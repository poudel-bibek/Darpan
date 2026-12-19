//! Native Win32 system tray (`Shell_NotifyIconW`, zero WebView2 dependency), bare-minimal native
//! setup/status window (auto-shown on first launch when not signed into Tailscale), and session
//! lock / desktop switch notifications (`WTSRegisterSessionNotification` + `SetWinEventHook`).

use std::sync::Arc;

use crate::session::HostHub;

/// Checks whether another `darpan-host.exe` tray instance (per-user or Windows Service worker)
/// is already running in this desktop session. When found and `show_window` is true, asks it to
/// pop its status window to the foreground (allowed across UIPI via `ChangeWindowMessageFilterEx`).
#[cfg(windows)]
pub fn signal_existing_tray_instance(show_window: bool) -> bool {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, FindWindowW, GetWindowThreadProcessId, PostMessageW,
        RegisterWindowMessageW,
    };
    use windows_core::{w, PCWSTR};

    unsafe {
        let Ok(existing) = FindWindowW(w!("DarpanHostTrayWindow"), PCWSTR::null()) else {
            return false;
        };
        if show_window {
            let show_msg = RegisterWindowMessageW(w!("DarpanHostShowWindow"));
            if show_msg != 0 {
                let mut pid = 0u32;
                let _ = GetWindowThreadProcessId(existing, Some(&mut pid));
                if pid != 0 {
                    let _ = AllowSetForegroundWindow(pid);
                }
                let _ = PostMessageW(Some(existing), show_msg, WPARAM(0), LPARAM(0));
            }
        }
        true
    }
}

#[cfg(not(windows))]
pub fn signal_existing_tray_instance(_show_window: bool) -> bool {
    false
}

