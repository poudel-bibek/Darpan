//! Win32 input handling: Raw Input keyboard, opt-in `WH_KEYBOARD_LL` capture with local escape
//! chord (`Ctrl+Alt+Shift+Escape`), IME text, cached PNG cursors, and COM `IDropTarget`.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc;

use darpan_core::input::{KeyEvent, KeyboardTracker, RawKeyInput};
use windows::Win32::Foundation::{GetLastError, HGLOBAL, HWND, LPARAM, LRESULT, POINTL, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HDC,
};
use windows::Win32::System::Com::{
    IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL,
};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, RegisterDragDrop, RevokeDragDrop, CF_HDROP, DROPEFFECT,
    DROPEFFECT_COPY, DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_RESULTSTR,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_MENU, VK_SHIFT};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RAWKEYBOARD, RID_INPUT, RIM_TYPEKEYBOARD,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateIconIndirect, DestroyIcon, GetForegroundWindow, PostMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, HCURSOR, HHOOK, ICONINFO, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_UP, RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1, WH_KEYBOARD_LL, WM_APP,
    WM_KEYDOWN, WM_SYSKEYDOWN,
};

/// Custom Win32 message posted when `WH_KEYBOARD_LL` detects the local escape chord.
pub const WM_DARPAN_ESCAPE_CAPTURE: u32 = WM_APP + 101;
/// Custom Win32 message posted by `WH_KEYBOARD_LL` for an intercepted system key.
pub const WM_DARPAN_HOOK_KEY: u32 = WM_APP + 102;

static HOOK_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Registers foreground-only Raw Input keyboard delivery (`dwFlags = 0`, never `RIDEV_INPUTSINK`).
pub fn register_raw_keyboard(hwnd: HWND) -> bool {
    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop Controls
        usUsage: 0x06,     // Keyboard
        dwFlags: Default::default(),
        hwndTarget: hwnd,
    };
    unsafe { RegisterRawInputDevices(&[device], std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_ok() }
}

/// Parses a `WM_INPUT` `HRAWINPUT` keyboard packet into `darpan_core` `KeyEvent`s.
pub fn handle_raw_input(
    lparam: LPARAM,
    tracker: &mut KeyboardTracker,
    timestamp_ms: u32,
) -> Vec<KeyEvent> {
    let hraw = HRAWINPUT(lparam.0 as *mut _);
    let mut size: u32 = 0;
    let hdr_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let rc = unsafe { GetRawInputData(hraw, RID_INPUT, None, &mut size, hdr_size) };
    if rc == u32::MAX || size == 0 || size > 4096 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let read = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr().cast()),
            &mut size,
            hdr_size,
        )
    };
    if read == u32::MAX || (read as usize) < std::mem::size_of::<RAWINPUTHEADER>() {
        return Vec::new();
    }
    let header = unsafe { ptr::read_unaligned(buf.as_ptr().cast::<RAWINPUTHEADER>()) };
    if header.dwType != RIM_TYPEKEYBOARD.0 {
        return Vec::new();
    }
    let kb_offset = std::mem::offset_of!(RAWINPUT, data);
    let kb_end = kb_offset + std::mem::size_of::<RAWKEYBOARD>();
    if (read as usize) < kb_end {
        return Vec::new();
    }
    let kb = unsafe { ptr::read_unaligned(buf.as_ptr().add(kb_offset).cast::<RAWKEYBOARD>()) };
    let flags = kb.Flags as u32;
    let input = RawKeyInput {
        scancode: kb.MakeCode,
        extended: (flags & RI_KEY_E0) != 0,
        extended_e1: (flags & RI_KEY_E1) != 0,
        down: (flags & RI_KEY_BREAK) == 0,
        timestamp_ms,
    };
    tracker.process(input)
}

/// Fallback handler for `WM_KEYDOWN`/`WM_SYSKEYDOWN`/`WM_KEYUP`/`WM_SYSKEYUP` when Raw Input is absent.
pub fn handle_wm_key(
    msg: u32,
    lparam: LPARAM,
    tracker: &mut KeyboardTracker,
    timestamp_ms: u32,
) -> Vec<KeyEvent> {
    let bits = lparam.0 as u64;
    let scancode = ((bits >> 16) & 0xFF) as u16;
    let extended = ((bits >> 24) & 1) != 0;
    let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    tracker.process(RawKeyInput {
        scancode,
        extended,
        extended_e1: false,
        down,
        timestamp_ms,
    })
}

/// Extracts committed IME composition text on `WM_IME_COMPOSITION` (`GCS_RESULTSTR`).
pub fn extract_ime_result(hwnd: HWND, lparam: LPARAM) -> Option<String> {
    if (lparam.0 as u32 & GCS_RESULTSTR.0) == 0 {
        return None;
    }
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return None;
        }
        let byte_len = ImmGetCompositionStringW(himc, GCS_RESULTSTR, None, 0);
        let result = if byte_len > 0 {
            let mut buf = vec![0u16; (byte_len as usize) / 2];
            let got = ImmGetCompositionStringW(
                himc,
                GCS_RESULTSTR,
                Some(buf.as_mut_ptr().cast()),
                byte_len as u32,
            );
            if got > 0 {
                let n = (got as usize) / 2;
                Some(String::from_utf16_lossy(&buf[..n]))
            } else {
                None
            }
        } else {
            None
        };
        let _ = ImmReleaseContext(hwnd, himc);
        result.filter(|s| !s.is_empty())
    }
}

