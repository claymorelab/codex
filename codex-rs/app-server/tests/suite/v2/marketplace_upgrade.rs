use super::connection_handling_websocket::WsClient;
use super::connection_handling_websocket::connect_websocket;
use super::connection_handling_websocket::create_config_toml;
use super::connection_handling_websocket::read_error_for_id;
use super::connection_handling_websocket::read_jsonrpc_message;
use super::connection_handling_websocket::read_response_and_notification_for_method;
use super::connection_handling_websocket::send_initialize_request;
use super::connection_handling_websocket::send_request;
use super::connection_handling_websocket::spawn_websocket_server_with_startup;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use app_test_support::TestAppServer;
use app_test_support::create_mock_responses_server_repeating_assistant;
use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::JSONRPCResponse;
use codex_app_server_protocol::MarketplaceUpgradeParams;
use codex_app_server_protocol::MarketplaceUpgradeResponse;
use codex_app_server_protocol::PluginInstallParams;
use codex_app_server_protocol::PluginInstallResponse;
use codex_app_server_protocol::PluginListMarketplaceKind;
use codex_app_server_protocol::PluginListParams;
use codex_app_server_protocol::PluginListResponse;
use codex_app_server_protocol::RequestId;
use codex_config::MarketplaceConfigUpdate;
use codex_config::record_user_marketplace;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tempfile::TempDir;
use test_case::test_case;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::time::timeout;

#[cfg(windows)]
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
#[cfg(not(windows))]
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const INSTALLED_MARKETPLACES_DIR: &str = ".tmp/marketplaces";

fn run_git(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").current_dir(cwd).args(args).output()?;
    if !output.status.success() {
        anyhow::bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            cwd.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn write_marketplace_files(root: &Path, marketplace_name: &str, marker: &str) -> Result<()> {
    std::fs::create_dir_all(root.join(".agents/plugins"))?;
    std::fs::write(
        root.join(".agents/plugins/marketplace.json"),
        format!(r#"{{"name":"{marketplace_name}","plugins":[]}}"#),
    )?;
    std::fs::write(root.join("marker.txt"), marker)?;
    Ok(())
}

fn init_marketplace_repo(root: &Path, marketplace_name: &str, marker: &str) -> Result<String> {
    run_git(root, &["init"])?;
    run_git(root, &["config", "user.email", "codex@example.com"])?;
    run_git(root, &["config", "user.name", "Codex Tests"])?;
    write_marketplace_files(root, marketplace_name, marker)?;
    run_git(root, &["add", "."])?;
    run_git(root, &["commit", "-m", "initial marketplace"])?;
    run_git(root, &["rev-parse", "HEAD"])
}

fn commit_marketplace_marker(root: &Path, marker: &str) -> Result<String> {
    std::fs::write(root.join("marker.txt"), marker)?;
    run_git(root, &["add", "marker.txt"])?;
    run_git(root, &["commit", "-m", "update marker"])?;
    run_git(root, &["rev-parse", "HEAD"])
}

fn configured_git_marketplace_update<'a>(
    source: &'a str,
    ref_name: Option<&'a str>,
) -> MarketplaceConfigUpdate<'a> {
    MarketplaceConfigUpdate {
        source_type: "git",
        source,
        ref_name,
        sparse_paths: &[],
    }
}

fn configured_local_marketplace_update(source: &str) -> MarketplaceConfigUpdate<'_> {
    MarketplaceConfigUpdate {
        source_type: "local",
        source,
        ref_name: None,
        sparse_paths: &[],
    }
}

fn record_git_marketplace(
    codex_home: &Path,
    marketplace_name: &str,
    source: &Path,
    ref_name: Option<&str>,
) -> Result<()> {
    let source = source.display().to_string();
    record_user_marketplace(
        codex_home,
        marketplace_name,
        &configured_git_marketplace_update(&source, ref_name),
    )?;
    Ok(())
}

fn disable_plugin_startup_tasks(codex_home: &Path) -> Result<()> {
    let config_path = codex_home.join("config.toml");
    let config = std::fs::read_to_string(&config_path)?;
    std::fs::write(
        config_path,
        format!("{config}\n[features]\nplugins = false\n"),
    )?;
    Ok(())
}

fn marketplace_install_root(codex_home: &Path) -> std::path::PathBuf {
    codex_home.join(INSTALLED_MARKETPLACES_DIR)
}

