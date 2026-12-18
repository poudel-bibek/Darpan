//! Native Win32 multi-window host: Viewer windows (D3D11 + Media Foundation + Direct2D),
//! on-demand WebView2 Connect & Files dialogs (Windows 11 Mica), Per-Monitor DPI v2,
//! power/lock/minimize zero-idle pausing, and Tokio session orchestration.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use darpan_core::auth::SavedKey;
use darpan_core::client::{Action, DecodeJob, Failure, SessionEngine, SessionStats, State};
use darpan_core::display::{Fit, Modes, ViewerPrefs};
use darpan_core::files::{Conflict, Direction, FileEntry, FileKind, FilesAccess, RemoteFs, TransferState, Transfers};
use darpan_core::input::{KeyboardTracker, MouseButton, Point2D, ScaleMode, VideoGeometry, WheelAccumulator};
use darpan_core::protocol::{HostAddress, Msg};
use darpan_core::update::UpdateManifest;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_tungstenite::tungstenite::Message;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11RenderTargetView, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGISwapChain1, DXGI_PRESENT};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::IDropTarget;
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification, HPOWERNOTIFY,
    POWERBROADCAST_SETTING,
};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowLongPtrW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA,
    IDC_ARROW, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
    PBT_POWERSETTINGCHANGE, SIZE_MINIMIZED, SWP_NOACTIVATE, SWP_NOZORDER, SW_SHOW, WM_ACTIVATE,
    WM_APP, WM_CHAR, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_IME_COMPOSITION,
    WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_POWERBROADCAST,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
    WM_WTSSESSION_CHANGE, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_APPWINDOW,
    WS_OVERLAPPEDWINDOW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

use crate::audio_out::AudioSession;
use crate::clipboard::{write_sensitive_clipboard_text, ClipboardSync};
use crate::credentials;
use crate::discovery::Discovery;
use crate::host_ctl::HostController;
use crate::input_win::{
    extract_ime_result, handle_raw_input, handle_wm_key, register_raw_keyboard, CursorCache,
    FileDropTarget, SystemKeyHook, WM_DARPAN_ESCAPE_CAPTURE, WM_DARPAN_HOOK_KEY,
};
use crate::net::{connect_websocket, is_safe_https_url, HttpClient, HttpRemoteFs, Socks5Config};
use crate::overlays::{OverlayAction, OverlayRenderer, OverlayState, PopoverKind};
use crate::settings::{detect_windows_theme, NetworkMode, Settings};
use crate::tailnet::TailnetController;
use crate::updater::{self, UpdateCheckResult};
use crate::video::{compute_video_rect, D3dContext, H264Decoder};
use crate::webview_ui::{
    apply_mica_backdrop, connect_html, files_html, show_missing_webview2_notice, WebViewHost,
};

const WM_DARPAN_APP_WAKE: u32 = WM_APP + 1;
const WM_DARPAN_VIEWER_WAKE: u32 = WM_APP + 2;
const WM_DARPAN_FILES_WAKE: u32 = WM_APP + 3;

const TIMER_TOOLBAR_HIDE: usize = 1;
const TIMER_FIT_DEBOUNCE: usize = 2;
const TIMER_INACTIVE_PAUSE: usize = 3;
const INACTIVE_PAUSE_MS: u32 = 15_000;

const CLASS_CONNECT: PCWSTR = w!("DarpanConnectWindow");
const CLASS_VIEWER: PCWSTR = w!("DarpanViewerWindow");
const CLASS_FILES: PCWSTR = w!("DarpanFilesWindow");

enum AppWakeMsg {
    RefreshConnect,
    HostRefresh,
    HostPasswordRevealed(String),
    HostPasswordCopy(String),
    ConnectError { origin: String, message: String, retry_after: u32 },
    UpdateResult(UpdateCheckResult),
    ConnectAction(String),
}

enum SessionCmd {
    Connect {
        password: Option<String>,
        saved_key: Option<SavedKey>,
        socks: Option<Socks5Config>,
    },
    Disconnect,
    SendText(String),
    SetVideoActive(bool),
    SetAudioWanted(bool),
    ApplyConfig { fps: u16, bitrate: u32, full_gpu: bool },
    SelectMonitor(String),
    Sleep,
    ScreensSlept,
    Wake,
    FrameDecoded {
        header: darpan_core::protocol::VideoHeader,
        submitted_ms: f64,
        finished_ms: f64,
        ok: bool,
        hardware: bool,
    },
}

enum ViewerUiEvent {
    StateChanged(State),
    Welcome { host_name: Option<String> },
    Stream { w: u32, h: u32 },
    Modes(Modes),
    Cursor(darpan_core::client::CursorUpdate),
    Clipboard { text: String, initial: bool },
    Files(FilesAccess),
    Stats(SessionStats),
    Notice { text: String, error: bool },
    Authenticated(SavedKey),
    ForgetKey,
}

enum RenderCmd {
    Decode(DecodeJob),
    ResetDecoder { width: u32, height: u32 },
    Resize { width: u32, height: u32, dpi: f32 },
    UpdateOverlay(OverlayState),
    SetScaleMode { mode: ScaleMode, pointer: Option<(f64, f64)> },
    HitTest { dip_x: f32, dip_y: f32, reply: mpsc::Sender<Option<OverlayAction>> },
    Repaint,
    Shutdown,
}

struct SharedApp {
    rt: tokio::runtime::Runtime,
    hinstance: HINSTANCE,
    settings: Settings,
    tailnet: Arc<TailnetController>,
    host_ctl: Arc<HostController>,
    discovery: Arc<Discovery>,
    http: HttpClient,
    available_update: Option<UpdateManifest>,
    connect_hwnd: Option<HWND>,
    connect_wv: Option<WebViewHost>,
    viewers: HashMap<isize, Rc<RefCell<ViewerController>>>,
    files_windows: HashMap<isize, Rc<RefCell<FilesController>>>,
    app_tx: mpsc::Sender<AppWakeMsg>,
    app_rx: mpsc::Receiver<AppWakeMsg>,
}

thread_local! {
    static APP: RefCell<Option<Rc<RefCell<SharedApp>>>> = const { RefCell::new(None) };
}

pub fn run_gui_app() -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("darpan-net")
        .build()
        .map_err(|e| format!("tokio runtime init: {e}"))?;

    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None) }
        .map_err(|e| format!("GetModuleHandleW: {e}"))?
        .into();

    register_window_classes(hinstance)?;

    let settings = Settings::load();
    let tailnet = TailnetController::new();
    let host_ctl = HostController::new();
    let discovery = Discovery::new();
    let (app_tx, app_rx) = mpsc::channel();

    let app = Rc::new(RefCell::new(SharedApp {
        rt,
        hinstance,
        settings,
        tailnet,
        host_ctl,
        discovery,
        http: HttpClient::new(),
        available_update: None,
        connect_hwnd: None,
        connect_wv: None,
        viewers: HashMap::new(),
        files_windows: HashMap::new(),
        app_tx,
        app_rx,
    }));

    APP.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&app));
    });

    // Start built-in Tailscale sidecar if configured in tailnet mode (shared node when host is installed).
    {
        let a = app.borrow();
        if a.settings.network == NetworkMode::Tailnet {
            let _ = a
                .tailnet
                .ensure_started(a.rt.handle(), a.host_ctl.is_installed());
        }
        if updater::should_auto_check(&a.settings) {
            let client = a.http.clone();
            let tx = a.app_tx.clone();
            a.rt.spawn(async move {
                let res = updater::check_for_update(&client).await;
                let _ = tx.send(AppWakeMsg::UpdateResult(res));
            });
        }
    }

    open_connect_window(&app)?;

    // Standard Win32 event loop (blocks inside GetMessageW at 0% CPU when idle).
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Clean shutdown of tailnet sidecar (detached if shared) and any remaining viewers.
    {
        let mut a = app.borrow_mut();
        a.tailnet.set_update_callback(None);
        a.host_ctl.detach_ui();
        a.discovery.set_active(false);
        a.tailnet.shutdown(a.rt.handle());
        a.viewers.clear();
        a.files_windows.clear();
    }
    APP.with(|cell| {
        *cell.borrow_mut() = None;
    });
    Ok(())
}

fn register_window_classes(hinstance: HINSTANCE) -> Result<(), String> {
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    let classes: [(PCWSTR, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT); 3] = [
        (CLASS_CONNECT, connect_wnd_proc),
        (CLASS_VIEWER, viewer_wnd_proc),
        (CLASS_FILES, files_wnd_proc),
    ];
    for (name, proc) in classes {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: hinstance,
            hCursor: cursor,
            lpszClassName: name,
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&wc) } == 0 {
            return Err(format!("RegisterClassExW failed for {:?}", name));
        }
    }
    Ok(())
}

fn open_connect_window(app: &Rc<RefCell<SharedApp>>) -> Result<(), String> {
    {
        let a = app.borrow();
        if let Some(hwnd) = a.connect_hwnd {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
            return Ok(());
        }
    }

    let hinstance = app.borrow().hinstance;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            CLASS_CONNECT,
            w!("Darpan"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            460,
            620,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(Connect): {e}"))?;

    let dark = detect_windows_theme() == "dark";
    apply_mica_backdrop(hwnd, dark);

    let hwnd_raw = hwnd.0 as isize;
    let tx_ipc = app.borrow().app_tx.clone();
    let wv = match WebViewHost::create(hwnd, &connect_html(), move |json| {
        let _ = tx_ipc.send(AppWakeMsg::ConnectAction(json));
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut _)),
                WM_DARPAN_APP_WAKE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }) {
        Ok(host) => Some(host),
        Err(_) => {
            show_missing_webview2_notice(hwnd);
            None
        }
    };

    {
        let mut a = app.borrow_mut();
        a.connect_hwnd = Some(hwnd);
        a.connect_wv = wv;
        a.discovery.set_active(true);

        let tx_wake = a.app_tx.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = tx_wake.send(AppWakeMsg::RefreshConnect);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_DARPAN_APP_WAKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        a.tailnet.set_update_callback(Some(Arc::clone(&notify)));
        a.discovery.probe_peers(a.rt.handle(), &a.tailnet, notify);

        let tx_host = a.app_tx.clone();
        let host_notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = tx_host.send(AppWakeMsg::HostRefresh);
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_DARPAN_APP_WAKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
        a.host_ctl.set_update_callback(Some(host_notify));
        a.host_ctl.attach_ui(a.rt.handle());
    }

    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    push_connect_state(app);
    Ok(())
}

fn push_connect_state(app: &Rc<RefCell<SharedApp>>) {
    push_connect_state_inner(app, None);
}

fn push_connect_state_inner(app: &Rc<RefCell<SharedApp>>, revealed_host_password: Option<&str>) {
    let a = app.borrow();
    let Some(wv) = a.connect_wv.as_ref() else {
        return;
    };
    let snap = a.tailnet.snapshot();
    let connected_origins: HashMap<String, bool> = a
        .viewers
        .values()
        .map(|v| {
            let vb = v.borrow();
            (vb.origin.clone(), vb.overlay_state.connected)
        })
        .collect();

    let mut comp_map: BTreeMap<String, Value> = BTreeMap::new();
    // 1) Discovered online Darpan peers from tailnet /api/info.
    for d in a.discovery.hosts() {
        let norm = d.origin.clone();
        let saved = a.settings.computers.get(&norm);
        let name = saved
            .and_then(|c| c.name.clone())
            .unwrap_or_else(|| d.host.clone());
        let emoji = saved.and_then(|c| c.emoji.clone()).unwrap_or_default();
        comp_map.insert(
            norm.clone(),
            json!({
                "origin": norm,
                "name": name,
                "emoji": emoji,
                "online": d.online,
                "connected": connected_origins.get(&norm).copied().unwrap_or(false),
                "hasSavedKey": credentials::has_saved_key(&norm),
                "version": d.ver,
            }),
        );
    }
    // 2) Remembered / credential-saved computers (even if currently offline).
    for origin in credentials::list_saved_origins()
        .into_iter()
        .chain(a.settings.computers.keys().cloned())
    {
        if comp_map.contains_key(&origin) {
            continue;
        }
        let fallback = HostAddress::parse(&origin)
            .map(|h| h.short_name().to_string())
            .unwrap_or_else(|_| origin.clone());
        let saved = a.settings.computers.get(&origin);
        let name = saved
            .and_then(|c| c.name.clone())
            .unwrap_or(fallback);
        let emoji = saved.and_then(|c| c.emoji.clone()).unwrap_or_default();
        let online = snap.peers.iter().any(|p| {
            p.online
                && !p.dns_name.is_empty()
                && origin
                    .to_ascii_lowercase()
                    .contains(&p.dns_name.trim_end_matches('.').to_ascii_lowercase())
        });
        comp_map.insert(
            origin.clone(),
            json!({
                "origin": origin,
                "name": name,
                "emoji": emoji,
                "online": online,
                "connected": connected_origins.get(&origin).copied().unwrap_or(false),
                "hasSavedKey": credentials::has_saved_key(&origin),
                "version": "",
            }),
        );
    }

    let update_val = match &a.available_update {
        Some(m) => json!({
            "available": true,
            "version": m.version,
            "notes": format!("Build {} ready to install", m.build),
        }),
        None => Value::Null,
    };

    let can_host = a.host_ctl.is_installed();
    let host_val = a
        .host_ctl
        .snapshot()
        .to_ui_json(can_host, revealed_host_password);

    let payload = json!({
        "t": "state",
        "version": updater::current_version(),
        "theme": detect_windows_theme(),
        "network": a.settings.network.as_str(),
        "tailnet": {
            "state": snap.backend_state,
            "authUrl": snap.auth_url,
            "account": snap.account,
            "device": snap.dns_name,
            "error": snap.error,
        },
        "computers": comp_map.into_values().collect::<Vec<_>>(),
        "update": update_val,
        "capabilities": {
            "canHost": can_host,
        },
        "host": host_val,
    });
    wv.post_json(&payload.to_string());
}

