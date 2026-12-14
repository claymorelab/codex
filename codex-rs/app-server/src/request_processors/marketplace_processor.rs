use super::*;
use crate::error_code::overloaded;
use crate::plugin_config_reload;
use crate::request_serialization::RequestSerializationAccess;
use crate::request_serialization::RequestSerializationQueueKey;
use crate::request_serialization::RequestSerializationQueues;
use codex_core_plugins::ConfigLayerReload;
use codex_core_plugins::ConfiguredMarketplaceUpgradeCommit;
use codex_core_plugins::PLUGIN_MUTATION_WAIT_TIMEOUT;
use codex_core_plugins::PluginMarketplaceUpgradeOutcome;
use codex_core_plugins::PreparedMarketplaceUpgrade;
use codex_core_plugins::marketplace_upgrade::is_piko_marketplace_name;
use codex_otel::auth_storage::AuthStorageOriginator;
use codex_plugin::validate_plugin_segment;
use std::future::Future;
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::Instrument;

const UPGRADE_POLICY_LOAD_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub(crate) struct MarketplaceRequestProcessor {
    config: Arc<Config>,
    config_manager: ConfigManager,
    thread_manager: Arc<ThreadManager>,
    request_serialization_queues: RequestSerializationQueues,
}

impl MarketplaceRequestProcessor {
    pub(crate) fn new(
        config: Arc<Config>,
        config_manager: ConfigManager,
        thread_manager: Arc<ThreadManager>,
        request_serialization_queues: RequestSerializationQueues,
    ) -> Self {
        Self {
            config,
            config_manager,
            thread_manager,
            request_serialization_queues,
        }
    }