fn expected_installed_root(codex_home: &Path, marketplace_name: &str) -> Result<AbsolutePathBuf> {
    AbsolutePathBuf::try_from(
        marketplace_install_root(&codex_home.canonicalize()?).join(marketplace_name),
    )
    .context("expected installed root should be absolute")
}

async fn send_marketplace_upgrade(
    mcp: &mut TestAppServer,
    marketplace_name: Option<&str>,
) -> Result<MarketplaceUpgradeResponse> {
    mcp.request(|request_id| ClientRequest::MarketplaceUpgrade {
        request_id,
        params: MarketplaceUpgradeParams {
            marketplace_name: marketplace_name.map(str::to_string),
        },
    })
    .await
}

#[tokio::test]
async fn marketplace_upgrade_all_configured_git_marketplaces() -> Result<()> {
    let codex_home = TempDir::new()?;
    let debug_source = TempDir::new()?;
    let tools_source = TempDir::new()?;
    init_marketplace_repo(debug_source.path(), "debug", "debug old")?;
    init_marketplace_repo(tools_source.path(), "tools", "tools old")?;
    let debug_new_revision = commit_marketplace_marker(debug_source.path(), "debug new")?;
    let tools_new_revision = commit_marketplace_marker(tools_source.path(), "tools new")?;
    record_git_marketplace(
        codex_home.path(),
        "debug",
        debug_source.path(),
        Some(&debug_new_revision),
    )?;
    let tools_override = format!(
        "marketplaces.tools={{ source_type = \"git\", source = {}, ref = {} }}",
        serde_json::to_string(&tools_source.path().to_string_lossy())?,
        serde_json::to_string(&tools_new_revision)?,
    );
    disable_plugin_startup_tasks(codex_home.path())?;
    let config_before = std::fs::read_to_string(codex_home.path().join("config.toml"))?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_args(&["--config", &tools_override])
        .without_auto_env()
        .build_initialized()
        .await?;

    let debug_root = expected_installed_root(codex_home.path(), "debug")?;
    let tools_root = expected_installed_root(codex_home.path(), "tools")?;
    let response = send_marketplace_upgrade(&mut mcp, /*marketplace_name*/ None).await?;

    assert_eq!(
        response,
        MarketplaceUpgradeResponse {
            selected_marketplaces: vec!["debug".to_string(), "tools".to_string()],
            upgraded_roots: vec![debug_root.clone(), tools_root.clone()],
            errors: Vec::new(),
        }
    );
    assert_eq!(
        std::fs::read_to_string(debug_root.as_path().join("marker.txt"))?,
        "debug new"
    );
    assert_eq!(
        std::fs::read_to_string(tools_root.as_path().join("marker.txt"))?,
        "tools new"
    );
    let config = std::fs::read_to_string(codex_home.path().join("config.toml"))?;
    assert_eq!(config, config_before);
    for (root, expected_revision) in [
        (debug_root, debug_new_revision),
        (tools_root, tools_new_revision),
    ] {
        let metadata: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            root.as_path().join(".codex-marketplace-install.json"),
        )?)?;
        assert_eq!(
            metadata.get("revision").and_then(serde_json::Value::as_str),
            Some(expected_revision.as_str())
        );
    }
    Ok(())
}

