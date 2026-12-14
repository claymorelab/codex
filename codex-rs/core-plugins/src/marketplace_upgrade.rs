mod activation;
pub(crate) mod git;

use self::activation::InstalledMarketplaceSnapshot;
use self::activation::activate_marketplace_root;
use self::activation::installed_marketplace_metadata_matches;
use self::activation::installed_marketplace_snapshot_changed_error;
use self::activation::read_installed_marketplace_snapshot;
use self::activation::write_installed_marketplace_metadata;
use self::git::clone_git_source;
use self::git::git_remote_revision;
use crate::PluginGitMode;
use crate::installed_marketplaces::marketplace_install_root;
use crate::marketplace::validate_marketplace_root;
use crate::marketplace_add::MarketplaceSource;
use crate::marketplace_policy::MarketplacePolicy;
use crate::marketplace_policy::validate_marketplace_name_for_add;
use codex_config::ConfigLayerStack;
use codex_config::types::MarketplaceConfig;
use codex_config::types::MarketplaceSourceType;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

/// Reloads configuration with the initiating operation's settings. Called only on a blocking worker.
pub type ConfigLayerReload = Arc<dyn Fn() -> std::io::Result<ConfigLayerStack> + Send + Sync>;

const MARKETPLACE_UPGRADE_GIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplaceUpgradeError {
    pub marketplace_name: String,
    pub message: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfiguredMarketplaceUpgradeOutcome {
    pub selected_marketplaces: Vec<String>,
    pub upgraded_roots: Vec<AbsolutePathBuf>,
    /// Set by the plugin manager when refresh changes an installed generation.
    pub plugin_cache_refreshed: bool,
    pub errors: Vec<ConfiguredMarketplaceUpgradeError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfiguredGitMarketplace {
    name: String,
    source: String,
    ref_name: Option<String>,
    sparse_paths: Vec<String>,
}

#[derive(Default)]
struct ConfiguredGitMarketplaceLoadOutcome {
    marketplaces: Vec<ConfiguredGitMarketplace>,
    errors: Vec<ConfiguredMarketplaceUpgradeError>,
}

impl ConfiguredMarketplaceUpgradeOutcome {
    pub fn all_succeeded(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Piko supplies per-request plugin access for exactly this generated Git namespace.
pub fn is_piko_marketplace_name(name: &str) -> bool {
    name.strip_prefix("piko-source-").is_some_and(|suffix| {
        suffix.len() == 24
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub fn configured_git_marketplace_names(config_layer_stack: &ConfigLayerStack) -> Vec<String> {
    let mut names = load_configured_git_marketplaces(config_layer_stack)
        .marketplaces
        .into_iter()
        .map(|marketplace| marketplace.name)
        .collect::<Vec<_>>();
    names.sort_unstable();
    names
}

pub fn upgrade_configured_git_marketplaces(
    codex_home: &Path,
    config_layer_stack: &ConfigLayerStack,
    marketplace_name: Option<&str>,
    reload_config: &ConfigLayerReload,
) -> ConfiguredMarketplaceUpgradeOutcome {
    upgrade_configured_git_marketplaces_with_mode(
        codex_home,
        config_layer_stack,
        marketplace_name,
        PluginGitMode::Manual,
        reload_config,
    )
}

/// Applies the initiating operation's Git trust policy to every selected marketplace.
pub(crate) fn upgrade_configured_git_marketplaces_with_mode(
    codex_home: &Path,
    config_layer_stack: &ConfigLayerStack,
    marketplace_name: Option<&str>,
    mode: PluginGitMode,
    reload_config: &ConfigLayerReload,
) -> ConfiguredMarketplaceUpgradeOutcome {
    let (mut outcome, staged) = stage_configured_git_marketplaces(
        codex_home,
        config_layer_stack,
        marketplace_name,
        /*allowed_plugin_names*/ None,
        mode,
    );
    let mut cleanup = Vec::new();
    for marketplace in staged {
        if !marketplace.checkout_changed() {
            continue;
        }
        let name = marketplace.name().to_string();
        let result = reload_config()
            .map_err(config_reload_error)
            .and_then(|config| marketplace.activate(&config, reload_config, &mut cleanup));
        match result {
            Ok(Some(root)) => outcome.upgraded_roots.push(root),
            Ok(None) => {}
            Err(message) => outcome.errors.push(ConfiguredMarketplaceUpgradeError {
                marketplace_name: name,
                message,
            }),
        }
    }
    outcome
}

pub(crate) fn stage_configured_git_marketplaces(
    codex_home: &Path,
    config_layer_stack: &ConfigLayerStack,
    marketplace_name: Option<&str>,
    allowed_plugin_names: Option<&HashSet<String>>,
    mode: PluginGitMode,
) -> (
    ConfiguredMarketplaceUpgradeOutcome,
    Vec<StagedGitMarketplace>,
) {
    // Startup and unscoped refreshes must skip Piko before any Git operation.
    let selected = |name: &str| match marketplace_name {
        Some(requested) => {
            requested == name && is_piko_marketplace_name(name) == allowed_plugin_names.is_some()
        }
        None => allowed_plugin_names.is_none() && !is_piko_marketplace_name(name),
    };
    let loaded = load_configured_git_marketplaces(config_layer_stack);
    let marketplaces = loaded
        .marketplaces
        .into_iter()
        .filter(|marketplace| selected(&marketplace.name))
        .collect::<Vec<_>>();
    let mut errors = loaded
        .errors
        .into_iter()
        .filter(|error| selected(&error.marketplace_name))
        .collect::<Vec<_>>();
    if marketplaces.is_empty() && errors.is_empty() {
        return (ConfiguredMarketplaceUpgradeOutcome::default(), Vec::new());
    }

    let install_root = marketplace_install_root(codex_home);
    let mut selected_marketplaces = marketplaces
        .iter()
        .map(|marketplace| marketplace.name.clone())
        .chain(errors.iter().map(|error| error.marketplace_name.clone()))
        .collect::<Vec<_>>();
    selected_marketplaces.sort_unstable();
    selected_marketplaces.dedup();
    let mut staged = Vec::new();
    let policy = MarketplacePolicy::from_requirements(config_layer_stack.requirements());
    for marketplace in marketplaces {
        let normalized_source =
            match validate_marketplace_name_for_add(/*expected_name*/ None, &marketplace.name)
                .and_then(|()| {
                    policy.validate_git_source(&marketplace.source, marketplace.ref_name.clone())
                }) {
                Ok(normalized_source) => normalized_source,
                Err(message) => {
                    errors.push(ConfiguredMarketplaceUpgradeError {
                        marketplace_name: marketplace.name,
                        message,
                    });
                    continue;
                }
            };
        match stage_configured_git_marketplace(
            codex_home,
            &install_root,
            &marketplace,
            normalized_source.as_ref(),
            mode,
        ) {
            Ok(marketplace) => staged.push(marketplace),
            Err(err) => {
                errors.push(ConfiguredMarketplaceUpgradeError {
                    marketplace_name: marketplace.name,
                    message: err,
                });
            }
        }
    }

    (
        ConfiguredMarketplaceUpgradeOutcome {
            selected_marketplaces,
            errors,
            ..Default::default()
        },
        staged,
    )
}

fn load_configured_git_marketplaces(
    config_layer_stack: &ConfigLayerStack,
) -> ConfiguredGitMarketplaceLoadOutcome {
    let effective_config = config_layer_stack.effective_config();
    let Some(marketplaces) = effective_config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
    else {
        return ConfiguredGitMarketplaceLoadOutcome::default();
    };

    let mut outcome = ConfiguredGitMarketplaceLoadOutcome::default();
    for (name, marketplace) in marketplaces {
        match parse_configured_git_marketplace(name, marketplace) {
            Ok(Some(marketplace)) => outcome.marketplaces.push(marketplace),
            Ok(None) => {}
            Err(message) => outcome.errors.push(ConfiguredMarketplaceUpgradeError {
                marketplace_name: name.clone(),
                message,
            }),
        }
    }
    outcome
        .marketplaces
        .sort_unstable_by(|left, right| left.name.cmp(&right.name));
    outcome
        .errors
        .sort_unstable_by(|left, right| left.marketplace_name.cmp(&right.marketplace_name));
    outcome
}

fn parse_configured_git_marketplace(
    name: &str,
    marketplace: &toml::Value,
) -> Result<Option<ConfiguredGitMarketplace>, String> {
    if marketplace.get("source_type").and_then(toml::Value::as_str) != Some("git") {
        return Ok(None);
    }
    let marketplace = marketplace
        .clone()
        .try_into::<MarketplaceConfig>()
        .map_err(|err| format!("invalid configured Git marketplace: {err}"))?;
    let MarketplaceConfig {
        last_updated: _,
        last_revision: _,
        source_type,
        source,
        ref_name,
        sparse_paths,
    } = marketplace;
    if source_type != Some(MarketplaceSourceType::Git) {
        return Ok(None);
    }
    let source =
        source.ok_or_else(|| "configured Git marketplace is missing source".to_string())?;
    Ok(Some(ConfiguredGitMarketplace {
        name: name.to_string(),
        source,
        ref_name,
        sparse_paths: sparse_paths.unwrap_or_default(),
    }))
}

fn stage_configured_git_marketplace(
    codex_home: &Path,
    install_root: &Path,
    marketplace: &ConfiguredGitMarketplace,
    normalized_source: Option<&MarketplaceSource>,
    mode: PluginGitMode,
) -> Result<StagedGitMarketplace, String> {
    validate_plugin_segment(&marketplace.name, "marketplace name")?;
    let (source, ref_name) = match normalized_source {
        Some(MarketplaceSource::Git { url, ref_name }) => (url.as_str(), ref_name.as_deref()),
        Some(MarketplaceSource::Local { .. }) => {
            return Err("validated Git marketplace source resolved to a local path".to_string());
        }
        None => (marketplace.source.as_str(), marketplace.ref_name.as_deref()),
    };
    let remote_revision = git_remote_revision(
        codex_home,
        source,
        ref_name,
        MARKETPLACE_UPGRADE_GIT_TIMEOUT,
        mode,
    )?;
    let destination = AbsolutePathBuf::try_from(install_root.join(&marketplace.name))
        .map_err(|err| format!("upgraded marketplace path is not absolute: {err}"))?;
    let previous_snapshot =
        read_installed_marketplace_snapshot(destination.as_path(), &marketplace.name);
    if validate_marketplace_root(destination.as_path())
        .is_ok_and(|marketplace_name| marketplace_name == marketplace.name)
        && installed_marketplace_metadata_matches(&previous_snapshot, marketplace, &remote_revision)
    {
        return Ok(StagedGitMarketplace {
            marketplace: marketplace.clone(),
            destination,
            previous_snapshot,
            checkout: None,
        });
    }

    let staging_parent = install_root.join(".staging");
    std::fs::create_dir_all(&staging_parent).map_err(|err| {
        format!(
            "failed to create marketplace upgrade staging directory {}: {err}",
            staging_parent.display()
        )
    })?;
    let staged_dir = tempfile::Builder::new()
        .prefix("marketplace-upgrade-")
        .tempdir_in(&staging_parent)
        .map_err(|err| {
            format!(
                "failed to create temporary marketplace upgrade directory in {}: {err}",
                staging_parent.display()
            )
        })?;

    let activated_revision = clone_git_source(
        codex_home,
        source,
        ref_name,
        &marketplace.sparse_paths,
        staged_dir.path(),
        MARKETPLACE_UPGRADE_GIT_TIMEOUT,
        mode,
    )?;
    let marketplace_name = validate_marketplace_root(staged_dir.path())
        .map_err(|err| format!("failed to validate upgraded marketplace root: {err}"))?;
    if marketplace_name != marketplace.name {
        return Err(format!(
            "upgraded marketplace name `{marketplace_name}` does not match configured marketplace `{}`",
            marketplace.name
        ));
    }
    write_installed_marketplace_metadata(staged_dir.path(), marketplace, &activated_revision)?;
    Ok(StagedGitMarketplace {
        marketplace: marketplace.clone(),
        destination,
        previous_snapshot,
        checkout: Some(staged_dir),
    })
}

#[derive(Debug)]
pub(crate) struct StagedGitMarketplace {
    marketplace: ConfiguredGitMarketplace,
    destination: AbsolutePathBuf,
    previous_snapshot: InstalledMarketplaceSnapshot,
    checkout: Option<TempDir>,
}

impl StagedGitMarketplace {
    pub(crate) fn name(&self) -> &str {
        &self.marketplace.name
    }

    pub(crate) fn destination(&self) -> &AbsolutePathBuf {
        &self.destination
    }

    pub(crate) fn source_root(&self) -> Result<AbsolutePathBuf, String> {
        match &self.checkout {
            Some(checkout) => AbsolutePathBuf::try_from(checkout.path().to_path_buf())
                .map_err(|err| format!("staged marketplace path is not absolute: {err}")),
            None => Ok(self.destination.clone()),
        }
    }

    pub(crate) fn checkout_changed(&self) -> bool {
        self.checkout.is_some()
    }

    pub(crate) fn discard(self, cleanup: &mut Vec<TempDir>) {
        cleanup.extend(self.checkout);
    }

    pub(crate) fn activate(
        self,
        config: &ConfigLayerStack,
        reload_config: &ConfigLayerReload,
        cleanup: &mut Vec<TempDir>,
    ) -> Result<Option<AbsolutePathBuf>, String> {
        let Self {
            marketplace,
            destination,
            previous_snapshot,
            checkout,
        } = self;
        if let Some(checkout) = checkout {
            let staged_root = checkout.path().to_path_buf();
            cleanup.push(checkout);
            ensure_configured_git_marketplace_unchanged(config, &marketplace)?;
            activate_marketplace_root(
                destination.as_path(),
                &staged_root,
                &previous_snapshot,
                cleanup,
                || {
                    let current = reload_config().map_err(config_reload_error)?;
                    ensure_configured_git_marketplace_unchanged(&current, &marketplace)
                },
            )?;
            Ok(Some(destination))
        } else {
            ensure_configured_git_marketplace_unchanged(config, &marketplace)?;
            if read_installed_marketplace_snapshot(destination.as_path(), &marketplace.name)
                != previous_snapshot
            {
                return Err(installed_marketplace_snapshot_changed_error(
                    &previous_snapshot,
                ));
            }
            Ok(None)
        }
    }
}

pub(crate) fn config_reload_error(err: std::io::Error) -> String {
    format!("failed to reload config while checking marketplace upgrade: {err}")
}

fn ensure_configured_git_marketplace_unchanged(
    config: &ConfigLayerStack,
    expected: &ConfiguredGitMarketplace,
) -> Result<(), String> {
    let current = read_configured_git_marketplace(config, &expected.name)?;
    match current {
        Some(current) if current == *expected => {
            MarketplacePolicy::from_requirements(config.requirements())
                .validate_git_source(&current.source, current.ref_name.clone())?;
            Ok(())
        }
        Some(_) => Err(format!(
            "configured marketplace `{}` changed while auto-upgrade was in flight",
            expected.name
        )),
        None => Err(format!(
            "configured marketplace `{}` was removed or is no longer a Git marketplace",
            expected.name
        )),
    }
}

fn read_configured_git_marketplace(
    config: &ConfigLayerStack,
    marketplace_name: &str,
) -> Result<Option<ConfiguredGitMarketplace>, String> {
    let effective_config = config.effective_config();
    let Some(marketplace) = effective_config
        .get("marketplaces")
        .and_then(toml::Value::as_table)
        .and_then(|marketplaces| marketplaces.get(marketplace_name))
    else {
        return Ok(None);
    };
    parse_configured_git_marketplace(marketplace_name, marketplace)
}

#[cfg(test)]
#[path = "marketplace_upgrade_tests.rs"]
mod tests;
