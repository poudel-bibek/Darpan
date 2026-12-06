//! Zero-idle clipboard synchronization (`PROTOCOL.md` §6, `#87 §4.4`):
//! - Hidden `HWND_MESSAGE` `AddClipboardFormatListener` active ONLY while >= 1 viewer is connected.
//! - Sequence-number loop guard + Windows password-manager privacy format checks (`GlobalSize >= 4`).
//! - Never echoes text received from a viewer back to that viewer.

#[cfg(windows)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use darpan_core::protocol::MAX_CLIPBOARD_BYTES;
use tokio::sync::broadcast;

#[derive(Debug, Clone)]
pub struct ClipboardEvent {
    pub text: String,
    /// Session ID that originated this update (skipped when broadcasting to avoid echo).
    pub origin_sid: Option<String>,
}

struct ClipboardRuntime {
    active_sessions: usize,
    #[cfg(windows)]
    listener_stop: Option<WindowsClipboardGuard>,
}

/// Coordinates host OS clipboard watching (0 Hz idle when 0 viewers connected) and broadcast.
pub struct ClipboardHub {
    runtime: Mutex<ClipboardRuntime>,
    tx: broadcast::Sender<ClipboardEvent>,
    last_text: Mutex<String>,
    own_seq: Arc<AtomicU32>,
}

