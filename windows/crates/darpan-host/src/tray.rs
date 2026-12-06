//! Native Win32 system tray (`Shell_NotifyIconW`, zero WebView2 dependency) + session lock /
//! desktop switch notifications (`WTSRegisterSessionNotification` + `SetWinEventHook` per `#94 §3`).

use std::sync::Arc;

use crate::session::HostHub;

/// Runs the native Win32 tray icon & WTS/desktop-switch message loop (blocking at 0% idle CPU
/// inside `GetMessageW`) until Quit or `hub.request_shutdown()`.
#[cfg(windows)]
pub fn run_tray_loop(hub: Arc<HostHub>) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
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
    use windows::Win32::UI::Shell::{
        ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, LoadIconW, PostMessageW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu,
        TranslateMessage, GWLP_USERDATA, IDI_APPLICATION, MF_CHECKED, MF_GRAYED, MF_SEPARATOR,
        MF_STRING, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP,
        WM_WTSSESSION_CHANGE, WNDCLASSW,
    };
    use windows_core::{w, PCWSTR};

    const WM_TRAY_ICON: u32 = WM_APP + 1;
    const EVENT_SYSTEM_DESKTOPSWITCH: u32 = 0x0020;
    const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
    const WTS_CONSOLE_CONNECT: usize = 0x1;
    const WTS_CONSOLE_DISCONNECT: usize = 0x2;
    const WTS_SESSION_LOCK: usize = 0x7;
    const WTS_SESSION_UNLOCK: usize = 0x8;
    const WTS_SESSION_DESKTOP_READY: usize = 0xF;

    const ID_COPY_ADDR: usize = 1001;
    const ID_COPY_PW: usize = 1002;
    const ID_GEN_PW: usize = 1003;
    const ID_KICK_ALL: usize = 1004;
    const ID_AUTOSTART: usize = 1005;
    const ID_SIGNIN_HTTPS: usize = 1006;
    const ID_TOGGLE_SHARE: usize = 1007;
    const ID_QUIT: usize = 1008;

    static TRAY_HUB_PTR: AtomicUsize = AtomicUsize::new(0);
    static SHARING_PAUSED: AtomicBool = AtomicBool::new(false);

    struct TrayState {
        hub: Arc<HostHub>,
        live_hwnd: Arc<Mutex<Option<usize>>>,
        hook: HWINEVENTHOOK,
        nid: NOTIFYICONDATAW,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        let mut v: Vec<u16> = OsStr::new(s).encode_wide().collect();
        v.push(0);
        v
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
                        // Windows Clipboard History (Win+V) and Cloud Clipboard (#129 P1 #1).
                        // Fail closed by clearing the clipboard if the privacy markers cannot be set.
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
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return;
        }
        let wurl = to_wide(url);
        unsafe {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wurl.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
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

    unsafe fn show_menu(hwnd: HWND, hub: &HostHub) {
        let Ok(menu) = CreatePopupMenu() else { return };
        let addr = hub
            .serve_url()
            .unwrap_or_else(|| format!("http://127.0.0.1:{}", hub.listening_port()));
        let addr_label = to_wide(&format!("Copy address ({addr})"));
        let _ = AppendMenuW(menu, MF_STRING, ID_COPY_ADDR, PCWSTR(addr_label.as_ptr()));

        let has_pw = hub.auth.lock().unwrap().visible_password().is_some();
        let pw_flags = if has_pw { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, pw_flags, ID_COPY_PW, w!("Copy password"));
        let _ = AppendMenuW(menu, MF_STRING, ID_GEN_PW, w!("Generate new password"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let count = hub.session_count();
        let kick_label = to_wide(&format!("Connected viewers ({count}) — Disconnect all"));
        let kick_flags = if count > 0 { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, kick_flags, ID_KICK_ALL, PCWSTR(kick_label.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let auto_flags = if crate::control::get_autostart() {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, auto_flags, ID_AUTOSTART, w!("Start at sign-in"));

        let tn = hub.tailnet.lock().unwrap().clone();
        if !tn.auth_url.is_empty() || !tn.serve_help_url.is_empty() {
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                ID_SIGNIN_HTTPS,
                w!("Sign in / Enable HTTPS…"),
            );
        }

        let paused = SHARING_PAUSED.load(Ordering::Acquire);
        let share_label = if paused {
            w!("Resume sharing")
        } else {
            w!("Pause sharing")
        };
        let _ = AppendMenuW(menu, MF_STRING, ID_TOGGLE_SHARE, share_label);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit Darpan Host"));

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
        let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayState;
        match msg {
            WM_TRAY_ICON => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                if (ev == WM_RBUTTONUP || ev == WM_LBUTTONUP) && !state_ptr.is_null() {
                    show_menu(hwnd, &(*state_ptr).hub);
                }
                LRESULT(0)
            }
            WM_WTSSESSION_CHANGE => {
                if !state_ptr.is_null() {
                    let hub = &(*state_ptr).hub;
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
                    let hub = &(*state_ptr).hub;
                    match wparam.0 & 0xFFFF {
                        ID_COPY_ADDR => {
                            let addr = hub
                                .serve_url()
                                .unwrap_or_else(|| format!("http://127.0.0.1:{}", hub.listening_port()));
                            write_clipboard(&addr, false);
                        }
                        ID_COPY_PW => {
                            if let Some(pw) =
                                hub.auth.lock().unwrap().visible_password().map(str::to_string)
                            {
                                write_clipboard(&pw, true);
                            }
                        }
                        ID_GEN_PW => {
                            if let Ok(pw) = hub.auth.lock().unwrap().generate() {
                                hub.kick(None, "password changed");
                                write_clipboard(&pw, true);
                                hub.notify_ctl();
                            }
                        }
                        ID_KICK_ALL => hub.kick(None, "disconnected by host"),
                        ID_AUTOSTART => {
                            let cur = crate::control::get_autostart();
                            let _ = crate::control::set_autostart(!cur);
                            hub.notify_ctl();
                        }
                        ID_SIGNIN_HTTPS => {
                            let tn = hub.tailnet.lock().unwrap().clone();
                            let url = if !tn.auth_url.is_empty() {
                                tn.auth_url
                            } else {
                                tn.serve_help_url
                            };
                            open_url_in_browser(&url);
                        }
                        ID_TOGGLE_SHARE => {
                            let prev = SHARING_PAUSED.fetch_xor(true, Ordering::AcqRel);
                            let now_paused = !prev;
                            hub.set_sharing_paused(now_paused);
                            if now_paused {
                                hub.kick(None, "sharing paused by host");
                            }
                        }
                        ID_QUIT => {
                            hub.request_shutdown("host exited");
                            let _ = DestroyWindow(hwnd);
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                // Clean up tray icon, WTS notification, and WinEventHook while HWND is still valid.
                if !state_ptr.is_null() {
                    let st = &*state_ptr;
                    *st.live_hwnd.lock().unwrap() = None;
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
        for (i, u) in "Darpan Host".encode_utf16().enumerate().take(127) {
            tip[i] = u;
        }
        let icon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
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

        let live_hwnd = Arc::new(Mutex::new(Some(hwnd.0 as usize)));
        let state = Box::new(TrayState {
            hub: Arc::clone(&hub),
            live_hwnd: Arc::clone(&live_hwnd),
            hook,
            nid,
        });
        TRAY_HUB_PTR.store(Arc::as_ptr(&state.hub) as usize, Ordering::Release);
        let state_ptr = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

        // Forward async shutdown signal to WM_CLOSE only while HWND is still alive.
        let mut shut_rx = hub.subscribe_shutdown();
        let live_clone = Arc::clone(&live_hwnd);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(rt) = rt {
                let _ = rt.block_on(shut_rx.recv());
                let guard = live_clone.lock().unwrap();
                if let Some(raw) = *guard {
                    let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Safety: WM_DESTROY cleared GWLP_USERDATA & TRAY_HUB_PTR before PostQuitMessage.
        drop(Box::from_raw(state_ptr));
    }
}

#[cfg(not(windows))]
pub fn run_tray_loop(hub: Arc<HostHub>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    if let Ok(rt) = rt {
        let mut shut = hub.subscribe_shutdown();
        let _ = rt.block_on(shut.recv());
    }
}
