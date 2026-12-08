use super::init_git_repo;
use super::load_config;
use super::run_git;
use super::write_plugin;
use super::write_plugin_with_version;
use crate::PluginGitMode;
use crate::installed_marketplaces::marketplace_install_root;
use crate::manager::PluginInstallRequest;
use crate::manager::PluginListBackgroundTaskOptions;
use crate::manager::PluginMarketplaceContext;
use crate::manager::PluginMarketplaceScope;
use crate::manager::PluginsConfigInput;
use crate::manager::PluginsManager;
use crate::marketplace_remove::MarketplaceRemoveRequest;
use crate::marketplace_remove::remove_marketplace;
use crate::marketplace_upgrade::ConfigLayerReload;
use crate::marketplace_upgrade::ConfiguredMarketplaceUpgradeOutcome;
use crate::store::PLUGIN_INSTALL_METADATA_FILE;
use crate::test_support::test_plugins_manager;
use crate::test_support::write_file;
use codex_config::CONFIG_TOML_FILE;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::test_support::PathBufExt;
use pretty_assertions::assert_eq;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use tempfile::TempDir;

const MANIFEST: &str = ".agents/plugins/marketplace.json";
const ACTIVATION_METADATA: &str = ".codex-marketplace-install.json";
const PACKAGE_PATH: &str = "plugins/package";
const PACKAGE_MANIFEST: &str = ".codex-plugin/plugin.json";

struct MarketplaceFixture {
    home: TempDir,
    repo: PathBuf,
    manager: PluginsManager,
    config: PluginsConfigInput,
    reload_config: ConfigLayerReload,
}

impl MarketplaceFixture {
    async fn new(configured_plugins: &[&str]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("remote-marketplace");
        let url = file_url(&repo);
        let mut config = format!(
            "[features]\nplugins = true\n\n[marketplaces.test]\nsource_type = \"git\"\nsource = {url:?}\n"
        );
        for name in configured_plugins {
            writeln!(config, "\n[plugins.\"{name}@test\"]\nenabled = true").unwrap();
        }
        write_file(&home.path().join(CONFIG_TOML_FILE), &config);
        let config = load_config(home.path(), home.path()).await;
        let stack = config.config_layer_stack.clone();
        let reload_config: ConfigLayerReload = Arc::new(move || Ok(stack.clone()));
        let manager = test_plugins_manager(home.path().to_path_buf());
        Self {
            home,
            repo,
            manager,
            config,
            reload_config,
        }
    }

    fn write_manifest(&self, plugins: &[JsonValue]) {
        let manifest = json!({ "name": "test", "plugins": plugins });
        write_file(&self.repo.join(MANIFEST), &manifest.to_string());
    }

    fn installed_marketplace(&self) -> PathBuf {
        marketplace_install_root(self.home.path()).join("test")
    }

    fn check_out_before_activation(&self) {
        // Reproduce the Git checkout written by marketplace/add for a file URL fixture.
        let installed = self.installed_marketplace();
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        run_git(
            self.home.path(),
            &["clone", &file_url(&self.repo), installed.to_str().unwrap()],
        );
        assert!(!installed.join(ACTIVATION_METADATA).exists());
    }

    fn upgrade(&self, mode: PluginGitMode) {
        let outcome = self
            .manager
            .upgrade_configured_marketplaces_for_config_with_mode(
                &self.config,
                Some("test"),
                mode,
                &self.reload_config,
            )
            .unwrap();
        assert_eq!(outcome.errors, Vec::new());
        assert_eq!(
            outcome.upgraded_roots,
            vec![self.installed_marketplace().abs()]
        );
    }

    async fn pin_marketplace(&mut self) {
        let config_path = self.home.path().join(CONFIG_TOML_FILE);
        let mut config: toml::Value =
            toml::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        config["marketplaces"]["test"]
            .as_table_mut()
            .unwrap()
            .insert("ref".to_string(), toml::Value::String(git_head(&self.repo)));
        write_file(&config_path, &toml::to_string(&config).unwrap());
        self.config = load_config(self.home.path(), self.home.path()).await;
        let stack = self.config.config_layer_stack.clone();
        self.reload_config = Arc::new(move || Ok(stack.clone()));
    }

    fn manual_upgrade(&self) -> ConfiguredMarketplaceUpgradeOutcome {
        self.manager
            .upgrade_configured_marketplaces_for_config(
                &self.config,
                Some("test"),
                &self.reload_config,
            )
            .unwrap()
    }

