mod dialogs;
mod onboarding;
mod pipe_client;
mod snap;

use serde_json::Value;
use std::sync::Mutex;
use tauri::ipc::Channel;
use tauri::window::{Effect, EffectsBuilder};
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tokio::sync::watch;

struct SubState {
    tx: Mutex<watch::Sender<Value>>,
}

fn mock_mode_enabled() -> bool {
    std::env::args().any(|a| a == "--mock")
        || std::env::var("PDM_MOCK").ok().as_deref() == Some("1")
}

#[tauri::command]
fn is_mock_mode() -> bool {
    mock_mode_enabled()
}

#[tauri::command]
async fn daemon_ensure_running() -> Result<(), String> {
    pipe_client::ensure_daemon_running().await
}

#[tauri::command]
async fn daemon_health() -> Result<Value, String> {
    let _ = pipe_client::ensure_daemon_running().await;
    pipe_client::request_json("GET", "/api/v1/health", None, false, None).await
}

#[tauri::command]
async fn daemon_stats() -> Result<Value, String> {
    pipe_client::request_json("GET", "/api/v1/stats", None, false, None).await
}

#[tauri::command]
async fn daemon_list_tasks(cursor: Option<String>) -> Result<Value, String> {
    let mut path = String::from("/api/v1/tasks?limit=100");
    if let Some(token) = cursor {
        if !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_=+/".contains(&b))
        {
            return Err("Invalid cursor".into());
        }
        path.push_str("&cursor=");
        path.push_str(&token.replace('+', "%2B"));
    }
    pipe_client::request_json("GET", &path, None, false, None).await
}

#[tauri::command]
async fn daemon_task_detail(id: String) -> Result<Value, String> {
    pipe_client::request_json("GET", &format!("/api/v1/tasks/{id}"), None, false, None).await
}

#[tauri::command]
async fn daemon_reveal_sensitive(id: String, fields: Vec<String>) -> Result<Value, String> {
    let body = serde_json::json!({ "fields": fields });
    pipe_client::request_json(
        "POST",
        &format!("/api/v1/tasks/{id}/sensitive"),
        Some(&body),
        false,
        None,
    )
    .await
}

#[tauri::command]
async fn daemon_probe(
    url: String,
    torrent_base64: Option<String>,
    headers: Option<Value>,
) -> Result<Value, String> {
    let source = if let Some(b64) = torrent_base64 {
        serde_json::json!({ "type": "torrent", "url": url, "torrent_base64": b64 })
    } else if url.starts_with("magnet:?") {
        serde_json::json!({ "type": "magnet", "uri": url })
    } else if url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .ends_with(".torrent")
    {
        serde_json::json!({ "type": "torrent", "url": url })
    } else {
        let mut source = serde_json::json!({ "type": "http", "url": url });
        if let Some(Value::Object(h)) = headers
            && !h.is_empty()
        {
            source["headers"] = Value::Object(h);
        }
        source
    };
    let body = serde_json::json!({ "source": source, "mode": "auto" });
    pipe_client::request_json("POST", "/api/v1/probe", Some(&body), false, None).await
}

#[tauri::command]
async fn daemon_browser_status() -> Result<Value, String> {
    pipe_client::request_json("GET", "/api/v1/browser/status", None, false, None).await
}

#[tauri::command]
async fn daemon_browser_repair() -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/browser/repair", None, true, None).await
}

#[tauri::command]
async fn daemon_update_torrent_files(
    id: String,
    rev: u64,
    selected: Vec<bool>,
    sequential: Option<bool>,
) -> Result<Value, String> {
    let mut body = serde_json::json!({ "selected": selected });
    if let Some(value) = sequential {
        body["sequential"] = Value::Bool(value);
    }
    pipe_client::request_json(
        "PATCH",
        &format!("/api/v1/tasks/{id}/files"),
        Some(&body),
        true,
        Some(rev),
    )
    .await
}

#[tauri::command]
async fn daemon_create_task(payload: Value) -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/tasks", Some(&payload), true, None).await
}