fn process_app_wake(app: &Rc<RefCell<SharedApp>>) {
    let drained: Vec<AppWakeMsg> = {
        let a = app.borrow();
        let mut v = Vec::new();
        while let Ok(m) = a.app_rx.try_recv() {
            v.push(m);
        }
        v
    };
    for msg in drained {
        match msg {
            AppWakeMsg::RefreshConnect => {
                {
                    let a = app.borrow();
                    if let Some(hwnd) = a.connect_hwnd {
                        let hwnd_raw = hwnd.0 as isize;
                        let tx_wake = a.app_tx.clone();
                        let notify = Arc::new(move || {
                            let _ = tx_wake.send(AppWakeMsg::RefreshConnect);
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(hwnd_raw as *mut _)),
                                    WM_DARPAN_APP_WAKE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        });
                        a.discovery.probe_peers(a.rt.handle(), &a.tailnet, notify);
                    }
                }
                push_connect_state(app);
            }
            AppWakeMsg::HostRefresh => {
                push_connect_state(app);
            }
            AppWakeMsg::HostPasswordRevealed(pw) => {
                push_connect_state_inner(app, Some(&pw));
            }
            AppWakeMsg::HostPasswordCopy(pw) => {
                let hwnd = app.borrow().connect_hwnd.unwrap_or_default();
                let _ = write_sensitive_clipboard_text(hwnd, &pw);
            }
            AppWakeMsg::ConnectError {
                origin,
                message,
                retry_after,
            } => {
                let a = app.borrow();
                if let Some(wv) = a.connect_wv.as_ref() {
                    let payload = json!({
                        "t": "connect_error",
                        "origin": origin,
                        "message": message,
                        "retryAfter": retry_after,
                    });
                    wv.post_json(&payload.to_string());
                }
            }
            AppWakeMsg::UpdateResult(res) => {
                {
                    let mut a = app.borrow_mut();
                    a.settings.last_update_check_secs = updater::now_unix_secs();
                    match res {
                        UpdateCheckResult::Available(m) => {
                            a.settings.last_update_failed = false;
                            a.available_update = Some(m);
                        }
                        UpdateCheckResult::UpToDate => {
                            a.settings.last_update_failed = false;
                            a.available_update = None;
                        }
                        UpdateCheckResult::Failed => {
                            a.settings.last_update_failed = true;
                        }
                    }
                    a.settings.save();
                }
                push_connect_state(app);
            }
            AppWakeMsg::ConnectAction(raw_json) => {
                handle_connect_ipc(app, &raw_json);
            }
        }
    }
}

fn handle_connect_ipc(app: &Rc<RefCell<SharedApp>>, raw_json: &str) {
    let Ok(v) = serde_json::from_str::<Value>(raw_json) else {
        return;
    };
    let Some(t) = v.get("t").and_then(Value::as_str) else {
        return;
    };
    match t {
        "init" => push_connect_state(app),
        "connect" => {
            let origin_raw = v.get("origin").and_then(Value::as_str).unwrap_or("");
            let password = v.get("password").and_then(Value::as_str).unwrap_or("");
            let use_saved = v.get("useSaved").and_then(Value::as_bool).unwrap_or(false);
            let remember = v.get("remember").and_then(Value::as_bool).unwrap_or(true);

            let addr = match HostAddress::parse(origin_raw) {
                Ok(a) => a,
                Err(prob) => {
                    let tx = app.borrow().app_tx.clone();
                    let _ = tx.send(AppWakeMsg::ConnectError {
                        origin: origin_raw.to_string(),
                        message: prob.to_string(),
                        retry_after: 0,
                    });
                    if let Some(hwnd) = app.borrow().connect_hwnd {
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), WM_DARPAN_APP_WAKE, WPARAM(0), LPARAM(0));
                        }
                    }
                    return;
                }
            };
            let saved_key = if use_saved {
                credentials::load_key(&addr.origin)
            } else {
                None
            };
            let pw = if !password.is_empty() {
                Some(password.to_string())
            } else {
                None
            };
            let _ = open_viewer_window(app, addr, pw, saved_key, remember);
        }
        "forget" => {
            if let Some(origin) = v.get("origin").and_then(Value::as_str) {
                let _ = credentials::delete_key(origin);
            }
            push_connect_state(app);
        }
        "rename" => {
            if let Some(origin) = v.get("origin").and_then(Value::as_str) {
                let name = v.get("name").and_then(Value::as_str).unwrap_or("");
                let emoji = v.get("emoji").and_then(Value::as_str).unwrap_or("");
                app.borrow_mut().settings.rename_computer(origin, name, emoji);
                push_connect_state(app);
            }
        }
        "tailnet_login" => {
            let auth_url = {
                let a = app.borrow();
                let _ = a
                    .tailnet
                    .ensure_started(a.rt.handle(), a.host_ctl.is_installed());
                let cur = a.tailnet.snapshot().auth_url;
                if !is_safe_https_url(&cur) {
                    a.tailnet.request_login(a.rt.handle(), |url| {
                        if is_safe_https_url(&url) {
                            open_external_url(&url);
                        }
                    });
                }
                cur
            };
            if is_safe_https_url(&auth_url) {
                open_external_url(&auth_url);
            }
            push_connect_state(app);
        }
        "tailnet_logout" => {
            let a = app.borrow();
            a.tailnet.logout(a.rt.handle());
        }
        "set_network" => {
            if let Some(mode) = v
                .get("mode")
                .and_then(Value::as_str)
                .and_then(NetworkMode::from_str_name)
            {
                {
                    let mut a = app.borrow_mut();
                    a.settings.network = mode;
                    a.settings.save();
                    if mode == NetworkMode::Tailnet {
                        let _ = a
                            .tailnet
                            .ensure_started(a.rt.handle(), a.host_ctl.is_installed());
                    }
                }
                push_connect_state(app);
            }
        }
        "open_url" | "host_open_url" => {
            if let Some(url) = v.get("url").and_then(Value::as_str) {
                if is_safe_https_url(url) {
                    open_external_url(url);
                }
            }
        }
        "host_start" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                a.host_ctl.start_host(a.rt.handle());
            }
        }
        "host_stop" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                a.host_ctl.stop_host(a.rt.handle());
            }
        }
        "host_reveal_password" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                let tx = a.app_tx.clone();
                let hwnd_raw = a.connect_hwnd.map(|h| h.0 as isize);
                a.host_ctl.fetch_password(a.rt.handle(), move |pw| {
                    if let Some(pw) = pw {
                        let _ = tx.send(AppWakeMsg::HostPasswordRevealed(pw));
                        if let Some(raw) = hwnd_raw {
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(raw as *mut _)),
                                    WM_DARPAN_APP_WAKE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                });
            }
        }
        "host_copy_password" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                let tx = a.app_tx.clone();
                let hwnd_raw = a.connect_hwnd.map(|h| h.0 as isize);
                a.host_ctl.fetch_password(a.rt.handle(), move |pw| {
                    if let Some(pw) = pw {
                        let _ = tx.send(AppWakeMsg::HostPasswordCopy(pw));
                        if let Some(raw) = hwnd_raw {
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(raw as *mut _)),
                                    WM_DARPAN_APP_WAKE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    }
                });
            }
        }
        "host_set_password" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                if let Some(pw) = v.get("password").and_then(Value::as_str) {
                    a.host_ctl.set_password(a.rt.handle(), pw.to_string());
                }
            }
        }
        "host_generate_password" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                a.host_ctl.generate_password(a.rt.handle());
            }
        }
        "host_kick" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                let sid = v.get("sid").and_then(Value::as_str).map(str::to_string);
                a.host_ctl.kick_session(a.rt.handle(), sid);
            }
        }
        "host_set_autostart" => {
            let a = app.borrow();
            if a.host_ctl.is_installed() {
                if let Some(enabled) = v.get("enabled").and_then(Value::as_bool) {
                    a.host_ctl.set_autostart(a.rt.handle(), enabled);
                }
            }
        }
        "check_update" => {
            let a = app.borrow();
            let client = a.http.clone();
            let tx = a.app_tx.clone();
            let hwnd_raw = a.connect_hwnd.map(|h| h.0 as isize);
            a.rt.spawn(async move {
                let res = updater::check_for_update(&client).await;
                let _ = tx.send(AppWakeMsg::UpdateResult(res));
                if let Some(raw) = hwnd_raw {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(raw as *mut _)),
                            WM_DARPAN_APP_WAKE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
        }
        "install_update" => {
            let a = app.borrow();
            if let Some(manifest) = a.available_update.clone() {
                let client = a.http.clone();
                a.rt.spawn(async move {
                    let _ = updater::download_and_install(&client, &manifest).await;
                });
            }
        }
        _ => {}
    }
}

fn open_external_url(url: &str) {
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let com = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED
                | windows::Win32::System::Com::COINIT_DISABLE_OLE1DDE,
        );
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOW,
        );
        if com.is_ok() {
            windows::Win32::System::Com::CoUninitialize();
        }
    }
}

