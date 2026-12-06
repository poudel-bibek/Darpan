//! Event-driven Win32 clipboard sync (`AddClipboardFormatListener`, zero polling).
//! Honors Windows clipboard privacy markers (`ExcludeClipboardContentFromMonitorProcessing` and
//! `CanIncludeInClipboardHistory`) so passwords/secrets are never synced to the remote host.

use std::ptr;
use std::sync::OnceLock;

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;

struct PrivacyFormats {
    exclude_monitor: u32,
    can_history: u32,
    can_cloud: u32,
}

fn privacy_formats() -> &'static PrivacyFormats {
    static FMTS: OnceLock<PrivacyFormats> = OnceLock::new();
    FMTS.get_or_init(|| unsafe {
        PrivacyFormats {
            exclude_monitor: RegisterClipboardFormatW(w!(
                "ExcludeClipboardContentFromMonitorProcessing"
            )),
            can_history: RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
            can_cloud: RegisterClipboardFormatW(w!("CanUploadClipboardContentToCloudClipboard")),
        }
    })
}

pub struct ClipboardSync {
    last_seq: u32,
    last_remote: Option<String>,
}

impl ClipboardSync {
    pub fn new() -> Self {
        Self {
            last_seq: unsafe { GetClipboardSequenceNumber() },
            last_remote: None,
        }
    }

    pub fn attach(hwnd: HWND) {
        unsafe {
            let _ = AddClipboardFormatListener(hwnd);
        }
    }

    pub fn detach(hwnd: HWND) {
        unsafe {
            let _ = RemoveClipboardFormatListener(hwnd);
        }
    }

    /// Reads local clipboard text on `WM_CLIPBOARDUPDATE`, returning `None` if it originated from
    /// our own remote write or carries Windows privacy exclusion formats.
    pub fn on_local_update(&mut self, hwnd: HWND) -> Option<String> {
        let seq = unsafe { GetClipboardSequenceNumber() };
        if seq == self.last_seq {
            return None;
        }
        self.last_seq = seq;

        let text = read_clipboard_text(hwnd)?;
        if self.last_remote.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.last_remote = Some(text.clone());
        Some(text)
    }

    /// Writes remote clipboard text to the Windows clipboard with echo suppression.
    pub fn apply_remote(&mut self, hwnd: HWND, text: &str) {
        if self.last_remote.as_deref() == Some(text) {
            return;
        }
        if write_clipboard_text(hwnd, text) {
            self.last_seq = unsafe { GetClipboardSequenceNumber() };
            self.last_remote = Some(text.to_string());
        }
    }
}

fn is_sensitive_clipboard_open() -> bool {
    let fmts = privacy_formats();
    unsafe {
        if fmts.exclude_monitor != 0 && IsClipboardFormatAvailable(fmts.exclude_monitor).is_ok() {
            return true;
        }
        if fmts.can_history != 0 && IsClipboardFormatAvailable(fmts.can_history).is_ok() {
            if let Ok(handle) = GetClipboardData(fmts.can_history) {
                let hglob = HGLOBAL(handle.0);
                if GlobalSize(hglob) >= std::mem::size_of::<u32>() {
                    let ptr_val = GlobalLock(hglob);
                    if !ptr_val.is_null() {
                        let allow = *(ptr_val as *const u32);
                        let _ = GlobalUnlock(hglob);
                        if allow == 0 {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
            return None;
        }
        if OpenClipboard(Some(hwnd)).is_err() {
            return None;
        }
        let result = (|| -> Option<String> {
            if is_sensitive_clipboard_open() {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let locked = GlobalLock(HGLOBAL(handle.0)) as *const u16;
            if locked.is_null() {
                return None;
            }
            let mut len = 0usize;
            // Cap clipboard read at 1 MiB of UTF-16 code units matching protocol text limit.
            while len < 512 * 1024 && *locked.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(locked, len);
            let s = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(HGLOBAL(handle.0));
            Some(s)
        })();
        let _ = CloseClipboard();
        result
    }
}

fn write_clipboard_text(hwnd: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let ok = (|| -> bool {
            if EmptyClipboard().is_err() {
                return false;
            }
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
                return false;
            };
            let locked = GlobalLock(hmem) as *mut u16;
            if locked.is_null() {
                let _ = GlobalFree(Some(hmem));
                return false;
            }
            ptr::copy_nonoverlapping(wide.as_ptr(), locked, wide.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0))).is_ok() {
                true
            } else {
                let _ = GlobalFree(Some(hmem));
                false
            }
        })();
        let _ = CloseClipboard();
        ok
    }
}

/// Writes sensitive text (such as the host access password) to the Windows clipboard marked with
/// `ExcludeClipboardContentFromMonitorProcessing`, `CanIncludeInClipboardHistory = 0`, and
/// `CanUploadClipboardContentToCloudClipboard = 0` so neither Windows Clipboard History nor
/// clipboard listeners (including remote Darpan viewers) capture it. Fails closed by emptying the
/// clipboard if the privacy markers cannot be attached.
pub fn write_sensitive_clipboard_text(hwnd: HWND, text: &str) -> bool {
    let fmts = privacy_formats();
    if fmts.exclude_monitor == 0 || fmts.can_history == 0 {
        return false;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let ok = (|| -> bool {
            if EmptyClipboard().is_err() {
                return false;
            }
            if !set_clipboard_bytes(
                CF_UNICODETEXT.0 as u32,
                std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), byte_len),
            ) {
                return false;
            }
            let zero = 0u32.to_ne_bytes();
            if !set_clipboard_bytes(fmts.exclude_monitor, &zero)
                || !set_clipboard_bytes(fmts.can_history, &zero)
            {
                let _ = EmptyClipboard();
                return false;
            }
            if fmts.can_cloud != 0 {
                let _ = set_clipboard_bytes(fmts.can_cloud, &zero);
            }
            true
        })();
        let _ = CloseClipboard();
        ok
    }
}

unsafe fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> bool {
    let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) else {
        return false;
    };
    let locked = GlobalLock(hmem) as *mut u8;
    if locked.is_null() {
        let _ = GlobalFree(Some(hmem));
        return false;
    }
    ptr::copy_nonoverlapping(bytes.as_ptr(), locked, bytes.len());
    let _ = GlobalUnlock(hmem);
    if SetClipboardData(format, Some(HANDLE(hmem.0))).is_ok() {
        true
    } else {
        let _ = GlobalFree(Some(hmem));
        false
    }
}
