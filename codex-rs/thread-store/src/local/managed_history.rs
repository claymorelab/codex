//! Restores the selected physical rollout when an opted-in host moves its managed home.
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_state::StateRuntime;
use codex_state::ThreadMetadata;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;

use super::LocalThreadStore;
use super::rollout_lineage::RolloutLineage;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

const DIR: &str = ".managed-history";
#[derive(Deserialize, Serialize)]
struct Roots {
    installation: String,
    homes: Vec<PathBuf>,
}

fn invalid(reason: &str) -> ThreadStoreError {
    ThreadStoreError::InvalidRequest {
        message: format!("Cannot restore selected rollout: {reason}"),
    }
}

fn storage(e: io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("Managed history storage: {}", e.kind()),
    }
}

fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("Invalid managed history record"));
    }
    fs::read(path)
}

fn directory(home: &Path) -> io::Result<PathBuf> {
    let dir = home.join(DIR);
    if fs::symlink_metadata(&dir)?.is_dir() {
        Ok(dir)
    } else {
        Err(io::Error::other("Invalid managed history directory"))
    }
}

fn persist(dir: &Path, name: &str, value: &[u8], replace: bool) -> io::Result<()> {
    let path = dir.join(name);
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(value)?;
    tmp.as_file().sync_all()?;
    if replace {
        tmp.persist(path)?;
    } else if let Err(e) = tmp.persist_noclobber(&path)
        && (e.error.kind() != io::ErrorKind::AlreadyExists || read_file(&path)? != value)
    {
        return Err(io::Error::other("Conflicting managed history record"));
    }
    fs::File::open(dir)?.sync_all()
}

impl LocalThreadStore {
    /// Bind the host's current managed home to its persistent installation identity.
    pub fn record_managed_home(home: &Path, installation: &str) -> io::Result<()> {
        let logical = home.to_path_buf();
        if !logical.is_absolute()
            || logical
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(io::Error::other("Invalid managed root"));
        }
        let home = home.canonicalize()?;
        match fs::create_dir(home.join(DIR)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let dir = directory(&home)?;
        let lock = fs::File::open(&dir)?;
        lock.lock()?;
        let mut record: Roots = match read_file(&dir.join("roots.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Roots {
                installation: installation.into(),
                homes: Vec::new(),
            },
            Err(e) => return Err(e),
        };
        if record.installation != installation {
            return Err(io::Error::other(
                "Managed home installation identity changed",
            ));
        }
        let old_len = record.homes.len();
        for observed in [home, logical] {
            if !record.homes.contains(&observed) {
                record.homes.push(observed);
            }
        }
        if old_len != record.homes.len() {
            persist(&dir, "roots.json", &serde_json::to_vec(&record)?, true)?;
        }
        Ok(())
    }

