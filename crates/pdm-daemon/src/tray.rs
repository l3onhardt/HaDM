//! Ultra-lightweight Win32 native system tray (`Shell_NotifyIconW`) running on a dedicated OS
//! thread with a hidden top-level `WS_POPUP | WS_EX_TOOLWINDOW` window (NOT `HWND_MESSAGE`, so
//! `TaskbarCreated` and `WM_QUERYENDSESSION`/`WM_ENDSESSION` broadcasts are reliably delivered).

#[cfg(not(windows))]
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    PauseAll,
    ResumeAll,
    Quit,
    SessionEnding,
}

#[cfg(windows)]
mod win_impl {
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::thread::JoinHandle;

    use tokio::sync::mpsc;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION, NIN_SELECT,
        NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
    };

    const NIN_KEYSELECT_EVENT: u32 = NIN_SELECT + 1;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu,
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
        GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, HICON, IDI_APPLICATION,
        LR_DEFAULTCOLOR, LoadIconW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
        UnregisterClassW, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_ENDSESSION, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_NULL, WM_QUERYENDSESSION, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
        WS_POPUP,
    };
    use windows_sys::core::w;

    use super::TrayAction;

    const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray-32.png");

    const WM_LOCALE: u32 = WM_APP + 3;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_RESTORE: u32 = WM_APP + 2;

    const CMD_SHOW: usize = 1;
    const CMD_PAUSE_ALL: usize = 2;
    const CMD_RESUME_ALL: usize = 3;
    const CMD_QUIT: usize = 4;

    thread_local! {
        static CHINESE:std::cell::Cell<bool>=const{std::cell::Cell::new(true)};
        static VERSION4: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static LAST_SHOW: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
        static CUSTOM_ICON: std::cell::Cell<HICON> = const { std::cell::Cell::new(null_mut()) };
    }

    unsafe fn load_hadm_tray_icon() -> HICON {
        let existing = CUSTOM_ICON.get();
        if !existing.is_null() {
            return existing;
        }
        let created = unsafe {
            CreateIconFromResourceEx(
                TRAY_ICON_PNG.as_ptr(),
                TRAY_ICON_PNG.len() as u32,
                1,
                0x0003_0000,
                32,
                32,
                LR_DEFAULTCOLOR,
            )
        };
        if !created.is_null() {
            CUSTOM_ICON.set(created);
            return created;
        }
        unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }
    }

    static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

    pub struct TrayHandle {
        hwnd: AtomicIsize,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn spawn(tx: mpsc::Sender<TrayAction>) -> std::io::Result<Self> {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<isize, std::io::Error>>();
            let thread = std::thread::Builder::new()
                .name("pdm-tray".to_string())
                .spawn(move || run_tray_loop(tx, ready_tx))?;

            let hwnd = ready_rx
                .recv()
                .map_err(|_| std::io::Error::other("tray thread exited prematurely"))??;
            Ok(Self {
                hwnd: AtomicIsize::new(hwnd),
                thread: Some(thread),
            })
        }

        pub fn notify(&self, title: &str, body: &str, is_error: bool) {
            use windows_sys::Win32::UI::Shell::{NIF_INFO, NIIF_ERROR, NIIF_INFO, NIM_MODIFY};
            let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = self.hwnd.load(Ordering::SeqCst) as HWND;
            data.uID = 1;
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = if is_error { NIIF_ERROR } else { NIIF_INFO };
            for (dst, s) in [
                (&mut data.szInfoTitle[..], title),
                (&mut data.szInfo[..], body),
            ] {
                let mut pos = 0;
                for c in s.chars() {
                    if pos + c.len_utf16() >= dst.len() {
                        break;
                    }
                    pos += c.encode_utf16(&mut dst[pos..]).len();
                }
            }
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }
        pub fn set_locale(&self, locale: pdm_ipc::Locale) {
            unsafe {
                PostMessageW(
                    self.hwnd.load(Ordering::SeqCst) as HWND,
                    WM_LOCALE,
                    (locale == pdm_ipc::Locale::ZhCn) as usize,
                    0,
                );
            }
        }
        pub fn close(&mut self) {
            let raw = self.hwnd.swap(0, Ordering::SeqCst);
            if raw != 0 {
                unsafe {
                    PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            self.close();
        }
    }

    fn add_tray_icon(hwnd: HWND) -> bool {
        unsafe {
            let mut data: NOTIFYICONDATAW = zeroed();
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            data.uFlags =
                NIF_ICON | NIF_MESSAGE | NIF_TIP | windows_sys::Win32::UI::Shell::NIF_SHOWTIP;
            data.uCallbackMessage = WM_TRAY_CALLBACK;
            data.hIcon = load_hadm_tray_icon();
            let tip: Vec<u16> = if CHINESE.get() {
                "哈DM — 哈基米 Download Manager\0"
            } else {
                "HaDM — Hakimi Download Manager\0"
            }
            .encode_utf16()
            .collect();
            let copy_len = tip.len().min(data.szTip.len());
            data.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;

            if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                return false;
            }
            VERSION4.set(Shell_NotifyIconW(NIM_SETVERSION, &data) != 0);
            if !VERSION4.get() {
                tracing::warn!("Using classic notification icon callbacks");
            }
            true
        }
    }

    fn remove_tray_icon(hwnd: HWND) {
        unsafe {
            let mut data: NOTIFYICONDATAW = zeroed();
            data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = 1;
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            let icon = CUSTOM_ICON.replace(null_mut());
            if !icon.is_null() {
                let _ = DestroyIcon(icon);
            }
        }
    }

    fn show_context_menu(hwnd: HWND, x: i32, y: i32) -> i32 {
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return 0;
            }
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_SHOW,
                if CHINESE.get() {
                    w!("打开 哈DM")
                } else {
                    w!("Open HaDM")
                },
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_PAUSE_ALL,
                if CHINESE.get() {
                    w!("全部暂停")
                } else {
                    w!("Pause All")
                },
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_RESUME_ALL,
                if CHINESE.get() {
                    w!("全部继续")
                } else {
                    w!("Resume All")
                },
            );
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                CMD_QUIT,
                if CHINESE.get() {
                    w!("退出 哈DM")
                } else {
                    w!("Quit HaDM")
                },
            );

            SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                x,
                y,
                0,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            selected
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let restart_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
        if msg != 0 && msg == restart_msg {
            unsafe {
                PostMessageW(hwnd, WM_TRAY_RESTORE, 0, 0);
            }
            return 0;
        }

        let send_action = |action: TrayAction| {
            if action == TrayAction::Show {
                let now = std::time::Instant::now();
                if LAST_SHOW
                    .replace(Some(now))
                    .is_some_and(|prev| now.duration_since(prev).as_millis() < 300)
                {
                    return;
                }
                unsafe {
                    AllowSetForegroundWindow(ASFW_ANY);
                }
            }
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
                as *const mpsc::Sender<TrayAction>;
            if !ptr.is_null() {
                let tx = unsafe { &*ptr };
                let _ = tx.try_send(action);
            }
        };

        match msg {
            WM_LOCALE => {
                CHINESE.set(wparam != 0);
                let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
                data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                data.hWnd = hwnd;
                data.uID = 1;
                data.uFlags = NIF_TIP | windows_sys::Win32::UI::Shell::NIF_SHOWTIP;
                let tip = if CHINESE.get() {
                    "哈DM — 哈基米 Download Manager"
                } else {
                    "HaDM — Hakimi Download Manager"
                };
                for (dest, c) in data.szTip.iter_mut().zip(tip.encode_utf16()) {
                    *dest = c;
                }
                unsafe {
                    Shell_NotifyIconW(windows_sys::Win32::UI::Shell::NIM_MODIFY, &data);
                }
                0
            }
            WM_TRAY_RESTORE => {
                if !add_tray_icon(hwnd) {
                    tracing::warn!("Failed to restore tray icon after Explorer restart");
                }
                0
            }
            WM_TRAY_CALLBACK => {
                let event = (lparam as u32) & 0xFFFF;
                match event {
                    windows_sys::Win32::UI::Shell::NIN_BALLOONUSERCLICK
                    | NIN_SELECT
                    | NIN_KEYSELECT_EVENT
                    | WM_LBUTTONUP
                    | WM_LBUTTONDBLCLK => {
                        send_action(TrayAction::Show);
                    }
                    WM_CONTEXTMENU | WM_RBUTTONUP if event == WM_CONTEXTMENU || !VERSION4.get() => {
                        // Signed i16 extraction handles negative multi-monitor coordinates
                        let x = (wparam as u32 & 0xFFFF) as i16 as i32;
                        let y = ((wparam as u32 >> 16) & 0xFFFF) as i16 as i32;
                        let mut point = windows_sys::Win32::Foundation::POINT { x, y };
                        if !VERSION4.get() || (x == -1 && y == -1) {
                            unsafe {
                                GetCursorPos(&mut point);
                            }
                        }
                        let cmd = show_context_menu(hwnd, point.x, point.y) as usize;
                        match cmd {
                            CMD_SHOW => send_action(TrayAction::Show),
                            CMD_PAUSE_ALL => send_action(TrayAction::PauseAll),
                            CMD_RESUME_ALL => send_action(TrayAction::ResumeAll),
                            CMD_QUIT => send_action(TrayAction::Quit),
                            _ => {}
                        }
                    }
                    _ => {}
                }
                0
            }
            WM_QUERYENDSESSION => 1,
            WM_ENDSESSION => {
                if wparam != 0 {
                    send_action(TrayAction::SessionEnding);
                    unsafe { PostQuitMessage(1) };
                }
                0
            }
            WM_CLOSE => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn run_tray_loop(
        tx: mpsc::Sender<TrayAction>,
        ready_tx: std::sync::mpsc::Sender<Result<isize, std::io::Error>>,
    ) {
        unsafe {
            let instance = GetModuleHandleW(null());
            let class_name = w!("PDM.Tray.v1");
            let restart = RegisterWindowMessageW(w!("TaskbarCreated"));
            TASKBAR_CREATED_MSG.store(restart, Ordering::Relaxed);

            let class = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance,
                lpszClassName: class_name,
                ..zeroed()
            };
            let _ = RegisterClassW(&class);

            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                class_name,
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                let err = std::io::Error::last_os_error();
                let _ = UnregisterClassW(class_name, instance);
                let _ = ready_tx.send(Err(err));
                return;
            }

            let boxed_tx = Box::new(tx);
            let tx_ptr = Box::into_raw(boxed_tx);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, tx_ptr as isize);

            if !add_tray_icon(hwnd) {
                let _ = ready_tx.send(Err(std::io::Error::other("Shell rejected PDM tray icon")));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(tx_ptr));
                DestroyWindow(hwnd);
                UnregisterClassW(class_name, instance);
                return;
            }
            let _ = ready_tx.send(Ok(hwnd as isize));

            let mut msg: MSG = zeroed();
            loop {
                let rc = GetMessageW(&mut msg, null_mut(), 0, 0);
                if rc <= 0 {
                    break;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            remove_tray_icon(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = Box::from_raw(tx_ptr);
            DestroyWindow(hwnd);
            UnregisterClassW(class_name, instance);
        }
    }
}

#[cfg(windows)]
pub use win_impl::TrayHandle;

#[cfg(not(windows))]
pub struct TrayHandle;

#[cfg(not(windows))]
impl TrayHandle {
    pub fn spawn(_tx: mpsc::Sender<TrayAction>) -> std::io::Result<Self> {
        Ok(Self)
    }

    pub fn close(&mut self) {}
}