#[tauri::command]
async fn daemon_create_media_task(payload: Value) -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/tasks/media", Some(&payload), true, None).await
}

#[tauri::command]
async fn daemon_task_action(id: String, rev: u64, action: String) -> Result<Value, String> {
    let allowed = matches!(action.as_str(), "pause" | "resume" | "cancel" | "retry");
    if !allowed {
        return Err(format!("Invalid task action: {action}"));
    }
    pipe_client::request_json(
        "POST",
        &format!("/api/v1/tasks/{id}/{action}"),
        None,
        true,
        Some(rev),
    )
    .await
}

#[tauri::command]
async fn daemon_refresh_source(
    id: String,
    rev: u64,
    url: String,
    audio_url: Option<String>,
    confirm_sample_resume: Option<bool>,
) -> Result<Value, String> {
    let body = serde_json::json!({
        "source": {"type": "http", "url": url},
        "audio_url": audio_url,
        "refetch_manifest": true,
        "resume": true,
        "confirm_sample_resume": confirm_sample_resume.unwrap_or(false),
    });
    pipe_client::request_json(
        "POST",
        &format!("/api/v1/tasks/{id}/refresh-source"),
        Some(&body),
        true,
        Some(rev),
    )
    .await
}

#[tauri::command]
async fn daemon_delete_task(id: String, rev: u64, delete_file: bool) -> Result<Value, String> {
    pipe_client::request_json(
        "DELETE",
        &format!("/api/v1/tasks/{id}?delete_file={delete_file}"),
        None,
        true,
        Some(rev),
    )
    .await
}

#[tauri::command]
async fn daemon_batch_op(op: String) -> Result<Value, String> {
    let body = serde_json::json!({ "op": op });
    pipe_client::request_json("POST", "/api/v1/tasks/batch", Some(&body), true, None).await
}

#[tauri::command]
async fn daemon_file_action(id: String, action: String) -> Result<Value, String> {
    if action != "open" && action != "reveal" {
        return Err(format!("Invalid file action: {action}"));
    }
    pipe_client::request_json(
        "POST",
        &format!("/api/v1/tasks/{id}/{action}"),
        None,
        false,
        None,
    )
    .await
}

#[tauri::command]
async fn daemon_rules(payload: Option<Value>, rev: Option<u64>) -> Result<Value, String> {
    pipe_client::request_json(
        if payload.is_some() { "PUT" } else { "GET" },
        "/api/v1/rules",
        payload.as_ref(),
        payload.is_some(),
        rev,
    )
    .await
}
#[tauri::command]
async fn daemon_destination(payload: Value) -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/destination", Some(&payload), false, None).await
}
#[tauri::command]
async fn daemon_drafts(
    id: Option<String>,
    action: Option<String>,
    payload: Option<Value>,
) -> Result<Value, String> {
    let mut path = "/api/v1/download-drafts".to_owned();
    if let Some(id) = id {
        let id = uuid::Uuid::parse_str(&id).map_err(|e| e.to_string())?;
        path.push_str(&format!("/{id}"));
    }
    let method = if let Some(op) = action {
        path.push_str(match op.as_str() {
            "confirm" => "/confirm",
            "cancel" => "/cancel",
            "browser" => "/cancel?browser=1",
            _ => return Err("Invalid action".into()),
        });
        "POST"
    } else {
        "GET"
    };
    pipe_client::request_json(method, &path, payload.as_ref(), false, None).await
}
#[tauri::command]
async fn daemon_get_settings() -> Result<Value, String> {
    pipe_client::request_json("GET", "/api/v1/settings", None, false, None).await
}

#[tauri::command]
async fn daemon_patch_settings(patch: Value, rev: u64) -> Result<Value, String> {
    pipe_client::request_json("PATCH", "/api/v1/settings", Some(&patch), true, Some(rev)).await
}

#[tauri::command]
async fn daemon_shutdown() -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/shutdown", None, true, None).await
}

