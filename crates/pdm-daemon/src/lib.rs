//! Library entry point for `pdm-daemon` enabling deterministic in-process & Named Pipe
//! integration tests alongside the `pdm-daemon.exe` binary.

pub mod api;
pub mod browser_integration;
pub mod destination;
pub mod native_ws;
pub mod rules_engine;
pub mod state;
pub mod supervisor;
pub mod tray;
mod update;
pub mod ws;

use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use pdm_ipc::RuntimeDiscovery;
use pdm_ipc::discovery::quit_intent_path;
use pdm_ipc::server::{NamedPipePool, generate_session_token};
use pdm_ipc::win_security::{
    acquire_daemon_lock, current_process_rss_bytes, current_process_start_filetime,
    current_user_sid, publish_runtime_discovery,
};

use crate::api::{ApiContext, build_router};
use crate::state::{DaemonApp, StateStore, now_ms};
use crate::supervisor::TransferSupervisor;

pub struct DaemonConfig {
    pub runtime_dir: PathBuf,
    /// Path to durable SQLite WAL database (`None` uses in-memory SQLite for ephemeral tests).
    pub db_path: Option<PathBuf>,
    pub default_download_dir: PathBuf,
    pub pipe_pool_size: usize,
    pub enable_tray: bool,
    /// When `true`, runs HKCU auto browser integration (`NativeMessagingHosts`, `pdm://`,
    /// `Run\PDM`) asynchronously after `runtime.json` is published. Keep `false` in unit/E2E tests.
    pub auto_register_browsers: bool,
    /// Optional idle exit timeout (seconds) for the on-demand `pdm-transfer.exe` worker.
    pub transfer_idle_secs: Option<u64>,
}

/// Restores and brings an existing `pdm-ui.exe` main window to the foreground (skipping
/// `WS_EX_TOOLWINDOW` popovers). Returns `true` if a live main window was found and restored.
#[cfg(windows)]
pub fn focus_existing_pdm_ui_window() -> bool {
    focus_window(false)
}
#[cfg(windows)]
fn focus_window(confirm: bool) -> bool {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW,
        GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindowVisible, SW_RESTORE, SW_SHOW,
        SetForegroundWindow, ShowWindowAsync, WS_EX_TOOLWINDOW,
    };

    struct Target {
        hwnd: HWND,
        confirm: bool,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TOOLWINDOW) != 0 {
                return 1;
            }

            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 {
                return 1;
            }

            let proc_h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_h.is_null() {
                return 1;
            }
            let _guard = OwnedHandle::from_raw_handle(proc_h);
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(proc_h, 0, buf.as_mut_ptr(), &mut len) == 0 {
                return 1;
            }
            let image_path = String::from_utf16_lossy(&buf[..len as usize]);
            let is_pdm_ui = std::path::Path::new(&image_path)
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("pdm-ui.exe"));
            if !is_pdm_ui {
                return 1;
            }

            let target = &mut *(lparam as *mut Target);
            if windows_sys::Win32::UI::WindowsAndMessaging::GetPropW(
                hwnd,
                if target.confirm {
                    windows_sys::core::w!("PDM.ConfirmReady.v1")
                } else {
                    windows_sys::core::w!("PDM.ReactReady.v1")
                },
            )
            .is_null()
            {
                return 1;
            }
            let slot = &mut target.hwnd;
            *slot = hwnd;
            0 // stop enumeration
        }
    }

    let mut target = Target {
        hwnd: null_mut(),
        confirm,
    };
    unsafe {
        EnumWindows(Some(enum_proc), (&mut target as *mut Target) as LPARAM);
        let found = target.hwnd;
        if found.is_null() {
            return false;
        }
        if IsHungAppWindow(found) != 0
            || windows_sys::Win32::UI::WindowsAndMessaging::GetPropW(
                found,
                if confirm {
                    windows_sys::core::w!("PDM.ConfirmReady.v1")
                } else {
                    windows_sys::core::w!("PDM.ReactReady.v1")
                },
            )
            .is_null()
        {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(found, &mut pid);
        AllowSetForegroundWindow(pid);
        if IsIconic(found) != 0 || IsWindowVisible(found) == 0 {
            ShowWindowAsync(
                found,
                if IsIconic(found) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
        }
        let accepted = SetForegroundWindow(found) != 0;
        for _ in 0..10 {
            if GetForegroundWindow() == found && IsIconic(found) == 0 && IsWindowVisible(found) != 0
            {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        tracing::debug!(pid, accepted, "Foreground activation was not confirmed");
        false
    }
}

#[cfg(not(windows))]
pub fn focus_existing_pdm_ui_window() -> bool {
    false
}

/// Restores an existing `pdm-ui.exe` main window if open, or spawns sibling `pdm-ui.exe`
/// (or `PDM_UI_EXE` override) on demand.
pub fn spawn_pdm_ui(tray_popover: bool, view: Option<String>, task_id: Option<String>) -> bool {
    static LAUNCH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LAUNCH.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
        AllowSetForegroundWindow(ASFW_ANY);
    }
    // When opening the normal main window, always prefer restoring & focusing any live PDM window
    if !tray_popover && view.is_none() && task_id.is_none() && focus_existing_pdm_ui_window() {
        return true;
    }
    let exe = locate_ui_binary();
    let Some(path) = exe else {
        tracing::debug!("pdm-ui.exe not found next to pdm-daemon; skipping spawn");
        return false;
    };
    let focus = || {
        #[cfg(windows)]
        {
            focus_window(view.as_deref() == Some("confirm"))
        }
        #[cfg(not(windows))]
        {
            false
        }
    };
    let mut cmd = std::process::Command::new(path);
    if tray_popover {
        cmd.arg("--tray");
    }
    if let Some(v) = &view {
        cmd.arg("--view").arg(v);
    }
    if let Some(tid) = task_id {
        cmd.arg("--task").arg(tid);
    }
    let Ok(mut child) = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    tracing::info!(pid = child.id(), "Launched PDM UI");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
        match child.try_wait() {
            Ok(Some(status)) => return status.success() && focus(),
            Err(_) => return false,
            Ok(None) => {}
        }
        if tray_popover || !cfg!(windows) || focus() {
            return true;
        }
    }
    tracing::warn!(pid = child.id(), "PDM UI readiness timed out");
    false
}

fn locate_ui_binary() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("PDM_UI_EXE") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
    }
    let exe_name = if cfg!(windows) {
        "pdm-ui.exe"
    } else {
        "pdm-ui"
    };
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