#[test_case(false; "user config")]
#[test_case(true; "invalid user config fallback")]
#[tokio::test]
async fn automatic_upgrade_isolates_git_while_explicit_install_preserves_configuration(
    invalid_user_config: bool,
) -> Result<()> {
    let codex_home = TempDir::new()?;
    let source = TempDir::new()?;
    let plugin_source = TempDir::new()?;
    init_marketplace_repo(source.path(), "trusted", "old")?;

    init_marketplace_repo(plugin_source.path(), "plugin", "plugin")?;
    let plugin_root = plugin_source.path().join(".codex-plugin");
    std::fs::create_dir_all(&plugin_root)?;
    std::fs::write(
        plugin_root.join("plugin.json"),
        r#"{"name":"toolkit","version":"1.0.0","interface":{"displayName":"Toolkit"}}"#,
    )?;
    run_git(plugin_source.path(), &["add", "."])?;
    run_git(plugin_source.path(), &["commit", "-qm", "add plugin"])?;
    let plugin_url = url::Url::from_directory_path(plugin_source.path())
        .map_err(|()| anyhow::anyhow!("invalid plugin source path"))?
        .to_string();
    std::fs::write(
        source.path().join(".agents/plugins/marketplace.json"),
        serde_json::json!({
            "name": "trusted",
            "plugins": [{
                "name": "toolkit",
                "source": {"source": "url", "url": plugin_url},
            }],
        })
        .to_string(),
    )?;
    run_git(source.path(), &["add", ".agents/plugins/marketplace.json"])?;
    commit_marketplace_marker(source.path(), "new")?;
    record_git_marketplace(
        codex_home.path(),
        "trusted",
        source.path(),
        /*ref_name*/ None,
    )?;
    let config_path = codex_home.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "{}\n[plugins.\"toolkit@trusted\"]\nenabled = true\n",
            std::fs::read_to_string(&config_path)?
        ),
    )?;

    run_git(codex_home.path(), &["init", "--quiet"])?;
    let source_path = source.path().display().to_string();
    let missing_path = codex_home.path().join("missing").display().to_string();
    let rewrite_key = format!("url.{missing_path}.insteadOf");
    for untrusted_source in [&source_path, &plugin_url] {
        run_git(
            codex_home.path(),
            &["config", "--add", &rewrite_key, untrusted_source],
        )?;
        assert!(run_git(codex_home.path(), &["ls-remote", untrusted_source, "HEAD"]).is_err());
    }

    let manual_plugin_alias = "https://manual.example/plugin.git";
    let manual_plugin_rewrite = format!("url.{}.insteadOf", plugin_source.path().display());
    let config_before = std::fs::read_to_string(&config_path)?;
    let mut builder = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_plugin_startup_tasks()
        .with_env_overrides(&[
            ("GIT_CONFIG_COUNT", Some("1")),
            ("GIT_CONFIG_KEY_0", Some(&manual_plugin_rewrite)),
            ("GIT_CONFIG_VALUE_0", Some(manual_plugin_alias)),
        ]);
    if invalid_user_config {
        // Runtime definitions remain available when startup ignores malformed user config.
        std::fs::write(&config_path, "invalid = [")?;
        let marketplace_override = format!(
            "marketplaces.trusted={{ source_type = 'git', source = {} }}",
            serde_json::to_string(&source_path)?,
        );
        builder = builder.with_args(&[
            "--config",
            &marketplace_override,
            "--config",
            "plugins={\"toolkit@trusted\"={enabled=true}}",
        ]);
    }
    let mut server = builder
        .build_initialized_with_timeout(DEFAULT_TIMEOUT)
        .await?;
    let plugin_root = codex_home
        .path()
        .join("plugins/cache/trusted/toolkit/1.0.0/.codex-plugin/plugin.json");
    timeout(DEFAULT_TIMEOUT, async {
        while !plugin_root.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    if invalid_user_config {
        // Subsequent explicit operations must pick up a repaired user config normally.
        std::fs::write(&config_path, config_before)?;
    }
    let marketplace_path = marketplace_install_root(codex_home.path())
        .join("trusted/.agents/plugins/marketplace.json");
    std::fs::write(
        &marketplace_path,
        serde_json::json!({
            "name": "trusted",
            "plugins": [{
                "name": "toolkit",
                "source": {"source": "url", "url": manual_plugin_alias},
            }],
        })
        .to_string(),
    )?;
    let marketplace_path = AbsolutePathBuf::try_from(marketplace_path)?;
    let _: PluginInstallResponse = server
        .request(|request_id| ClientRequest::PluginInstall {
            request_id,
            params: PluginInstallParams {
                marketplace_path: Some(marketplace_path),
                remote_marketplace_name: None,
                install_attempt_id: None,
                plugin_name: "toolkit".to_string(),
            },
        })
        .await?;

    std::fs::write(
        plugin_source.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"toolkit","version":"1.1.0","interface":{"displayName":"Toolkit"}}"#,
    )?;
    run_git(plugin_source.path(), &["add", "."])?;
    run_git(plugin_source.path(), &["commit", "-qm", "upgrade plugin"])?;
    let _: PluginListResponse = server
        .request(|request_id| ClientRequest::PluginList {
            request_id,
            params: PluginListParams {
                cwds: None,
                marketplace_kinds: Some(vec![PluginListMarketplaceKind::Local]),
                force_refetch: true,
            },
        })
        .await?;
    assert!(
        codex_home
            .path()
            .join("plugins/cache/trusted/toolkit/1.1.0/.codex-plugin/plugin.json")
            .is_file(),
        "explicit plugin/list refresh must preserve command-scoped Git configuration"
    );
    Ok(())
}