    fn context(&self) -> PluginMarketplaceContext {
        PluginMarketplaceContext {
            global_config: self.config.clone(),
            scopes: vec![PluginMarketplaceScope {
                cwd: None,
                config: self.config.clone(),
            }],
            load_errors: Vec::new(),
        }
    }

    async fn install(&self, name: &str) {
        self.manager
            .install_plugin(
                &self.config.config_layer_stack,
                PluginInstallRequest {
                    marketplace_path: self.installed_marketplace().join(MANIFEST).abs(),
                    plugin_name: name.to_string(),
                },
            )
            .await
            .unwrap();
    }

    fn metadata(&self, name: &str) -> JsonValue {
        serde_json::from_slice(
            &fs::read(self.cache(name).join(PLUGIN_INSTALL_METADATA_FILE)).unwrap(),
        )
        .unwrap()
    }

    fn cache(&self, name: &str) -> AbsolutePathBuf {
        self.manager
            .store
            .active_plugin_root(&plugin_id(name))
            .unwrap()
    }
}

fn plugin_id(name: &str) -> PluginId {
    PluginId::new(name.to_string(), "test".to_string()).unwrap()
}

fn file_url(repo: &Path) -> String {
    url::Url::from_directory_path(repo).unwrap().to_string()
}

fn git_entry(name: &str, repo: &Path, path: &str, sha: Option<&str>) -> JsonValue {
    let mut source = json!({ "source": "git-subdir", "url": file_url(repo), "path": path });
    if let Some(sha) = sha {
        source["sha"] = json!(sha);
    } else {
        source["ref"] = json!("HEAD");
    }
    json!({ "name": name, "source": source })
}

fn git_head(repo: &Path) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn commit_fixture(repo: &Path) {
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "update fixture"]);
}

#[derive(Debug, PartialEq, Eq)]
struct CacheEntry {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
    modified: SystemTime,
    permissions: fs::Permissions,
    #[cfg(unix)]
    inode: u64,
}

fn cache_snapshot(root: &Path) -> Vec<CacheEntry> {
    fn visit(root: &Path, path: &Path, entries: &mut Vec<CacheEntry>) {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let metadata = fs::metadata(path).unwrap();
        entries.push(CacheEntry {
            path: path.strip_prefix(root).unwrap().to_path_buf(),
            bytes: metadata.is_file().then(|| fs::read(path).unwrap()),
            modified: metadata.modified().unwrap(),
            permissions: metadata.permissions(),
            #[cfg(unix)]
            inode: metadata.ino(),
        });
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), entries);
            }
        }
    }

    let mut entries = Vec::new();
    visit(root, root, &mut entries);
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

#[tokio::test]
async fn upgrade_only_reinstalls_changed_pinned_git_plugins() {
    let stable = ["stable-one", "stable-two"];
    let fixture = MarketplaceFixture::new(&[stable[0], stable[1], "changed"]).await;
    let stable_repos = stable.map(|name| fixture.home.path().join(name));
    let mut entries = stable
        .iter()
        .zip(&stable_repos)
        .map(|(name, repo)| {
            write_plugin(repo, PACKAGE_PATH, name);
            init_git_repo(repo);
            git_entry(name, repo, PACKAGE_PATH, Some(&git_head(repo)))
        })
        .collect::<Vec<_>>();
    let changed_repo = fixture.home.path().join("changed");
    write_plugin(&changed_repo, PACKAGE_PATH, "changed");
    init_git_repo(&changed_repo);
    entries.push(git_entry(
        "changed",
        &changed_repo,
        PACKAGE_PATH,
        Some(&git_head(&changed_repo)),
    ));
    fixture.write_manifest(&entries);
    init_git_repo(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);

    let initial_config = fs::read(fixture.home.path().join(CONFIG_TOML_FILE)).unwrap();
    let stable_before = stable.map(|name| cache_snapshot(fixture.cache(name).as_path()));
    let changed_before = cache_snapshot(fixture.cache("changed").as_path());
    // The upgrade reports a refresh error if it even attempts to clone either stable plugin.
    for repo in stable_repos {
        fs::rename(&repo, repo.with_extension("unavailable")).unwrap();
    }

    write_plugin_with_version(&changed_repo, PACKAGE_PATH, "changed", Some("2.0.0"));
    commit_fixture(&changed_repo);
    entries[2]["source"]["sha"] = json!(git_head(&changed_repo));
    fixture.write_manifest(&entries);
    commit_fixture(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);
    let changed_after = cache_snapshot(fixture.cache("changed").as_path());
    assert_eq!(
        fixture.metadata("changed")["source"]["commit"],
        json!(git_head(&changed_repo))
    );
    assert_ne!(changed_after, changed_before);
    assert_eq!(
        fixture
            .manager
            .store
            .active_plugin_version(&plugin_id("changed"))
            .as_deref(),
        Some("2.0.0")
    );
    assert_eq!(
        stable.map(|name| cache_snapshot(fixture.cache(name).as_path())),
        stable_before
    );
    assert_eq!(
        fs::read(fixture.home.path().join(CONFIG_TOML_FILE)).unwrap(),
        initial_config
    );

    // A new manifest commit with identical sources must succeed even if all plugin repos are gone.
    fs::rename(&changed_repo, changed_repo.with_extension("unavailable")).unwrap();
    let manifest = fixture.repo.join(MANIFEST);
    write_file(&manifest, &(fs::read_to_string(&manifest).unwrap() + "\n"));
    commit_fixture(&fixture.repo);
    let cache_generation = fixture
        .manager
        .loaded_plugins_cache
        .lock()
        .unwrap()
        .generation;
    fixture.upgrade(PluginGitMode::Automatic);
    assert_eq!(
        fixture
            .manager
            .loaded_plugins_cache
            .lock()
            .unwrap()
            .generation,
        cache_generation
    );
    assert_eq!(
        stable.map(|name| cache_snapshot(fixture.cache(name).as_path())),
        stable_before
    );
    assert_eq!(
        cache_snapshot(fixture.cache("changed").as_path()),
        changed_after
    );
}