pub struct RunningDaemon {
    pub app: Arc<DaemonApp>,
    pub supervisor: Arc<TransferSupervisor>,
    pub discovery: RuntimeDiscovery,
    pub runtime_dir: PathBuf,
    _lock_file: File,
    server_task: tokio::task::JoinHandle<io::Result<()>>,
    supervisor_task: tokio::task::JoinHandle<()>,
}

impl RunningDaemon {
    pub async fn start(cfg: DaemonConfig) -> io::Result<Self> {
        let user_sid = current_user_sid()?;
        let lock_path = cfg.runtime_dir.join("daemon.lock");
        let lock_file = acquire_daemon_lock(&lock_path, &user_sid)?;

        // Clear any stale explicit quit intent when starting cleanly
        let _ = std::fs::remove_file(quit_intent_path(&cfg.runtime_dir));

        let token = generate_session_token()?;
        let pool = NamedPipePool::bind(&user_sid, cfg.pipe_pool_size)?;
        let start_filetime = current_process_start_filetime()?;

        let capabilities = vec![
            "http".to_string(),
            "https".to_string(),
            "http2".to_string(),
            "http3".to_string(),
            "tls.profile".to_string(),
            "torrents".to_string(),
            "bittorrent".to_string(),
            "magnet".to_string(),
            "media.hls.vod".to_string(),
            "media.dash.vod".to_string(),
            "media.progressive".to_string(),
            "media.resolve".to_string(),
            "media.downloads".to_string(),
            "media.thumbnails".to_string(),
            "update.status".to_string(),
            "tools.status".to_string(),
            "tools.install".to_string(),
            "media.mux.fmp4".to_string(),
            "media.mux.mp4".to_string(),
            "media.mux.mkv".to_string(),
            "source.refresh".to_string(),
            "telemetry.map128".to_string(),
            "native.handoff.v1".to_string(),
            "download.draft".into(),
            "download.confirm".into(),
            "browser.auto_integration".to_string(),
        ];

        let mut app = DaemonApp::open(
            cfg.db_path.as_deref(),
            cfg.default_download_dir,
            capabilities,
        )
        .map_err(|e| io::Error::other(format!("failed to open SQLite state db: {e}")))?;

        Arc::get_mut(&mut app).unwrap().updates.base = cfg.runtime_dir.join("updates");
        let supervisor = TransferSupervisor::new(
            app.clone(),
            pool.endpoint.clone(),
            user_sid.clone(),
            cfg.transfer_idle_secs,
        );

        let discovery = RuntimeDiscovery {
            version: 1,
            transport: "named_pipe".to_string(),
            endpoint: pool.endpoint.clone(),
            pid: std::process::id(),
            process_start_filetime: start_filetime.to_string(),
            boot_id: app.boot_id(),
            token: token.clone(),
            created_ms: now_ms(),
        };

        let ui_launcher: Arc<dyn Fn(Option<String>, Option<String>) -> bool + Send + Sync> =
            if cfg.enable_tray {
                Arc::new(|view, task_id| spawn_pdm_ui(false, view, task_id))
            } else {
                // In headless test harness, launch if PDM_UI_EXE exists or return true for RPC verification
                Arc::new(|view, task_id| {
                    if locate_ui_binary().is_some() {
                        spawn_pdm_ui(false, view, task_id)
                    } else {
                        true
                    }
                })
            };

        let mut drafts = app.subscribe_events();
        let launch = ui_launcher.clone();
        let focus_failed = app.draft_focus_failed.clone();
        let weak = Arc::downgrade(&supervisor);
        let existing = app
            .drafts(None)
            .map_err(|e| io::Error::other(e.error.message))?;
        let mut stop = app.subscribe_shutdown();
        let ctx = ApiContext {
            app: app.clone(),
            supervisor: supervisor.clone(),
            bearer_token: Arc::new(token),
            rss_provider: Arc::new(current_process_rss_bytes),
            ui_launcher,
            sync_startup: cfg.auto_register_browsers,
        };
        let router = build_router(ctx);
        let shutdown_rx = app.subscribe_shutdown();
        let supervisor_task = supervisor.clone().spawn_loop();
        let server_task = tokio::spawn(async move { pool.serve(router, shutdown_rx).await });

        // Publish runtime.json ONLY AFTER pipe pool is bound & DACL locked down
        publish_runtime_discovery(&cfg.runtime_dir, &discovery, &user_sid)?;

        // Run zero-UAC HKCU browser auto-integration in the background so IPC startup stays <5ms
        tokio::spawn(async move {
            let probes = Arc::new(tokio::sync::Semaphore::new(4));
            let open = |d: pdm_ipc::DownloadDraft, show: bool| {
                let Some(sup) = weak.upgrade() else { return };
                if show {
                    let launcher = launch.clone();
                    let id = d.id.clone();
                    let failed = focus_failed.clone();
                    tokio::task::spawn_blocking(move || {
                        if !launcher(Some("confirm".into()), Some(id.clone())) {
                            let _ = failed.send(id);
                        }
                    });
                }
                if !d.is_media
                    && (d.size_bytes.is_none()
                        || !d.filename.contains('.')
                        || d.filename == "download.bin"
                        || d.resumable.is_none())
                {
                    let probes = probes.clone();
                    tokio::spawn(async move {
                        let Ok(_permit) = probes.acquire().await else {
                            return;
                        };
                        if let Err(e) = sup.probe_draft(d).await {
                            tracing::debug!(code=%e.error.code,"draft probe unavailable");
                        }
                    });
                }
            };
            for (index, d) in existing.into_iter().enumerate() {
                open(d, index == 0);
            }
            let mut activation = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(1))
                .unwrap_or_else(std::time::Instant::now);
            loop {
                let event = tokio::select! {_ = stop.changed()=>break, event=drafts.recv()=>event};
                match event {
                    Ok(state::BroadcastEvent::Media(
                        _,
                        pdm_ipc::WsEventPayload::DraftCreated(d),
                    )) => {
                        let show = activation.elapsed() >= std::time::Duration::from_millis(400);
                        if show {
                            activation = std::time::Instant::now();
                        }
                        open(d, show);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
        });
        if cfg.auto_register_browsers {
            tokio::task::spawn_blocking(move || {
                let status = browser_integration::repair_browsers();
                tracing::info!(
                    fixed_id = %status.fixed_extension_id,
                    discovered = ?status.discovered_extension_ids,
                    protocol = status.protocol_registered,
                    "HKCU browser integration synced"
                );
            });
        }

        Ok(Self {
            app,
            supervisor,
            discovery,
            runtime_dir: cfg.runtime_dir,
            _lock_file: lock_file,
            server_task,
            supervisor_task,
        })
    }

    pub async fn shutdown(self, write_quit_intent: bool) {
        self.app.trigger_shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.server_task).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.supervisor_task).await;
        if write_quit_intent {
            let _ = std::fs::write(quit_intent_path(&self.runtime_dir), b"quit");
        }
        let _ = RuntimeDiscovery::cleanup_if_owned(&self.runtime_dir, &self.discovery.boot_id);
        drop(self._lock_file);
    }
}