    fn managed_roots(&self) -> ThreadStoreResult<Option<(PathBuf, Roots)>> {
        if !cfg!(any(target_os = "ios", test)) {
            return Ok(None);
        }
        let home = self.config.codex_home.as_path();
        let dir = match directory(home) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage(e)),
        };
        let roots: Roots =
            serde_json::from_slice(&read_file(&dir.join("roots.json")).map_err(storage)?)
                .map_err(|_| invalid("invalid root record"))?;
        let id = read_file(&home.join("installation_id")).map_err(storage)?;
        if std::str::from_utf8(&id).ok().map(str::trim) != Some(roots.installation.as_str()) {
            return Err(invalid("installation identity changed"));
        }
        Ok(Some((dir, roots)))
    }

    pub(super) fn was_relocated(&self, thread: ThreadId) -> ThreadStoreResult<bool> {
        let Some((dir, _)) = self.managed_roots()? else {
            return Ok(false);
        };
        Ok(dir
            .join(format!("verified-{thread}"))
            .try_exists()
            .map_err(storage)?)
    }

    pub(super) fn remember_lineage(&self, lineage: &RolloutLineage) -> ThreadStoreResult<()> {
        let Some((dir, _)) = self.managed_roots()? else {
            return Ok(());
        };
        let home = self.config.codex_home.canonicalize().map_err(storage)?;
        for segment in lineage.segments() {
            let path = segment.rollout_path.canonicalize().map_err(storage)?;
            let locations = locations(&path, segment.rollout_id)?;
            let plain = codex_rollout::plain_rollout_path(&path);
            if !locations.iter().any(|suffix| home.join(suffix) == plain) {
                return Err(invalid("source outside managed locations"));
            }
            let name = plain
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| invalid("invalid source name"))?;
            persist(
                &dir,
                &format!("source-{}", segment.rollout_id),
                name.as_bytes(),
                false,
            )
            .map_err(storage)?;
        }
        Ok(())
    }

    pub(super) async fn managed_source(&self, id: ThreadId) -> ThreadStoreResult<PathBuf> {
        let Some((dir, roots)) = self.managed_roots()? else {
            return Err(invalid("missing source provenance"));
        };
        let name = match read_file(&dir.join(format!("source-{id}"))) {
            Ok(bytes) => {
                let name = PathBuf::from(
                    String::from_utf8(bytes).map_err(|_| invalid("invalid source name"))?,
                );
                if name.components().count() != 1 {
                    return Err(invalid("invalid source name"));
                }
                name
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let db = self
                    .state_db()
                    .await
                    .ok_or_else(|| invalid("missing source index"))?;
                let row = db
                    .get_thread(id)
                    .await
                    .map_err(|_| invalid("unavailable source index"))?
                    .ok_or_else(|| invalid("unproven source rollout"))?;
                let plain = codex_rollout::plain_rollout_path(&row.rollout_path);
                let paths = locations(&plain, id)?;
                if !roots
                    .homes
                    .iter()
                    .any(|root| paths.iter().any(|s| root.join(s) == plain))
                {
                    return Err(invalid("unproven source path"));
                }
                plain
            }
            Err(e) => return Err(storage(e)),
        };
        unique(
            &self.config.codex_home.canonicalize().map_err(storage)?,
            &locations(&name, id)?,
        )
    }

    pub(super) async fn recover_selection(
        &self,
        db: &StateRuntime,
        mut row: ThreadMetadata,
        held_writer: Option<&super::WriterLockGuard>,
    ) -> ThreadStoreResult<ThreadMetadata> {
        if !cfg!(any(target_os = "ios", test))
            || row.history_mode != ThreadHistoryMode::Paginated
            || row.rollout_path.starts_with(&self.config.codex_home)
        {
            return Ok(row);
        }
        let Some((dir, roots)) = self.managed_roots()? else {
            return Ok(row);
        };
        let home = self.config.codex_home.canonicalize().map_err(storage)?;
        if row.rollout_path.starts_with(&home) {
            return Ok(row);
        }
        // Direct resume/revert already own this thread's non-reentrant file lock.
        let _guard = match held_writer {
            Some(guard) => guard.clone(),
            None => self.acquire_writer_lock(row.id)?,
        };
        row = db
            .get_thread(row.id)
            .await
            .map_err(|_| invalid("unavailable selection"))?
            .ok_or_else(|| invalid("selection disappeared"))?;
        if row.rollout_path.starts_with(&home) {
            let id = codex_rollout::rollout_id_from_path(&row.rollout_path)
                .ok_or_else(|| invalid("invalid winning selection"))?;
            self.verified_selected(&home, &row, id).await?;
            persist(&dir, &format!("verified-{}", row.id), b"", false).map_err(storage)?;
            return Ok(row);
        }
        let id = codex_rollout::rollout_id_from_path(&row.rollout_path)
            .ok_or_else(|| invalid("invalid selected name"))?;
        let paths = locations(&row.rollout_path, id)?;
        let suffix = &paths[usize::from(row.archived_at.is_some())];
        let plain = codex_rollout::plain_rollout_path(&row.rollout_path);
        let old = roots
            .homes
            .iter()
            .position(|root| root.join(suffix) == plain)
            .ok_or_else(|| ThreadStoreError::Conflict {
                message: "Previous managed home cannot be authenticated. Original selection retained; retry when the prior installation record is available.".into()
            })?;
        let candidate = self.verified_selected(&home, &row, id).await?;
        persist(
            &dir,
            &format!("selection-{old}-{}-{id}", row.id),
            &serde_json::to_vec(&row.rollout_path).map_err(|_| invalid("invalid selection"))?,
            false,
        )
        .map_err(storage)?;
        persist(&dir, &format!("verified-{}", row.id), b"", false).map_err(storage)?;
        if !db
            .replace_rollout_path_if_current(row.id, &row.rollout_path, &candidate)
            .await
            .map_err(|_| invalid("conditional update failed"))?
        {
            // A simultaneous conditional update can win even while new writers are fenced.
            // Trust the winning selection only after checking its physical identity and sources.
            let winner = db
                .get_thread(row.id)
                .await
                .map_err(|_| invalid("unavailable winning selection"))?
                .ok_or_else(|| invalid("winning selection disappeared"))?;
            if winner.rollout_path.starts_with(&home)
                && winner.history_mode == ThreadHistoryMode::Paginated
            {
                let winner_id = codex_rollout::rollout_id_from_path(&winner.rollout_path)
                    .ok_or_else(|| invalid("invalid winning selection"))?;
                let checked = self.verified_selected(&home, &winner, winner_id).await?;
                if codex_rollout::plain_rollout_path(&checked)
                    == codex_rollout::plain_rollout_path(&winner.rollout_path)
                {
                    return Ok(winner);
                }
            }
            return Err(ThreadStoreError::Conflict {
                message: "Selection changed during recovery; retry the current selection".into(),
            });
        }
        row.rollout_path = candidate;
        Ok(row)
    }

    async fn verified_selected(
        &self,
        home: &Path,
        row: &ThreadMetadata,
        id: ThreadId,
    ) -> ThreadStoreResult<PathBuf> {
        let paths = locations(&row.rollout_path, id)?;
        let candidate = unique(home, &paths)?;
        if codex_rollout::plain_rollout_path(&candidate)
            != home.join(&paths[usize::from(row.archived_at.is_some())])
        {
            return Err(invalid("selected archive scope changed"));
        }
        if codex_rollout::thread_id_from_rollout_path(&candidate) != Some(row.id) {
            return Err(invalid("wrong selected thread"));
        }
        Box::pin(self.verified_relocation_lineage(row.id, candidate.clone())).await?;
        Ok(candidate)
    }
}

