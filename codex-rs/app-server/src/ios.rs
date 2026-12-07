//! C entry points for an iOS application embedding the authenticated loopback server.
use super::*;
use codex_websocket_auth::WebsocketAuthConfig;
use codex_websocket_auth::WebsocketCapabilityTokenSource;
use std::ffi::CStr;
use std::ffi::c_char;
use std::sync::atomic::Ordering;

const SERVER_STACK_BYTES: usize = 16 * 1024 * 1024;

#[unsafe(no_mangle)]
pub extern "C" fn codex_ios_app_server_abi_version() -> u32 {
    1
}

pub struct Instance {
    home: AbsolutePathBuf,
    stop: CancellationToken,
    started: AtomicBool,
}

#[unsafe(no_mangle)]
pub extern "C" fn codex_ios_app_server_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn codex_ios_app_server_new(home: *const c_char) -> *mut Instance {
    if home.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the caller supplies a NUL-terminated string for this call.
    let Ok(home) = unsafe { CStr::from_ptr(home) }.to_str() else {
        return std::ptr::null_mut();
    };
    let path = Path::new(home);
    if !path.is_absolute() || !path.is_dir() || !path.join("config.toml").is_file() {
        return std::ptr::null_mut();
    }
    let Ok(home) = path
        .canonicalize()
        .and_then(AbsolutePathBuf::from_absolute_path)
    else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(Instance {
        home,
        stop: CancellationToken::new(),
        started: AtomicBool::new(false),
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn codex_ios_app_server_run(
    handle: *const Instance,
    port: u16,
    digest: *const [u8; 32],
) -> i32 {
    // SAFETY: the caller retains the instance throughout run and supplies 32 readable bytes.
    let (Some(instance), Some(digest)) = (
        unsafe { handle.as_ref() },
        unsafe { digest.as_ref() }.copied(),
    ) else {
        return 1;
    };
    if port == 0 {
        return 1;
    }
    if instance.started.swap(true, Ordering::AcqRel) {
        return 2;
    }
    if instance.stop.is_cancelled() {
        return 0;
    }
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .stack_size(SERVER_STACK_BYTES)
            .spawn_scoped(scope, || instance.serve(port, digest));
        match worker.map(|worker| worker.join()) {
            Ok(Ok(Ok(()))) => 0,
            Ok(Err(_)) => 4,
            Ok(Ok(Err(_))) | Err(_) => 3,
        }
    })
}

impl Instance {
    fn serve(&self, port: u16, digest: [u8; 32]) -> IoResult<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_stack_size(SERVER_STACK_BYTES)
            .enable_all()
            .build()?;
        runtime.block_on(run_with_embedded_host(
            Arg0DispatchPaths {
                codex_self_exe: Some(std::env::current_exe()?),
                ..Default::default()
            },
            CliConfigOverrides::default(),
            LoaderOverrides::default(),
            /*strict_config*/ true,
            /*default_analytics_enabled*/ false,
            AppServerTransport::WebSocket {
                bind_address: ([127, 0, 0, 1], port).into(),
            },
            SessionSource::Cli,
            WebsocketAuthSettings {
                config: Some(WebsocketAuthConfig::CapabilityToken {
                    source: WebsocketCapabilityTokenSource::TokenSha256 {
                        token_sha256: digest,
                    },
                }),
            },
            AppServerRuntimeOptions {
                install_shutdown_signal_handler: false,
                plugin_startup_tasks: PluginStartupTasks::Skip,
                remote_control_startup_mode: RemoteControlStartupMode::DisabledEphemeral,
                ..Default::default()
            },
            Some(EmbeddedHost {
                home: self.home.clone(),
                stop: self.stop.clone(),
            }),
        ))?;
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn codex_ios_app_server_request_stop(handle: *const Instance) {
    // SAFETY: the caller retains the handle until all calls finish.
    if let Some(instance) = unsafe { handle.as_ref() } {
        instance.stop.cancel();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn codex_ios_app_server_free(handle: *mut Instance) {
    if !handle.is_null() {
        // SAFETY: ownership is returned exactly once after all calls finish.
        drop(unsafe { Box::from_raw(handle) });
    }
}