#[tokio::test]
async fn marketplace_upgrade_named_marketplace_only() -> Result<()> {
    let codex_home = TempDir::new()?;
    let debug_source = TempDir::new()?;
    let tools_source = TempDir::new()?;
    init_marketplace_repo(debug_source.path(), "debug", "debug old")?;
    init_marketplace_repo(tools_source.path(), "tools", "tools old")?;
    commit_marketplace_marker(debug_source.path(), "debug new")?;
    commit_marketplace_marker(tools_source.path(), "tools new")?;
    record_git_marketplace(
        codex_home.path(),
        "debug",
        debug_source.path(),
        /*ref_name*/ None,
    )?;
    let tools_source_alias = "manual:tools";
    record_user_marketplace(
        codex_home.path(),
        "tools",
        &configured_git_marketplace_update(tools_source_alias, /*ref_name*/ None),
    )?;
    disable_plugin_startup_tasks(codex_home.path())?;
    let tools_rewrite = format!("url.{}.insteadOf", tools_source.path().display());

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[
            ("GIT_CONFIG_COUNT", Some("1")),
            ("GIT_CONFIG_KEY_0", Some(&tools_rewrite)),
            ("GIT_CONFIG_VALUE_0", Some(tools_source_alias)),
        ])
        .without_auto_env()
        .build_initialized()
        .await?;

    let tools_root = expected_installed_root(codex_home.path(), "tools")?;
    let response = send_marketplace_upgrade(&mut mcp, Some("tools")).await?;

    assert_eq!(
        response,
        MarketplaceUpgradeResponse {
            selected_marketplaces: vec!["tools".to_string()],
            upgraded_roots: vec![tools_root.clone()],
            errors: Vec::new(),
        }
    );
    assert_eq!(
        std::fs::read_to_string(tools_root.as_path().join("marker.txt"))?,
        "tools new"
    );
    assert!(
        !marketplace_install_root(codex_home.path())
            .join("debug")
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn marketplace_upgrade_returns_empty_roots_when_already_up_to_date() -> Result<()> {
    let codex_home = TempDir::new()?;
    let source = TempDir::new()?;
    init_marketplace_repo(source.path(), "debug", "debug old")?;
    commit_marketplace_marker(source.path(), "debug new")?;
    record_git_marketplace(
        codex_home.path(),
        "debug",
        source.path(),
        /*ref_name*/ None,
    )?;
    disable_plugin_startup_tasks(codex_home.path())?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;
    let first_response = send_marketplace_upgrade(&mut mcp, Some("debug")).await?;
    assert!(first_response.errors.is_empty());

    let response = send_marketplace_upgrade(&mut mcp, Some("debug")).await?;

    assert_eq!(
        response,
        MarketplaceUpgradeResponse {
            selected_marketplaces: vec!["debug".to_string()],
            upgraded_roots: Vec::new(),
            errors: Vec::new(),
        }
    );
    Ok(())
}

#[tokio::test]
async fn marketplace_upgrade_rejects_unknown_or_non_git_marketplace() -> Result<()> {
    let codex_home = TempDir::new()?;
    let local_source = TempDir::new()?;
    record_user_marketplace(
        codex_home.path(),
        "local-only",
        &configured_local_marketplace_update(&local_source.path().display().to_string()),
    )?;

    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;

    for marketplace_name in ["missing", "local-only"] {
        let request_id = mcp
            .send_marketplace_upgrade_request(MarketplaceUpgradeParams {
                marketplace_name: Some(marketplace_name.to_string()),
            })
            .await?;

        let err = timeout(
            DEFAULT_TIMEOUT,
            mcp.read_stream_until_error_message(RequestId::Integer(request_id)),
        )
        .await??;

        assert_eq!(err.error.code, -32600);
        assert_eq!(
            err.error.message,
            format!("marketplace `{marketplace_name}` is not configured as a Git marketplace"),
        );
    }
    Ok(())
}

struct GitRequestGate {
    requests: AtomicUsize,
    entered: Notify,
    release: Semaphore,
}

impl Default for GitRequestGate {
    fn default() -> Self {
        Self {
            requests: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Semaphore::new(/*permits*/ 0),
        }
    }
}

impl GitRequestGate {
    async fn wait_for_release(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.entered.notify_one();
        // Closing this test gate releases both current and future requests.
        let _ = self.release.acquire().await;
    }
}

async fn read_success(stream: &mut WsClient, id: i64) -> Result<JSONRPCResponse> {
    let id = RequestId::Integer(id);
    loop {
        match read_jsonrpc_message(stream).await? {
            JSONRPCMessage::Response(response) if response.id == id => return Ok(response),
            JSONRPCMessage::Error(response) if response.id == id => {
                anyhow::bail!("request {id:?} failed: {:?}", response.error);
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum ConcurrentWrite {
    ChangeRef,
    AddLocalMarketplace,
    Uninstall,
    Install,
    RemoveAndAdd,
    PolicyFailure,
    Overlap,
    List,
    Disconnect,
}

#[test_case(Some(ConcurrentWrite::ChangeRef); "manual upgrade with ref change")]
#[test_case(Some(ConcurrentWrite::AddLocalMarketplace); "manual upgrade with local marketplace add")]
#[test_case(Some(ConcurrentWrite::Uninstall); "manual upgrade with same-marketplace uninstall")]
#[test_case(Some(ConcurrentWrite::Install); "manual upgrade with same-marketplace install")]
#[test_case(Some(ConcurrentWrite::RemoveAndAdd); "manual upgrade with remove and add")]
#[test_case(Some(ConcurrentWrite::PolicyFailure); "policy load fails after staging")]
#[test_case(Some(ConcurrentWrite::Overlap); "overlapping upgrades")]
#[test_case(Some(ConcurrentWrite::List); "ordinary and forced list")]
#[test_case(Some(ConcurrentWrite::Disconnect); "admitted upgrade outlives disconnect")]
#[test_case(None; "startup upgrade")]
#[tokio::test]
async fn marketplace_upgrade_releases_config_during_git(
    concurrent_write: Option<ConcurrentWrite>,
) -> Result<()> {
    let startup = concurrent_write.is_none();
    let home = TempDir::new()?;
    let source = TempDir::new()?;
    let model = create_mock_responses_server_repeating_assistant("Done.").await;
    create_config_toml(home.path(), &model.uri(), "never")?;
    init_marketplace_repo(source.path(), "debug", "old")?;
    std::fs::create_dir_all(source.path().join(".codex-plugin"))?;
    std::fs::write(
        source.path().join(".codex-plugin/plugin.json"),
        r#"{"name":"toolkit","version":"1.0.0"}"#,
    )?;
    std::fs::create_dir_all(source.path().join("local-package/.codex-plugin"))?;
    std::fs::write(
        source
            .path()
            .join("local-package/.codex-plugin/plugin.json"),
        r#"{"name":"toolkit","version":"7.0.0"}"#,
    )?;
    std::fs::write(
        source.path().join(".agents/plugins/marketplace.json"),
        r#"{"name":"debug","plugins":[{"name":"toolkit","source":"./local-package"}]}"#,
    )?;
    run_git(source.path(), &["add", "."])?;
    let old_revision = commit_marketplace_marker(source.path(), "old")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let git_address = listener.local_addr()?;
    std::fs::write(
        source.path().join(".agents/plugins/marketplace.json"),
        json!({
            "name": "debug",
            "plugins": [{
                "name": "toolkit",
                "source": {"source": "url", "url": format!("http://{git_address}/package"), "sha": old_revision},
            }],
        }).to_string(),
    )?;
    run_git(source.path(), &["add", "."])?;
    let new_revision = commit_marketplace_marker(source.path(), "new")?;
    run_git(source.path(), &["update-server-info"])?;
    record_user_marketplace(
        home.path(),
        "debug",
        &configured_git_marketplace_update(
            &format!("http://{git_address}/market"),
            Some(&new_revision),
        ),
    )?;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(home.path().join("config.toml"))?,
        r#"
[plugins."toolkit@debug"]
enabled = true"#,
    )?;

    let root = expected_installed_root(home.path(), "debug")?;
    if matches!(
        concurrent_write,
        Some(ConcurrentWrite::Install | ConcurrentWrite::RemoveAndAdd)
    ) {
        std::fs::create_dir_all(root.parent().expect("marketplace install parent"))?;
        run_git(
            home.path(),
            &[
                "clone",
                source.path().to_str().expect("repository path"),
                root.to_str().expect("installed path"),
            ],
        )?;
        let initial_revision = if matches!(concurrent_write, Some(ConcurrentWrite::RemoveAndAdd)) {
            &new_revision
        } else {
            &old_revision
        };
        run_git(root.as_path(), &["checkout", initial_revision])?;
    }

    let list_marketplace = TempDir::new()?;
    if matches!(concurrent_write, Some(ConcurrentWrite::List)) {
        write_marketplace_files(list_marketplace.path(), "list-market", "local")?;
        std::fs::write(
            list_marketplace
                .path()
                .join(".agents/plugins/marketplace.json"),
            json!({
                "name": "list-market",
                "plugins": [{
                    "name": "toolkit",
                    "source": {"source": "url", "url": format!("http://{git_address}/list-package")},
                }],
            })
            .to_string(),
        )?;
        record_user_marketplace(
            home.path(),
            "list-market",
            &configured_local_marketplace_update(
                list_marketplace.path().to_str().expect("local source"),
            ),
        )?;
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(home.path().join("config.toml"))?,
            r#"
[plugins."toolkit@list-market"]
enabled = true"#,
        )?;
    }

    let marketplace_gate = Arc::new(GitRequestGate::default());
    let package_gate = Arc::new(GitRequestGate::default());
    let list_gate = Arc::new(GitRequestGate::default());
    let router = Router::new().route(
        "/{repository}/{*path}",
        get({
            let marketplace_gate = Arc::clone(&marketplace_gate);
            let package_gate = Arc::clone(&package_gate);
            let list_gate = Arc::clone(&list_gate);
            let git_dir = source.path().join(".git");
            move |axum::extract::Path((repository, path)): axum::extract::Path<(String, String)>| {
                let gate = Arc::clone(match repository.as_str() {
                    "market" => &marketplace_gate,
                    "list-package" => &list_gate,
                    _ => &package_gate,
                });
                let git_dir = git_dir.clone();
                async move {
                    if path == "info/refs" {
                        gate.wait_for_release().await;
                    }
                    if !Path::new(&path)
                        .components()
                        .all(|part| matches!(part, std::path::Component::Normal(_)))
                    {
                        return Err(StatusCode::NOT_FOUND);
                    }
                    tokio::fs::read(git_dir.join(path))
                        .await
                        .map_err(|_| StatusCode::NOT_FOUND)
                }
            }
        }),
    );
    let git_server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await
    }));

    let (mut process, address) =
        spawn_websocket_server_with_startup(home.path(), "ws://127.0.0.1:0", &[], startup).await?;
    let had_checkout = root.as_path().exists();
    let start = json!({"marketplaceName": "debug"});
    let result = async {
        let mut upgrader = connect_websocket(address).await?;
        let mut turn_client = connect_websocket(address).await?;
        let mut list_client = connect_websocket(address).await?;
        send_initialize_request(&mut list_client, 1, "list-test").await?;
        timeout(DEFAULT_TIMEOUT, read_success(&mut list_client, 1)).await??;
        send_initialize_request(&mut upgrader, 1, "upgrade-test").await?;
        send_initialize_request(&mut turn_client, 1, "turn-test").await?;
        timeout(DEFAULT_TIMEOUT, read_success(&mut upgrader, 1)).await??;
        timeout(DEFAULT_TIMEOUT, read_success(&mut turn_client, 1)).await??;
        if !startup {
            send_request(&mut upgrader, "marketplace/upgrade", 2, Some(start.clone())).await?;
        }
        timeout(DEFAULT_TIMEOUT, marketplace_gate.entered.notified())
            .await.context("waiting for the first marketplace clone")?;
        timeout(DEFAULT_TIMEOUT, async {
            send_request(&mut turn_client, "config/read", 2, Some(json!({}))).await?;
            read_success(&mut turn_client, 2).await?;
            send_request(&mut turn_client, "skills/list", 3, Some(json!({"forceReload": true}))).await?;
            read_success(&mut turn_client, 3).await?;
            send_request(&mut turn_client, "thread/start", 4, Some(json!({"cwd": home.path()}))).await?;
            let thread = read_success(&mut turn_client, 4).await?.result;
            send_request(&mut turn_client, "turn/start", 5, Some(json!({
                "threadId": thread["thread"]["id"], "input": [{"type":"text","text":"Hello"}],
            }))).await?;
            read_response_and_notification_for_method(&mut turn_client, 5, "turn/started").await?;
            Ok::<(), anyhow::Error>(())
        }).await.context("turn RPCs must finish with the marketplace clone gated")??;
        send_request(&mut turn_client, "marketplace/upgrade", 11, Some(json!({
            "marketplaceName": "../invalid",
        }))).await?;
        let invalid = timeout(DEFAULT_TIMEOUT, read_error_for_id(&mut turn_client, 11))
            .await.context("invalid marketplace name must be rejected while Git is gated")??;
        assert_eq!(invalid.error.code, -32600);
        assert!(invalid.error.message.starts_with("invalid marketplace name:"));

        assert_eq!(marketplace_gate.requests.load(Ordering::Relaxed), 1);
        assert_eq!(root.as_path().exists(), had_checkout);

        let second_upgrade = startup || matches!(concurrent_write, Some(ConcurrentWrite::Overlap | ConcurrentWrite::Disconnect));
        if matches!(concurrent_write, Some(ConcurrentWrite::Disconnect)) {
            upgrader.close(None).await?;
        }
        if second_upgrade {
            send_request(&mut turn_client, "marketplace/upgrade", 6, Some(start.clone())).await?;
            assert!(
                timeout(Duration::from_millis(200), read_success(&mut turn_client, 6)).await.is_err(),
                "the second upgrade must wait while Git is gated"
            );
        }
        let check_list = matches!(concurrent_write, Some(ConcurrentWrite::List));
        if check_list {
            send_request(&mut list_client, "plugin/list", 6, Some(json!({"marketplaceKinds": ["local"]}))).await?;
            timeout(DEFAULT_TIMEOUT, read_success(&mut list_client, 6))
                .await.context("ordinary list should return while the mutation gate is held")??;
            send_request(&mut list_client, "plugin/list", 8, Some(json!({"marketplaceKinds": ["local"], "forceRefetch": true}))).await?;
            assert!(
                timeout(Duration::from_millis(200), read_success(&mut list_client, 8)).await.is_err(),
                "forceRefetch must wait for the refresh"
            );
            assert_eq!(list_gate.requests.load(Ordering::Relaxed), 0);
            // This request joins behind the refresh, which is already waiting for the gate.
            send_request(&mut turn_client, "marketplace/upgrade", 6, Some(start.clone())).await?;
        }

        marketplace_gate.release.close();
        timeout(DEFAULT_TIMEOUT, package_gate.entered.notified())
            .await.context("waiting for the plugin materialization clone")?;
        assert_eq!(root.as_path().exists(), had_checkout, "the staged marketplace must remain private");
        if let Some(concurrent_write) = concurrent_write {
            timeout(DEFAULT_TIMEOUT, async {
                match concurrent_write {
                    ConcurrentWrite::AddLocalMarketplace => {
                        let local = TempDir::new()?;
                        write_marketplace_files(local.path(), "local-team", "local")?;
                        send_request(&mut turn_client, "marketplace/add", 7, Some(json!({
                            "source": local.path(),
                        }))).await?;
                        let response = read_success(&mut turn_client, 7).await?;
                        assert_eq!(response.result["marketplaceName"], "local-team");
                    }
                    ConcurrentWrite::ChangeRef => {
                        send_request(&mut turn_client, "config/batchWrite", 7, Some(json!({
                            "edits": [{"keyPath": "marketplaces.debug.ref", "value": old_revision, "mergeStrategy": "replace"}],
                        }))).await?;
                        read_success(&mut turn_client, 7).await?;
                    }
                    ConcurrentWrite::Uninstall => {
                        send_request(&mut turn_client, "plugin/uninstall", 7, Some(json!({
                            "pluginId": "toolkit@debug",
                        }))).await?;
                        read_success(&mut turn_client, 7).await?;
                    }
                    ConcurrentWrite::Install => {
                        send_request(&mut turn_client, "plugin/install", 7, Some(json!({
                            "marketplacePath": root.join(".agents/plugins/marketplace.json"),
                            "pluginName": "toolkit",
                        }))).await?;
                        read_success(&mut turn_client, 7).await?;
                    }
                    ConcurrentWrite::RemoveAndAdd => {
                        send_request(&mut turn_client, "marketplace/remove", 7, Some(start.clone())).await?;
                        read_success(&mut turn_client, 7).await?;
                        send_request(&mut turn_client, "marketplace/add", 9, Some(json!({
                            "source": format!("http://{git_address}/market"),
                            "refName": new_revision,
                        }))).await?;
                        read_success(&mut turn_client, 9).await?;
                    }
                    ConcurrentWrite::PolicyFailure => {
                        std::fs::write(home.path().join("requirements.toml"), "invalid = [")?;
                    }
                    ConcurrentWrite::Overlap | ConcurrentWrite::List | ConcurrentWrite::Disconnect => {}
                }
                Ok::<(), anyhow::Error>(())
            }).await.context("explicit writer must finish with the plugin clone gated")??;
        }
        package_gate.release.close();

        let plugin = home.path().join("plugins/cache/debug/toolkit/1.0.0/.codex-plugin/plugin.json");
        if second_upgrade {
            let response = timeout(DEFAULT_TIMEOUT, read_success(&mut turn_client, 6)).await??;
            let response: MarketplaceUpgradeResponse = serde_json::from_value(response.result)?;
            assert!(response.errors.is_empty());
            assert!(response.upgraded_roots.is_empty());
            assert_eq!(std::fs::read_to_string(root.join("marker.txt"))?, "new");
            assert!(plugin.is_file());
        }
        if check_list {
            timeout(DEFAULT_TIMEOUT, list_gate.entered.notified())
                .await.context("queued list refresh should get the gate after upgrade")?;
            assert!(
                timeout(Duration::from_millis(200), read_success(&mut turn_client, 6)).await.is_err(),
                "a later upgrade must wait for the queued refresh to release the gate"
            );
            list_gate.release.close();
            timeout(DEFAULT_TIMEOUT, read_success(&mut list_client, 8))
                .await.context("forced list should finish after refresh")??;
            let response = timeout(DEFAULT_TIMEOUT, read_success(&mut turn_client, 6)).await??;
            let response: MarketplaceUpgradeResponse = serde_json::from_value(response.result)?;
            assert!(response.errors.is_empty());
            assert!(response.upgraded_roots.is_empty());
            assert!(home.path().join("plugins/cache/list-market/toolkit/1.0.0/.codex-plugin/plugin.json").is_file());
        }
        if !startup && !matches!(concurrent_write, Some(ConcurrentWrite::Disconnect)) {
            let response = timeout(DEFAULT_TIMEOUT, read_success(&mut upgrader, 2)).await??;
            let response: MarketplaceUpgradeResponse = serde_json::from_value(response.result)?;
            match concurrent_write.expect("manual upgrade case") {
                ConcurrentWrite::AddLocalMarketplace | ConcurrentWrite::Overlap | ConcurrentWrite::List => {
                    assert_eq!(response.upgraded_roots, vec![root.clone()]);
                    assert!(response.errors.is_empty());
                    assert_eq!(std::fs::read_to_string(root.join("marker.txt"))?, "new");
                    assert!(plugin.is_file());
                }
                write => {
                    assert!(response.upgraded_roots.is_empty());
                    assert_eq!(response.errors.len(), 1);
                    let expected = match write {
                        ConcurrentWrite::ChangeRef => "configured marketplace `debug` changed while",
                        ConcurrentWrite::PolicyFailure => "failed to reload config",
                        _ => "marketplace or installed plugins changed while",
                    };
                    assert!(response.errors[0].message.contains(expected), "{response:?}");
                    assert!(!plugin.exists());
                    match write {
                        ConcurrentWrite::Install => {
                            assert!(home.path().join("plugins/cache/debug/toolkit/7.0.0/.codex-plugin/plugin.json").is_file());
                            assert_eq!(std::fs::read_to_string(root.join("marker.txt"))?, "old");
                        }
                        ConcurrentWrite::RemoveAndAdd => {
                            assert_eq!(std::fs::read_to_string(root.join("marker.txt"))?, "new");
                            assert!(!root.join(".codex-marketplace-install.json").as_path().exists());
                        }
                        ConcurrentWrite::PolicyFailure => {
                            assert!(!root.as_path().exists());
                            assert_eq!(marketplace_install_root(home.path()).join(".staging").read_dir()?.count(), 0);
                            assert_eq!(home.path().join("plugins/cache/debug").read_dir()?.count(), 0);
                        }
                        _ => assert!(!root.as_path().exists()),
                    }
                }
            }
        }
        let expected_marketplace_requests = if matches!(concurrent_write, Some(ConcurrentWrite::RemoveAndAdd)) { 2 } else { 1 };
        assert_eq!(marketplace_gate.requests.load(Ordering::Relaxed), expected_marketplace_requests);
        assert_eq!(package_gate.requests.load(Ordering::Relaxed), 1);
        Ok::<(), anyhow::Error>(())
    }.await;

    process.kill().await?;
    drop(git_server);
    result
}
