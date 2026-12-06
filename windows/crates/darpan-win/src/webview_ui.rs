//! On-demand Evergreen WebView2 host for Connect and Files dialogs with Windows 11 Mica backdrop.
//! `CoreWebView2Controller` is closed and dropped immediately when a dialog closes so zero
//! Chromium memory remains while streaming.

use std::ptr;
use std::sync::mpsc;

use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, GetAvailableCoreWebView2BrowserVersionString,
    ICoreWebView2, ICoreWebView2Controller, ICoreWebView2Controller2, COREWEBVIEW2_COLOR,
};
use webview2_com::{
    CoTaskMemPWSTR, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, WebMessageReceivedEventHandler,
};
use windows::core::{Interface, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{E_POINTER, HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, MessageBoxW, MB_ICONINFORMATION, MB_OK};

use crate::settings::app_data_dir;

const THEME_CSS: &str = include_str!("../../../ui/theme.css");
const BRIDGE_JS: &str = include_str!("../../../ui/bridge.js");
const CONNECT_HTML: &str = include_str!("../../../ui/connect.html");
const CONNECT_JS: &str = include_str!("../../../ui/connect.js");
const FILES_HTML: &str = include_str!("../../../ui/files.html");
const FILES_JS: &str = include_str!("../../../ui/files.js");

/// Builds the self-contained offline Connect dialog HTML with embedded Fluent CSS and JS.
pub fn connect_html() -> String {
    inline_assets(CONNECT_HTML, CONNECT_JS, "connect.js")
}

/// Builds the self-contained offline Files dialog HTML with embedded Fluent CSS and JS.
pub fn files_html() -> String {
    inline_assets(FILES_HTML, FILES_JS, "files.js")
}

fn inline_assets(html: &str, page_js: &str, page_script: &str) -> String {
    let with_css = html.replace(
        r#"<link rel="stylesheet" href="theme.css">"#,
        &format!("<style>\n{THEME_CSS}\n</style>"),
    );
    let with_bridge = with_css.replace(
        r#"<script src="bridge.js"></script>"#,
        &format!("<script>\n{BRIDGE_JS}\n</script>"),
    );
    with_bridge.replace(
        &format!(r#"<script src="{page_script}"></script>"#),
        &format!("<script>\n{page_js}\n</script>"),
    )
}

/// Applies Windows 11 Mica backdrop and immersive dark/light title bar styling.
pub fn apply_mica_backdrop(hwnd: HWND, dark: bool) {
    unsafe {
        let dark_val = BOOL::from(dark);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
        let backdrop = DWMSBT_MAINWINDOW.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&backdrop as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

/// Returns the installed Evergreen WebView2 runtime version, if available.
pub fn probe_webview2_version() -> Option<String> {
    let mut ver = PWSTR(ptr::null_mut());
    let ok = unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), &mut ver) };
    if ok.is_ok() && !ver.0.is_null() {
        let owned = CoTaskMemPWSTR::from(ver);
        let s = owned.to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

/// Shows a native Win32 notice when WebView2 Runtime is missing on the machine.
pub fn show_missing_webview2_notice(hwnd: HWND) {
    let title: Vec<u16> = "Darpan — WebView2 Runtime Required\0".encode_utf16().collect();
    let msg: Vec<u16> = concat!(
        "Microsoft Edge WebView2 Runtime was not found on this PC.\n\n",
        "Install the Evergreen WebView2 Runtime from Microsoft ",
        "(https://go.microsoft.com/fwlink/p/?LinkId=2124703) and reopen Darpan.\0"
    )
    .encode_utf16()
    .collect();
    unsafe {
        let _ = MessageBoxW(
            Some(hwnd),
            PCWSTR(msg.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub struct WebViewHost {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

impl WebViewHost {
    /// Creates an Evergreen WebView2 instance hosted inside `hwnd`, loads `html`, and delivers
    /// incoming JSON messages from `window.chrome.webview.postMessage(...)` via `on_msg`.
    pub fn create<F>(hwnd: HWND, html: &str, on_msg: F) -> Result<Self, String>
    where
        F: Fn(String) + 'static,
    {
        if probe_webview2_version().is_none() {
            return Err("WebView2 runtime not installed".to_string());
        }

        let udf = app_data_dir().join("WebView2");
        let _ = std::fs::create_dir_all(&udf);
        let udf_wide: Vec<u16> = udf
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let env = {
            let (tx, rx) = mpsc::channel();
            CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
                Box::new(move |handler| unsafe {
                    CreateCoreWebView2EnvironmentWithOptions(
                        PCWSTR::null(),
                        PCWSTR(udf_wide.as_ptr()),
                        None,
                        &handler,
                    )
                    .map_err(webview2_com::Error::WindowsError)
                }),
                Box::new(move |hr, env| {
                    hr?;
                    let _ = tx.send(env.ok_or_else(|| windows::core::Error::from(E_POINTER)));
                    Ok(())
                }),
            )
            .map_err(|e| format!("WebView2 environment create: {e:?}"))?;
            rx.recv()
                .map_err(|_| "WebView2 environment channel closed".to_string())?
                .map_err(|e| format!("WebView2 environment error: {e}"))?
        };

        let controller = {
            let (tx, rx) = mpsc::channel();
            CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
                Box::new(move |handler| unsafe {
                    env.CreateCoreWebView2Controller(hwnd, &handler)
                        .map_err(webview2_com::Error::WindowsError)
                }),
                Box::new(move |hr, ctrl| {
                    hr?;
                    let _ = tx.send(ctrl.ok_or_else(|| windows::core::Error::from(E_POINTER)));
                    Ok(())
                }),
            )
            .map_err(|e| format!("WebView2 controller create: {e:?}"))?;
            rx.recv()
                .map_err(|_| "WebView2 controller channel closed".to_string())?
                .map_err(|e| format!("WebView2 controller error: {e}"))?
        };

        // Transparent background so native Windows 11 Mica shines through cleanly.
        if let Ok(ctrl2) = controller.cast::<ICoreWebView2Controller2>() {
            unsafe {
                let _ = ctrl2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    A: 0,
                    R: 0,
                    G: 0,
                    B: 0,
                });
            }
        }

        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rect);
            let _ = controller.SetBounds(rect);
            let _ = controller.SetIsVisible(true);
        }

        let webview = unsafe { controller.CoreWebView2() }
            .map_err(|e| format!("CoreWebView2 getter: {e}"))?;

        if let Ok(settings) = unsafe { webview.Settings() } {
            unsafe {
                let _ = settings.SetIsWebMessageEnabled(true);
                let _ = settings.SetAreDefaultContextMenusEnabled(false);
                let _ = settings.SetIsStatusBarEnabled(false);
                #[cfg(not(debug_assertions))]
                let _ = settings.SetAreDevToolsEnabled(false);
            }
        }

        let mut _token = 0i64;
        unsafe {
            webview
                .add_WebMessageReceived(
                    &WebMessageReceivedEventHandler::create(Box::new(move |_wv, args| {
                        if let Some(args) = args {
                            let mut raw = PWSTR(ptr::null_mut());
                            if args.WebMessageAsJson(&mut raw).is_ok() && !raw.0.is_null() {
                                let json = CoTaskMemPWSTR::from(raw).to_string();
                                on_msg(json);
                            }
                        }
                        Ok(())
                    })),
                    &mut _token,
                )
                .map_err(|e| format!("add_WebMessageReceived: {e}"))?;
        }

        let html_wide: Vec<u16> = html.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            webview
                .NavigateToString(PCWSTR(html_wide.as_ptr()))
                .map_err(|e| format!("NavigateToString: {e}"))?;
        }

        Ok(Self {
            controller,
            webview,
        })
    }

    pub fn resize(&self, rect: RECT) {
        unsafe {
            let _ = self.controller.SetBounds(rect);
        }
    }

    pub fn post_json(&self, json: &str) {
        let wide: Vec<u16> = json.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = self.webview.PostWebMessageAsJson(PCWSTR(wide.as_ptr()));
        }
    }

    pub fn close(&self) {
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

impl Drop for WebViewHost {
    fn drop(&mut self) {
        self.close();
    }
}