/// Opt-in `WH_KEYBOARD_LL` hook active ONLY while the viewer HWND is foreground and capture is enabled.
/// Always reserves `Ctrl+Alt+Shift+Escape` locally so the user can never be trapped.
pub struct SystemKeyHook {
    hook: Option<HHOOK>,
}

impl SystemKeyHook {
    pub fn new() -> Self {
        Self { hook: None }
    }

    pub fn set_enabled(&mut self, hwnd: HWND, enabled: bool) {
        if enabled {
            HOOK_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
            HOOK_ACTIVE.store(true, Ordering::SeqCst);
            if self.hook.is_none() {
                if let Ok(h) =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) }
                {
                    self.hook = Some(h);
                }
            }
        } else {
            HOOK_ACTIVE.store(false, Ordering::SeqCst);
            if let Some(h) = self.hook.take() {
                unsafe {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
        }
    }
}

impl Drop for SystemKeyHook {
    fn drop(&mut self) {
        HOOK_ACTIVE.store(false, Ordering::SeqCst);
        if let Some(h) = self.hook.take() {
            unsafe {
                let _ = UnhookWindowsHookEx(h);
            }
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && HOOK_ACTIVE.load(Ordering::Relaxed) {
        let target = HWND(HOOK_HWND.load(Ordering::Relaxed) as *mut _);
        if !target.0.is_null() && GetForegroundWindow() == target {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let down = (kb.flags.0 & LLKHF_UP.0) == 0;
            let vk = kb.vkCode as u16;

            // Reserved local escape chord: Ctrl + Alt + Shift + Escape immediately exits capture.
            if down && vk == VK_ESCAPE.0 {
                let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                if ctrl && alt && shift {
                    HOOK_ACTIVE.store(false, Ordering::SeqCst);
                    let _ = PostMessageW(Some(target), WM_DARPAN_ESCAPE_CAPTURE, WPARAM(0), LPARAM(0));
                    return LRESULT(1);
                }
            }

            // Intercept Windows keys (LWin/RWin) and Alt+Tab / Alt+Escape / Ctrl+Escape to forward to Linux.
            let is_win = vk == 0x5B || vk == 0x5C;
            let alt_held = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
            let ctrl_held = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
            let is_sys_chord = is_win
                || (alt_held && (vk == 0x09 || vk == 0x1B || vk == 0x73))
                || (ctrl_held && vk == 0x1B);

            if is_sys_chord {
                let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
                let packed_w = (kb.scanCode as usize & 0xFFFF)
                    | if extended { 1 << 16 } else { 0 }
                    | if down { 1 << 17 } else { 0 };
                let _ = PostMessageW(
                    Some(target),
                    WM_DARPAN_HOOK_KEY,
                    WPARAM(packed_w),
                    LPARAM(kb.time as isize),
                );
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Decodes Darpan remote PNG cursors into cached native Win32 `HCURSOR`s (LRU capped at 64).
pub struct CursorCache {
    map: HashMap<u64, HCURSOR>,
    order: VecDeque<u64>,
    current: Option<HCURSOR>,
    hidden: bool,
}

impl CursorCache {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            current: None,
            hidden: false,
        }
    }

    pub fn current(&self) -> Option<HCURSOR> {
        if self.hidden {
            None
        } else {
            self.current
        }
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }

    pub fn select_cached(&mut self, id: u64) -> bool {
        if let Some(&h) = self.map.get(&id) {
            self.hidden = false;
            self.current = Some(h);
            true
        } else {
            false
        }
    }

    pub fn put_png(&mut self, id: u64, hx: i32, hy: i32, png_bytes: &[u8]) {
        if let Some(hcur) = create_cursor_from_png(png_bytes, hx, hy) {
            if let Some(old) = self.map.insert(id, hcur) {
                unsafe {
                    let _ = DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(old.0));
                }
            } else {
                self.order.push_back(id);
                while self.order.len() > 64 {
                    if let Some(evict) = self.order.pop_front() {
                        if let Some(old) = self.map.remove(&evict) {
                            unsafe {
                                let _ = DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(
                                    old.0,
                                ));
                            }
                        }
                    }
                }
            }
            self.hidden = false;
            self.current = Some(hcur);
        }
    }

    pub fn clear(&mut self) {
        for (_, h) in self.map.drain() {
            unsafe {
                let _ = DestroyIcon(windows::Win32::UI::WindowsAndMessaging::HICON(h.0));
            }
        }
        self.order.clear();
        self.current = None;
        self.hidden = false;
    }
}

impl Drop for CursorCache {
    fn drop(&mut self) {
        self.clear();
    }
}

fn create_cursor_from_png(png_bytes: &[u8], hx: i32, hy: i32) -> Option<HCURSOR> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 || w > 256 || h > 256 {
        return None;
    }

    // Convert decoded PNG into top-down 32-bit BGRA for CreateDIBSection.
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    match info.color_type {
        png::ColorType::Rgba => {
            for i in 0..(w * h) as usize {
                bgra[i * 4] = buf[i * 4 + 2];
                bgra[i * 4 + 1] = buf[i * 4 + 1];
                bgra[i * 4 + 2] = buf[i * 4];
                bgra[i * 4 + 3] = buf[i * 4 + 3];
            }
        }
        png::ColorType::Rgb => {
            for i in 0..(w * h) as usize {
                bgra[i * 4] = buf[i * 3 + 2];
                bgra[i * 4 + 1] = buf[i * 3 + 1];
                bgra[i * 4 + 2] = buf[i * 3];
                bgra[i * 4 + 3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for i in 0..(w * h) as usize {
                let g = buf[i * 2];
                bgra[i * 4] = g;
                bgra[i * 4 + 1] = g;
                bgra[i * 4 + 2] = g;
                bgra[i * 4 + 3] = buf[i * 2 + 1];
            }
        }
        png::ColorType::Grayscale => {
            for i in 0..(w * h) as usize {
                let g = buf[i];
                bgra[i * 4] = g;
                bgra[i * 4 + 1] = g;
                bgra[i * 4 + 2] = g;
                bgra[i * 4 + 3] = 255;
            }
        }
        png::ColorType::Indexed => return None,
    }

    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let hbm_color: HBITMAP =
            CreateDIBSection(Some(HDC::default()), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(hbm_color.into());
            return None;
        }
        ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
        // Zeroed 1-bpp WORD-aligned AND-mask so 32-bpp alpha cursors never read uninitialized bits.
        let mask_stride = ((w as usize).div_ceil(16)) * 2;
        let mask_bits = vec![0u8; mask_stride * (h as usize)];
        let hbm_mask = CreateBitmap(w as i32, h as i32, 1, 1, Some(mask_bits.as_ptr().cast()));
        let icon_info = ICONINFO {
            fIcon: false.into(),
            xHotspot: hx.clamp(0, (w as i32) - 1) as u32,
            yHotspot: hy.clamp(0, (h as i32) - 1) as u32,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&icon_info).ok();
        let _ = DeleteObject(hbm_color.into());
        let _ = DeleteObject(hbm_mask.into());
        let _ = GetLastError();
        hicon.map(|ic| HCURSOR(ic.0))
    }
}

/// COM `IDropTarget` receiving Windows Explorer `CF_HDROP` file drops onto a viewer window.
#[windows_core::implement(IDropTarget)]
pub struct FileDropTarget {
    tx: mpsc::Sender<Vec<PathBuf>>,
}

impl FileDropTarget {
    pub fn register(hwnd: HWND, tx: mpsc::Sender<Vec<PathBuf>>) -> Option<IDropTarget> {
        let target: IDropTarget = Self { tx }.into();
        if unsafe { RegisterDragDrop(hwnd, &target) }.is_ok() {
            Some(target)
        } else {
            None
        }
    }

    pub fn revoke(hwnd: HWND) {
        unsafe {
            let _ = RevokeDragDrop(hwnd);
        }
    }
}

impl IDropTarget_Impl for FileDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: windows_core::Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let has_files = pdataobj.as_ref().is_some_and(has_hdrop);
        if !pdweffect.is_null() {
            unsafe {
                *pdweffect = if has_files {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        if !pdweffect.is_null() {
            unsafe {
                *pdweffect = DROPEFFECT_COPY;
            }
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: windows_core::Ref<IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows_core::Result<()> {
        let paths = pdataobj
            .as_ref()
            .map(extract_hdrop_paths)
            .unwrap_or_default();
        if !paths.is_empty() {
            let _ = self.tx.send(paths);
            if !pdweffect.is_null() {
                unsafe {
                    *pdweffect = DROPEFFECT_COPY;
                }
            }
        } else if !pdweffect.is_null() {
            unsafe {
                *pdweffect = DROPEFFECT_NONE;
            }
        }
        Ok(())
    }
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn has_hdrop(obj: &IDataObject) -> bool {
    let fmt = hdrop_format();
    unsafe { obj.QueryGetData(&fmt).is_ok() }
}

fn extract_hdrop_paths(obj: &IDataObject) -> Vec<PathBuf> {
    let fmt = hdrop_format();
    let Ok(mut stg) = (unsafe { obj.GetData(&fmt) }) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    unsafe {
        let hglobal: HGLOBAL = stg.u.hGlobal;
        let hdrop = HDROP(hglobal.0);
        let count = DragQueryFileW(hdrop, u32::MAX, None);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let got = DragQueryFileW(hdrop, i, Some(&mut buf));
            if got > 0 {
                paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..got as usize])));
            }
        }
        windows::Win32::System::Ole::ReleaseStgMedium(&mut stg);
    }
    paths
}