unsafe extern "system" fn connect_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DARPAN_APP_WAKE => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    process_app_wake(app);
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    if let Some(wv) = app.borrow().connect_wv.as_ref() {
                        wv.resize(rect);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            // Immediately release WebView2 controller so zero Chromium memory survives while streaming.
            let should_quit = APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    let mut a = app.borrow_mut();
                    a.discovery.set_active(false);
                    a.tailnet.set_update_callback(None);
                    a.host_ctl.detach_ui();
                    if let Some(wv) = a.connect_wv.take() {
                        wv.close();
                    }
                    a.connect_hwnd = None;
                    a.viewers.is_empty() && a.files_windows.is_empty()
                } else {
                    true
                }
            });
            if should_quit {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

// ============================================================================
// Viewer window (D3D11 + Media Foundation + Direct2D + Raw Input + Clipboard)
// ============================================================================

struct ViewerController {
    hwnd: HWND,
    origin: String,
    host_short_name: String,
    session_state: State,
    remember_key: bool,
    stream_w: u32,
    stream_h: u32,
    dpi: f32,
    pointer_px: Option<(f64, f64)>,
    prefs: ViewerPrefs,
    overlay_state: OverlayState,
    raw_keyboard: bool,
    keyboard: KeyboardTracker,
    wheel: WheelAccumulator,
    clipboard: ClipboardSync,
    cursors: CursorCache,
    sys_hook: SystemKeyHook,
    drop_target: Option<IDropTarget>,
    drop_rx: mpsc::Receiver<Vec<PathBuf>>,
    power_notify: Option<HPOWERNOTIFY>,
    session_tx: tokio_mpsc::UnboundedSender<SessionCmd>,
    ui_rx: mpsc::Receiver<ViewerUiEvent>,
    render_tx: mpsc::Sender<RenderCmd>,
    render_thread: Option<std::thread::JoinHandle<()>>,
    last_fit_sent: Option<Fit>,
    files_access: Option<FilesAccess>,
    pending_drops: Vec<Vec<PathBuf>>,
    open_files_on_access: bool,
    window_active: bool,
    is_minimized: bool,
    session_locked: bool,
    display_off: bool,
    paused_inactive: bool,
    swallow_resume_until: Option<Instant>,
    swallow_resume_button: Option<MouseButton>,
}

impl ViewerController {
    fn is_hidden(&self) -> bool {
        self.is_minimized || self.session_locked || self.display_off
    }
}

fn open_viewer_window(
    app: &Rc<RefCell<SharedApp>>,
    addr: HostAddress,
    password: Option<String>,
    saved_key: Option<SavedKey>,
    remember_key: bool,
) -> Result<(), String> {
    // If already open for this origin, bring existing viewer window to front; if its
    // session failed or is idle, reconnect it with the newly supplied credentials.
    let existing = {
        let a = app.borrow();
        let socks = if a.settings.network == NetworkMode::Tailnet {
            a.tailnet.socks_config()
        } else {
            None
        };
        a.viewers
            .values()
            .find(|v| v.borrow().origin == addr.origin)
            .cloned()
            .map(|v| (v, socks))
    };
    if let Some((v, fresh_socks)) = existing {
        let h = {
            let mut vb = v.borrow_mut();
            if matches!(vb.session_state, State::Failed(_) | State::Idle) {
                vb.remember_key = remember_key;
                vb.session_state = State::Connecting;
                vb.overlay_state.toast = None;
                vb.overlay_state.reconnecting_label = Some("Connecting…".to_string());
                let _ = vb
                    .render_tx
                    .send(RenderCmd::UpdateOverlay(vb.overlay_state.clone()));
                let _ = vb.session_tx.send(SessionCmd::Connect {
                    password,
                    saved_key,
                    socks: fresh_socks,
                });
            }
            vb.hwnd
        };
        unsafe {
            let _ = ShowWindow(h, SW_SHOW);
            let _ = SetForegroundWindow(h);
        }
        return Ok(());
    }

    let (hinstance, prefs, title, socks, rt_handle) = {
        let a = app.borrow();
        let prefs = a.settings.viewer_prefs(&addr.origin);
        let title = a.settings.computer_title(&addr.origin, addr.short_name());
        let socks = if a.settings.network == NetworkMode::Tailnet {
            a.tailnet.socks_config()
        } else {
            None
        };
        (a.hinstance, prefs, title, socks, a.rt.handle().clone())
    };

    let title_w: Vec<u16> = format!("{title} — Darpan")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            CLASS_VIEWER,
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            760,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(Viewer): {e}"))?;

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32;
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    let init_w = (rect.right - rect.left).max(1) as u32;
    let init_h = (rect.bottom - rect.top).max(1) as u32;

    let raw_keyboard = register_raw_keyboard(hwnd);
    ClipboardSync::attach(hwnd);
    unsafe {
        let _ = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION);
    }
    let power_notify = unsafe {
        RegisterPowerSettingNotification(
            windows::Win32::Foundation::HANDLE(hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            windows::Win32::UI::WindowsAndMessaging::REGISTER_NOTIFICATION_FLAGS(0),
        )
        .ok()
    };

    let (drop_tx, drop_rx) = mpsc::channel();
    let drop_target = FileDropTarget::register(hwnd, drop_tx);

    let (session_tx, session_rx) = tokio_mpsc::unbounded_channel();
    let (ui_tx, ui_rx) = mpsc::channel();
    let (render_tx, render_rx) = mpsc::channel();

    let mut overlay_state = OverlayState::default();
    overlay_state.title = title;
    overlay_state.prefs = prefs.clone();

    let session_epoch = Instant::now();
    let render_session_tx = session_tx.clone();
    let hwnd_raw = hwnd.0 as isize;
    let init_overlay = overlay_state.clone();
    let render_thread = std::thread::Builder::new()
        .name("darpan-render".to_string())
        .spawn(move || {
            run_render_thread(
                HWND(hwnd_raw as *mut _),
                init_w,
                init_h,
                dpi,
                init_overlay,
                session_epoch,
                render_rx,
                render_session_tx,
            );
        })
        .ok();

    let session_render_tx = render_tx.clone();
    let origin_clone = addr.origin.clone();
    let rt_for_audio = rt_handle.clone();
    let prefs_for_session = prefs.clone();
    let socks_for_cmd = socks.clone();
    rt_handle.spawn(async move {
        run_session_task(
            addr,
            socks,
            prefs_for_session,
            session_epoch,
            session_rx,
            ui_tx,
            session_render_tx,
            hwnd_raw,
            rt_for_audio,
        )
        .await;
    });

    let _ = session_tx.send(SessionCmd::Connect {
        password,
        saved_key,
        socks: socks_for_cmd,
    });

    let wheel = WheelAccumulator::new(prefs.scroll_speed, prefs.invert_scroll);
    let viewer = Rc::new(RefCell::new(ViewerController {
        hwnd,
        origin: origin_clone,
        host_short_name: overlay_state.title.clone(),
        session_state: State::Connecting,
        remember_key,
        stream_w: 1280,
        stream_h: 720,
        dpi,
        pointer_px: None,
        prefs,
        overlay_state,
        raw_keyboard,
        keyboard: KeyboardTracker::new(),
        wheel,
        clipboard: ClipboardSync::new(),
        cursors: CursorCache::new(),
        sys_hook: SystemKeyHook::new(),
        drop_target,
        drop_rx,
        power_notify,
        session_tx,
        ui_rx,
        render_tx,
        render_thread,
        last_fit_sent: None,
        files_access: None,
        pending_drops: Vec::new(),
        open_files_on_access: false,
        window_active: true,
        is_minimized: false,
        session_locked: false,
        display_off: false,
        paused_inactive: false,
        swallow_resume_until: None,
        swallow_resume_button: None,
    }));

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, hwnd.0 as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetTimer(Some(hwnd), TIMER_TOOLBAR_HIDE, 2500, None);
    }

    app.borrow_mut().viewers.insert(hwnd.0 as isize, viewer);
    push_connect_state(app);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_render_thread(
    hwnd: HWND,
    mut width: u32,
    mut height: u32,
    mut dpi: f32,
    mut overlay_state: OverlayState,
    epoch: Instant,
    rx: mpsc::Receiver<RenderCmd>,
    session_tx: tokio_mpsc::UnboundedSender<SessionCmd>,
) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let Ok(mut d3d) = D3dContext::new(false) else {
        if com_ok {
            unsafe { CoUninitialize() };
        }
        return;
    };
    let Ok(swapchain) = d3d.create_swapchain(hwnd, width, height) else {
        if com_ok {
            unsafe { CoUninitialize() };
        }
        return;
    };
    let mut overlays = OverlayRenderer::new(&d3d.device).ok();
    let mut decoder: Option<H264Decoder> = None;
    let mut last_frame: Option<crate::video::DecodedFrame> = None;
    let mut scale_mode = overlay_state.prefs.scale;
    let mut pointer: Option<(f64, f64)> = None;

    let present_current = |d3d: &mut D3dContext,
                           sc: &IDXGISwapChain1,
                           overlays: &mut Option<OverlayRenderer>,
                           frame: Option<&crate::video::DecodedFrame>,
                           ov_state: &OverlayState,
                           w: u32,
                           h: u32,
                           dpi: f32,
                           mode: ScaleMode,
                           ptr_px: Option<(f64, f64)>| {
        let Ok(backbuf): Result<ID3D11Texture2D, _> = (unsafe { sc.GetBuffer(0) }) else {
            return;
        };
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        if unsafe { d3d.device.CreateRenderTargetView(&backbuf, None, Some(&mut rtv)) }.is_err() {
            return;
        }
        let Some(rtv) = rtv else { return };
        if let Some(f) = frame {
            let rc = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            let dest = compute_video_rect(mode, f.width, f.height, rc, (dpi as f64) / 96.0, ptr_px);
            let _ = d3d.render_frame(f, &rtv, w, h, dest);
        } else {
            unsafe {
                let clear = [0.05f32, 0.06, 0.09, 1.0];
                d3d.context.ClearRenderTargetView(&rtv, &clear);
            }
        }
        if let Some(ov) = overlays.as_mut() {
            let _ = ov.draw(&backbuf, w, h, dpi, ov_state);
        }
        unsafe {
            let _ = sc.Present(0, DXGI_PRESENT(0));
        }
    };

    while let Ok(cmd) = rx.recv() {
        match cmd {
            RenderCmd::Shutdown => break,
            RenderCmd::ResetDecoder { width: sw, height: sh } => {
                if let Some(dec) = decoder.as_mut() {
                    dec.flush();
                } else {
                    decoder = H264Decoder::new(Some(&d3d), sw, sh).ok();
                }
                last_frame = None;
            }
            RenderCmd::Decode(job) => {
                if decoder.is_none() {
                    decoder = H264Decoder::new(Some(&d3d), 1280, 720).ok();
                }
                let res = match decoder.as_mut() {
                    Some(dec) => dec.decode_job(&job.avcc, job.sps.as_deref(), job.pps.as_deref()),
                    None => Err("H.264 decoder unavailable".to_string()),
                };
                let finished_ms = epoch.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok(mut frames) => {
                        let hw = frames
                            .last()
                            .map(|f| f.hardware)
                            .unwrap_or_else(|| decoder.as_ref().is_some_and(|d| d.hardware));
                        if let Some(f) = frames.pop() {
                            last_frame = Some(f);
                            present_current(
                                &mut d3d,
                                &swapchain,
                                &mut overlays,
                                last_frame.as_ref(),
                                &overlay_state,
                                width,
                                height,
                                dpi,
                                scale_mode,
                                pointer,
                            );
                        }
                        let _ = session_tx.send(SessionCmd::FrameDecoded {
                            header: job.header,
                            submitted_ms: job.submitted_ms,
                            finished_ms,
                            ok: true,
                            hardware: hw,
                        });
                    }
                    Err(_) => {
                        let _ = session_tx.send(SessionCmd::FrameDecoded {
                            header: job.header,
                            submitted_ms: job.submitted_ms,
                            finished_ms,
                            ok: false,
                            hardware: false,
                        });
                    }
                }
            }
            RenderCmd::Resize {
                width: nw,
                height: nh,
                dpi: ndpi,
            } => {
                width = nw.max(1);
                height = nh.max(1);
                dpi = ndpi.max(96.0);
                unsafe {
                    d3d.context.OMSetRenderTargets(None, None);
                    let _ = swapchain.ResizeBuffers(
                        0,
                        width,
                        height,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0),
                    );
                }
                present_current(
                    &mut d3d,
                    &swapchain,
                    &mut overlays,
                    last_frame.as_ref(),
                    &overlay_state,
                    width,
                    height,
                    dpi,
                    scale_mode,
                    pointer,
                );
            }
            RenderCmd::UpdateOverlay(st) => {
                scale_mode = st.prefs.scale;
                overlay_state = st;
                present_current(
                    &mut d3d,
                    &swapchain,
                    &mut overlays,
                    last_frame.as_ref(),
                    &overlay_state,
                    width,
                    height,
                    dpi,
                    scale_mode,
                    pointer,
                );
            }
            RenderCmd::SetScaleMode { mode, pointer: p } => {
                scale_mode = mode;
                pointer = p;
                present_current(
                    &mut d3d,
                    &swapchain,
                    &mut overlays,
                    last_frame.as_ref(),
                    &overlay_state,
                    width,
                    height,
                    dpi,
                    scale_mode,
                    pointer,
                );
            }
            RenderCmd::HitTest {
                dip_x,
                dip_y,
                reply,
            } => {
                let hit = overlays.as_ref().and_then(|ov| ov.hit_test(dip_x, dip_y));
                let _ = reply.send(hit);
            }
            RenderCmd::Repaint => {
                present_current(
                    &mut d3d,
                    &swapchain,
                    &mut overlays,
                    last_frame.as_ref(),
                    &overlay_state,
                    width,
                    height,
                    dpi,
                    scale_mode,
                    pointer,
                );
            }
        }
    }

    if com_ok {
        unsafe { CoUninitialize() };
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session_task(
    addr: HostAddress,
    mut socks: Option<Socks5Config>,
    prefs: ViewerPrefs,
    epoch: Instant,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<SessionCmd>,
    ui_tx: mpsc::Sender<ViewerUiEvent>,
    render_tx: mpsc::Sender<RenderCmd>,
    hwnd_raw: isize,
    rt_handle: tokio::runtime::Handle,
) {
    let client_name = darpan_core::auth::default_client_name("Windows");
    // Universal 4:2:0 HW decode in v1; advertise multi-monitor capability.
    let mut engine = SessionEngine::new(client_name, vec!["monitors".to_string()]);
    let _ = engine.set_video_params(prefs.fps, prefs.quality, prefs.full_gpu);
    let _ = engine.set_audio(prefs.sound);
    let _ = engine.set_video_active(true, 0.0);

    let now_ms = || epoch.elapsed().as_secs_f64() * 1000.0;

    let mut ws_opt: Option<tokio_tungstenite::WebSocketStream<crate::net::TransportStream>> = None;
    let mut audio_sess: Option<AudioSession> = None;
    let mut reconnect_at: Option<tokio::time::Instant> = None;
    let mut next_tick: Option<tokio::time::Instant> = None;
    let mut stream_dims = (1280u32, 720u32);

    let wake_ui = || unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            WM_DARPAN_VIEWER_WAKE,
            WPARAM(0),
            LPARAM(0),
        );
    };

    loop {
        // Zero-idle invariant: only arm the 1 s session ticker while authenticated on a live socket.
        if engine.is_authenticated() && ws_opt.is_some() {
            if next_tick.is_none() {
                next_tick = Some(tokio::time::Instant::now() + Duration::from_secs(1));
            }
        } else {
            next_tick = None;
        }
        let reconn_sleep = async {
            match reconnect_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending::<()>().await,
            }
        };
        let tick_sleep = async {
            match next_tick {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending::<()>().await,
            }
        };

        let pending_actions: Option<Vec<Action>> = tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    SessionCmd::Connect { password, saved_key, socks: new_socks } => {
                        socks = new_socks;
                        Some(engine.connect(password, saved_key))
                    }
                    SessionCmd::Disconnect => {
                        let acts = engine.disconnect();
                        apply_session_actions(
                            acts,
                            &addr,
                            socks.as_ref(),
                            &mut engine,
                            &mut ws_opt,
                            &mut audio_sess,
                            &mut reconnect_at,
                            &mut stream_dims,
                            &ui_tx,
                            &render_tx,
                            hwnd_raw,
                            &rt_handle,
                            now_ms(),
                        ).await;
                        break;
                    }
                    SessionCmd::SendText(txt) => {
                        if let Some(ws) = ws_opt.as_mut() {
                            let _ = ws.send(Message::Text(txt.into())).await;
                        }
                        None
                    }
                    SessionCmd::SetVideoActive(active) => {
                        Some(engine.set_video_active(active, now_ms()))
                    }
                    SessionCmd::SetAudioWanted(wanted) => {
                        Some(engine.set_audio(wanted))
                    }
                    SessionCmd::ApplyConfig { fps, bitrate, full_gpu } => {
                        Some(engine.set_video_params(fps, bitrate, full_gpu))
                    }
                    SessionCmd::SelectMonitor(name) => {
                        Some(engine.select_monitor(&name))
                    }
                    SessionCmd::Sleep => {
                        Some(engine.sleep())
                    }
                    SessionCmd::ScreensSlept => {
                        engine.screens_slept();
                        None
                    }
                    SessionCmd::Wake => {
                        Some(engine.wake(now_ms()))
                    }
                    SessionCmd::FrameDecoded { header, submitted_ms, finished_ms, ok, hardware } => {
                        Some(engine.on_frame_decoded(header, submitted_ms, finished_ms, ok, hardware))
                    }
                }
            }
            _ = reconn_sleep => {
                reconnect_at = None;
                Some(engine.on_reconnect_timer())
            }
            _ = tick_sleep => {
                next_tick = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                let t = now_ms();
                let acts = engine.tick(t);
                if engine.is_authenticated() {
                    let stats = engine.take_stats(t);
                    let _ = ui_tx.send(ViewerUiEvent::Stats(stats));
                    wake_ui();
                }
                Some(acts)
            }
            ws_msg = async {
                match ws_opt.as_mut() {
                    Some(ws) => ws.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match ws_msg {
                    Some(Ok(Message::Text(txt))) => {
                        Some(engine.on_text(txt.as_bytes(), now_ms()))
                    }
                    Some(Ok(Message::Binary(bin))) => {
                        Some(engine.on_video_frame(&bin, now_ms()))
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if let Some(ws) = ws_opt.as_mut() {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        None
                    }
                    Some(Ok(Message::Pong(_))) => None,
                    Some(Ok(Message::Close(frame))) => {
                        ws_opt = None;
                        let code = frame.as_ref().map(|f| f.code.into());
                        let reason = frame
                            .as_ref()
                            .filter(|f| !f.reason.is_empty())
                            .map(|f| Failure::Unreachable(Some(f.reason.to_string())));
                        Some(engine.on_closed(code, reason))
                    }
                    Some(Err(e)) => {
                        ws_opt = None;
                        Some(engine.on_closed(None, Some(Failure::Unreachable(Some(e.to_string())))))
                    }
                    None => {
                        ws_opt = None;
                        Some(engine.on_closed(None, None))
                    }
                    _ => None,
                }
            }
        };

        if let Some(acts) = pending_actions {
            apply_session_actions(
                acts,
                &addr,
                socks.as_ref(),
                &mut engine,
                &mut ws_opt,
                &mut audio_sess,
                &mut reconnect_at,
                &mut stream_dims,
                &ui_tx,
                &render_tx,
                hwnd_raw,
                &rt_handle,
                now_ms(),
            )
            .await;
        }
    }
    if let Some(mut a) = audio_sess.take() {
        a.stop();
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_session_actions(
    actions: Vec<Action>,
    addr: &HostAddress,
    socks: Option<&Socks5Config>,
    engine: &mut SessionEngine,
    ws_opt: &mut Option<tokio_tungstenite::WebSocketStream<crate::net::TransportStream>>,
    audio_sess: &mut Option<AudioSession>,
    reconnect_at: &mut Option<tokio::time::Instant>,
    stream_dims: &mut (u32, u32),
    ui_tx: &mpsc::Sender<ViewerUiEvent>,
    render_tx: &mpsc::Sender<RenderCmd>,
    hwnd_raw: isize,
    rt_handle: &tokio::runtime::Handle,
    now_ms: f64,
) {
    let wake_ui = || unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            WM_DARPAN_VIEWER_WAKE,
            WPARAM(0),
            LPARAM(0),
        );
    };

    for act in actions {
        match act {
            Action::OpenSocket { .. } => {
                *reconnect_at = None;
                *ws_opt = None;
                match connect_websocket(&addr.websocket_url, socks).await {
                    Ok(ws) => {
                        *ws_opt = Some(ws);
                        engine.on_socket_open(now_ms);
                    }
                    Err(e) => {
                        let follow =
                            engine.on_closed(None, Some(Failure::Unreachable(Some(e))));
                        for f in follow {
                            match f {
                                Action::StateChanged(st) => {
                                    let _ = ui_tx.send(ViewerUiEvent::StateChanged(st));
                                    wake_ui();
                                }
                                Action::ScheduleReconnect { delay_ms } => {
                                    *reconnect_at = Some(
                                        tokio::time::Instant::now()
                                            + Duration::from_millis(delay_ms),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Action::CloseSocket => {
                if let Some(mut ws) = ws_opt.take() {
                    let _ = ws.close(None).await;
                }
            }
            Action::SendText(txt) => {
                if let Some(ws) = ws_opt.as_mut() {
                    let _ = ws.send(Message::Text(txt.into())).await;
                }
            }
            Action::DecodeVideo(job) => {
                let _ = render_tx.send(RenderCmd::Decode(job));
            }
            Action::ResetDecoder => {
                let _ = render_tx.send(RenderCmd::ResetDecoder {
                    width: stream_dims.0,
                    height: stream_dims.1,
                });
            }
            Action::AudioToken { token, .. } => {
                *audio_sess = Some(AudioSession::start(
                    rt_handle,
                    addr.audio_url.clone(),
                    token,
                    socks.cloned(),
                    false,
                ));
            }
            Action::CloseAudio => {
                if let Some(mut a) = audio_sess.take() {
                    a.stop();
                }
            }
            Action::StateChanged(st) => {
                let _ = ui_tx.send(ViewerUiEvent::StateChanged(st));
                wake_ui();
            }
            Action::Welcome(w) => {
                let _ = ui_tx.send(ViewerUiEvent::Welcome {
                    host_name: w.host_name,
                });
                wake_ui();
            }
            Action::Stream(s) => {
                *stream_dims = (s.width, s.height);
                let _ = ui_tx.send(ViewerUiEvent::Stream {
                    w: s.width,
                    h: s.height,
                });
                wake_ui();
            }
            Action::Screen(dm) => {
                *stream_dims = (dm.w, dm.h);
                let _ = ui_tx.send(ViewerUiEvent::Stream { w: dm.w, h: dm.h });
                wake_ui();
            }
            Action::Modes(m) => {
                let _ = ui_tx.send(ViewerUiEvent::Modes(m));
                wake_ui();
            }
            Action::Cursor(c) => {
                let _ = ui_tx.send(ViewerUiEvent::Cursor(c));
                wake_ui();
            }
            Action::Clipboard { text, initial } => {
                let _ = ui_tx.send(ViewerUiEvent::Clipboard { text, initial });
                wake_ui();
            }
            Action::Files(fa) => {
                let _ = ui_tx.send(ViewerUiEvent::Files(fa));
                wake_ui();
            }
            Action::Notice { text, error } => {
                let _ = ui_tx.send(ViewerUiEvent::Notice { text, error });
                wake_ui();
            }
            Action::Authenticated(k) => {
                let _ = ui_tx.send(ViewerUiEvent::Authenticated(k));
                wake_ui();
            }
            Action::ForgetKey => {
                let _ = ui_tx.send(ViewerUiEvent::ForgetKey);
                wake_ui();
            }
            Action::ScheduleReconnect { delay_ms } => {
                *reconnect_at =
                    Some(tokio::time::Instant::now() + Duration::from_millis(delay_ms));
            }
        }
    }
}

fn with_viewer<F, R>(hwnd: HWND, f: F) -> Option<R>
where
    F: FnOnce(&Rc<RefCell<SharedApp>>, &Rc<RefCell<ViewerController>>) -> R,
{
    APP.with(|cell| {
        let app = cell.borrow().as_ref()?.clone();
        let viewer = app.borrow().viewers.get(&(hwnd.0 as isize))?.clone();
        Some(f(&app, &viewer))
    })
}

fn drain_viewer_events(app: &Rc<RefCell<SharedApp>>, viewer_rc: &Rc<RefCell<ViewerController>>) {
    let events: Vec<ViewerUiEvent> = {
        let v = viewer_rc.borrow();
        let mut list = Vec::new();
        while let Ok(ev) = v.ui_rx.try_recv() {
            list.push(ev);
        }
        list
    };
    let dropped_files: Vec<Vec<PathBuf>> = {
        let v = viewer_rc.borrow();
        let mut list = Vec::new();
        while let Ok(p) = v.drop_rx.try_recv() {
            list.push(p);
        }
        list
    };

    let mut overlay_dirty = false;
    let mut connect_err: Option<(String, String, u32)> = None;
    let mut files_to_open: Option<(String, String, FilesAccess)> = None;

    {
        let mut v = viewer_rc.borrow_mut();
        for ev in events {
            match ev {
                ViewerUiEvent::StateChanged(st) => {
                    v.session_state = st.clone();
                    match &st {
                        State::Connected => {
                            v.overlay_state.connected = true;
                            v.overlay_state.reconnecting_label = None;
                            let _ = v
                                .session_tx
                                .send(SessionCmd::SetVideoActive(!v.is_hidden() && !v.paused_inactive));
                            if !v.window_active {
                                schedule_inactive_pause(v.hwnd, &v);
                            }
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            app.borrow_mut().settings.touch_connected(&v.origin, now);
                            let _ = v.session_tx.send(SessionCmd::SendText(Msg::MODES.to_string()));
                            if let Some(mon) = v.prefs.monitor.clone() {
                                let _ = v.session_tx.send(SessionCmd::SelectMonitor(mon));
                            }
                            // Close Connect dialog cleanly once viewer connects to free WebView2 memory.
                            if let Some(ch) = app.borrow().connect_hwnd {
                                unsafe {
                                    let _ = PostMessageW(Some(ch), WM_CLOSE, WPARAM(0), LPARAM(0));
                                }
                            }
                        }
                        State::Reconnecting { restarting } => {
                            v.overlay_state.connected = false;
                            clear_inactive_pause(v.hwnd, &mut v, false);
                            v.overlay_state.reconnecting_label = Some(if *restarting {
                                "Remote computer is restarting Darpan…".to_string()
                            } else {
                                "Reconnecting…".to_string()
                            });
                        }
                        State::Failed(fail) => {
                            v.overlay_state.connected = false;
                            clear_inactive_pause(v.hwnd, &mut v, false);
                            let msg = failure_message(fail);
                            let retry = fail.retry_after().unwrap_or(0);
                            v.overlay_state.toast = Some((msg.clone(), true));
                            connect_err = Some((v.origin.clone(), msg, retry));
                        }
                        State::Connecting => {
                            v.overlay_state.connected = false;
                            clear_inactive_pause(v.hwnd, &mut v, false);
                            v.overlay_state.reconnecting_label = Some("Connecting…".to_string());
                        }
                        State::Idle => {
                            v.overlay_state.connected = false;
                            clear_inactive_pause(v.hwnd, &mut v, false);
                        }
                    }
                    overlay_dirty = true;
                }
                ViewerUiEvent::Welcome { host_name } => {
                    if let Some(name) = host_name {
                        v.host_short_name = name.clone();
                        let title = app.borrow().settings.computer_title(&v.origin, &name);
                        v.overlay_state.title = title.clone();
                        let w_title: Vec<u16> = format!("{title} — Darpan")
                            .encode_utf16()
                            .chain(std::iter::once(0))
                            .collect();
                        unsafe {
                            let _ = SetWindowTextW(v.hwnd, PCWSTR(w_title.as_ptr()));
                        }
                        overlay_dirty = true;
                    }
                }
                ViewerUiEvent::Stream { w, h } => {
                    v.stream_w = w;
                    v.stream_h = h;
                }
                ViewerUiEvent::Modes(m) => {
                    v.overlay_state.modes = Some(m);
                    overlay_dirty = true;
                }
                ViewerUiEvent::Cursor(cu) => {
                    if cu.id <= 0 {
                        v.cursors.set_hidden(true);
                    } else if let Some(png) = cu.png {
                        v.cursors.put_png(cu.id as u64, cu.hot_x, cu.hot_y, &png);
                    } else {
                        v.cursors.select_cached(cu.id as u64);
                    }
                }
                ViewerUiEvent::Clipboard { text, initial } => {
                    if !initial {
                        let hwnd = v.hwnd;
                        v.clipboard.apply_remote(hwnd, &text);
                    }
                }
                ViewerUiEvent::Files(access) => {
                    v.files_access = Some(access.clone());
                    let open_dialog = v.open_files_on_access;
                    v.open_files_on_access = false;
                    let queued: Vec<Vec<PathBuf>> = v.pending_drops.drain(..).collect();
                    for batch in queued {
                        spawn_drop_upload(app, &v.origin, access.clone(), batch);
                    }
                    if open_dialog {
                        files_to_open = Some((v.origin.clone(), v.host_short_name.clone(), access));
                    }
                }
                ViewerUiEvent::Stats(stats) => {
                    v.overlay_state.stats = Some(stats);
                    if v.prefs.show_stats || v.overlay_state.popover == PopoverKind::Display {
                        overlay_dirty = true;
                    }
                }
                ViewerUiEvent::Notice { text, error } => {
                    v.overlay_state.toast = Some((text, error));
                    overlay_dirty = true;
                }
                ViewerUiEvent::Authenticated(key) => {
                    if v.remember_key {
                        let _ = credentials::save_key(&v.origin, &key);
                    }
                }
                ViewerUiEvent::ForgetKey => {
                    let _ = credentials::delete_key(&v.origin);
                }
            }
        }

        if overlay_dirty {
            let _ = v
                .render_tx
                .send(RenderCmd::UpdateOverlay(v.overlay_state.clone()));
        }

        // Upload any files dragged from Explorer onto the viewer directly to remote inbox.
        for batch in dropped_files {
            if let Some(access) = v.files_access.clone() {
                spawn_drop_upload(app, &v.origin, access, batch);
            } else {
                v.pending_drops.push(batch);
                let _ = v.session_tx.send(SessionCmd::SendText(Msg::FS.to_string()));
            }
        }
    }

    if let Some((origin, message, retry_after)) = connect_err {
        let _ = open_connect_window(app);
        let tx = app.borrow().app_tx.clone();
        let _ = tx.send(AppWakeMsg::ConnectError {
            origin,
            message,
            retry_after,
        });
        if let Some(ch) = app.borrow().connect_hwnd {
            unsafe {
                let _ = PostMessageW(Some(ch), WM_DARPAN_APP_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    if let Some((origin, host_name, access)) = files_to_open {
        let _ = open_files_window(app, origin, host_name, access);
    }
}

fn spawn_drop_upload(
    app: &Rc<RefCell<SharedApp>>,
    origin: &str,
    access: FilesAccess,
    batch: Vec<PathBuf>,
) {
    let origin = origin.to_string();
    let (socks, client, rt) = {
        let a = app.borrow();
        let socks = if a.settings.network == NetworkMode::Tailnet {
            a.tailnet.socks_config()
        } else {
            None
        };
        (socks, a.http.clone(), a.rt.handle().clone())
    };
    std::thread::spawn(move || {
        let mut rfs = HttpRemoteFs {
            origin,
            token: access.token,
            socks,
            client,
            rt,
            cancel: None,
        };
        let mut xfers = Transfers::new();
        xfers.enqueue_send(&batch, &access.inbox);
        xfers.run_all(&mut rfs, |_, _| (Conflict::KeepBoth, true));
    });
}

fn failure_message(f: &Failure) -> String {
    match f {
        Failure::WrongPassword { .. } => "That password didn't work.".to_string(),
        Failure::SavedKeyExpired => "The saved password expired. Enter the new password.".to_string(),
        Failure::PasswordChanged => "The password on the Linux computer changed.".to_string(),
        Failure::NeedPassword => "Enter the password to connect.".to_string(),
        Failure::Locked { .. } => "Too many wrong passwords.".to_string(),
        Failure::NoPassword => "Set a password in Darpan on the Linux computer first.".to_string(),
        Failure::Busy => "Another session is already using this slot.".to_string(),
        Failure::Kicked(Some(r)) => format!("Disconnected: {r}"),
        Failure::Kicked(None) => "Disconnected by host.".to_string(),
        Failure::Unreachable(Some(e)) | Failure::Tls(e) | Failure::ProtocolError(e) => e.clone(),
        Failure::Unreachable(None) => "Couldn't reach the remote computer.".to_string(),
        Failure::Offline => "This PC appears to be offline.".to_string(),
        Failure::Denied => "Connection denied by host.".to_string(),
    }
}

fn handle_overlay_action(
    app: &Rc<RefCell<SharedApp>>,
    viewer_rc: &Rc<RefCell<ViewerController>>,
    action: OverlayAction,
) {
    let mut should_close = false;
    {
        let mut v = viewer_rc.borrow_mut();
        match action {
            OverlayAction::ToggleDisplay => {
                v.overlay_state.popover = if v.overlay_state.popover == PopoverKind::Display {
                    PopoverKind::None
                } else {
                    let _ = v.session_tx.send(SessionCmd::SendText(Msg::MODES.to_string()));
                    PopoverKind::Display
                };
            }
            OverlayAction::ToggleKeys => {
                v.overlay_state.popover = if v.overlay_state.popover == PopoverKind::Keys {
                    PopoverKind::None
                } else {
                    PopoverKind::Keys
                };
            }
            OverlayAction::OpenFiles => {
                v.overlay_state.popover = PopoverKind::None;
                v.open_files_on_access = true;
                let _ = v.session_tx.send(SessionCmd::SendText(Msg::FS.to_string()));
            }
            OverlayAction::ToggleSound => {
                v.prefs.sound = !v.prefs.sound;
                v.overlay_state.prefs = v.prefs.clone();
                let _ = v.session_tx.send(SessionCmd::SetAudioWanted(v.prefs.sound));
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
            }
            OverlayAction::ToggleStats => {
                v.prefs.show_stats = !v.prefs.show_stats;
                v.overlay_state.prefs = v.prefs.clone();
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
            }
            OverlayAction::Disconnect => {
                let _ = v.session_tx.send(SessionCmd::Disconnect);
                should_close = true;
            }
            OverlayAction::FitThisWindow => {
                send_fit_for_window(&mut v, None);
            }
            OverlayAction::SetFitScale(scale) => {
                let backing = (v.dpi as f64) / 96.0;
                v.prefs.remember_fit_scale(backing, scale);
                v.overlay_state.prefs = v.prefs.clone();
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
                send_fit_for_window(&mut v, Some(scale));
            }
            OverlayAction::SetScaleMode(mode) => {
                v.prefs.scale = mode;
                v.overlay_state.prefs = v.prefs.clone();
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
                let _ = v.render_tx.send(RenderCmd::SetScaleMode {
                    mode,
                    pointer: v.pointer_px,
                });
            }
            OverlayAction::SelectMonitor(mon) => {
                v.prefs.monitor = Some(mon.clone());
                v.overlay_state.prefs = v.prefs.clone();
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
                let _ = v.session_tx.send(SessionCmd::SelectMonitor(mon));
            }
            OverlayAction::SetQuality(q) => {
                v.prefs.quality = q;
                v.overlay_state.prefs = v.prefs.clone();
                let _ = v.session_tx.send(SessionCmd::ApplyConfig {
                    fps: v.prefs.fps,
                    bitrate: v.prefs.quality,
                    full_gpu: v.prefs.full_gpu,
                });
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
            }
            OverlayAction::SetFps(fps) => {
                v.prefs.fps = fps;
                v.overlay_state.prefs = v.prefs.clone();
                let _ = v.session_tx.send(SessionCmd::ApplyConfig {
                    fps: v.prefs.fps,
                    bitrate: v.prefs.quality,
                    full_gpu: v.prefs.full_gpu,
                });
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
            }
            OverlayAction::ToggleFullGpu => {
                v.prefs.full_gpu = !v.prefs.full_gpu;
                v.overlay_state.prefs = v.prefs.clone();
                let _ = v.session_tx.send(SessionCmd::ApplyConfig {
                    fps: v.prefs.fps,
                    bitrate: v.prefs.quality,
                    full_gpu: v.prefs.full_gpu,
                });
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
            }
            OverlayAction::TogglePauseWhenInactive => {
                v.prefs.pause_when_inactive = !v.prefs.pause_when_inactive;
                v.overlay_state.prefs = v.prefs.clone();
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
                let hwnd = v.hwnd;
                if !v.prefs.pause_when_inactive {
                    clear_inactive_pause(hwnd, &mut v, true);
                } else if !v.window_active {
                    schedule_inactive_pause(hwnd, &v);
                }
            }
            OverlayAction::ResumeFromInactive => {
                let hwnd = v.hwnd;
                v.window_active = true;
                clear_inactive_pause(hwnd, &mut v, true);
            }
            OverlayAction::ToggleCaptureSystemKeys => {
                v.prefs.capture_system_keys = !v.prefs.capture_system_keys;
                let hwnd = v.hwnd;
                let enabled = v.prefs.capture_system_keys;
                v.sys_hook.set_enabled(hwnd, enabled);
                v.overlay_state.prefs = v.prefs.clone();
                app.borrow_mut().settings.set_viewer_prefs(&v.origin, v.prefs.clone());
            }
            OverlayAction::SendShortcut(codes) => {
                v.overlay_state.popover = PopoverKind::None;
                for ev in KeyboardTracker::combo(codes) {
                    let _ = v
                        .session_tx
                        .send(SessionCmd::SendText(Msg::key(ev.code, ev.down, false)));
                }
            }
        }
        let _ = v
            .render_tx
            .send(RenderCmd::UpdateOverlay(v.overlay_state.clone()));
    }
    if should_close {
        let hwnd = viewer_rc.borrow().hwnd;
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn clear_inactive_pause(hwnd: HWND, v: &mut ViewerController, resume: bool) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_INACTIVE_PAUSE);
    }
    let was_paused = v.paused_inactive;
    v.paused_inactive = false;
    v.overlay_state.paused_inactive = false;
    if !resume {
        v.swallow_resume_until = None;
        v.swallow_resume_button = None;
    }
    if was_paused {
        let _ = v
            .render_tx
            .send(RenderCmd::UpdateOverlay(v.overlay_state.clone()));
        if !v.is_hidden() && (resume || !v.overlay_state.connected) {
            // Keep engine's want_video aligned across focus resume and reconnects.
            let _ = v.session_tx.send(SessionCmd::SetVideoActive(true));
        }
    }
}

fn schedule_inactive_pause(hwnd: HWND, v: &ViewerController) {
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_INACTIVE_PAUSE);
    }
    if v.prefs.pause_when_inactive
        && v.overlay_state.connected
        && !v.window_active
        && !v.is_hidden()
        && !v.paused_inactive
    {
        unsafe {
            let _ = SetTimer(Some(hwnd), TIMER_INACTIVE_PAUSE, INACTIVE_PAUSE_MS, None);
        }
    }
}

fn resume_if_unhidden(hwnd: HWND, vb: &mut ViewerController) {
    if vb.is_hidden() {
        return;
    }
    if vb.window_active {
        clear_inactive_pause(hwnd, vb, false);
    }
    if !vb.paused_inactive {
        let _ = vb.session_tx.send(SessionCmd::SetVideoActive(true));
        if !vb.window_active {
            schedule_inactive_pause(hwnd, vb);
        }
    }
}

fn send_fit_for_window(v: &mut ViewerController, explicit_scale: Option<u16>) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(v.hwnd, &mut rc);
    }
    let w = (rc.right - rc.left).max(0) as f64;
    let h = (rc.bottom - rc.top).max(0) as f64;
    let backing = (v.dpi as f64) / 96.0;
    let offered = v
        .overlay_state
        .modes
        .as_ref()
        .filter(|m| !m.fit_scales.is_empty())
        .map(|m| m.fit_scales.as_slice())
        .unwrap_or(&Fit::STANDARD_SCALES);
    let scale = explicit_scale
        .or_else(|| v.prefs.fit_scale_for(backing, offered))
        .unwrap_or(100);
    if let Some(fit) = Fit::request(w, h, scale) {
        if v.last_fit_sent != Some(fit) {
            v.last_fit_sent = Some(fit);
            let _ = v.session_tx.send(SessionCmd::SendText(Msg::res_fit(fit)));
        }
    }
}

fn client_to_stream(v: &ViewerController, px: f64, py: f64) -> (u32, u32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(v.hwnd, &mut rc);
    }
    let rect = compute_video_rect(
        v.prefs.scale,
        v.stream_w,
        v.stream_h,
        rc,
        (v.dpi as f64) / 96.0,
        v.pointer_px,
    );
    VideoGeometry::stream_point(Point2D::new(px, py), rect, v.stream_w, v.stream_h)
}

unsafe extern "system" fn viewer_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    match msg {
        WM_DARPAN_VIEWER_WAKE => {
            with_viewer(hwnd, |app, v| drain_viewer_events(app, v));
            return LRESULT(0);
        }
        WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            with_viewer(hwnd, |_, v| {
                let _ = v.borrow().render_tx.send(RenderCmd::Repaint);
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let kind = wparam.0 as u32;
            let nw = (lparam.0 & 0xFFFF) as u32;
            let nh = ((lparam.0 >> 16) & 0xFFFF) as u32;
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                if kind == SIZE_MINIMIZED {
                    vb.is_minimized = true;
                    let _ = KillTimer(Some(hwnd), TIMER_INACTIVE_PAUSE);
                    let _ = vb.session_tx.send(SessionCmd::SetVideoActive(false));
                } else if nw > 0 && nh > 0 {
                    vb.is_minimized = false;
                    resume_if_unhidden(hwnd, &mut vb);
                    let _ = vb.render_tx.send(RenderCmd::Resize {
                        width: nw,
                        height: nh,
                        dpi: vb.dpi,
                    });
                    if vb
                        .overlay_state
                        .modes
                        .as_ref()
                        .and_then(|m| m.fitted)
                        .is_some()
                    {
                        let _ = SetTimer(Some(hwnd), TIMER_FIT_DEBOUNCE, 250, None);
                    }
                }
            });
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as f32;
            let suggested = *(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                vb.dpi = new_dpi.max(96.0);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let _ = vb.render_tx.send(RenderCmd::Resize {
                    width: (rc.right - rc.left).max(1) as u32,
                    height: (rc.bottom - rc.top).max(1) as u32,
                    dpi: vb.dpi,
                });
                let _ = SetTimer(Some(hwnd), TIMER_FIT_DEBOUNCE, 200, None);
            });
            return LRESULT(0);
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_TOOLBAR_HIDE => {
                    let _ = KillTimer(Some(hwnd), TIMER_TOOLBAR_HIDE);
                    with_viewer(hwnd, |_, v| {
                        let mut vb = v.borrow_mut();
                        if vb.overlay_state.popover == PopoverKind::None
                            && vb.overlay_state.toolbar_visible
                        {
                            vb.overlay_state.toolbar_visible = false;
                            let _ = vb
                                .render_tx
                                .send(RenderCmd::UpdateOverlay(vb.overlay_state.clone()));
                        }
                    });
                }
                TIMER_FIT_DEBOUNCE => {
                    let _ = KillTimer(Some(hwnd), TIMER_FIT_DEBOUNCE);
                    with_viewer(hwnd, |_, v| {
                        let mut vb = v.borrow_mut();
                        if vb
                            .overlay_state
                            .modes
                            .as_ref()
                            .and_then(|m| m.fitted)
                            .is_some()
                        {
                            send_fit_for_window(&mut vb, None);
                        }
                    });
                }
                TIMER_INACTIVE_PAUSE => {
                    let _ = KillTimer(Some(hwnd), TIMER_INACTIVE_PAUSE);
                    with_viewer(hwnd, |_, v| {
                        let mut vb = v.borrow_mut();
                        if vb.prefs.pause_when_inactive
                            && vb.overlay_state.connected
                            && !vb.window_active
                            && !vb.is_hidden()
                            && !vb.paused_inactive
                        {
                            vb.paused_inactive = true;
                            vb.overlay_state.paused_inactive = true;
                            let _ = vb.session_tx.send(SessionCmd::SetVideoActive(false));
                            let _ = vb
                                .render_tx
                                .send(RenderCmd::UpdateOverlay(vb.overlay_state.clone()));
                        }
                    });
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_WTSSESSION_CHANGE => {
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                match wparam.0 as u32 {
                    WTS_SESSION_LOCK => {
                        vb.session_locked = true;
                        let _ = KillTimer(Some(hwnd), TIMER_INACTIVE_PAUSE);
                        let _ = vb.session_tx.send(SessionCmd::SetVideoActive(false));
                    }
                    WTS_SESSION_UNLOCK => {
                        vb.session_locked = false;
                        resume_if_unhidden(hwnd, &mut vb);
                    }
                    _ => {}
                }
            });
            return LRESULT(0);
        }
        WM_POWERBROADCAST => {
            with_viewer(hwnd, |_, v| {
                match wparam.0 as u32 {
                    PBT_APMSUSPEND => {
                        let _ = v.borrow().session_tx.send(SessionCmd::Sleep);
                    }
                    PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                        let _ = v.borrow().session_tx.send(SessionCmd::Wake);
                    }
                    PBT_POWERSETTINGCHANGE if lparam.0 != 0 => {
                        let ps = &*(lparam.0 as *const POWERBROADCAST_SETTING);
                        if ps.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && ps.DataLength >= 4 {
                            let state = *(ps.Data.as_ptr() as *const u32);
                            let mut vb = v.borrow_mut();
                            if state == 0 {
                                vb.display_off = true;
                                let _ = KillTimer(Some(hwnd), TIMER_INACTIVE_PAUSE);
                                let _ = vb.session_tx.send(SessionCmd::ScreensSlept);
                                let _ = vb.session_tx.send(SessionCmd::SetVideoActive(false));
                            } else {
                                vb.display_off = false;
                                let _ = vb.session_tx.send(SessionCmd::Wake);
                                resume_if_unhidden(hwnd, &mut vb);
                            }
                        }
                    }
                    _ => {}
                }
            });
            return LRESULT(1);
        }
        WM_CLIPBOARDUPDATE => {
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                if vb.overlay_state.connected {
                    if let Some(txt) = vb.clipboard.on_local_update(hwnd) {
                        let _ = vb.session_tx.send(SessionCmd::SendText(Msg::clip(&txt)));
                    }
                }
            });
            return LRESULT(0);
        }
        WM_ACTIVATE => {
            let loword = (wparam.0 & 0xFFFF) as u32;
            let hiword = ((wparam.0 >> 16) & 0xFFFF) as u32;
            let active = loword != 0 && hiword == 0;
            let click_active = loword == 2 && hiword == 0; // WA_CLICKACTIVE
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                vb.window_active = active;
                let want_hook = active && vb.prefs.capture_system_keys;
                vb.sys_hook.set_enabled(hwnd, want_hook);
                if active {
                    let was_paused = vb.paused_inactive;
                    clear_inactive_pause(hwnd, &mut vb, true);
                    if click_active && was_paused {
                        // Win32 delivers WM_ACTIVATE(WA_CLICKACTIVE) before WM_*BUTTONDOWN;
                        // swallow the activating click so it never hits the blurred desktop.
                        vb.swallow_resume_until = Some(Instant::now() + Duration::from_millis(250));
                        vb.swallow_resume_button = None;
                    }
                } else {
                    vb.swallow_resume_until = None;
                    vb.swallow_resume_button = None;
                    schedule_inactive_pause(hwnd, &vb);
                }
            });
        }
        WM_KILLFOCUS => {
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                vb.sys_hook.set_enabled(hwnd, false);
                if vb.keyboard.reset() {
                    let _ = vb.session_tx.send(SessionCmd::SendText(Msg::REL.to_string()));
                }
            });
            return LRESULT(0);
        }
        WM_DARPAN_ESCAPE_CAPTURE => {
            with_viewer(hwnd, |app, v| {
                let mut vb = v.borrow_mut();
                vb.prefs.capture_system_keys = false;
                vb.sys_hook.set_enabled(hwnd, false);
                vb.overlay_state.prefs = vb.prefs.clone();
                vb.overlay_state.toast = Some(("Windows key capture released".to_string(), false));
                app.borrow_mut().settings.set_viewer_prefs(&vb.origin, vb.prefs.clone());
                let _ = vb
                    .render_tx
                    .send(RenderCmd::UpdateOverlay(vb.overlay_state.clone()));
            });
            return LRESULT(0);
        }
        WM_DARPAN_HOOK_KEY => {
            let packed = wparam.0;
            let scancode = (packed & 0xFFFF) as u16;
            let extended = (packed & (1 << 16)) != 0;
            let down = (packed & (1 << 17)) != 0;
            let ts = lparam.0 as u32;
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                let events = vb.keyboard.process(darpan_core::input::RawKeyInput {
                    scancode,
                    extended,
                    extended_e1: false,
                    down,
                    timestamp_ms: ts,
                });
                for ev in events {
                    let _ = vb
                        .session_tx
                        .send(SessionCmd::SendText(Msg::key(ev.code, ev.down, false)));
                }
            });
            return LRESULT(0);
        }
        WM_INPUT => {
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                let ts = windows::Win32::System::SystemInformation::GetTickCount();
                let events = handle_raw_input(lparam, &mut vb.keyboard, ts);
                for ev in events {
                    let _ = vb
                        .session_tx
                        .send(SessionCmd::SendText(Msg::key(ev.code, ev.down, false)));
                }
            });
            return LRESULT(0);
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            // Raw Input handles physical scancodes; only fall back to WM_KEY* when Raw Input failed.
            // Returning 0 suppresses default Windows Alt-menu focus/beep while focused.
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                if !vb.raw_keyboard {
                    let ts = windows::Win32::System::SystemInformation::GetTickCount();
                    let events = handle_wm_key(msg, lparam, &mut vb.keyboard, ts);
                    for ev in events {
                        let _ = vb
                            .session_tx
                            .send(SessionCmd::SendText(Msg::key(ev.code, ev.down, false)));
                    }
                }
            });
            return LRESULT(0);
        }
        WM_IME_COMPOSITION => {
            if let Some(txt) = extract_ime_result(hwnd, lparam) {
                with_viewer(hwnd, |_, v| {
                    let _ = v
                        .borrow()
                        .session_tx
                        .send(SessionCmd::SendText(Msg::txt(&txt)));
                });
                return LRESULT(0);
            }
        }
        WM_CHAR => {
            // Forward composed non-ASCII Unicode characters (dead keys / IME fallback).
            if let Some(ch) = char::from_u32(wparam.0 as u32) {
                if !ch.is_ascii() && !ch.is_control() {
                    let s = ch.to_string();
                    with_viewer(hwnd, |_, v| {
                        let _ = v
                            .borrow()
                            .session_tx
                            .send(SessionCmd::SendText(Msg::txt(&s)));
                    });
                    return LRESULT(0);
                }
            }
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as f64;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f64;
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                vb.pointer_px = Some((x, y));
                let scale = (vb.dpi as f64) / 96.0;
                let dip_y = y / scale;
                if dip_y < 48.0 {
                    if !vb.overlay_state.toolbar_visible {
                        vb.overlay_state.toolbar_visible = true;
                        let _ = vb
                            .render_tx
                            .send(RenderCmd::UpdateOverlay(vb.overlay_state.clone()));
                    }
                    let _ = SetTimer(Some(hwnd), TIMER_TOOLBAR_HIDE, 2500, None);
                }
                if vb.prefs.scale == ScaleMode::Actual {
                    let _ = vb.render_tx.send(RenderCmd::SetScaleMode {
                        mode: ScaleMode::Actual,
                        pointer: Some((x, y)),
                    });
                }
                let (sx, sy) = client_to_stream(&vb, x, y);
                let _ = vb.session_tx.send(SessionCmd::SendText(Msg::mm(sx, sy)));
            });
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as f64;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f64;
            let down = matches!(
                msg,
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
            );

            // Check Direct2D overlay hit targets on left click down so HUD clicks never leak to Linux.
            if msg == WM_LBUTTONDOWN {
                let hit = with_viewer(hwnd, |_, v| {
                    let vb = v.borrow();
                    let scale = vb.dpi / 96.0;
                    let (tx, rx) = mpsc::channel();
                    let _ = vb.render_tx.send(RenderCmd::HitTest {
                        dip_x: (x as f32) / scale,
                        dip_y: (y as f32) / scale,
                        reply: tx,
                    });
                    rx.recv_timeout(Duration::from_millis(50)).ok().flatten()
                })
                .flatten();

                if let Some(action) = hit {
                    let is_resume = matches!(action, OverlayAction::ResumeFromInactive);
                    with_viewer(hwnd, |app, v| {
                        {
                            let mut vb = v.borrow_mut();
                            vb.swallow_resume_until = None;
                            vb.swallow_resume_button = if is_resume {
                                Some(MouseButton::Left)
                            } else {
                                None
                            };
                        }
                        handle_overlay_action(app, v, action);
                    });
                    return LRESULT(0);
                }
                // Clicking outside open popover dismisses it cleanly.
                with_viewer(hwnd, |_, v| {
                    let mut vb = v.borrow_mut();
                    if vb.overlay_state.popover != PopoverKind::None {
                        vb.overlay_state.popover = PopoverKind::None;
                        let _ = vb
                            .render_tx
                            .send(RenderCmd::UpdateOverlay(vb.overlay_state.clone()));
                    }
                });
            }

            let btn = match msg {
                WM_LBUTTONDOWN | WM_LBUTTONUP => Some(MouseButton::Left),
                WM_MBUTTONDOWN | WM_MBUTTONUP => Some(MouseButton::Middle),
                WM_RBUTTONDOWN | WM_RBUTTONUP => Some(MouseButton::Right),
                WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    MouseButton::from_win32_xbutton(((wparam.0 >> 16) & 0xFFFF) as u16)
                }
                _ => None,
            };
            if let Some(b) = btn {
                let swallowed = with_viewer(hwnd, |_, v| {
                    let mut vb = v.borrow_mut();
                    if down {
                        if let Some(until) = vb.swallow_resume_until.take() {
                            if Instant::now() <= until {
                                vb.swallow_resume_button = Some(b);
                                return true;
                            }
                        }
                    } else if vb.swallow_resume_button == Some(b) {
                        vb.swallow_resume_button = None;
                        return true;
                    }
                    false
                })
                .unwrap_or(false);
                if swallowed {
                    return LRESULT(0);
                }
                with_viewer(hwnd, |_, v| {
                    let vb = v.borrow();
                    let (sx, sy) = client_to_stream(&vb, x, y);
                    let _ = vb.session_tx.send(SessionCmd::SendText(Msg::mb(
                        b.protocol_id(),
                        down,
                        Some((sx, sy)),
                    )));
                });
            }
            return LRESULT(0);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f64;
            let (dx_in, dy_in) = if msg == WM_MOUSEHWHEEL {
                (delta, 0.0)
            } else {
                (0.0, delta)
            };
            with_viewer(hwnd, |_, v| {
                let mut vb = v.borrow_mut();
                if let Some((dx, dy)) = vb.wheel.add_win32(dx_in, dy_in) {
                    let _ = vb.session_tx.send(SessionCmd::SendText(Msg::wh(dx, dy)));
                }
            });
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let hit_client = (lparam.0 & 0xFFFF) as u32 == 1; // HTCLIENT
            if hit_client {
                let handled = with_viewer(hwnd, |_, v| {
                    let vb = v.borrow();
                    if vb.cursors.is_hidden() {
                        SetCursor(None);
                        true
                    } else if let Some(hcur) = vb.cursors.current() {
                        SetCursor(Some(hcur));
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
                if handled {
                    return LRESULT(1);
                }
            }
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            ClipboardSync::detach(hwnd);
            FileDropTarget::revoke(hwnd);
            let _ = WTSUnRegisterSessionNotification(hwnd);

            let reopen_or_quit = APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    if let Some(v_rc) = app.borrow_mut().viewers.remove(&(hwnd.0 as isize)) {
                        let mut vb = v_rc.borrow_mut();
                        vb.sys_hook.set_enabled(hwnd, false);
                        if let Some(pn) = vb.power_notify.take() {
                            let _ = UnregisterPowerSettingNotification(pn);
                        }
                        let _ = vb.session_tx.send(SessionCmd::Disconnect);
                        let _ = vb.render_tx.send(RenderCmd::Shutdown);
                        if let Some(th) = vb.render_thread.take() {
                            let _ = th.join();
                        }
                        vb.drop_target = None;
                    }
                    let a = app.borrow();
                    a.viewers.is_empty() && a.connect_hwnd.is_none() && a.files_windows.is_empty()
                } else {
                    true
                }
            });
            if reopen_or_quit {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

// ============================================================================
// Dual-pane Files window (on-demand WebView2 + Windows 11 Mica + /fs/*)
// ============================================================================

enum FilesWorkerEvent {
    RemoteListed(darpan_core::files::Listing),
    Snapshot(Vec<darpan_core::files::TransferItem>),
    AskConflict {
        transfer_id: u64,
        name: String,
        dest_path: String,
        reply: mpsc::Sender<Conflict>,
    },
    Done,
}

struct FilesController {
    origin: String,
    host_name: String,
    access: FilesAccess,
    wv: Option<WebViewHost>,
    local_path: PathBuf,
    remote_path: String,
    local_entries: Vec<Value>,
    remote_entries: Vec<FileEntry>,
    transfer_items: Vec<darpan_core::files::TransferItem>,
    ipc_rx: mpsc::Receiver<String>,
    worker_tx: mpsc::Sender<FilesWorkerEvent>,
    worker_rx: mpsc::Receiver<FilesWorkerEvent>,
    pending_conflict: Option<(u64, mpsc::Sender<Conflict>)>,
    cancel_flags: HashMap<u64, Arc<AtomicBool>>,
    next_transfer_id: u64,
}

fn open_files_window(
    app: &Rc<RefCell<SharedApp>>,
    origin: String,
    host_name: String,
    access: FilesAccess,
) -> Result<(), String> {
    let hinstance = app.borrow().hinstance;
    let title_w: Vec<u16> = format!("Files — {host_name} — Darpan")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            CLASS_FILES,
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            920,
            640,
            None,
            None,
            Some(hinstance),
            None,
        )
    }
    .map_err(|e| format!("CreateWindowExW(Files): {e}"))?;

    let dark = detect_windows_theme() == "dark";
    apply_mica_backdrop(hwnd, dark);

    let hwnd_raw = hwnd.0 as isize;
    let (ipc_tx, ipc_rx) = mpsc::channel();
    let wv = match WebViewHost::create(hwnd, &files_html(), move |json| {
        let _ = ipc_tx.send(json);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut _)),
                WM_DARPAN_FILES_WAKE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }) {
        Ok(host) => Some(host),
        Err(_) => {
            show_missing_webview2_notice(hwnd);
            None
        }
    };

    let local_home = std::env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("C:\\"));
    let remote_path = access.home.clone();
    let local_entries = read_local_entries(&local_home);
    let (worker_tx, worker_rx) = mpsc::channel();

    let ctrl = Rc::new(RefCell::new(FilesController {
        origin,
        host_name,
        access,
        wv,
        local_path: local_home,
        remote_path,
        local_entries,
        remote_entries: Vec::new(),
        transfer_items: Vec::new(),
        ipc_rx,
        worker_tx,
        worker_rx,
        pending_conflict: None,
        cancel_flags: HashMap::new(),
        next_transfer_id: 1,
    }));

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, hwnd.0 as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
    }

    app.borrow_mut().files_windows.insert(hwnd.0 as isize, ctrl);
    refresh_remote_files(app, hwnd);
    Ok(())
}

