//! Native Windows 11 Snap Layouts (`HTMAXBUTTON` on `WM_NCHITTEST`), DWM Rounded Corners,
//! bottom-right tray flyout positioning, and single-instance main window restore/foreground.

#[cfg(windows)]
mod win {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWCP_ROUND, DWMWA_WINDOW_CORNER_PREFERENCE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, EnumWindows, GetForegroundWindow, GetWindowRect,
        GetWindowThreadProcessId, HTMAXBUTTON, HWND_TOPMOST, IsHungAppWindow, IsIconic,
        IsWindowVisible, SMTO_ABORTIFHUNG, SPI_GETWORKAREA, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE,
        SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindowAsync,
        SystemParametersInfoW, WM_COPYDATA, WM_NCHITTEST,
    };

    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    static APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

    pub fn acquire_instance(confirm: bool) -> std::io::Result<Option<OwnedHandle>> {
        unsafe {
            let handle = CreateMutexW(
                std::ptr::null(),
                0,
                if confirm {
                    windows_sys::core::w!(r"Local\PDM.Confirm.v1")
                } else {
                    windows_sys::core::w!(r"Local\PDM.Main.v1")
                },
            );
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let exists = windows_sys::Win32::Foundation::GetLastError()
                == windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
            let handle = OwnedHandle::from_raw_handle(handle);
            Ok((!exists).then_some(handle))
        }
    }

    pub fn bind_activation(app: tauri::AppHandle) {
        let _ = APP.set(app);
    }

    const SUBCLASS_ID: usize = 0x5044_4D01; // "PDM\x01"
    const CAPTION_BTN_W_LOGICAL: i32 = 46;
    const TITLEBAR_H_LOGICAL: i32 = 52;

    unsafe extern "system" fn snap_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid: usize,
        _ref_data: usize,
    ) -> LRESULT {
        if msg == WM_COPYDATA && lparam != 0 {
            use tauri::{Emitter, Manager};
            let data = unsafe { &*(lparam as *const COPYDATASTRUCT) };
            if data.dwData == SUBCLASS_ID
                && !data.lpData.is_null()
                && (1..=32768).contains(&data.cbData)
            {
                let bytes = unsafe {
                    std::slice::from_raw_parts(data.lpData.cast::<u8>(), data.cbData as usize)
                };
                if let Ok(args) = serde_json::from_slice::<Vec<String>>(bytes)
                    && let Some(win) = APP.get().and_then(|app| app.get_webview_window("main"))
                {
                    let _ = win.unminimize();
                    let _ = win.show();
                    let _ = win.set_focus();
                    return win.emit("pdm-activate", args).is_ok() as LRESULT;
                }
            }
        }
        if msg == WM_NCHITTEST
            && unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetPropW(
                    hwnd,
                    windows_sys::core::w!("PDM.ConfirmReady.v1"),
                )
            }
            .is_null()
        {
            let x = (lparam as i32 & 0xFFFF) as i16 as i32;
            let y = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;

            let mut rect = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
                let scale = dpi / 96.0;
                let btn_w = (CAPTION_BTN_W_LOGICAL as f32 * scale).round() as i32;
                let bar_h = (TITLEBAR_H_LOGICAL as f32 * scale).round() as i32;

                // Maximize button sits immediately left of the Close button (top-right: [Min][Max][Close])
                let max_right = rect.right - btn_w;
                let max_left = rect.right - btn_w * 2;
                let max_top = rect.top;
                let max_bottom = rect.top + bar_h;

                if x >= max_left && x < max_right && y >= max_top && y < max_bottom {
                    return HTMAXBUTTON as LRESULT;
                }
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    pub fn install_snap_layouts(hwnd_raw: isize) {
        let hwnd = hwnd_raw as HWND;
        unsafe {
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&pref as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
            let _ = SetWindowSubclass(hwnd, Some(snap_subclass_proc), SUBCLASS_ID, 0);
        }
    }

    pub fn apply_rounded_corners(hwnd_raw: isize) {
        let hwnd = hwnd_raw as HWND;
        unsafe {
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE as u32,
                (&pref as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            );
        }
    }

    /// Sizes and positions the ephemeral tray flyout tightly above the Windows 11
    /// bottom-right taskbar work area (exact logical size, zero full-screen white box).
    pub fn position_tray_window_bottom_right(hwnd_raw: isize, logical_w: f64, logical_h: f64) {
        let hwnd = hwnd_raw as HWND;
        unsafe {
            let mut work = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0) == 0 {
                return;
            }
            let dpi = GetDpiForWindow(hwnd).max(96) as f64;
            let scale = dpi / 96.0;
            let phys_w = (logical_w * scale).round() as i32;
            let phys_h = (logical_h * scale).round() as i32;
            let margin = (12.0 * scale).round() as i32;

            let x = (work.right - phys_w - margin).max(work.left);
            let y = (work.bottom - phys_h - margin).max(work.top);

            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, phys_w, phys_h, SWP_NOACTIVATE);
        }
    }

    struct FindMainState {
        confirm: bool,
        self_pid: u32,
        found: HWND,
    }

    fn pid_is_pdm_ui(pid: u32) -> bool {
        unsafe {
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                return false;
            }
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(proc_handle, 0, buf.as_mut_ptr(), &mut len);
            CloseHandle(proc_handle);
            if ok == 0 || len == 0 {
                return false;
            }
            let path = OsString::from_wide(&buf[..len as usize]);
            path.to_string_lossy()
                .to_ascii_lowercase()
                .ends_with("pdm-ui.exe")
        }
    }

    unsafe extern "system" fn enum_main_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam as *mut FindMainState) };
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid == 0 || pid == state.self_pid {
            return 1;
        }
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongW, WS_EX_TOOLWINDOW,
        };
        if pid_is_pdm_ui(pid)
            && unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 } & WS_EX_TOOLWINDOW == 0
            && !unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetPropW(
                    hwnd,
                    if state.confirm {
                        windows_sys::core::w!("PDM.ConfirmReady.v1")
                    } else {
                        windows_sys::core::w!("PDM.ReactReady.v1")
                    },
                )
            }
            .is_null()
        {
            state.found = hwnd;
            return 0; // stop enumeration
        }
        1
    }

    /// Finds any already-running `pdm-ui.exe` main window,
    /// restores it if minimized, and brings it reliably to the foreground.
    pub fn focus_existing_main_window() -> bool {
        activate(&[]) == Some(true)
    }

    /// None means the primary has not acknowledged the request. Once it has,
    /// never deliver the same navigation twice, even if Windows denies focus.
    pub fn activate(args: &[String]) -> Option<bool> {
        let mut state = FindMainState {
            confirm: args.windows(2).any(|a| a == ["--view", "confirm"]),
            self_pid: std::process::id(),
            found: std::ptr::null_mut(),
        };
        unsafe {
            EnumWindows(
                Some(enum_main_window_proc),
                (&mut state as *mut FindMainState) as LPARAM,
            );
            if state.found.is_null() {
                return None;
            }
            let target = state.found;
            if IsHungAppWindow(target) != 0 {
                return None;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(target, &mut pid);
            AllowSetForegroundWindow(pid);
            let Ok(mut bytes) = serde_json::to_vec(args) else {
                return None;
            };
            let data = COPYDATASTRUCT {
                dwData: SUBCLASS_ID,
                cbData: bytes.len() as u32,
                lpData: bytes.as_mut_ptr().cast(),
            };
            let mut result = 0;
            if SendMessageTimeoutW(
                target,
                WM_COPYDATA,
                0,
                &data as *const _ as LPARAM,
                SMTO_ABORTIFHUNG,
                500,
                &mut result,
            ) == 0
                || result == 0
            {
                return None;
            }
            if IsIconic(target) != 0 || IsWindowVisible(target) == 0 {
                ShowWindowAsync(
                    target,
                    if IsIconic(target) != 0 {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    },
                );
            }
            let accepted = SetForegroundWindow(target) != 0;
            for _ in 0..10 {
                if GetForegroundWindow() == target && IsWindowVisible(target) != 0 && IsIconic(target) == 0 {
                    return Some(true);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            eprintln!("Primary window acknowledged activation, foreground unconfirmed (accepted={accepted})");
            Some(false)
        }
    }
}

#[cfg(windows)]
pub use win::{
    acquire_instance, activate, apply_rounded_corners, bind_activation, focus_existing_main_window,
    install_snap_layouts, position_tray_window_bottom_right,
};

#[cfg(not(windows))]
pub fn install_snap_layouts(_hwnd_raw: isize) {}

#[cfg(not(windows))]
pub fn apply_rounded_corners(_hwnd_raw: isize) {}

#[cfg(not(windows))]
pub fn position_tray_window_bottom_right(_hwnd_raw: isize, _logical_w: f64, _logical_h: f64) {}

#[cfg(not(windows))]
pub fn focus_existing_main_window() -> bool {
    false
}