    pub(crate) async fn marketplace_add(
        &self,
        params: MarketplaceAddParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.marketplace_add_inner(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn marketplace_remove(
        &self,
        params: MarketplaceRemoveParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.marketplace_remove_inner(params)
            .await
            .map(|response| Some(response.into()))
    }

    pub(crate) async fn marketplace_upgrade(
        &self,
        params: MarketplaceUpgradeParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let MarketplaceUpgradeParams {
            marketplace_name,
            allowed_plugin_names,
        } = params;
        if let Some(name) = marketplace_name.as_deref() {
            validate_plugin_segment(name, "marketplace name").map_err(invalid_request)?;
        }
        let piko = marketplace_name
            .as_deref()
            .is_some_and(is_piko_marketplace_name);
        if piko != allowed_plugin_names.is_some() {
            return Err(invalid_request(if piko {
                "allowedPluginNames is required for Piko marketplaces"
            } else {
                "allowedPluginNames requires a named Piko marketplace"
            }));
        }
        for name in allowed_plugin_names.iter().flatten() {
            validate_plugin_segment(name, "plugin name").map_err(invalid_request)?;
        }
        let allowed_plugin_names = allowed_plugin_names.map(|names| names.into_iter().collect());
        // This unqueued handler holds no config serialization while waiting for admission.
        let plugins_manager = self.thread_manager.plugins_manager();
        let permit = acquire_upgrade_permit(plugins_manager.plugin_mutation_gate()).await?;
        let processor = self.clone();
        spawn_admitted_upgrade(permit, async move {
            processor
                .marketplace_upgrade_response_inner(marketplace_name, allowed_plugin_names)
                .await
        })
        .await
        .map_err(|err| internal_error(format!("marketplace upgrade task failed: {err}")))?
        .map(|response| Some(response.into()))
    }

    async fn marketplace_remove_inner(
        &self,
        params: MarketplaceRemoveParams,
    ) -> Result<MarketplaceRemoveResponse, JSONRPCErrorError> {
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        remove_marketplace(
            config.codex_home.to_path_buf(),
            config.config_layer_stack,
            CoreMarketplaceRemoveRequest {
                marketplace_name: params.marketplace_name,
            },
        )
        .await
        .map(|outcome| MarketplaceRemoveResponse {
            marketplace_name: outcome.marketplace_name,
            installed_root: outcome.removed_installed_root,
        })
        .map_err(|err| match err {
            MarketplaceRemoveError::InvalidRequest(message) => invalid_request(message),
            MarketplaceRemoveError::Internal(message) => internal_error(message),
        })
    }

    async fn marketplace_upgrade_response_inner(
        &self,
        marketplace_name: Option<String>,
        allowed_plugin_names: Option<HashSet<String>>,
    ) -> Result<MarketplaceUpgradeResponse, JSONRPCErrorError> {
        let plugins_manager = self.thread_manager.plugins_manager();
        let config = timeout(
            UPGRADE_POLICY_LOAD_TIMEOUT,
            self.load_latest_config(/*fallback_cwd*/ None),
        )
        .await
        .map_err(|_| internal_error("timed out loading config for marketplace upgrade"))??;
        let plugins_input = config.plugins_config_input();
        let prepared = tokio::task::spawn_blocking(move || {
            plugins_manager.prepare_marketplace_upgrade(
                &plugins_input,
                marketplace_name.as_deref(),
                allowed_plugin_names.as_ref(),
            )
        })
        .await
        .map_err(|err| internal_error(format!("failed to stage marketplace upgrade: {err}")))?
        .map_err(invalid_request)?;
        let outcome = self
            .commit_upgrade(prepared, Some(config.cwd))
            .await
            .map_err(internal_error)?;

        Ok(MarketplaceUpgradeResponse {
            selected_marketplaces: outcome.selected_marketplaces,
            upgraded_roots: outcome.upgraded_roots,
            errors: outcome
                .errors
                .into_iter()
                .map(|err| MarketplaceUpgradeErrorInfo {
                    marketplace_name: err.marketplace_name,
                    message: err.message,
                })
                .collect(),
        })
    }

    pub(crate) fn startup_upgrade_commit(
        &self,
        startup_config: plugin_config_reload::PluginStartupConfig,
    ) -> ConfiguredMarketplaceUpgradeCommit {
        let cwd = match startup_config {
            plugin_config_reload::PluginStartupConfig::Current => Some(self.config.cwd.clone()),
            plugin_config_reload::PluginStartupConfig::Defaults => None,
        };
        let processor = self.clone();
        let runtime = tokio::runtime::Handle::current();
        Arc::new(move |prepared| runtime.block_on(processor.commit_upgrade(prepared, cwd.clone())))
    }

    async fn commit_upgrade(
        &self,
        mut prepared: PreparedMarketplaceUpgrade,
        cwd: Option<AbsolutePathBuf>,
    ) -> Result<PluginMarketplaceUpgradeOutcome, String> {
        if let Some(outcome) = prepared.take_outcome_if_unstaged() {
            return Ok(outcome);
        }
        // Cloud policy may itself require I/O. Freeze it before entering the config queue.
        let reload_config = timeout(UPGRADE_POLICY_LOAD_TIMEOUT, async {
            match cwd {
                Some(cwd) => plugin_config_reload::for_cwd(self.config_manager.clone(), cwd).await,
                None => Ok(plugin_config_reload::defaults(self.config_manager.clone()).await),
            }
        })
        .await
        .unwrap_or_else(|err| Err(std::io::Error::new(std::io::ErrorKind::TimedOut, err)));
        let reload_config = match reload_config {
            Ok(reload_config) => reload_config,
            Err(err) => return reject_upgrade(prepared, err).await,
        };
        let thread_manager = Arc::clone(&self.thread_manager);
        let (send_ready, ready) = oneshot::channel();
        let (send_work, work) =
            oneshot::channel::<(PreparedMarketplaceUpgrade, ConfigLayerReload)>();
        let (send_result, receive) = oneshot::channel();
        self.request_serialization_queues
            .enqueue_background(
                RequestSerializationQueueKey::Global("config"),
                RequestSerializationAccess::Exclusive,
                async move {
                    // Only accept the staged work when the config queue admits the commit.
                    // A timed-out waiter can drop the work without a later commit racing it.
                    if send_ready.send(()).is_err() {
                        return;
                    }
                    let Ok((mut prepared, reload_config)) = work.await else {
                        return;
                    };
                    let plugins_manager = thread_manager.plugins_manager();
                    let result = tokio::task::spawn_blocking(move || {
                        let mut cleanup = Vec::new();
                        let outcome = plugins_manager.commit_marketplace_upgrade(
                            &mut prepared,
                            &reload_config,
                            &mut cleanup,
                        );
                        (outcome, prepared, cleanup)
                    })
                    .await;
                    if let Ok((Ok(outcome), _, _)) = &result
                        && (!outcome.upgraded_roots.is_empty() || outcome.plugin_cache_refreshed)
                    {
                        thread_manager.plugins_manager().clear_cache();
                        thread_manager.skills_service().clear_cache();
                        thread_manager.invalidate_mcp_runtimes().await;
                        thread_manager.refresh_hook_runtimes().await;
                    }
                    let _ = send_result.send(result);
                },
            )
            .await;
        if !matches!(
            timeout(PLUGIN_MUTATION_WAIT_TIMEOUT, ready).await,
            Ok(Ok(()))
        ) {
            return reject_upgrade(
                prepared,
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out waiting for marketplace upgrade commit",
                ),
            )
            .await;
        }
        if let Err((prepared, _)) = send_work.send((prepared, reload_config)) {
            return reject_upgrade(
                prepared,
                std::io::Error::other("marketplace upgrade commit did not accept staged work"),
            )
            .await;
        }
        let (outcome, prepared, cleanup) = receive
            .await
            .map_err(|err| format!("marketplace upgrade commit did not run: {err}"))?
            .map_err(|err| format!("marketplace upgrade commit failed: {err}"))?;
        tokio::task::spawn_blocking(move || drop((prepared, cleanup)))
            .await
            .map_err(|err| format!("marketplace upgrade cleanup failed: {err}"))?;
        outcome
    }

    async fn marketplace_add_inner(
        &self,
        params: MarketplaceAddParams,
    ) -> Result<MarketplaceAddResponse, JSONRPCErrorError> {
        let config = self.load_latest_config(/*fallback_cwd*/ None).await?;
        add_marketplace_to_codex_home(
            self.config.codex_home.to_path_buf(),
            config.config_layer_stack.requirements().clone(),
            MarketplaceAddRequest {
                source: params.source,
                ref_name: params.ref_name,
                sparse_paths: params.sparse_paths.unwrap_or_default(),
            },
        )
        .await
        .map(|outcome| MarketplaceAddResponse {
            marketplace_name: outcome.marketplace_name,
            installed_root: outcome.installed_root,
            already_added: outcome.already_added,
        })
        .map_err(|err| match err {
            MarketplaceAddError::InvalidRequest(message) => invalid_request(message),
            MarketplaceAddError::Internal(message) => internal_error(message),
        })
    }

    async fn load_latest_config(
        &self,
        fallback_cwd: Option<PathBuf>,
    ) -> Result<Config, JSONRPCErrorError> {
        self.config_manager
            .load_latest_config(fallback_cwd)
            .await
            .map_err(|err| internal_error(format!("failed to reload config: {err}")))
    }
}

async fn reject_upgrade(
    mut prepared: PreparedMarketplaceUpgrade,
    err: std::io::Error,
) -> Result<PluginMarketplaceUpgradeOutcome, String> {
    let outcome = prepared.reject_config_reload(err);
    tokio::task::spawn_blocking(move || drop(prepared))
        .await
        .map_err(|err| format!("marketplace upgrade cleanup failed: {err}"))?;
    Ok(outcome)
}

pub(super) async fn acquire_upgrade_permit(
    gate: Arc<Semaphore>,
) -> Result<OwnedSemaphorePermit, JSONRPCErrorError> {
    timeout(PLUGIN_MUTATION_WAIT_TIMEOUT, gate.acquire_owned())
        .await
        .map_err(|_| overloaded("timed out waiting for the plugin mutation gate"))?
        .map_err(|_| internal_error("plugin mutation gate closed"))
}

fn spawn_admitted_upgrade<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    work: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    // The app-owned task retains the permit if the request future stops waiting.
    tokio::spawn(
        AuthStorageOriginator::current().scope(
            async move {
                let _permit = permit;
                work.await
            }
            .in_current_span(),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn marketplace_upgrade_wait_timeout_has_overloaded_code() {
        let gate = Arc::new(Semaphore::new(/*permits*/ 0));
        let error = acquire_upgrade_permit(gate)
            .await
            .expect_err("gate is held");
        assert_eq!(error.code, crate::error_code::OVERLOADED_ERROR_CODE);
    }

    #[tokio::test(start_paused = true)]
    async fn marketplace_upgrade_holds_permit_after_caller_drops_join_handle() {
        let gate = Arc::new(Semaphore::new(/*permits*/ 1));
        let permit = acquire_upgrade_permit(Arc::clone(&gate)).await.unwrap();
        let (started, wait_started) = oneshot::channel();
        let (finish, wait_finish) = oneshot::channel();
        let task = spawn_admitted_upgrade(permit, async move {
            started.send(()).unwrap();
            wait_finish.await.unwrap();
        });
        wait_started.await.unwrap();
        drop(task);
        assert!(gate.try_acquire().is_err());
        finish.send(()).unwrap();
        assert!(acquire_upgrade_permit(gate).await.is_ok());
    }
}