fn read_local_entries(dir: &Path) -> Vec<Value> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if let Ok(meta) = ent.metadata() {
            let kind = if meta.is_dir() {
                "d"
            } else if meta.is_file() {
                "f"
            } else {
                "o"
            };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(json!({
                "name": name,
                "kind": kind,
                "size": if meta.is_file() { meta.len() } else { 0 },
                "modified": modified,
            }));
        }
    }
    out
}

fn push_files_state(ctrl: &FilesController) {
    let Some(wv) = ctrl.wv.as_ref() else {
        return;
    };
    let remote_entries: Vec<Value> = ctrl
        .remote_entries
        .iter()
        .map(|e| {
            json!({
                "name": e.name,
                "kind": match e.kind {
                    FileKind::Directory => "d",
                    FileKind::File => "f",
                    FileKind::Other => "o",
                },
                "size": e.size,
                "modified": e.mtime,
            })
        })
        .collect();
    let transfers: Vec<Value> = ctrl
        .transfer_items
        .iter()
        .map(|it| {
            let (st, err) = match &it.state {
                TransferState::Waiting => ("queued", ""),
                TransferState::Running => ("running", ""),
                TransferState::Done => ("done", ""),
                TransferState::Skipped => ("skipped", ""),
                TransferState::Cancelled => ("cancelled", ""),
                TransferState::Failed(msg) => ("failed", msg.as_str()),
            };
            json!({
                "id": it.id,
                "name": it.name,
                "dir": if it.direction == Direction::Send { "upload" } else { "download" },
                "done": it.sent,
                "total": it.total,
                "state": st,
                "error": err,
            })
        })
        .collect();

    let payload = json!({
        "t": "files_state",
        "hostName": ctrl.host_name,
        "theme": detect_windows_theme(),
        "localPath": ctrl.local_path.to_string_lossy(),
        "remotePath": ctrl.remote_path,
        "localEntries": ctrl.local_entries,
        "remoteEntries": remote_entries,
        "transfers": transfers,
    });
    wv.post_json(&payload.to_string());
}