async fn first_activation_fixture(names: [&str; 3]) -> (MarketplaceFixture, [PathBuf; 3]) {
    let fixture = MarketplaceFixture::new(&names).await;
    let repos = names.map(|name| fixture.home.path().join(name));
    let entries: [_; 3] = std::array::from_fn(|index| {
        let name = names[index];
        let repo = &repos[index];
        write_plugin(repo, PACKAGE_PATH, name);
        init_git_repo(repo);
        git_entry(name, repo, PACKAGE_PATH, Some(&git_head(repo)))
    });
    fixture.write_manifest(&entries);
    init_git_repo(&fixture.repo);

    fixture.check_out_before_activation();
    for name in names {
        fixture.install(name).await;
    }
    (fixture, repos)
}

#[tokio::test]
async fn first_activation_at_same_commit_keeps_all_installed_caches() {
    let names = ["one", "two", "three"];
    let (fixture, repos) = first_activation_fixture(names).await;
    let before = names.map(|name| cache_snapshot(fixture.cache(name).as_path()));
    for repo in repos {
        fs::rename(&repo, repo.with_extension("unavailable")).unwrap();
    }

    fixture.upgrade(PluginGitMode::Automatic);

    let installed = fixture.installed_marketplace();
    assert!(installed.join(ACTIVATION_METADATA).is_file());
    assert_eq!(git_head(&installed), git_head(&fixture.repo));
    assert_eq!(
        names.map(|name| cache_snapshot(fixture.cache(name).as_path())),
        before
    );
}