#[tauri::command]
async fn daemon_subscribe(
    state: State<'_, SubState>,
    on_event: Channel<Value>,
) -> Result<(), String> {
    let rx = {
        let mut slot = state.tx.lock().map_err(|e| e.to_string())?;
        let (tx, rx) = watch::channel(slot.borrow().clone());
        *slot = tx;
        rx
    };
    pipe_client::ensure_daemon_running().await?;
    pipe_client::spawn_event_stream(rx, move |ev| {
        let _ = on_event.send(ev);
    })
    .await?;
    Ok(())
}

#[tauri::command]
async fn daemon_update_subscription(
    state: State<'_, SubState>,
    params: Value,
) -> Result<(), String> {
    let tx = state.tx.lock().map_err(|e| e.to_string())?;
    tx.send_if_modified(|previous| {
        if *previous == params {
            return false;
        }
        *previous = params;
        true
    });
    Ok(())
}

/// Full process exit on close so WebView2 drops to 0 bytes idle RAM (architecture.md §8.2).
#[tauri::command]
fn exit_ui_process(app: AppHandle) {
    for (_, win) in app.webview_windows() {
        let _ = win.destroy();
    }
    app.exit(0);
}

#[cfg(windows)]
fn spawn_sibling_main_ui() -> Result<(), String> {
    use std::ffi::OsStr;
    use std::io;
    use std::mem::zeroed;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let dir = exe.parent().unwrap_or_else(|| std::path::Path::new("."));

    let mut app_wide: Vec<u16> = OsStr::new(&exe).encode_wide().collect();
    app_wide.push(0);
    let mut cmd_wide: Vec<u16> = OsStr::new(&format!("\"{}\"", exe.display()))
        .encode_wide()
        .collect();
    cmd_wide.push(0);
    let mut dir_wide: Vec<u16> = OsStr::new(dir).encode_wide().collect();
    dir_wide.push(0);

    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };

    let ok = unsafe {
        CreateProcessW(
            app_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            null(),
            null(),
            0, // bInheritHandles = FALSE
            0,
            null(),
            dir_wide.as_ptr(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(format!(
            "Failed to launch main PDM window: {}",
            io::Error::last_os_error()
        ));
    }
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn spawn_sibling_main_ui() -> Result<(), String> {
    Err("Not supported on this platform".into())
}

#[tauri::command]
fn open_main_window(app: AppHandle) -> Result<(), String> {
    // If already running as the full main window, simply unminimize & focus it.
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(());
    }

    // Running inside ephemeral `--tray` process: restore any existing main `pdm-ui.exe`
    // or spawn a clean sibling main `pdm-ui.exe` (without `--tray`), then exit this tray popover!
    if !snap::focus_existing_main_window() {
        spawn_sibling_main_ui()?;
    }
    for (_, win) in app.webview_windows() {
        let _ = win.destroy();
    }
    app.exit(0);
    Ok(())
}

#[cfg(windows)]
const WEBVIEW2_LOW_MEMORY_ARGS: &str = concat!(
    "--disable-gpu ",
    "--disable-gpu-compositing ",
    "--renderer-process-limit=1 ",
    "--disable-extensions ",
    "--disable-background-networking ",
    "--disable-default-apps ",
    "--disable-sync ",
    "--disable-translate ",
    "--disable-component-update ",
    "--disable-domain-reliability ",
    "--disable-client-side-phishing-detection ",
    "--disable-hang-monitor ",
    "--no-pings ",
    "--no-first-run ",
    "--disk-cache-size=1048576 ",
    "--media-cache-size=1048576 ",
    "--js-flags=--max-old-space-size=48 ",
    "--disable-features=SpareRendererForSitePerProcess,BackForwardCache,msEdgeTranslate,msSmartScreenProtection,MediaRouter,OptimizationHints,DialMediaRouteProvider,InterestFeedContentSuggestions,AutofillServerCommunication,HeavyAdIntervention,AudioServiceOutOfProcess"
);

#[cfg(windows)]
fn trim_current_working_set() {
    unsafe {
        let cur = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let _ = windows_sys::Win32::System::Memory::SetProcessWorkingSetSizeEx(
            cur,
            usize::MAX,
            usize::MAX,
            0,
        );
    }
}

#[cfg(windows)]
fn apply_webview_low_memory(win: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, ICoreWebView2_19,
    };
    use windows::core::Interface;

    let _ = win.with_webview(|wv| unsafe {
        if let Ok(core) = wv.controller().CoreWebView2()
            && let Ok(wv19) = core.cast::<ICoreWebView2_19>()
        {
            let _ = wv19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
        }
    });
    trim_current_working_set();
}