fn refresh_remote_files(app: &Rc<RefCell<SharedApp>>, hwnd: HWND) {
    let Some(ctrl_rc) = app.borrow().files_windows.get(&(hwnd.0 as isize)).cloned() else {
        return;
    };
    let (origin, token, path, socks, client, rt, worker_tx) = {
        let c = ctrl_rc.borrow();
        let a = app.borrow();
        let socks = if a.settings.network == NetworkMode::Tailnet {
            a.tailnet.socks_config()
        } else {
            None
        };
        (
            c.origin.clone(),
            c.access.token.clone(),
            c.remote_path.clone(),
            socks,
            a.http.clone(),
            a.rt.handle().clone(),
            c.worker_tx.clone(),
        )
    };
    // Dispatch remote /fs/list asynchronously off the Win32 UI thread.
    let hwnd_raw = hwnd.0 as isize;
    let rt_spawn = rt.clone();
    rt_spawn.spawn_blocking(move || {
        let mut rfs = HttpRemoteFs {
            origin,
            token,
            socks,
            client,
            rt,
            cancel: None,
        };
        if let Ok(listing) = rfs.list(&path, false) {
            let _ = worker_tx.send(FilesWorkerEvent::RemoteListed(listing));
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_DARPAN_FILES_WAKE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    });
}

fn handle_files_ipc(app: &Rc<RefCell<SharedApp>>, hwnd: HWND) {
    let Some(ctrl_rc) = app.borrow().files_windows.get(&(hwnd.0 as isize)).cloned() else {
        return;
    };
    let msgs: Vec<String> = {
        let c = ctrl_rc.borrow();
        let mut out = Vec::new();
        while let Ok(s) = c.ipc_rx.try_recv() {
            out.push(s);
        }
        out
    };
    let worker_events: Vec<FilesWorkerEvent> = {
        let c = ctrl_rc.borrow();
        let mut out = Vec::new();
        while let Ok(ev) = c.worker_rx.try_recv() {
            out.push(ev);
        }
        out
    };

    let mut need_remote_refresh = false;
    for ev in worker_events {
        match ev {
            FilesWorkerEvent::RemoteListed(listing) => {
                let mut c = ctrl_rc.borrow_mut();
                c.remote_path = listing.path;
                c.remote_entries = listing.entries;
                push_files_state(&c);
            }
            FilesWorkerEvent::Snapshot(items) => {
                let mut c = ctrl_rc.borrow_mut();
                for mut it in items {
                    if it.state.is_finished() {
                        c.cancel_flags.remove(&it.id);
                    } else if c
                        .cancel_flags
                        .get(&it.id)
                        .is_some_and(|f| f.load(Ordering::Relaxed))
                    {
                        it.state = TransferState::Cancelled;
                    }
                    if let Some(existing) = c.transfer_items.iter_mut().find(|x| x.id == it.id) {
                        *existing = it;
                    } else {
                        c.transfer_items.push(it);
                    }
                }
                push_files_state(&c);
            }
            FilesWorkerEvent::AskConflict {
                transfer_id,
                name,
                dest_path,
                reply,
            } => {
                let mut c = ctrl_rc.borrow_mut();
                c.pending_conflict = Some((transfer_id, reply));
                if let Some(wv) = c.wv.as_ref() {
                    let payload = json!({
                        "t": "conflict",
                        "transferId": transfer_id,
                        "name": name,
                        "destPath": dest_path,
                    });
                    wv.post_json(&payload.to_string());
                }
            }
            FilesWorkerEvent::Done => {
                need_remote_refresh = true;
            }
        }
    }

    for raw in msgs {
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(t) = v.get("t").and_then(Value::as_str) else {
            continue;
        };
        match t {
            "files_init" => {
                refresh_remote_files(app, hwnd);
            }
            "list" => {
                let side = v.get("side").and_then(Value::as_str).unwrap_or("");
                let path = v.get("path").and_then(Value::as_str).unwrap_or("");
                if side == "local" {
                    let p = if path.is_empty() {
                        std::env::var("USERPROFILE")
                            .map(PathBuf::from)
                            .unwrap_or_else(|_| PathBuf::from("C:\\"))
                    } else {
                        PathBuf::from(path)
                    };
                    let mut c = ctrl_rc.borrow_mut();
                    c.local_path = p.clone();
                    c.local_entries = read_local_entries(&p);
                    push_files_state(&c);
                } else if side == "remote" {
                    {
                        let mut c = ctrl_rc.borrow_mut();
                        c.remote_path = if path.is_empty() {
                            c.access.home.clone()
                        } else {
                            path.to_string()
                        };
                    }
                    refresh_remote_files(app, hwnd);
                }
            }
            "mkdir" => {
                let side = v.get("side").and_then(Value::as_str).unwrap_or("");
                let path = v.get("path").and_then(Value::as_str).unwrap_or("");
                if side == "local" && !path.is_empty() {
                    let _ = std::fs::create_dir(path);
                    let mut c = ctrl_rc.borrow_mut();
                    let cur = c.local_path.clone();
                    c.local_entries = read_local_entries(&cur);
                    push_files_state(&c);
                } else if side == "remote" && !path.is_empty() {
                    let mkdir_path = path.to_string();
                    let (origin, token, list_path, socks, client, rt, worker_tx) = {
                        let c = ctrl_rc.borrow();
                        let a = app.borrow();
                        let socks = if a.settings.network == NetworkMode::Tailnet {
                            a.tailnet.socks_config()
                        } else {
                            None
                        };
                        (
                            c.origin.clone(),
                            c.access.token.clone(),
                            c.remote_path.clone(),
                            socks,
                            a.http.clone(),
                            a.rt.handle().clone(),
                            c.worker_tx.clone(),
                        )
                    };
                    let hwnd_raw = hwnd.0 as isize;
                    let rt_spawn = rt.clone();
                    rt_spawn.spawn_blocking(move || {
                        let mut rfs = HttpRemoteFs {
                            origin,
                            token,
                            socks,
                            client,
                            rt,
                            cancel: None,
                        };
                        let _ = rfs.mkdir(&mkdir_path);
                        if let Ok(listing) = rfs.list(&list_path, false) {
                            let _ = worker_tx.send(FilesWorkerEvent::RemoteListed(listing));
                            unsafe {
                                let _ = PostMessageW(
                                    Some(HWND(hwnd_raw as *mut _)),
                                    WM_DARPAN_FILES_WAKE,
                                    WPARAM(0),
                                    LPARAM(0),
                                );
                            }
                        }
                    });
                }
            }
            "transfer" => {
                let dir = v.get("dir").and_then(Value::as_str).unwrap_or("upload").to_string();
                let conflict_str = v.get("conflict").and_then(Value::as_str).unwrap_or("ask");
                // If resolving an active conflict prompt, deliver answer to blocked worker thread.
                if let Some(tid) = v.get("transferId").and_then(Value::as_u64) {
                    let choice = match conflict_str {
                        "overwrite" => Conflict::Replace,
                        "skip" => Conflict::Skip,
                        _ => Conflict::KeepBoth,
                    };
                    let mut c = ctrl_rc.borrow_mut();
                    if c.pending_conflict.as_ref().is_some_and(|(id, _)| *id == tid) {
                        if let Some((_, tx)) = c.pending_conflict.take() {
                            let _ = tx.send(choice);
                        }
                        continue;
                    }
                }

                let items: Vec<String> = v
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let dest_dir = v.get("destDir").and_then(Value::as_str).unwrap_or("").to_string();
                let default_conflict = match conflict_str {
                    "overwrite" => Some(Conflict::Replace),
                    "rename" => Some(Conflict::KeepBoth),
                    "skip" => Some(Conflict::Skip),
                    _ => None,
                };

                enum QueuedJob {
                    Upload {
                        id: u64,
                        path: PathBuf,
                        name: String,
                        is_folder: bool,
                        cancel: Arc<AtomicBool>,
                    },
                    Download {
                        id: u64,
                        entry: FileEntry,
                        cancel: Arc<AtomicBool>,
                    },
                }

                let (origin, token, socks, client, rt, remote_folder, worker_tx, jobs) = {
                    let mut c = ctrl_rc.borrow_mut();
                    let a = app.borrow();
                    let socks = if a.settings.network == NetworkMode::Tailnet {
                        a.tailnet.socks_config()
                    } else {
                        None
                    };
                    let mut jobs = Vec::new();
                    if dir == "upload" {
                        for raw_path in &items {
                            let path = PathBuf::from(raw_path);
                            let name = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("file")
                                .to_string();
                            let is_folder = std::fs::metadata(&path)
                                .map(|m| m.is_dir())
                                .unwrap_or(false);
                            let tid = c.next_transfer_id;
                            c.next_transfer_id += 1;
                            let cancel = Arc::new(AtomicBool::new(false));
                            c.cancel_flags.insert(tid, Arc::clone(&cancel));
                            c.transfer_items.push(darpan_core::files::TransferItem {
                                id: tid,
                                name: name.clone(),
                                direction: Direction::Send,
                                state: TransferState::Waiting,
                                total: 0,
                                sent: 0,
                                is_folder,
                                destination: None,
                            });
                            jobs.push(QueuedJob::Upload {
                                id: tid,
                                path,
                                name,
                                is_folder,
                                cancel,
                            });
                        }
                    } else {
                        for full in &items {
                            let fname = full.rsplit('/').next().unwrap_or(full);
                            let Some(entry) = c.remote_entries.iter().find(|e| e.name == fname).cloned() else {
                                continue;
                            };
                            if entry.kind == FileKind::Other
                                || !darpan_core::files::FileNames::is_safe_relative(&entry.name, false)
                            {
                                continue;
                            }
                            let tid = c.next_transfer_id;
                            c.next_transfer_id += 1;
                            let cancel = Arc::new(AtomicBool::new(false));
                            c.cancel_flags.insert(tid, Arc::clone(&cancel));
                            c.transfer_items.push(darpan_core::files::TransferItem {
                                id: tid,
                                name: entry.name.clone(),
                                direction: Direction::Receive,
                                state: TransferState::Waiting,
                                total: 0,
                                sent: 0,
                                is_folder: entry.is_directory(),
                                destination: None,
                            });
                            jobs.push(QueuedJob::Download {
                                id: tid,
                                entry,
                                cancel,
                            });
                        }
                    }
                    push_files_state(&c);
                    (
                        c.origin.clone(),
                        c.access.token.clone(),
                        socks,
                        a.http.clone(),
                        a.rt.handle().clone(),
                        c.remote_path.clone(),
                        c.worker_tx.clone(),
                        jobs,
                    )
                };

                if jobs.is_empty() {
                    continue;
                }

                let hwnd_raw = hwnd.0 as isize;
                std::thread::spawn(move || {
                    let wake = || unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut _)),
                            WM_DARPAN_FILES_WAKE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    };
                    let mut rfs = HttpRemoteFs {
                        origin,
                        token,
                        socks,
                        client,
                        rt,
                        cancel: None,
                    };
                    let dest_base = dest_dir.clone();
                    for job in jobs {
                        let (tid, name, direction, is_folder, cancel) = match &job {
                            QueuedJob::Upload {
                                id,
                                name,
                                is_folder,
                                cancel,
                                ..
                            } => (*id, name.clone(), Direction::Send, *is_folder, Arc::clone(cancel)),
                            QueuedJob::Download { id, entry, cancel } => (
                                *id,
                                entry.name.clone(),
                                Direction::Receive,
                                entry.is_directory(),
                                Arc::clone(cancel),
                            ),
                        };

                        if cancel.load(Ordering::Relaxed) {
                            let _ = worker_tx.send(FilesWorkerEvent::Snapshot(vec![
                                darpan_core::files::TransferItem {
                                    id: tid,
                                    name,
                                    direction,
                                    state: TransferState::Cancelled,
                                    total: 0,
                                    sent: 0,
                                    is_folder,
                                    destination: None,
                                },
                            ]));
                            wake();
                            continue;
                        }

                        rfs.cancel = Some(Arc::clone(&cancel));
                        let _ = worker_tx.send(FilesWorkerEvent::Snapshot(vec![
                            darpan_core::files::TransferItem {
                                id: tid,
                                name: name.clone(),
                                direction,
                                state: TransferState::Running,
                                total: 0,
                                sent: 0,
                                is_folder,
                                destination: None,
                            },
                        ]));
                        wake();

                        let mut q = Transfers::new();
                        match job {
                            QueuedJob::Upload { path, .. } => {
                                q.enqueue_send(&[path], &dest_dir);
                            }
                            QueuedJob::Download { entry, .. } => {
                                q.enqueue_receive(&[entry], &remote_folder, Path::new(&dest_dir));
                            }
                        }

                        let cancel_in_ask = Arc::clone(&cancel);
                        q.run_all(&mut rfs, |conflict_name, _is_folder| {
                            if cancel_in_ask.load(Ordering::Relaxed) {
                                return (Conflict::Skip, false);
                            }
                            if let Some(preset) = default_conflict {
                                return (preset, false);
                            }
                            let (tx, rx) = mpsc::channel();
                            let dest_path = if dest_base.ends_with('/') || dest_base.ends_with('\\') {
                                format!("{dest_base}{conflict_name}")
                            } else if dir == "upload" {
                                format!("{dest_base}/{conflict_name}")
                            } else {
                                format!("{dest_base}\\{conflict_name}")
                            };
                            let _ = worker_tx.send(FilesWorkerEvent::AskConflict {
                                transfer_id: tid,
                                name: conflict_name.to_string(),
                                dest_path,
                                reply: tx,
                            });
                            wake();
                            let ans = rx.recv().unwrap_or(Conflict::Skip);
                            (ans, false)
                        });

                        if let Some(mut it) = q.items().first().cloned() {
                            it.id = tid;
                            if cancel.load(Ordering::Relaxed) && it.state != TransferState::Done {
                                it.state = TransferState::Cancelled;
                            }
                            let _ = worker_tx.send(FilesWorkerEvent::Snapshot(vec![it]));
                            wake();
                        }
                    }

                    let _ = worker_tx.send(FilesWorkerEvent::Done);
                    wake();
                });
            }
            "cancel_transfer" => {
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    let mut c = ctrl_rc.borrow_mut();
                    if let Some(flag) = c.cancel_flags.get(&id) {
                        flag.store(true, Ordering::SeqCst);
                    }
                    if c.pending_conflict.as_ref().is_some_and(|(cid, _)| *cid == id) {
                        if let Some((_, tx)) = c.pending_conflict.take() {
                            let _ = tx.send(Conflict::Skip);
                        }
                    }
                    if let Some(it) = c.transfer_items.iter_mut().find(|i| i.id == id) {
                        if !it.state.is_finished() {
                            it.state = TransferState::Cancelled;
                        }
                    }
                    push_files_state(&c);
                }
            }
            "clear_finished" => {
                let mut c = ctrl_rc.borrow_mut();
                c.transfer_items.retain(|i| !i.state.is_finished());
                push_files_state(&c);
            }
            _ => {}
        }
    }

    if need_remote_refresh {
        {
            let mut c = ctrl_rc.borrow_mut();
            let cur = c.local_path.clone();
            c.local_entries = read_local_entries(&cur);
        }
        refresh_remote_files(app, hwnd);
    }
}

unsafe extern "system" fn files_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    match msg {
        WM_DARPAN_FILES_WAKE => {
            APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    handle_files_ipc(app, hwnd);
                }
            });
            return LRESULT(0);
        }
        WM_SIZE => {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    if let Some(c) = app.borrow().files_windows.get(&(hwnd.0 as isize)) {
                        if let Some(wv) = c.borrow().wv.as_ref() {
                            wv.resize(rect);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            let should_quit = APP.with(|cell| {
                if let Some(app) = cell.borrow().as_ref() {
                    let mut a = app.borrow_mut();
                    if let Some(ctrl) = a.files_windows.remove(&(hwnd.0 as isize)) {
                        let mut c = ctrl.borrow_mut();
                        for flag in c.cancel_flags.values() {
                            flag.store(true, Ordering::SeqCst);
                        }
                        c.cancel_flags.clear();
                        if let Some((_, tx)) = c.pending_conflict.take() {
                            let _ = tx.send(Conflict::Skip);
                        }
                        if let Some(wv) = c.wv.take() {
                            wv.close();
                        }
                    }
                    a.viewers.is_empty() && a.connect_hwnd.is_none() && a.files_windows.is_empty()
                } else {
                    true
                }
            });
            if should_quit {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}