fn locations(path: &Path, id: ThreadId) -> ThreadStoreResult<[PathBuf; 2]> {
    let plain = codex_rollout::plain_rollout_path(path);
    let name = plain
        .file_name()
        .ok_or_else(|| invalid("missing rollout name"))?;
    if codex_rollout::rollout_id_from_path(&plain) != Some(id) {
        return Err(invalid("physical identity mismatch"));
    }
    let (year, month, day) =
        codex_rollout::rollout_date_parts(name).ok_or_else(|| invalid("invalid rollout date"))?;
    Ok([
        PathBuf::from(codex_rollout::SESSIONS_SUBDIR)
            .join(year)
            .join(month)
            .join(day)
            .join(name),
        PathBuf::from(codex_rollout::ARCHIVED_SESSIONS_SUBDIR).join(name),
    ])
}

fn unique(home: &Path, suffixes: &[PathBuf]) -> ThreadStoreResult<PathBuf> {
    let mut found = None;
    for suffix in suffixes {
        let plain = home.join(suffix);
        for path in [
            plain.clone(),
            codex_rollout::compressed_rollout_path(&plain),
        ] {
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(storage(e)),
                Ok(meta) if !meta.is_file() || path.canonicalize().map_err(storage)? != path => {
                    return Err(invalid("invalid managed file or symbolic link"));
                }
                Ok(_) => {}
            }
            if found.replace(path).is_some() {
                return Err(invalid("ambiguous physical rollout"));
            }
        }
    }
    found.ok_or_else(|| invalid("missing selected or source rollout"))
}