#[cfg(windows)]
fn set_webview_suspended(win: &tauri::WebviewWindow, suspend: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
    use webview2_com::TrySuspendCompletedHandler;
    use windows::core::Interface;

    let _ = win.with_webview(move |wv| unsafe {
        if let Ok(core) = wv.controller().CoreWebView2()
            && let Ok(wv3) = core.cast::<ICoreWebView2_3>()
        {
            if suspend {
                let handler = TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(())));
                let _ = wv3.TrySuspend(&handler);
            } else {
                let _ = wv3.Resume();
            }
        }
    });
    if suspend {
        trim_current_working_set();
    }
}

static READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[tauri::command]
fn frontend_ready(window: tauri::WebviewWindow) -> Result<Vec<String>, String> {
    let confirm = std::env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|a| a == ["--view", "confirm"]);
    if window.label() == "main" && !confirm {
        window
            .set_title("哈DM — 哈基米 Download Manager")
            .map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    if window.label() == "main" {
        let hwnd = window.hwnd().map_err(|e| e.to_string())?.0;
        unsafe {
            if windows_sys::Win32::UI::WindowsAndMessaging::SetPropW(
                hwnd,
                if confirm {
                    windows_sys::core::w!("PDM.ConfirmReady.v1")
                } else {
                    windows_sys::core::w!("PDM.ReactReady.v1")
                },
                hwnd,
            ) == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
    }
    window.show().map_err(|e| e.to_string())?;
    let _ = window.set_focus();
    READY.store(true, std::sync::atomic::Ordering::Release);
    Ok(std::env::args().skip(1).collect())
}

pub fn run() {
    let confirm = std::env::args()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|a| a == ["--view", "confirm"]);
    let tray_mode = std::env::args().any(|a| a == "--tray");

    #[cfg(windows)]
    let _instance = if !tray_mode && !mock_mode_enabled() {
        match snap::acquire_instance(confirm).expect("PDM instance mutex") {
            Some(lock) => Some(lock),
            None => {
                let args: Vec<_> = std::env::args().skip(1).collect();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
                while std::time::Instant::now() < deadline {
                    if snap::activate(&args).is_some() {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                eprintln!("Existing PDM window did not acknowledge activation");
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    tauri::Builder::default()
        .manage(SubState {
            tx: Mutex::new(
                watch::channel(serde_json::json!({"rows":[],"maps":[],"inspect":null,"hz":10})).0,
            ),
        })
        .setup(move |app| {
            if !mock_mode_enabled() {
                tauri::async_runtime::spawn(async {
                    let _ = pipe_client::ensure_daemon_running().await;
                });
            }
            if tray_mode {
                // Build ONLY the tight 340x420 corner flyout — NEVER instantiate the 1220x760 main window.
                let mut tray_builder = WebviewWindowBuilder::new(
                    app,
                    "tray",
                    WebviewUrl::App("index.html?mode=tray".into()),
                )
                .title("哈DM 托盘")
                .inner_size(340.0, 420.0)
                .min_inner_size(340.0, 420.0)
                .max_inner_size(340.0, 420.0)
                .resizable(false)
                .decorations(false)
                .transparent(true)
                .shadow(true)
                .skip_taskbar(true)
                .always_on_top(true)
                .visible(false)
                .effects(EffectsBuilder::new().effect(Effect::Acrylic).build());
                #[cfg(windows)]
                {
                    tray_builder = tray_builder.additional_browser_args(WEBVIEW2_LOW_MEMORY_ARGS);
                }
                let tray_win = tray_builder.build()?;

                #[cfg(windows)]
                {
                    apply_webview_low_memory(&tray_win);
                    if let Ok(hwnd) = tray_win.hwnd() {
                        snap::apply_rounded_corners(hwnd.0 as isize);
                        snap::position_tray_window_bottom_right(hwnd.0 as isize, 340.0, 420.0);
                    }
                }

                let handle = app.handle().clone();
                let seen_focus = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let opened_at = std::time::Instant::now();
                tray_win.on_window_event(move |ev| match ev {
                    WindowEvent::Focused(true) => {
                        seen_focus.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    WindowEvent::Focused(false) => {
                        if seen_focus.load(std::sync::atomic::Ordering::Relaxed)
                            && opened_at.elapsed() >= std::time::Duration::from_millis(450)
                        {
                            for (_, w) in handle.webview_windows() {
                                let _ = w.destroy();
                            }
                            handle.exit(0);
                        }
                    }
                    WindowEvent::CloseRequested { .. } => {
                        for (_, w) in handle.webview_windows() {
                            let _ = w.destroy();
                        }
                        handle.exit(0);
                    }
                    _ => {}
                });
            } else {
                // Build ONLY the full 1220x760 desktop window with Win11 Mica & Snap Layouts.
                let mut main_builder = WebviewWindowBuilder::new(
                    app,
                    "main",
                    WebviewUrl::App(
                        if confirm {
                            "index.html?mode=confirm"
                        } else {
                            "index.html"
                        }
                        .into(),
                    ),
                )
                .title(if confirm {
                    "哈DM"
                } else {
                    "哈DM — 正在启动"
                })
                .inner_size(
                    if confirm { 588. } else { 1220. },
                    if confirm { 640. } else { 760. },
                )
                .min_inner_size(if confirm { 480. } else { 600. }, 420.0)
                .decorations(false)
                .transparent(true)
                .shadow(true)
                .visible(false)
                .effects(EffectsBuilder::new().effect(Effect::Mica).build());
                #[cfg(windows)]
                {
                    main_builder = main_builder.additional_browser_args(WEBVIEW2_LOW_MEMORY_ARGS);
                }
                let main_win = main_builder.build()?;

                #[cfg(windows)]
                {
                    apply_webview_low_memory(&main_win);
                    if let Ok(hwnd) = main_win.hwnd() {
                        snap::bind_activation(app.handle().clone());
                        snap::install_snap_layouts(hwnd.0 as isize);
                    }
                }
                let handle = app.handle().clone();
                let main_for_events = main_win.clone();
                main_win.on_window_event(move |ev| match ev {
                    WindowEvent::Resized(_) => {
                        #[cfg(windows)]
                        if main_for_events.is_minimized().unwrap_or(false) {
                            set_webview_suspended(&main_for_events, true);
                        } else {
                            set_webview_suspended(&main_for_events, false);
                        }
                    }
                    WindowEvent::Focused(true) => {
                        #[cfg(windows)]
                        set_webview_suspended(&main_for_events, false);
                    }
                    WindowEvent::Focused(false) => {
                        #[cfg(windows)]
                        trim_current_working_set();
                    }
                    WindowEvent::CloseRequested { api, .. } => {
                        if confirm {
                            return;
                        }
                        api.prevent_close();
                        let handle = handle.clone();
                        tauri::async_runtime::spawn(async move {
                            if !mock_mode_enabled()
                                && let Ok(Ok(settings)) = tokio::time::timeout(
                                    std::time::Duration::from_secs(2),
                                    daemon_get_settings(),
                                )
                                .await
                                && settings
                                    .pointer("/value/close_to_tray")
                                    .and_then(Value::as_bool)
                                    == Some(false)
                            {
                                let _ = tokio::time::timeout(
                                    std::time::Duration::from_secs(2),
                                    daemon_shutdown(),
                                )
                                .await;
                            }
                            exit_ui_process(handle);
                        });
                    }
                    _ => {}
                });
            }
            let startup = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                if !READY.load(std::sync::atomic::Ordering::Acquire) {
                    eprintln!("PDM frontend failed to render within 15 seconds");
                    startup.exit(1);
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            frontend_ready,
            onboarding::extension_folder,
            onboarding::open_extensions,
            onboarding::export_feedback,
            is_mock_mode,
            daemon_ensure_running,
            daemon_health,
            daemon_stats,
            daemon_list_tasks,
            daemon_task_detail,
            daemon_reveal_sensitive,
            daemon_probe,
            dialogs::pick_directory,
            dialogs::pick_executable,
            daemon_start_media_resolution,
            daemon_get_media_resolution,
            daemon_cancel_media_resolution,
            daemon_create_resolved_download,
            daemon_update_status,
            daemon_update_check,
            daemon_update_download,
            daemon_update_install,
            daemon_get_tools_status,
            daemon_install_tool,
            daemon_get_thumbnail_data_url,
            daemon_browser_status,
            daemon_browser_repair,
            daemon_update_torrent_files,
            daemon_create_task,
            daemon_create_media_task,
            daemon_task_action,
            daemon_refresh_source,
            daemon_delete_task,
            daemon_batch_op,
            daemon_file_action,
            daemon_get_settings,
            daemon_rules,
            daemon_destination,
            daemon_drafts,
            daemon_patch_settings,
            daemon_shutdown,
            daemon_subscribe,
            daemon_update_subscription,
            exit_ui_process,
            open_main_window,
        ])
        .run(tauri::generate_context!())
        .expect("error while running PDM desktop UI");
}

#[tauri::command]
async fn daemon_start_media_resolution(payload: Value) -> Result<Value, String> {
    pipe_client::request_json(
        "POST",
        "/api/v1/media/resolutions",
        Some(&payload),
        false,
        None,
    )
    .await
}
async fn media_session(method: &str, id: String) -> Result<Value, String> {
    let id = uuid::Uuid::parse_str(&id).map_err(|e| e.to_string())?;
    pipe_client::request_json(
        method,
        &format!("/api/v1/media/resolutions/{id}"),
        None,
        false,
        None,
    )
    .await
}
#[tauri::command]
async fn daemon_get_media_resolution(id: String) -> Result<Value, String> {
    media_session("GET", id).await
}
#[tauri::command]
async fn daemon_cancel_media_resolution(id: String) -> Result<Value, String> {
    media_session("DELETE", id).await
}
#[tauri::command]
async fn daemon_create_resolved_download(payload: Value) -> Result<Value, String> {
    pipe_client::request_json(
        "POST",
        "/api/v1/media/downloads",
        Some(&payload),
        true,
        None,
    )
    .await
}
#[tauri::command]
async fn daemon_get_tools_status() -> Result<Value, String> {
    pipe_client::request_json("GET", "/api/v1/tools/status", None, false, None).await
}
#[tauri::command]
async fn daemon_install_tool(tool: String, rollback: Option<bool>) -> Result<Value, String> {
    let payload = serde_json::json!({"tool":tool,"rollback":rollback.unwrap_or(false)});
    pipe_client::request_json("POST", "/api/v1/tools/install", Some(&payload), true, None).await
}
#[tauri::command]
async fn daemon_get_thumbnail_data_url(id: String) -> Result<Value, String> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid thumbnail id".into());
    }
    pipe_client::request_json(
        "GET",
        &format!("/api/v1/media/thumbnails/{id}?format=data_url"),
        None,
        false,
        None,
    )
    .await
}

#[tauri::command]
async fn daemon_update_status() -> Result<Value, String> {
    pipe_client::request_json("GET", "/api/v1/update/status", None, false, None).await
}

#[tauri::command]
async fn daemon_update_check() -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/update/check", Some(&serde_json::json!({})), false, None).await
}

#[tauri::command]
async fn daemon_update_download() -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/update/download", Some(&serde_json::json!({})), false, None).await
}

#[tauri::command]
async fn daemon_update_install() -> Result<Value, String> {
    pipe_client::request_json("POST", "/api/v1/update/install", Some(&serde_json::json!({})), true, None).await
}