/// Runs the native Win32 tray icon, minimal setup/status window, and WTS/desktop-switch message
/// loop (blocking at 0% idle CPU inside `GetMessageW`) until Quit or `hub.request_shutdown()`.
#[cfg(windows)]
pub fn run_tray_loop(hub: Arc<HostHub>, show_on_start: bool) {
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{
        COLORREF, GlobalFree, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateFontW, DeleteObject, GetStockObject, GetSysColor, GetSysColorBrush, SetBkColor,
        SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_WINDOW, COLOR_WINDOWTEXT,
        DEFAULT_CHARSET, DEFAULT_GUI_FONT, DEFAULT_PITCH, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD,
        HDC, HFONT, HGDIOBJ, OUT_DEFAULT_PRECIS,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    use windows::Win32::System::RemoteDesktop::{
        WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
    };
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
    use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
    use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    use windows::Win32::UI::Shell::{
        ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics,
        GetWindowLongPtrW, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
        RegisterWindowMessageW, SendMessageW, SetForegroundWindow, SetWindowDisplayAffinity,
        SetWindowLongPtrW, SetWindowTextW, ShowWindow, TrackPopupMenu, TranslateMessage,
        BS_DEFPUSHBUTTON, BS_PUSHBUTTON, ES_AUTOHSCROLL, ES_READONLY, GWLP_USERDATA, HMENU,
        IDC_ARROW, IDI_APPLICATION, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
        MSGFLT_ALLOW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
        TPM_BOTTOMALIGN, TPM_LEFTALIGN, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE,
        WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_RBUTTONUP, WM_SETFONT, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_BORDER,
        WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    };
    use windows_core::{w, PCWSTR};

    const WM_TRAY_ICON: u32 = WM_APP + 1;
    const WM_TRAY_REFRESH: u32 = WM_APP + 2;
    const WM_SHOW_ONBOARDING: u32 = WM_APP + 3;
    const WM_FORCE_QUIT: u32 = WM_APP + 4;

    const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
    const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
    const WTS_CONSOLE_CONNECT: usize = 0x1;
    const WTS_CONSOLE_DISCONNECT: usize = 0x2;
    const WTS_SESSION_LOCK: usize = 0x7;
    const WTS_SESSION_UNLOCK: usize = 0x8;
    const WTS_SESSION_DESKTOP_READY: usize = 0xF;

    const ID_OPEN_WINDOW: usize = 1000;
    const ID_COPY_ADDR: usize = 1001;
    const ID_COPY_PW: usize = 1002;
    const ID_GEN_PW: usize = 1003;
    const ID_KICK_ALL: usize = 1004;
    const ID_AUTOSTART: usize = 1005;
    const ID_SIGNIN_HTTPS: usize = 1006;
    const ID_TOGGLE_SHARE: usize = 1007;
    const ID_QUIT: usize = 1008;
    const ID_HIDE_WINDOW: usize = 1009;
    const ID_SERVICE_MODE: usize = 1010;
    const ID_STATUS_INFO: usize = 1099;

    const TAILSCALE_DNS_ADMIN_URL: &str = "https://login.tailscale.com/admin/dns";

    static TRAY_HUB_PTR: AtomicUsize = AtomicUsize::new(0);
    static SHARING_PAUSED: AtomicBool = AtomicBool::new(false);
    static LOGIN_PENDING: AtomicBool = AtomicBool::new(false);
    static SERVICE_OP_PENDING: AtomicBool = AtomicBool::new(false);
    static WM_TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static WM_SHOW_STATUS_WINDOW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn can_manage_host() -> bool {
        !crate::service::is_running_as_system() || crate::service::is_console_user_admin()
    }

    struct StatusWindowControls {
        hwnd: HWND,
        status_lbl: HWND,
        addr_edit: HWND,
        signin_btn: HWND,
        copy_addr_btn: HWND,
        pw_lbl: HWND,
        copy_pw_btn: HWND,
        gen_pw_btn: HWND,
        service_lbl: HWND,
        service_btn: HWND,
        quit_btn: HWND,
        viewers_lbl: HWND,
        font_body: HFONT,
        font_title: HFONT,
        font_mono: HFONT,
    }

    // Mutable fields use Cell/RefCell so wnd_proc never creates `&mut *state_ptr` across
    // re-entrant Win32 calls (DestroyWindow / TrackPopupMenu).
    struct TrayState {
        hub: Arc<HostHub>,
        live_hwnd: Arc<Mutex<Option<usize>>>,
        hook: HWINEVENTHOOK,
        nid: NOTIFYICONDATAW,
        ui: RefCell<Option<StatusWindowControls>>,
        onboarded_once: Cell<bool>,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = OsStr::new(s).encode_wide().collect();
        v.push(0);
        v
    }

    fn is_safe_https_url(raw: &str) -> bool {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return false;
        }
        url::Url::parse(raw)
            .ok()
            .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some())
    }

    fn truncate_chars(s: &str, max_chars: usize) -> String {
        let mut out = String::new();
        for (idx, ch) in s.chars().enumerate() {
            if idx >= max_chars {
                out.push('…');
                break;
            }
            out.push(ch);
        }
        out
    }

    unsafe fn set_u32_clipboard_format(name: PCWSTR, value: u32) -> bool {
        let fmt = RegisterClipboardFormatW(name);
        if fmt == 0 {
            return false;
        }
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, 4) {
            let dst = GlobalLock(hmem) as *mut u32;
            if !dst.is_null() {
                *dst = value;
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(fmt, Some(HANDLE(hmem.0))).is_ok() {
                    return true;
                }
                let _ = GlobalFree(Some(hmem));
            } else {
                let _ = GlobalFree(Some(hmem));
            }
        }
        false
    }

    fn write_clipboard(text: &str, secret: bool) {
        let utf16 = to_wide(text);
        unsafe {
            if OpenClipboard(None).is_err() {
                return;
            }
            let _ = EmptyClipboard();
            if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, utf16.len() * 2) {
                let dst = GlobalLock(hmem) as *mut u16;
                if !dst.is_null() {
                    core::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
                    let _ = GlobalUnlock(hmem);
                    if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0))).is_err() {
                        let _ = GlobalFree(Some(hmem));
                    } else if secret {
                        // Prevent ClipboardHub broadcast to remote viewers AND exclude from
                        // Windows Clipboard History (Win+V) and Cloud Clipboard.
                        let ok_exclude = set_u32_clipboard_format(
                            w!("ExcludeClipboardContentFromMonitorProcessing"),
                            1,
                        );
                        let ok_hist =
                            set_u32_clipboard_format(w!("CanIncludeInClipboardHistory"), 0);
                        let _ = set_u32_clipboard_format(
                            w!("CanUploadClipboardContentToCloudClipboard"),
                            0,
                        );
                        if !(ok_exclude && ok_hist) {
                            let _ = EmptyClipboard();
                        }
                    }
                } else {
                    let _ = GlobalFree(Some(hmem));
                }
            }
            let _ = CloseClipboard();
        }
    }

    fn open_url_in_browser(url: &str) {
        if !is_safe_https_url(url) {
            return;
        }
        // Security: never launch a web browser under LocalSystem. Launch under the active
        // console user's non-elevated token instead.
        if crate::service::is_running_as_system() {
            let _ = crate::service::open_url_as_console_user(url);
            return;
        }
        let wurl = to_wide(url);
        unsafe {
            let com = CoInitializeEx(
                None,
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            );
            let _ = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wurl.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
            if com.is_ok() {
                CoUninitialize();
            }
        }
    }

    /// Handles clicking "Sign in with Tailscale…" / "Enable HTTPS…" / "Retry Tailscale…" from
    /// either the tray menu or the setup window. Event-driven and never blocks the Win32 UI thread.
    fn trigger_signin_or_https(hub: &Arc<HostHub>) {
        let tn = hub.tailnet.lock().unwrap().clone();
        if is_safe_https_url(&tn.auth_url) {
            open_url_in_browser(&tn.auth_url);
            return;
        }
        if tn.serve_state == "needs_https" {
            let target = if is_safe_https_url(&tn.serve_help_url) {
                tn.serve_help_url.as_str()
            } else {
                TAILSCALE_DNS_ADMIN_URL
            };
            open_url_in_browser(target);
            return;
        }
        if LOGIN_PENDING.swap(true, Ordering::AcqRel) {
            return;
        }
        let hub_bg = Arc::clone(hub);
        let hub_done = Arc::clone(hub);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(async move {
                    let mut ctl_rx = hub_bg.subscribe_ctl();
                    let mut shut_rx = hub_bg.subscribe_shutdown();
                    let _ = crate::control::request_tailnet_login(&hub_bg).await;
                    let deadline = Instant::now() + Duration::from_secs(12);
                    loop {
                        let cur = hub_bg.tailnet.lock().unwrap().clone();
                        if is_safe_https_url(&cur.auth_url) {
                            open_url_in_browser(&cur.auth_url);
                            break;
                        }
                        if cur.serve_state == "needs_https" {
                            let target = if is_safe_https_url(&cur.serve_help_url) {
                                cur.serve_help_url.as_str()
                            } else {
                                TAILSCALE_DNS_ADMIN_URL
                            };
                            open_url_in_browser(target);
                            break;
                        }
                        if !cur.serve_url.is_empty() {
                            break;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        tokio::select! {
                            _ = shut_rx.recv() => break,
                            res = tokio::time::timeout(rem, ctl_rx.recv()) => {
                                match res {
                                    Ok(Ok(())) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                                    _ => break,
                                }
                            }
                        }
                    }
                });
            }
            LOGIN_PENDING.store(false, Ordering::Release);
            hub_done.notify_ctl();
        });
    }

    unsafe fn set_text(hwnd: HWND, text: &str) {
        let w = to_wide(text);
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }

    unsafe fn refresh_status_window(state: &TrayState) {
        let ui_ref = state.ui.borrow();
        let Some(ref ui) = *ui_ref else { return };
        let tn = state.hub.tailnet.lock().unwrap().clone();
        let paused = SHARING_PAUSED.load(Ordering::Acquire);
        let pending = LOGIN_PENDING.load(Ordering::Acquire);

        let (status_text, btn_label, btn_enabled, addr_text) = if !tn.serve_url.is_empty() {
            let msg = if paused {
                "Sharing is paused. Resume from the tray menu when ready."
            } else {
                "Ready! Open Darpan on your Mac, Linux, or Windows computer (same Tailscale account) and select this PC."
            };
            (msg.to_string(), "Signed in".to_string(), false, tn.serve_url.clone())
        } else if !tn.auth_url.is_empty() {
            (
                "Step 1: Sign in with your Tailscale account so your other devices can reach this PC privately."
                    .to_string(),
                "Sign in with Tailscale".to_string(),
                true,
                "Sign in with Tailscale to get your private address".to_string(),
            )
        } else if tn.serve_state == "needs_https" {
            (
                "Almost ready: Enable HTTPS Certificates in your Tailscale admin DNS settings, then Darpan will connect automatically."
                    .to_string(),
                "Enable Tailscale HTTPS…".to_string(),
                true,
                "Waiting for Tailscale HTTPS certificates…".to_string(),
            )
        } else if tn.serve_state == "error" {
            let err = if tn.serve_error.is_empty() {
                "could not start private network".to_string()
            } else {
                truncate_chars(&tn.serve_error, 110)
            };
            (
                format!("Tailscale error: {err}"),
                if pending {
                    "Retrying…".to_string()
                } else {
                    "Retry Tailscale sign-in".to_string()
                },
                !pending,
                format!("http://127.0.0.1:{} (local only)", state.hub.listening_port()),
            )
        } else {
            (
                if pending {
                    "Opening Tailscale sign-in in your browser…".to_string()
                } else {
                    "Step 1: Sign in with Tailscale to share this PC privately with your other devices."
                        .to_string()
                },
                if pending {
                    "Starting sign-in…".to_string()
                } else {
                    "Sign in with Tailscale".to_string()
                },
                !pending,
                "Starting private network…".to_string(),
            )
        };

        set_text(ui.status_lbl, &status_text);
        set_text(ui.addr_edit, &addr_text);
        set_text(ui.signin_btn, &btn_label);
        let _ = EnableWindow(ui.signin_btn, btn_enabled);
        let _ = EnableWindow(ui.copy_addr_btn, !tn.serve_url.is_empty());

        let admin_ok = can_manage_host();
        let pw_opt = if admin_ok {
            state
                .hub
                .auth
                .lock()
                .unwrap()
                .visible_password()
                .map(str::to_string)
        } else {
            None
        };
        if !admin_ok {
            set_text(ui.pw_lbl, " (Administrator required)");
            let _ = EnableWindow(ui.copy_pw_btn, false);
        } else {
            match pw_opt {
                Some(pw) => {
                    set_text(ui.pw_lbl, &format!(" {pw}"));
                    let _ = EnableWindow(ui.copy_pw_btn, true);
                }
                None => {
                    set_text(ui.pw_lbl, " (Custom password set)");
                    let _ = EnableWindow(ui.copy_pw_btn, false);
                }
            }
        }
        let _ = EnableWindow(ui.gen_pw_btn, admin_ok);
        let _ = EnableWindow(ui.quit_btn, admin_ok);

        let running_as_svc = crate::service::is_running_as_system();
        let svc_running = running_as_svc || crate::service::is_service_starting_or_running();
        let svc_installed = svc_running || crate::service::is_service_installed();
        let svc_pending = SERVICE_OP_PENDING.load(Ordering::Acquire);
        let (svc_status, svc_btn_label, svc_btn_enabled) = if svc_pending {
            (
                "Updating Windows Service — approve UAC if shown…",
                "Working…",
                false,
            )
        } else if running_as_svc {
            (
                "Active (Windows Service) — Admin, UAC & Lock Screen enabled.",
                if admin_ok {
                    "Turn off Service"
                } else {
                    "Admin required"
                },
                admin_ok,
            )
        } else if svc_running {
            (
                "Windows Service is starting elevated host…",
                "Turn off Service",
                admin_ok,
            )
        } else if svc_installed {
            (
                "Service installed but stopped — running in standard mode.",
                "Turn off Service",
                admin_ok,
            )
        } else {
            (
                "Off (standard mode) — Admin & UAC prompts are blocked.",
                "Enable Admin & UAC",
                admin_ok,
            )
        };
        set_text(ui.service_lbl, svc_status);
        set_text(ui.service_btn, svc_btn_label);
        let _ = EnableWindow(ui.service_btn, svc_btn_enabled);

        let count = state.hub.session_count();
        let viewers_text = if count == 0 {
            "Connected viewers: 0 · Closing this window keeps Darpan Host running in the tray."
                .to_string()
        } else {
            format!("Connected viewers: {count} · Right-click the tray icon to disconnect viewers.")
        };
        set_text(ui.viewers_lbl, &viewers_text);
    }

    unsafe fn show_status_window(state: &TrayState) {
        refresh_status_window(state);
        let hwnd_opt = state.ui.borrow().as_ref().map(|u| u.hwnd);
        if let Some(hwnd) = hwnd_opt {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    unsafe fn destroy_fonts(fonts: [HFONT; 3]) {
        let stock = GetStockObject(DEFAULT_GUI_FONT);
        for f in fonts {
            if !f.0.is_null() && f.0 != stock.0 {
                let _ = DeleteObject(HGDIOBJ(f.0));
            }
        }
    }

    unsafe fn create_status_window(
        tray_hwnd: HWND,
        hinst: windows::Win32::Foundation::HMODULE,
        icon: windows::Win32::UI::WindowsAndMessaging::HICON,
    ) -> Option<StatusWindowControls> {
        let class_name = w!("DarpanHostStatusWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(status_wnd_proc),
            hInstance: hinst.into(),
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let dpi = GetDpiForWindow(tray_hwnd).max(96) as i32;
        let sc = |px: i32| -> i32 { (px * dpi + 48) / 96 };

        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let ex_style = WINDOW_EX_STYLE(0);
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: sc(464),
            bottom: sc(442),
        };
        let _ = AdjustWindowRectExForDpi(&mut rc, style, false, ex_style, dpi as u32);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;
        let scr_w = GetSystemMetrics(SM_CXSCREEN);
        let scr_h = GetSystemMetrics(SM_CYSCREEN);
        let pos_x = ((scr_w - win_w) / 2).max(40);
        let pos_y = ((scr_h - win_h) / 2).max(40);

        let hwnd = CreateWindowExW(
            ex_style,
            class_name,
            w!("Darpan Host"),
            style,
            pos_x,
            pos_y,
            win_w,
            win_h,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        // Prevent non-elevated screen-scraping / BitBlt from reading the password displayed in the
        // status window (especially important when running in LocalSystem Windows Service mode).
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        let make_font = |pt: i32, weight: i32, face: PCWSTR| -> HFONT {
            let h = CreateFontW(
                -sc(pt),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                face,
            );
            if h.0.is_null() {
                HFONT(GetStockObject(DEFAULT_GUI_FONT).0)
            } else {
                h
            }
        };
        let font_title = make_font(18, FW_SEMIBOLD.0 as i32, w!("Segoe UI"));
        let font_body = make_font(13, FW_NORMAL.0 as i32, w!("Segoe UI"));
        let font_mono = make_font(13, FW_NORMAL.0 as i32, w!("Consolas"));

        let build = || -> Option<StatusWindowControls> {
            let apply_font = |ctrl: HWND, font: HFONT| {
                let _ = SendMessageW(
                    ctrl,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            };

            let pad = sc(20);
            let inner_w = sc(424);

            let title_str = to_wide(&format!("Darpan Host {}", crate::HOST_VERSION));
            let title = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                PCWSTR(title_str.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(16),
                inner_w,
                sc(26),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(title, font_title);

            let status_lbl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Starting private network…"),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(46),
                inner_w,
                sc(44),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(status_lbl, font_body);

            let addr_hdr = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Address"),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(96),
                inner_w,
                sc(18),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(addr_hdr, font_body);

            let addr_edit = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!("Starting private network…"),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WINDOW_STYLE((ES_READONLY | ES_AUTOHSCROLL) as u32),
                pad,
                sc(116),
                sc(314),
                sc(26),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(addr_edit, font_mono);

            let copy_addr_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Copy"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                pad + sc(322),
                sc(115),
                sc(102),
                sc(28),
                Some(hwnd),
                Some(HMENU(ID_COPY_ADDR as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(copy_addr_btn, font_body);

            let signin_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Sign in with Tailscale"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                pad,
                sc(150),
                inner_w,
                sc(32),
                Some(hwnd),
                Some(HMENU(ID_SIGNIN_HTTPS as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(signin_btn, font_body);

            let pw_hdr = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Password (paste once when connecting from another device)"),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(192),
                inner_w,
                sc(18),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(pw_hdr, font_body);

            // Non-copyable STATIC control so password copies strictly go through the protected
            // "Copy password" button (which sets Windows Clipboard History / Cloud / remote exclusions).
            let pw_lbl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(0x0200), // SS_CENTERIMAGE
                pad,
                sc(212),
                sc(216),
                sc(26),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(pw_lbl, font_mono);

            let copy_pw_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Copy password"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                pad + sc(224),
                sc(211),
                sc(106),
                sc(28),
                Some(hwnd),
                Some(HMENU(ID_COPY_PW as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(copy_pw_btn, font_body);

            let gen_pw_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("New"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                pad + sc(336),
                sc(211),
                sc(88),
                sc(28),
                Some(hwnd),
                Some(HMENU(ID_GEN_PW as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(gen_pw_btn, font_body);

            let service_hdr = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Admin, UAC & Lock Screen"),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(250),
                inner_w,
                sc(18),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(service_hdr, font_body);

            let service_lbl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Checking service status…"),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(270),
                sc(266),
                sc(44),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(service_lbl, font_body);

            let service_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Enable Admin & UAC"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                pad + sc(274),
                sc(272),
                sc(150),
                sc(30),
                Some(hwnd),
                Some(HMENU(ID_SERVICE_MODE as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(service_btn, font_body);

            let viewers_lbl = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Connected viewers: 0"),
                WS_CHILD | WS_VISIBLE,
                pad,
                sc(326),
                inner_w,
                sc(36),
                Some(hwnd),
                None,
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(viewers_lbl, font_body);

            let hide_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Hide to tray"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                pad,
                sc(386),
                sc(120),
                sc(30),
                Some(hwnd),
                Some(HMENU(ID_HIDE_WINDOW as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(hide_btn, font_body);

            let quit_btn = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Quit Darpan Host"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                pad + sc(294),
                sc(386),
                sc(130),
                sc(30),
                Some(hwnd),
                Some(HMENU(ID_QUIT as *mut _)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            apply_font(quit_btn, font_body);

            Some(StatusWindowControls {
                hwnd,
                status_lbl,
                addr_edit,
                signin_btn,
                copy_addr_btn,
                pw_lbl,
                copy_pw_btn,
                gen_pw_btn,
                service_lbl,
                service_btn,
                quit_btn,
                viewers_lbl,
                font_body,
                font_title,
                font_mono,
            })
        };

        let result = build();
        if result.is_none() {
            let _ = DestroyWindow(hwnd);
            destroy_fonts([font_body, font_title, font_mono]);
        }
        result
    }

    unsafe extern "system" fn status_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let tray_raw = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
        match msg {
            WM_CTLCOLORSTATIC => {
                let hdc = HDC(wparam.0 as *mut _);
                SetTextColor(hdc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
                SetBkColor(hdc, COLORREF(GetSysColor(COLOR_WINDOW)));
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
            }
            WM_COMMAND => {
                // Forward only BN_CLICKED / menu commands (notify code 0) with a valid control ID.
                let notify = (wparam.0 >> 16) & 0xFFFF;
                let id = wparam.0 & 0xFFFF;
                if notify != 0 || id == 0 {
                    return LRESULT(0);
                }
                if id == ID_HIDE_WINDOW {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    return LRESULT(0);
                }
                if tray_raw != 0 {
                    let _ = PostMessageW(
                        Some(HWND(tray_raw as *mut _)),
                        WM_COMMAND,
                        WPARAM(id),
                        LPARAM(0),
                    );
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                // Closing the window hides it to the system tray instead of stopping sharing.
                let _ = ShowWindow(hwnd, SW_HIDE);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe extern "system" fn desktop_switch_proc(
        _hook: HWINEVENTHOOK,
        _event: u32,
        _hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _thread: u32,
        _time: u32,
    ) {
        crate::service::notify_desktop_switched();
        let ptr = TRAY_HUB_PTR.load(Ordering::Acquire) as *const HostHub;
        if ptr.is_null() {
            return;
        }
        let hub = &*ptr;
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0001)) {
            Ok(desk) => {
                let _ = CloseDesktop(desk);
                hub.set_desktop_locked(false);
            }
            Err(_) => {
                hub.set_desktop_locked(true);
            }
        }
    }

    unsafe fn show_menu(hwnd: HWND, hub: Arc<HostHub>) {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN_WINDOW, w!("Open Darpan Host…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let tn = hub.tailnet.lock().unwrap().clone();
        if !tn.serve_url.is_empty() {
            let addr_label = to_wide(&format!("Copy address ({})", tn.serve_url));
            let _ = AppendMenuW(menu, MF_STRING, ID_COPY_ADDR, PCWSTR(addr_label.as_ptr()));
        } else {
            let (status_label, action_label) = if !tn.auth_url.is_empty() {
                (None, "Sign in with Tailscale…".to_string())
            } else if tn.serve_state == "needs_https" {
                (
                    Some("Tailscale: HTTPS certificate needed".to_string()),
                    "Enable Tailscale HTTPS…".to_string(),
                )
            } else if tn.serve_state == "error" {
                (
                    Some(format!(
                        "Tailscale error: {}",
                        truncate_chars(&tn.serve_error, 48)
                    )),
                    "Retry Tailscale sign-in…".to_string(),
                )
            } else {
                (None, "Sign in with Tailscale…".to_string())
            };
            if let Some(st) = status_label {
                let w_st = to_wide(&st);
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | MF_GRAYED,
                    ID_STATUS_INFO,
                    PCWSTR(w_st.as_ptr()),
                );
            }
            let w_act = to_wide(&action_label);
            let _ = AppendMenuW(menu, MF_STRING, ID_SIGNIN_HTTPS, PCWSTR(w_act.as_ptr()));
        }

        let admin_ok = can_manage_host();
        let has_pw = admin_ok && hub.auth.lock().unwrap().visible_password().is_some();
        let pw_flags = if has_pw { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, pw_flags, ID_COPY_PW, w!("Copy password"));
        let gen_flags = if admin_ok {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let _ = AppendMenuW(menu, gen_flags, ID_GEN_PW, w!("Generate new password"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let count = hub.session_count();
        let kick_label = to_wide(&format!("Connected viewers ({count}) — Disconnect all"));
        let kick_flags = if count > 0 { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, kick_flags, ID_KICK_ALL, PCWSTR(kick_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let running_as_svc = crate::service::is_running_as_system();
        let svc_installed = running_as_svc || crate::service::is_service_installed();
        let svc_pending = SERVICE_OP_PENDING.load(Ordering::Acquire);
        let mut svc_flags = if svc_installed {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        if !admin_ok || svc_pending {
            svc_flags |= MF_GRAYED;
        }
        let _ = AppendMenuW(
            menu,
            svc_flags,
            ID_SERVICE_MODE,
            w!("Admin & UAC access (Windows Service)"),
        );

        if running_as_svc {
            let _ = AppendMenuW(
                menu,
                MF_STRING | MF_CHECKED | MF_GRAYED,
                ID_AUTOSTART,
                w!("Starts at boot (Windows Service)"),
            );
        } else {
            let auto_flags = if crate::control::get_autostart() {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, auto_flags, ID_AUTOSTART, w!("Start at sign-in"));
        }

        let paused = SHARING_PAUSED.load(Ordering::Acquire);
        let share_label = if paused {
            w!("Resume sharing")
        } else {
            w!("Pause sharing")
        };
        let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE_SHARE, share_label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let quit_flags = if admin_ok {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        };
        let _ = AppendMenuW(menu, quit_flags, ID_QUIT, w!("Quit Darpan Host"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
        let tb_msg = WM_TASKBAR_CREATED.load(Ordering::Acquire);
        if tb_msg != 0 && msg == tb_msg {
            if !state_ptr.is_null() {
                let st = &*state_ptr;
                let _ = Shell_NotifyIconW(NIM_ADD, &st.nid);
            }
            return LRESULT(0);
        }
        let show_msg = WM_SHOW_STATUS_WINDOW.load(Ordering::Acquire);
        if show_msg != 0 && msg == show_msg {
            if !state_ptr.is_null() {
                show_status_window(&*state_ptr);
            }
            return LRESULT(0);
        }
        match msg {
            WM_TRAY_ICON => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                if !state_ptr.is_null() {
                    if ev == WM_RBUTTONUP {
                        let hub = Arc::clone(&(*state_ptr).hub);
                        show_menu(hwnd, hub);
                    } else if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                        show_status_window(&*state_ptr);
                    }
                }
                LRESULT(0)
            }
            WM_TRAY_REFRESH => {
                if !state_ptr.is_null() {
                    let st = &*state_ptr;
                    refresh_status_window(st);
                    if !st.onboarded_once.get() {
                        let tn = st.hub.tailnet.lock().unwrap().clone();
                        if !tn.serve_url.is_empty() {
                            st.onboarded_once.set(true);
                        } else if !tn.auth_url.is_empty()
                            || tn.serve_state == "needs_https"
                            || tn.serve_state == "error"
                        {
                            st.onboarded_once.set(true);
                            show_status_window(st);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_SHOW_ONBOARDING => {
                if !state_ptr.is_null() {
                    let st = &*state_ptr;
                    if !st.onboarded_once.get() {
                        let tn = st.hub.tailnet.lock().unwrap().clone();
                        st.onboarded_once.set(true);
                        // Avoid popping up at Windows sign-in for already-authenticated users
                        // whose tailnet is still finishing initial reconnection ("starting").
                        if tn.serve_url.is_empty() && tn.serve_state != "starting" {
                            show_status_window(st);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_WTSSESSION_CHANGE => {
                if !state_ptr.is_null() {
                    let hub = Arc::clone(&(*state_ptr).hub);
                    match wparam.0 {
                        WTS_SESSION_LOCK | WTS_CONSOLE_DISCONNECT => hub.set_desktop_locked(true),
                        WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_SESSION_DESKTOP_READY => {
                            hub.set_desktop_locked(false);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                if !state_ptr.is_null() {
                    let cmd = wparam.0 & 0xFFFF;
                    if cmd == ID_QUIT {
                        if !can_manage_host() {
                            return LRESULT(0);
                        }
                        let hub = Arc::clone(&(*state_ptr).hub);
                        if crate::service::is_running_as_system() {
                            // Signal SCM to stop BEFORE exiting so supervisor does not respawn us.
                            let _ = crate::service::signal_service_stop();
                        }
                        hub.request_shutdown("host exited");
                        let _ = DestroyWindow(hwnd);
                        return LRESULT(0);
                    }
                    let st = &*state_ptr;
                    let hub = &st.hub;
                    match cmd {
                        ID_OPEN_WINDOW => show_status_window(st),
                        ID_COPY_ADDR => {
                            let addr = hub.serve_url().unwrap_or_else(|| {
                                format!("http://127.0.0.1:{}", hub.listening_port())
                            });
                            write_clipboard(&addr, false);
                        }
                        ID_COPY_PW => {
                            if !can_manage_host() {
                                return LRESULT(0);
                            }
                            if let Some(pw) =
                                hub.auth.lock().unwrap().visible_password().map(str::to_string)
                            {
                                write_clipboard(&pw, true);
                            }
                        }
                        ID_GEN_PW => {
                            if !can_manage_host() {
                                return LRESULT(0);
                            }
                            if let Ok(pw) = hub.auth.lock().unwrap().generate() {
                                hub.kick(None, "password changed");
                                write_clipboard(&pw, true);
                                hub.notify_ctl();
                            }
                        }
                        ID_KICK_ALL => hub.kick(None, "disconnected by host"),
                        ID_SERVICE_MODE => {
                            if !can_manage_host()
                                || SERVICE_OP_PENDING.swap(true, Ordering::AcqRel)
                            {
                                return LRESULT(0);
                            }
                            let data_dir = hub.cfg.data_dir.clone();
                            let running_as_sys = crate::service::is_running_as_system();
                            let installed = running_as_sys || crate::service::is_service_installed();
                            refresh_status_window(st);
                            let hub_c = Arc::clone(hub);
                            std::thread::spawn(move || {
                                if running_as_sys {
                                    // Never invoke ShellExecuteW as LocalSystem; uninstall directly.
                                    if let Err(e) = crate::service::uninstall_service() {
                                        hub_c.log(&format!("service uninstall failed: {e}"));
                                    }
                                } else if installed {
                                    if let Err(e) =
                                        crate::service::request_elevated_service_uninstall()
                                    {
                                        hub_c.log(&format!("service uninstall skipped: {e}"));
                                    }
                                } else if let Err(e) =
                                    crate::service::request_elevated_service_install(&data_dir)
                                {
                                    hub_c.log(&format!("service install skipped: {e}"));
                                }
                                SERVICE_OP_PENDING.store(false, Ordering::Release);
                                hub_c.notify_ctl();
                            });
                        }
                        ID_AUTOSTART => {
                            if crate::service::is_running_as_system() {
                                return LRESULT(0);
                            }
                            let cur = crate::control::get_autostart();
                            let _ = crate::control::set_autostart(!cur);
                            hub.notify_ctl();
                        }
                        ID_SIGNIN_HTTPS => {
                            trigger_signin_or_https(hub);
                            refresh_status_window(st);
                        }
                        ID_TOGGLE_SHARE => {
                            let prev = SHARING_PAUSED.fetch_xor(true, Ordering::AcqRel);
                            let now_paused = !prev;
                            hub.set_sharing_paused(now_paused);
                            if now_paused {
                                hub.kick(None, "sharing paused by host");
                            }
                            refresh_status_window(st);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE | WM_FORCE_QUIT => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                if !state_ptr.is_null() {
                    let st = &*state_ptr;
                    *st.live_hwnd.lock().unwrap() = None;
                    let ui_opt = st.ui.borrow_mut().take();
                    if let Some(ui) = ui_opt {
                        SetWindowLongPtrW(ui.hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(ui.hwnd);
                        destroy_fonts([ui.font_body, ui.font_title, ui.font_mono]);
                    }
                    let _ = Shell_NotifyIconW(NIM_DELETE, &st.nid);
                    if !st.hook.is_invalid() {
                        let _ = UnhookWinEvent(st.hook);
                    }
                    let _ = WTSUnRegisterSessionNotification(hwnd);
                    TRAY_HUB_PTR.store(0, Ordering::Release);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("DarpanHostTrayWindow");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("Darpan Host"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return;
        };

        let tb_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        WM_TASKBAR_CREATED.store(tb_created, Ordering::Release);
        if tb_created != 0 {
            let _ = ChangeWindowMessageFilterEx(hwnd, tb_created, MSGFLT_ALLOW, None);
        }
        let show_win_msg = RegisterWindowMessageW(w!("DarpanHostShowWindow"));
        WM_SHOW_STATUS_WINDOW.store(show_win_msg, Ordering::Release);
        if show_win_msg != 0 {
            let _ = ChangeWindowMessageFilterEx(hwnd, show_win_msg, MSGFLT_ALLOW, None);
        }
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_TRAY_ICON, MSGFLT_ALLOW, None);

        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
        let hook = SetWinEventHook(
            EVENT_SYSTEM_DESKTOPSWITCH,
            EVENT_SYSTEM_DESKTOPSWITCH,
            None,
            Some(desktop_switch_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        let mut tip = [0u16; 128];
        for (i, u) in "Darpan Host (click to open)"
            .encode_utf16()
            .enumerate()
            .take(127)
        {
            tip[i] = u;
        }
        // Prefer our embedded Darpan.ico resource (ID 1 from winresource) over generic app icon.
        let icon = LoadIconW(Some(hinst.into()), PCWSTR(1usize as *const u16))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
        let nid = NOTIFYICONDATAW {
            cbSize: core::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: icon,
            szTip: tip,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let ui = create_status_window(hwnd, hinst, icon);
        if let Some(ref controls) = ui {
            SetWindowLongPtrW(controls.hwnd, GWLP_USERDATA, hwnd.0 as isize);
        }

        let live_hwnd = Arc::new(Mutex::new(Some(hwnd.0 as usize)));
        let state = Box::new(TrayState {
            hub: Arc::clone(&hub),
            live_hwnd: Arc::clone(&live_hwnd),
            hook,
            nid,
            ui: RefCell::new(ui),
            onboarded_once: Cell::new(false),
        });
        TRAY_HUB_PTR.store(Arc::as_ptr(&state.hub) as usize, Ordering::Release);
        refresh_status_window(&state);
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        if show_on_start {
            show_status_window(&*state_ptr);
        }

        // Zero-Hz idle bridge: forward shutdown & ctl state changes to the Win32 message loop,
        // and show the onboarding window once after 4 s if still not signed into Tailscale.
        let mut shut_rx = hub.subscribe_shutdown();
        let mut ctl_rx = hub.subscribe_ctl();
        let live_clone = Arc::clone(&live_hwnd);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                rt.block_on(async move {
                    let post = |m: u32| {
                        let guard = live_clone.lock().unwrap();
                        if let Some(raw) = *guard {
                            let _ = PostMessageW(
                                Some(HWND(raw as *mut _)),
                                m,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    };
                    let onboard_timer = tokio::time::sleep(Duration::from_secs(4));
                    tokio::pin!(onboard_timer);
                    let mut onboard_fired = false;
                    loop {
                        tokio::select! {
                            _ = shut_rx.recv() => {
                                post(WM_FORCE_QUIT);
                                break;
                            }
                            res = ctl_rx.recv() => {
                                match res {
                                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                        post(WM_TRAY_REFRESH);
                                    }
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                            _ = &mut onboard_timer, if !onboard_fired => {
                                onboard_fired = true;
                                post(WM_SHOW_ONBOARDING);
                            }
                        }
                    }
                });
            }
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Ensure WM_DESTROY runs even if GetMessageW exited via an external WM_QUIT or error,
        // clearing GWLP_USERDATA, TRAY_HUB_PTR, the tray icon, hook, and GDI fonts before drop.
        if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
            let _ = DestroyWindow(hwnd);
        }
        drop(Box::from_raw(state_ptr));
    }
}

#[cfg(not(windows))]
pub fn run_tray_loop(hub: Arc<HostHub>, _show_on_start: bool) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    if let Ok(rt) = rt {
        let mut shut = hub.subscribe_shutdown();
        let _ = rt.block_on(shut.recv());
    }
}
