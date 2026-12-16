use std::path::PathBuf;

use pdm_daemon::browser_integration::{self, PdmUriAction};
use pdm_daemon::tray::{TrayAction, TrayHandle};
use pdm_daemon::{DaemonConfig, RunningDaemon, spawn_pdm_ui};
use pdm_ipc::{BatchRequest, default_runtime_dir};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let mut no_tray = false;
    let mut no_auto_register = false;
    let mut register_browsers_only = false;
    let mut unregister_browsers_only = false;
    let mut handle_uri: Option<String> = None;
    let mut runtime_dir = default_runtime_dir();
    let mut data_dir: Option<PathBuf> = None;
    let mut transfer_idle_secs: Option<u64> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--no-tray" => no_tray = true,
            "--no-auto-register" => no_auto_register = true,
            "--register-browsers" => register_browsers_only = true,
            "--unregister-browsers" => unregister_browsers_only = true,
            "--handle-uri" => {
                handle_uri = args.next();
            }
            "--runtime-dir" => {
                if let Some(dir) = args.next() {
                    runtime_dir = PathBuf::from(dir);
                }
            }
            "--data-dir" => {
                if let Some(dir) = args.next() {
                    data_dir = Some(PathBuf::from(dir));
                }
            }
            "--transfer-idle-secs" => {
                if let Some(v) = args.next() {
                    transfer_idle_secs = v.parse::<u64>().ok();
                }
            }
            _ => {}
        }
    }

    // One-shot HKCU registration CLI mode (`pdm-daemon.exe --register-browsers`)
    if unregister_browsers_only {
        return Ok(browser_integration::unregister_browsers()?);
    }

    if register_browsers_only {
        let status = browser_integration::repair_browsers();
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    // One-shot custom protocol handler (`pdm-daemon.exe --handle-uri "pdm://..."`)
    if let Some(uri) = handle_uri {
        match browser_integration::parse_pdm_uri(&uri) {
            Ok(PdmUriAction::RepairBrowserIntegration) => {
                let status = browser_integration::repair_browsers();
                tracing::info!(
                    fixed_id = %status.fixed_extension_id,
                    discovered = ?status.discovered_extension_ids,
                    "repaired HKCU browser integration via pdm:// URI"
                );
                let _ = spawn_pdm_ui(false, Some("settings".to_string()), None);
            }
            Ok(PdmUriAction::Launch) => {
                let _ = spawn_pdm_ui(false, None, None);
            }
            Ok(PdmUriAction::AddDownload { uri: target }) => {
                tracing::info!("received pdm://add URI; opening PDM UI");
                let _ = spawn_pdm_ui(false, Some("add".to_string()), Some(target));
            }
            Err(reason) => {
                tracing::warn!(reason, "rejected invalid pdm:// URI");
            }
        }
        return Ok(());
    }

    let db_dir = data_dir.unwrap_or_else(|| runtime_dir.join("data"));
    let db_path = db_dir.join("pdm.sqlite3");

    let default_download_dir = std::env::var("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads"))
        .unwrap_or_else(|_| std::env::temp_dir().join("PDM-Downloads"));

    let daemon = RunningDaemon::start(DaemonConfig {
        runtime_dir,
        db_path: Some(db_path),
        default_download_dir,
        pipe_pool_size: 16,
        enable_tray: !no_tray,
        auto_register_browsers: !no_auto_register,
        transfer_idle_secs,
    })
    .await?;

    tracing::info!(
        endpoint = %daemon.discovery.endpoint,
        boot_id = %daemon.discovery.boot_id,
        "pdm-daemon ready"
    );

    if std::env::var("PDM_DISABLE_AUTO_UPDATE_CHECK").as_deref() != Ok("1") {
        let app = daemon.app.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            app.check_on_startup().await;
        });
    }

    let (tray_tx, mut tray_rx) = mpsc::channel::<TrayAction>(16);
    let mut tray_handle = if !no_tray {
        match TrayHandle::spawn(tray_tx) {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::warn!(error = %e, "failed to initialize Win32 tray icon; continuing headless");
                None
            }
        }
    } else {
        None
    };

    #[cfg(windows)]
    if let Some(tray) = &tray_handle {
        tray.set_locale(daemon.app.get_settings().value.locale);
    }
    let mut settings_events = daemon.app.subscribe_events();
    let mut shutdown_rx = daemon.app.subscribe_shutdown();
    let mut explicit_quit = false;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    explicit_quit = true;
                    break;
                }
            }
            event=settings_events.recv()=>{
                #[cfg(windows)]
                if matches!(event,
                    Ok(pdm_daemon::state::BroadcastEvent::Durable {
                        payload: pdm_ipc::WsEventPayload::SettingsUpdated { .. }, ..
                    }) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
                ) && let Some(tray) = &tray_handle {
                    tray.set_locale(daemon.app.get_settings().value.locale);
                }
            }
            Some(action) = tray_rx.recv() => {
                match action {
                    TrayAction::Show => {
                        tracing::info!("tray requested Open PDM");
                        tokio::task::spawn_blocking(|| {
                            if !spawn_pdm_ui(false, None, None) { tracing::warn!("PDM window activation failed"); }
                        });
                    }
                    TrayAction::PauseAll => {
                        let _ = daemon.app.batch(BatchRequest::PauseAll);
                    }
                    TrayAction::ResumeAll => {
                        let _ = daemon.app.batch(BatchRequest::ResumeAll);
                    }
                    TrayAction::Quit => {
                        explicit_quit = true;
                        break;
                    }
                    TrayAction::SessionEnding => {
                        explicit_quit = false;
                        break;
                    }
                }
            }
        }
    }

    if let Some(mut h) = tray_handle.take() {
        h.close();
    }
    // Brief grace window so HTTP 202 shutdown response flushes before tearing down pipe pool
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let updating = daemon.app.update_status().state == pdm_ipc::UpdateState::Installing;
    daemon.shutdown(explicit_quit && !updating).await;
    Ok(())
}