impl ClipboardHub {
    pub fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(16);
        Arc::new(Self {
            runtime: Mutex::new(ClipboardRuntime {
                active_sessions: 0,
                #[cfg(windows)]
                listener_stop: None,
            }),
            tx,
            last_text: Mutex::new(String::new()),
            own_seq: Arc::new(AtomicU32::new(0)),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ClipboardEvent> {
        self.tx.subscribe()
    }

    /// Reads the current clipboard snapshot (called once right after `ok`).
    pub fn current_snapshot(&self) -> String {
        #[cfg(windows)]
        if let Some(txt) = read_windows_clipboard_text() {
            let clamped = clamp_utf8(txt, MAX_CLIPBOARD_BYTES);
            *self.last_text.lock().unwrap() = clamped.clone();
            return clamped;
        }
        self.last_text.lock().unwrap().clone()
    }

    /// Increments active viewer count and starts the OS clipboard listener atomically on 0 -> 1.
    pub fn retain(self: &Arc<Self>) {
        let mut rt = self.runtime.lock().unwrap();
        rt.active_sessions = rt.active_sessions.saturating_add(1);
        #[cfg(windows)]
        if rt.active_sessions > 0 && rt.listener_stop.is_none() {
            rt.listener_stop = start_windows_clipboard_listener(Arc::clone(self));
        }
    }

    /// Decrements active viewer count and stops the OS clipboard listener atomically on 1 -> 0.
    pub fn release(&self) {
        #[cfg(windows)]
        let stop_guard = {
            let mut rt = self.runtime.lock().unwrap();
            rt.active_sessions = rt.active_sessions.saturating_sub(1);
            if rt.active_sessions == 0 {
                rt.listener_stop.take()
            } else {
                None
            }
        };
        #[cfg(windows)]
        drop(stop_guard);
        #[cfg(not(windows))]
        {
            let mut rt = self.runtime.lock().unwrap();
            rt.active_sessions = rt.active_sessions.saturating_sub(1);
        }
    }

    /// Applies clipboard text received from a viewer (`{"t":"clip","text":...}`) without echoing.
    pub fn set_from_client(&self, sid: &str, text: &str) {
        let clamped = clamp_utf8(text.to_string(), MAX_CLIPBOARD_BYTES);
        {
            let mut last = self.last_text.lock().unwrap();
            if *last == clamped {
                return;
            }
            *last = clamped.clone();
        }
        #[cfg(windows)]
        {
            if let Some(seq) = write_windows_clipboard_text(&clamped) {
                self.own_seq.store(seq, Ordering::Release);
            }
        }
        let _ = self.tx.send(ClipboardEvent {
            text: clamped,
            origin_sid: Some(sid.to_string()),
        });
    }

    /// Called by the OS clipboard listener (or tests) when local clipboard contents change.
    pub fn on_local_change(&self, text: String, seq: u32) {
        if seq != 0 && self.own_seq.load(Ordering::Acquire) == seq {
            return;
        }
        let clamped = clamp_utf8(text, MAX_CLIPBOARD_BYTES);
        {
            let mut last = self.last_text.lock().unwrap();
            if *last == clamped {
                return;
            }
            *last = clamped.clone();
        }
        let _ = self.tx.send(ClipboardEvent {
            text: clamped,
            origin_sid: None,
        });
    }

    /// Diagnostic round-trip check for `--self-test` on Windows.
    pub fn self_test_probe() -> Result<String, String> {
        #[cfg(windows)]
        {
            let marker = format!("darpan-host-selftest-{}", crate::now_us());
            let prev = read_windows_clipboard_text();
            let seq = write_windows_clipboard_text(&marker)
                .ok_or_else(|| "SetClipboardData failed or desktop restricted".to_string())?;
            let read_back = read_windows_clipboard_text()
                .ok_or_else(|| "GetClipboardData readback failed".to_string())?;
            if let Some(old) = prev {
                let _ = write_windows_clipboard_text(&old);
            }
            if read_back != marker {
                return Err(format!("clipboard mismatch: got {:?}", read_back));
            }
            Ok(format!("clipboard round-trip ok (seq={seq})"))
        }
        #[cfg(not(windows))]
        {
            Ok("non-Windows stub ok".to_string())
        }
    }
}

pub fn clamp_utf8(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

#[cfg(windows)]
struct WindowsClipboardGuard {
    hwnd_raw: usize,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl Drop for WindowsClipboardGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        self.stop.store(true, Ordering::Release);
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd_raw as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
fn start_windows_clipboard_listener(hub: Arc<ClipboardHub>) -> Option<WindowsClipboardGuard> {
    use std::sync::mpsc;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::DataExchange::{
        AddClipboardFormatListener, GetClipboardSequenceNumber, RemoveClipboardFormatListener,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowLongPtrW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW, TranslateMessage,
        GWLP_USERDATA, HWND_MESSAGE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE,
        WM_CLOSE, WM_DESTROY, WNDCLASSW,
    };
    use windows_core::w;

    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<usize>();

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLIPBOARDUPDATE => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const ClipboardHub;
                if !ptr.is_null() {
                    let hub = &*ptr;
                    let seq = GetClipboardSequenceNumber();
                    if seq != hub.own_seq.load(Ordering::Acquire) {
                        if let Some(text) = read_windows_clipboard_text() {
                            hub.on_local_change(text, seq);
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    let join = std::thread::Builder::new()
        .name("darpan-clipboard".into())
        .spawn(move || {
            let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
            let class_name = w!("DarpanHostClipboardListener");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            unsafe {
                let _ = RegisterClassW(&wc);
            }
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class_name,
                    w!("DarpanHostClipboard"),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    Some(hinst.into()),
                    None,
                )
            };
            let Ok(hwnd) = hwnd else {
                let _ = ready_tx.send(0);
                return;
            };
            let hub_ptr = Arc::into_raw(hub);
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, hub_ptr as isize);
                let _ = AddClipboardFormatListener(hwnd);
            }
            let _ = ready_tx.send(hwnd.0 as usize);

            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            unsafe {
                drop(Arc::from_raw(hub_ptr));
            }
        })
        .ok()?;

    let hwnd_raw = ready_rx.recv().unwrap_or(0);
    if hwnd_raw == 0 {
        let _ = join.join();
        return None;
    }
    Some(WindowsClipboardGuard {
        hwnd_raw,
        stop,
        join: Some(join),
    })
}

#[cfg(windows)]
fn is_privacy_excluded_clipboard() -> bool {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        GetClipboardData, IsClipboardFormatAvailable, RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_core::w;

    unsafe {
        let fmt_exclude = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        if fmt_exclude != 0 && IsClipboardFormatAvailable(fmt_exclude).is_ok() {
            return true;
        }
        let fmt_history = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
        if fmt_history != 0 && IsClipboardFormatAvailable(fmt_history).is_ok() {
            if let Ok(handle) = GetClipboardData(fmt_history) {
                let hglob = HGLOBAL(handle.0);
                if GlobalSize(hglob) >= 4 {
                    let ptr = GlobalLock(hglob);
                    if !ptr.is_null() {
                        let val = *(ptr as *const u32);
                        let _ = GlobalUnlock(hglob);
                        if val == 0 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(windows)]
fn open_clipboard_retry() -> bool {
    use windows::Win32::System::DataExchange::OpenClipboard;
    for _ in 0..5 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

#[cfg(windows)]
fn read_windows_clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    if !open_clipboard_retry() {
        return None;
    }
    struct CloseGuard;
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    let _guard = CloseGuard;

    if is_privacy_excluded_clipboard() {
        return None;
    }
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }.ok()?;
    let hglob = HGLOBAL(handle.0);
    let size = unsafe { GlobalSize(hglob) };
    if size < 2 {
        return Some(String::new());
    }
    let ptr = unsafe { GlobalLock(hglob) };
    if ptr.is_null() {
        return None;
    }
    let u16_len = (size / 2).min(MAX_CLIPBOARD_BYTES);
    let slice = unsafe { core::slice::from_raw_parts(ptr as *const u16, u16_len) };
    let nul = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let text = String::from_utf16_lossy(&slice[..nul]);
    unsafe {
        let _ = GlobalUnlock(hglob);
    }
    Some(text)
}

#[cfg(windows)]
fn write_windows_clipboard_text(text: &str) -> Option<u32> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * 2;

    if !open_clipboard_retry() {
        return None;
    }
    struct CloseGuard;
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    let _guard = CloseGuard;

    unsafe {
        let _ = EmptyClipboard();
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, byte_len).ok()?;
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            let _ = GlobalFree(Some(hmem));
            return None;
        }
        core::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
            return None;
        }
        Some(GetClipboardSequenceNumber())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_hub_loop_guard_and_utf8_clamp() {
        let hub = ClipboardHub::new();
        let mut rx = hub.subscribe();
        hub.set_from_client("sid-a", "hello");
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.text, "hello");
        assert_eq!(ev.origin_sid.as_deref(), Some("sid-a"));

        // Duplicate text is suppressed
        hub.on_local_change("hello".into(), 5);
        assert!(rx.try_recv().is_err());

        // UTF-8 clamp never splits a multi-byte char
        let clamped = clamp_utf8("ééé".into(), 5);
        assert_eq!(clamped, "éé");
    }
}