#[tokio::test]
async fn remove_and_readd_only_reinstalls_plugins_whose_installed_pins_changed() {
    let stable = ["one", "two"];
    let (fixture, [one, two, changed]) = first_activation_fixture(["one", "two", "changed"]).await;
    let before = stable.map(|name| cache_snapshot(fixture.cache(name).as_path()));
    let old_cache = fixture.cache("changed");
    let old_revision = git_head(&fixture.installed_marketplace());
    let config_path = fixture.home.path().join(CONFIG_TOML_FILE);
    let added_config = fs::read(&config_path).unwrap();
    let removed = remove_marketplace(
        fixture.home.path().to_path_buf(),
        fixture.config.config_layer_stack.clone(),
        MarketplaceRemoveRequest {
            marketplace_name: "test".to_string(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        removed.removed_installed_root,
        Some(fixture.installed_marketplace().abs())
    );
    assert_eq!(fixture.cache("changed"), old_cache);
    write_plugin_with_version(&changed, PACKAGE_PATH, "changed", Some("2.0.0"));
    commit_fixture(&changed);
    fixture.write_manifest(&[
        git_entry("one", &one, PACKAGE_PATH, Some(&git_head(&one))),
        git_entry("two", &two, PACKAGE_PATH, Some(&git_head(&two))),
        git_entry("changed", &changed, PACKAGE_PATH, Some(&git_head(&changed))),
    ]);
    commit_fixture(&fixture.repo);
    // Re-create the add's config and checkout at B while the packages are still from A.
    fixture.check_out_before_activation();
    fs::write(config_path, added_config).unwrap();
    for repo in [one, two] {
        fs::rename(&repo, repo.with_extension("unavailable")).unwrap();
    }

    fixture.upgrade(PluginGitMode::Automatic);

    let installed = fixture.installed_marketplace();
    assert!(installed.join(ACTIVATION_METADATA).is_file());
    assert_ne!(git_head(&installed), old_revision);
    assert_eq!(git_head(&installed), git_head(&fixture.repo));
    assert_eq!(
        stable.map(|name| cache_snapshot(fixture.cache(name).as_path())),
        before
    );
    assert_ne!(fixture.cache("changed"), old_cache);
    assert_eq!(
        fixture
            .manager
            .store
            .active_plugin_version(&plugin_id("changed"))
            .as_deref(),
        Some("2.0.0")
    );
}

#[tokio::test]
async fn upgrade_reinstalls_when_the_pinned_source_or_active_cache_cannot_be_matched() {
    let names = [
        "ref-only",
        "sha-removed",
        "sha-added",
        "new-url",
        "new-path",
        "new-entry",
        "missing-cache",
    ];
    let fixture = MarketplaceFixture::new(&names).await;
    let package = fixture.home.path().join("package");
    for name in names {
        write_plugin(&package, &format!("plugins/{name}"), name);
    }
    write_plugin(&package, "plugins/moved", "new-path");
    init_git_repo(&package);
    let sha = git_head(&package);
    let mirror = fixture.home.path().join("mirror");
    run_git(
        fixture.home.path(),
        &["clone", package.to_str().unwrap(), mirror.to_str().unwrap()],
    );

    let mut before = names
        .map(|name| git_entry(name, &package, &format!("plugins/{name}"), Some(&sha)))
        .to_vec();
    let mut after = before.clone();
    before[0] = git_entry("ref-only", &package, "plugins/ref-only", /*sha*/ None);
    after[0] = before[0].clone();
    after[1] = git_entry(
        "sha-removed",
        &package,
        "plugins/sha-removed",
        /*sha*/ None,
    );
    before[2] = git_entry(
        "sha-added",
        &package,
        "plugins/sha-added",
        /*sha*/ None,
    );
    after[3]["source"]["url"] = json!(file_url(&mirror));
    after[4]["source"]["path"] = json!("plugins/moved");
    before.remove(5);
    fixture.write_manifest(&before);
    init_git_repo(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);
    fixture
        .manager
        .store
        .install(
            package.join("plugins/new-entry").abs(),
            plugin_id("new-entry"),
        )
        .unwrap();
    assert_eq!(
        fixture.metadata("ref-only")["source"],
        json!({
            "kind": "git",
            "url": file_url(&package),
            "path": "plugins/ref-only",
            "commit": sha,
            "pinned": false,
        })
    );
    fs::remove_dir_all(fixture.cache("missing-cache")).unwrap();
    for name in &names[..6] {
        write_file(&fixture.cache(name).join("old-cache"), "to be replaced");
    }

    fixture.write_manifest(&after);
    commit_fixture(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);
    for name in names {
        let cache = fixture.cache(name);
        assert!(
            cache.join(PACKAGE_MANIFEST).is_file(),
            "missing cache for {name}"
        );
        assert!(!cache.join("old-cache").exists(), "stale cache for {name}");
    }
}

#[tokio::test]
async fn explicit_install_replaces_a_matching_git_generation_and_uninstall_removes_its_record() {
    let (fixture, [repo, _, _]) = first_activation_fixture(["package", "two", "three"]).await;
    let old_file = fixture.cache("package").join("old-cache");
    write_file(&old_file, "explicit repair");
    fixture.install("package").await;

    assert!(!old_file.as_path().exists());
    assert_eq!(
        fixture.metadata("package"),
        json!({
            "schema_version": 1,
            "source": {
                "kind": "git",
                "url": file_url(&repo),
                "path": PACKAGE_PATH,
                "commit": git_head(&repo),
                "pinned": true,
            },
            "manifest": "packaged",
        })
    );
    let installed = fixture.cache("package");
    assert_eq!(
        fs::read_dir(installed.as_path().parent().unwrap())
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        fs::read_dir(installed.as_path()).unwrap().count(),
        fs::read_dir(repo.join(PACKAGE_PATH)).unwrap().count() + 1
    );

    fixture
        .manager
        .uninstall_plugin("package@test".to_string())
        .await
        .unwrap();
    assert!(!installed.join(PLUGIN_INSTALL_METADATA_FILE).exists());
    assert!(!fixture.manager.store.is_installed(&plugin_id("package")));
}

#[tokio::test]
async fn git_install_replaces_a_forged_record_before_a_later_refresh() {
    let fixture = MarketplaceFixture::new(&["package"]).await;
    let repo = fixture.home.path().join("package");
    write_plugin_with_version(&repo, PACKAGE_PATH, "package", Some("1.0.0"));
    write_file(&repo.join(PACKAGE_PATH).join("marker"), "desired payload");
    init_git_repo(&repo);
    let desired_commit = git_head(&repo);

    let forged = json!({
        "schema_version": 1,
        "source": {
            "kind": "git",
            "url": file_url(&repo),
            "path": PACKAGE_PATH,
            "commit": desired_commit,
            "pinned": true,
        },
        "manifest": "packaged",
    });
    write_file(
        &repo.join(PACKAGE_PATH).join(PLUGIN_INSTALL_METADATA_FILE),
        &forged.to_string(),
    );
    write_file(&repo.join(PACKAGE_PATH).join("marker"), "initial payload");
    commit_fixture(&repo);
    let initial_commit = git_head(&repo);

    fixture.write_manifest(&[git_entry(
        "package",
        &repo,
        PACKAGE_PATH,
        Some(&initial_commit),
    )]);
    init_git_repo(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);
    fixture.install("package").await;
    assert_eq!(
        fixture.metadata("package")["source"]["commit"],
        json!(initial_commit)
    );

    fixture.write_manifest(&[git_entry(
        "package",
        &repo,
        PACKAGE_PATH,
        Some(&desired_commit),
    )]);
    commit_fixture(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);
    assert_eq!(fixture.metadata("package"), forged);
    assert_eq!(
        fs::read_to_string(fixture.cache("package").join("marker")).unwrap(),
        "desired payload"
    );
}

#[tokio::test]
async fn ordinary_and_forced_list_refresh_skip_matching_git_sources_before_clone() {
    let names = ["one", "two", "three"];
    let (fixture, repos) = first_activation_fixture(names).await;
    let before = names.map(|name| cache_snapshot(fixture.cache(name).as_path()));
    for repo in repos {
        fs::rename(&repo, repo.with_extension("unavailable")).unwrap();
    }

    let manager = Arc::new(test_plugins_manager(fixture.home.path().to_path_buf()));
    let context = fixture.context();
    let marketplaces = manager
        .list_marketplaces_for_context(&context, /*include_openai_curated*/ false)
        .unwrap()
        .marketplaces;
    let mut completion = manager.non_curated_cache_refresh_completion.subscribe();
    manager.maybe_start_plugin_list_background_tasks(
        &context,
        /*auth*/ None,
        PluginListBackgroundTaskOptions {
            local_marketplaces: marketplaces,
            remote_catalog_cache_refresh_scopes: Default::default(),
        },
        /*on_effective_plugins_changed*/ None,
    );
    tokio::time::timeout(std::time::Duration::from_secs(20), completion.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(
        manager
            .non_curated_cache_refresh_state
            .read()
            .unwrap()
            .last_refreshed
            .is_some()
    );

    let manager = Arc::new(test_plugins_manager(fixture.home.path().to_path_buf()));
    assert!(
        !manager
            .refresh_non_curated_plugin_cache_for_context(&context)
            .await
    );
    assert!(
        manager
            .non_curated_cache_refresh_state
            .read()
            .unwrap()
            .last_refreshed
            .is_some()
    );
    assert_eq!(
        before,
        names.map(|name| cache_snapshot(fixture.cache(name).as_path()))
    );
}

#[tokio::test]
async fn list_refresh_installs_same_version_when_git_provenance_is_missing_or_invalid() {
    let names = ["legacy", "invalid", "future"];
    let (fixture, repos) = first_activation_fixture(names).await;
    fixture
        .manager
        .store
        .install(repos[0].join(PACKAGE_PATH).abs(), plugin_id("legacy"))
        .unwrap();
    fs::write(
        fixture.cache("invalid").join(PLUGIN_INSTALL_METADATA_FILE),
        b"not JSON",
    )
    .unwrap();
    let mut future = fixture.metadata("future");
    future["schema_version"] = json!(2);
    fs::write(
        fixture.cache("future").join(PLUGIN_INSTALL_METADATA_FILE),
        future.to_string().as_bytes(),
    )
    .unwrap();
    for name in names {
        write_file(&fixture.cache(name).join("stale"), "must be replaced");
    }

    let manager = Arc::new(test_plugins_manager(fixture.home.path().to_path_buf()));
    assert!(
        manager
            .refresh_non_curated_plugin_cache_for_context(&fixture.context())
            .await
    );
    for (name, repo) in names.into_iter().zip(&repos) {
        assert_eq!(fixture.metadata(name)["schema_version"], json!(1));
        assert_eq!(
            fixture.metadata(name)["source"]["commit"],
            json!(git_head(repo))
        );
        assert!(!fixture.cache(name).join("stale").as_path().exists());
    }
}

#[tokio::test]
async fn list_refresh_replaces_a_changed_injected_fallback_at_the_same_git_pin_and_version() {
    let fixture = MarketplaceFixture::new(&["fallback", "packaged"]).await;
    let fallback_repo = fixture.home.path().join("fallback");
    write_file(
        &fallback_repo.join(PACKAGE_PATH).join("payload"),
        "from Git",
    );
    init_git_repo(&fallback_repo);
    let packaged_repo = fixture.home.path().join("packaged");
    write_plugin(&packaged_repo, PACKAGE_PATH, "packaged");
    init_git_repo(&packaged_repo);
    let mut entries = [
        git_entry(
            "fallback",
            &fallback_repo,
            PACKAGE_PATH,
            Some(&git_head(&fallback_repo)),
        ),
        git_entry(
            "packaged",
            &packaged_repo,
            PACKAGE_PATH,
            Some(&git_head(&packaged_repo)),
        ),
    ];
    entries[0]["description"] = json!("old description");
    entries[1]["description"] = json!("unused old description");
    fixture.write_manifest(&entries);
    init_git_repo(&fixture.repo);
    fixture.upgrade(PluginGitMode::Manual);

    let manager = Arc::new(test_plugins_manager(fixture.home.path().to_path_buf()));
    let context = fixture.context();
    assert!(
        !manager
            .refresh_non_curated_plugin_cache_for_context(&context)
            .await
    );
    let before = fixture.metadata("fallback");
    let packaged_before = cache_snapshot(fixture.cache("packaged").as_path());
    fs::rename(&packaged_repo, packaged_repo.with_extension("unavailable")).unwrap();

    entries[0]["description"] = json!("new description");
    entries[1]["description"] = json!("unused new description");
    write_file(
        &fixture.installed_marketplace().join(MANIFEST),
        &json!({ "name": "test", "plugins": entries }).to_string(),
    );
    assert!(
        manager
            .refresh_non_curated_plugin_cache_for_context(&context)
            .await
    );
    assert!(
        manager
            .non_curated_cache_refresh_state
            .read()
            .unwrap()
            .last_refreshed
            .as_ref()
            .unwrap()
            .configured_plugin_sources
            .iter()
            .any(|source| {
                source
                    .git_manifest_fallback
                    .as_deref()
                    .is_some_and(|fallback| fallback.contains("new description"))
            })
    );
    let after = fixture.metadata("fallback");
    assert_eq!(before["source"], after["source"]);
    assert_ne!(before["manifest"], after["manifest"]);
    let contents = fs::read_to_string(fixture.cache("fallback").join(PACKAGE_MANIFEST)).unwrap();
    let manifest: JsonValue = serde_json::from_str(&contents).unwrap();
    assert_eq!(manifest["description"], json!("new description"));
    assert_eq!(
        cache_snapshot(fixture.cache("packaged").as_path()),
        packaged_before
    );
}

#[tokio::test]
async fn manual_upgrade_retries_a_stale_git_install_at_the_same_marketplace_revision() {
    retry_stale_git_install(PluginGitMode::Manual).await;
}

#[tokio::test]
async fn startup_retries_a_stale_git_install_at_the_same_marketplace_revision() {
    retry_stale_git_install(PluginGitMode::Automatic).await;
}

async fn retry_stale_git_install(retry_mode: PluginGitMode) {
    let mut fixture = MarketplaceFixture::new(&["stable-one", "stable-two", "package"]).await;
    let stable = ["stable-one", "stable-two"];
    let stable_repos = stable.map(|name| fixture.home.path().join(name));
    let mut entries = Vec::new();
    for (name, repo) in stable.into_iter().zip(&stable_repos) {
        write_plugin(repo, PACKAGE_PATH, name);
        init_git_repo(repo);
        entries.push(git_entry(name, repo, PACKAGE_PATH, Some(&git_head(repo))));
    }

    let package = fixture.home.path().join("package");
    write_plugin_with_version(&package, PACKAGE_PATH, "package", Some("1.0.0"));
    write_file(&package.join(PACKAGE_PATH).join("marker"), "old");
    init_git_repo(&package);
    entries.push(git_entry(
        "package",
        &package,
        PACKAGE_PATH,
        Some(&git_head(&package)),
    ));
    fixture.write_manifest(&entries);
    init_git_repo(&fixture.repo);
    fixture.pin_marketplace().await;
    fixture.upgrade(PluginGitMode::Manual);
    let installed_before = fixture.metadata("package");
    let cache_before = cache_snapshot(fixture.cache("package").as_path());
    let stable_before = stable.map(|name| cache_snapshot(fixture.cache(name).as_path()));

    write_file(&package.join(PACKAGE_PATH).join("marker"), "new");
    commit_fixture(&package);
    let new_sha = git_head(&package);
    entries[2]["source"]["sha"] = json!(new_sha);
    fixture.write_manifest(&entries);
    commit_fixture(&fixture.repo);
    fixture.pin_marketplace().await;
    let offline = package.with_extension("unavailable");
    fs::rename(&package, &offline).unwrap();
    for repo in stable_repos {
        // Any attempted reinstall of a stable plugin would fail.
        fs::rename(&repo, repo.with_extension("unavailable")).unwrap();
    }

    for changed_checkout in [true, false] {
        let failed = fixture.manual_upgrade();
        let expected_roots = if changed_checkout {
            vec![fixture.installed_marketplace().abs()]
        } else {
            Vec::new()
        };
        assert_eq!(failed.upgraded_roots, expected_roots);
        assert!(!failed.plugin_cache_refreshed);
        assert_eq!(failed.errors.len(), 1);
        assert_eq!(failed.errors[0].marketplace_name, "test");
        assert!(
            failed.errors[0]
                .message
                .contains("failed to materialize plugin source for package@test")
        );
        assert_eq!(fixture.metadata("package"), installed_before);
        assert_eq!(
            cache_snapshot(fixture.cache("package").as_path()),
            cache_before
        );
    }

    fs::rename(offline, &package).unwrap();
    // The configured SHA is already active. An attempted marketplace Git operation would fail.
    fs::rename(&fixture.repo, fixture.repo.with_extension("unavailable")).unwrap();
    match retry_mode {
        PluginGitMode::Manual | PluginGitMode::NonInteractive => {
            let repaired = fixture.manual_upgrade();
            assert_eq!(repaired.selected_marketplaces, vec!["test".to_string()]);
            assert!(repaired.upgraded_roots.is_empty());
            assert!(repaired.errors.is_empty());
            assert!(repaired.plugin_cache_refreshed);
        }
        PluginGitMode::Automatic => {
            assert_eq!(run_startup_upgrade(&fixture).await, 1);
        }
    }
    assert_eq!(
        fixture.metadata("package")["source"]["commit"],
        json!(new_sha)
    );
    assert_eq!(
        fs::read_to_string(fixture.cache("package").join("marker")).unwrap(),
        "new"
    );
    assert_eq!(
        stable.map(|name| cache_snapshot(fixture.cache(name).as_path())),
        stable_before
    );

    fs::rename(&package, package.with_extension("unavailable")).unwrap();
    let repaired_cache = cache_snapshot(fixture.cache("package").as_path());
    let settled = fixture.manual_upgrade();
    assert!(settled.upgraded_roots.is_empty());
    assert!(settled.errors.is_empty());
    assert!(!settled.plugin_cache_refreshed);
    assert_eq!(run_startup_upgrade(&fixture).await, 0);
    assert_eq!(
        cache_snapshot(fixture.cache("package").as_path()),
        repaired_cache
    );
}

async fn run_startup_upgrade(fixture: &MarketplaceFixture) -> usize {
    let manager = Arc::new(test_plugins_manager(fixture.home.path().to_path_buf()));
    let (notify, changes) = tokio::sync::mpsc::unbounded_channel();
    let reload_config = fixture.reload_config.clone();
    let commit_manager = Arc::clone(&manager);
    manager.maybe_start_configured_marketplace_auto_upgrade(
        &fixture.config,
        Arc::new(move |mut prepared| {
            let outcome = commit_manager.commit_marketplace_upgrade(
                &mut prepared,
                &reload_config,
                &mut Vec::new(),
            )?;
            if !outcome.upgraded_roots.is_empty() || outcome.plugin_cache_refreshed {
                let _ = notify.send(());
            }
            Ok(outcome)
        }),
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        let _permit = manager
            .plugin_mutation_gate()
            .acquire_owned()
            .await
            .unwrap();
    })
    .await
    .expect("startup marketplace upgrade should finish");
    // Let the callback queued by the worker run before inspecting notifications.
    tokio::task::yield_now().await;
    changes.len()
}

#[tokio::test]
async fn unchanged_marketplace_installs_a_missing_pin_record_once_and_skips_ref_only_plugins() {
    let mut fixture = MarketplaceFixture::new(&["legacy", "tracked"]).await;
    let legacy = fixture.home.path().join("legacy");
    let tracked = fixture.home.path().join("tracked");
    write_plugin_with_version(&legacy, PACKAGE_PATH, "legacy", Some("1.0.0"));
    init_git_repo(&legacy);
    write_plugin(&tracked, PACKAGE_PATH, "tracked");
    init_git_repo(&tracked);
    fixture.write_manifest(&[
        git_entry("legacy", &legacy, PACKAGE_PATH, Some(&git_head(&legacy))),
        git_entry("tracked", &tracked, PACKAGE_PATH, None),
    ]);
    init_git_repo(&fixture.repo);
    fixture.pin_marketplace().await;
    fixture.upgrade(PluginGitMode::Manual);

    fixture
        .manager
        .store
        .install(legacy.join(PACKAGE_PATH).abs(), plugin_id("legacy"))
        .unwrap();
    assert!(
        !fixture
            .cache("legacy")
            .join(PLUGIN_INSTALL_METADATA_FILE)
            .as_path()
            .exists()
    );
    let tracked_before = cache_snapshot(fixture.cache("tracked").as_path());
    fs::rename(&tracked, tracked.with_extension("unavailable")).unwrap();

    let repaired = fixture.manual_upgrade();
    assert!(repaired.upgraded_roots.is_empty());
    assert!(repaired.errors.is_empty());
    assert!(repaired.plugin_cache_refreshed);
    assert_eq!(
        fixture.metadata("legacy")["source"]["commit"],
        json!(git_head(&legacy))
    );

    fs::rename(&legacy, legacy.with_extension("unavailable")).unwrap();
    let settled = fixture.manual_upgrade();
    assert!(settled.upgraded_roots.is_empty());
    assert!(settled.errors.is_empty());
    assert!(!settled.plugin_cache_refreshed);
    assert_eq!(
        cache_snapshot(fixture.cache("tracked").as_path()),
        tracked_before
    );
}

#[tokio::test]
async fn unpinned_refresh_preserves_legacy_generation_until_version_changes() {
    let fixture = MarketplaceFixture::new(&["tracked"]).await;
    let tracked = fixture.home.path().join("tracked");
    write_plugin_with_version(&tracked, PACKAGE_PATH, "tracked", Some("1.0.0"));
    init_git_repo(&tracked);
    fixture.write_manifest(&[git_entry("tracked", &tracked, PACKAGE_PATH, None)]);
    init_git_repo(&fixture.repo);
    fixture.check_out_before_activation();
    fixture
        .manager
        .store
        .install(tracked.join(PACKAGE_PATH).abs(), plugin_id("tracked"))
        .unwrap();

    let cache = fixture.cache("tracked");
    let before = cache_snapshot(cache.as_path());
    assert!(!cache.join(PLUGIN_INSTALL_METADATA_FILE).as_path().exists());
    let refresh = || {
        crate::loader::refresh_non_curated_plugin_cache_detailed(
            fixture.home.path(),
            &[fixture.installed_marketplace().abs()],
            &[plugin_id("tracked").as_key()],
            PluginGitMode::Manual,
        )
        .unwrap()
    };

    let unchanged = refresh();
    assert!(unchanged.errors.is_empty(), "{:?}", unchanged.errors);
    assert!(!unchanged.cache_refreshed);
    assert_eq!(cache_snapshot(cache.as_path()), before);

    write_plugin_with_version(&tracked, PACKAGE_PATH, "tracked", Some("2.0.0"));
    commit_fixture(&tracked);
    let updated = refresh();
    assert!(updated.errors.is_empty(), "{:?}", updated.errors);
    assert!(updated.cache_refreshed);
    assert_eq!(
        fixture.metadata("tracked")["source"]["commit"],
        json!(git_head(&tracked))
    );
    assert_eq!(
        fixture.metadata("tracked")["source"]["pinned"],
        json!(false)
    );
}
