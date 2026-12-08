//! Adapts existing config loaders for blocking plugin-upgrade workers.
//! Reloads must use the same normal or fallback entry point as the initial load.

use crate::config_manager::ConfigManager;
use codex_core_plugins::ConfigLayerReload;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::sync::Arc;

/// The config-loading path used to select marketplaces for startup tasks.
pub(crate) enum PluginStartupConfig {
    Current,
    Defaults,
}

pub(crate) async fn for_cwd(
    manager: ConfigManager,
    cwd: AbsolutePathBuf,
) -> std::io::Result<ConfigLayerReload> {
    let policy = manager.refresh_application_network_policy().await?;
    let thread_config = manager.snapshot_thread_config_sources(cwd.clone()).await?;
    let runtime = tokio::runtime::Handle::current();
    Ok(Arc::new(move || {
        runtime.block_on(manager.load_config_layers_with_policy(
            Some(cwd.clone()),
            &policy,
            &thread_config,
        ))
    }))
}

pub(crate) async fn defaults(manager: ConfigManager) -> ConfigLayerReload {
    let ignore_managed_requirements = manager.default_config_ignores_managed_requirements().await;
    let runtime = tokio::runtime::Handle::current();
    Arc::new(move || {
        runtime
            .block_on(manager.load_default_config_with_requirements(ignore_managed_requirements))
            .map(|config| config.config_layer_stack)
    })
}
