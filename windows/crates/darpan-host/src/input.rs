//! W3C `KeyboardEvent.code` → Win32 Set-1 scancode mapping, UTF-16 surrogate-pair Unicode
//! typing, virtual-desktop mouse coordinate normalization, inverted wheel sign, per-session
//! held-key/button tracking, and `SendInput` injection (`PROTOCOL.md` §5, §10; `#87 §4.3`).

use std::collections::HashSet;

/// Rectangle in desktop pixel coordinates (may have negative origin on secondary monitors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// How to inject a physical key via Win32 `SendInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// PS/2 Set-1 hardware scancode (`KEYEVENTF_SCANCODE`, plus `KEYEVENTF_EXTENDEDKEY` if `extended`).
    Scancode { scan: u16, extended: bool },
    /// Virtual key without `KEYEVENTF_SCANCODE` (required for `Pause` = `VK_PAUSE` 0x13).
    VirtualKey(u16),
}

pub const VK_PAUSE_CODE: u16 = 0x13;
pub const WHEEL_DELTA_UNITS: i32 = 120;

/// Inverts `darpan_core::input::scancode_to_code` across every key listed in `PROTOCOL.md` §10.
pub fn code_to_key_action(code: &str) -> Option<KeyAction> {
    let sc = |scan: u16| Some(KeyAction::Scancode { scan, extended: false });
    let ext = |scan: u16| Some(KeyAction::Scancode { scan, extended: true });

    match code {
        // Letters
        "KeyA" => sc(0x1E),
        "KeyB" => sc(0x30),
        "KeyC" => sc(0x2E),
        "KeyD" => sc(0x20),
        "KeyE" => sc(0x12),
        "KeyF" => sc(0x21),
        "KeyG" => sc(0x22),
        "KeyH" => sc(0x23),
        "KeyI" => sc(0x17),
        "KeyJ" => sc(0x24),
        "KeyK" => sc(0x25),
        "KeyL" => sc(0x26),
        "KeyM" => sc(0x32),
        "KeyN" => sc(0x31),
        "KeyO" => sc(0x18),
        "KeyP" => sc(0x19),
        "KeyQ" => sc(0x10),
        "KeyR" => sc(0x13),
        "KeyS" => sc(0x1F),
        "KeyT" => sc(0x14),
        "KeyU" => sc(0x16),
        "KeyV" => sc(0x2F),
        "KeyW" => sc(0x11),
        "KeyX" => sc(0x2D),
        "KeyY" => sc(0x15),
        "KeyZ" => sc(0x2C),

        // Digits
        "Digit1" => sc(0x02),
        "Digit2" => sc(0x03),
        "Digit3" => sc(0x04),
        "Digit4" => sc(0x05),
        "Digit5" => sc(0x06),
        "Digit6" => sc(0x07),
        "Digit7" => sc(0x08),
        "Digit8" => sc(0x09),
        "Digit9" => sc(0x0A),
        "Digit0" => sc(0x0B),

        // Function keys
        "F1" => sc(0x3B),
        "F2" => sc(0x3C),
        "F3" => sc(0x3D),
        "F4" => sc(0x3E),
        "F5" => sc(0x3F),
        "F6" => sc(0x40),
        "F7" => sc(0x41),
        "F8" => sc(0x42),
        "F9" => sc(0x43),
        "F10" => sc(0x44),
        "F11" => sc(0x57),
        "F12" => sc(0x58),
        "F13" => sc(0x64),
        "F14" => sc(0x65),
        "F15" => sc(0x66),
        "F16" => sc(0x67),
        "F17" => sc(0x68),
        "F18" => sc(0x69),
        "F19" => sc(0x6A),
        "F20" => sc(0x6B),
        "F21" => sc(0x6C),
        "F22" => sc(0x6D),
        "F23" => sc(0x6E),
        "F24" => sc(0x76),

        // Main punctuation, whitespace, modifiers
        "Escape" => sc(0x01),
        "Backquote" => sc(0x29),
        "Minus" => sc(0x0C),
        "Equal" => sc(0x0D),
        "Backspace" => sc(0x0E),
        "Tab" => sc(0x0F),
        "BracketLeft" => sc(0x1A),
        "BracketRight" => sc(0x1B),
        "Backslash" => sc(0x2B),
        "CapsLock" => sc(0x3A),
        "Semicolon" => sc(0x27),
        "Quote" => sc(0x28),
        "Enter" => sc(0x1C),
        "ShiftLeft" => sc(0x2A),
        "ShiftRight" => sc(0x36),
        "Comma" => sc(0x33),
        "Period" => sc(0x34),
        "Slash" => sc(0x35),
        "ControlLeft" => sc(0x1D),
        "ControlRight" => ext(0x1D),
        "MetaLeft" => ext(0x5B),
        "MetaRight" => ext(0x5C),
        "AltLeft" => sc(0x38),
        "AltRight" => ext(0x38),
        "Space" => sc(0x39),
        "ContextMenu" => ext(0x5D),

        // International keys
        "IntlBackslash" => sc(0x56),
        "IntlRo" => sc(0x73),
        "IntlYen" => sc(0x7D),

        // Navigation & system
        "Insert" => ext(0x52),
        "Delete" => ext(0x53),
        "Home" => ext(0x47),
        "End" => ext(0x4F),
        "PageUp" => ext(0x49),
        "PageDown" => ext(0x51),
        "ArrowUp" => ext(0x48),
        "ArrowDown" => ext(0x50),
        "ArrowLeft" => ext(0x4B),
        "ArrowRight" => ext(0x4D),
        "PrintScreen" => ext(0x37),
        "ScrollLock" => sc(0x46),
        // Hardware Pause is a 6-byte E1 1D 45 sequence that KEYBDINPUT.wScan cannot express.
        "Pause" => Some(KeyAction::VirtualKey(VK_PAUSE_CODE)),

        // Numpad
        "NumLock" => ext(0x45),
        "NumpadDivide" => ext(0x35),
        "NumpadMultiply" => sc(0x37),
        "NumpadSubtract" => sc(0x4A),
        "NumpadAdd" => sc(0x4E),
        "NumpadEnter" => ext(0x1C),
        "NumpadDecimal" => sc(0x53),
        "NumpadEqual" => sc(0x59),
        "NumpadComma" => sc(0x7E),
        "Numpad0" => sc(0x52),
        "Numpad1" => sc(0x4F),
        "Numpad2" => sc(0x50),
        "Numpad3" => sc(0x51),
        "Numpad4" => sc(0x4B),
        "Numpad5" => sc(0x4C),
        "Numpad6" => sc(0x4D),
        "Numpad7" => sc(0x47),
        "Numpad8" => sc(0x48),
        "Numpad9" => sc(0x49),

        // Media
        "AudioVolumeMute" => ext(0x20),
        "AudioVolumeDown" => ext(0x2E),
        "AudioVolumeUp" => ext(0x30),
        "MediaPlayPause" => ext(0x22),
        "MediaStop" => ext(0x24),
        "MediaTrackNext" => ext(0x19),
        "MediaTrackPrevious" => ext(0x10),

        // IME / Lang
        "Lang1" => sc(0x72),
        "Lang2" => sc(0x71),
        "KanaMode" => sc(0x70),
        "Convert" => sc(0x79),
        "NonConvert" => sc(0x7B),

        _ => None,
    }
}

/// One `KEYEVENTF_UNICODE` unit (`utf16` code unit + down/up flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnicodeKeyUnit {
    pub unit: u16,
    pub down: bool,
}

/// Encodes UTF-8 text into Win32 `KEYEVENTF_UNICODE` batches.
/// BMP characters emit `[Down, Up]`; supplementary characters (`> U+FFFF`) emit a 4-event
/// surrogate-pair batch `[HighDown, LowDown, HighUp, LowUp]` matching `#87 §4.3`.
pub fn encode_unicode_batches(text: &str) -> Vec<Vec<UnicodeKeyUnit>> {
    let mut batches = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if encoded.len() == 1 {
            let u = encoded[0];
            batches.push(vec![
                UnicodeKeyUnit { unit: u, down: true },
                UnicodeKeyUnit {
                    unit: u,
                    down: false,
                },
            ]);
        } else {
            let hi = encoded[0];
            let lo = encoded[1];
            batches.push(vec![
                UnicodeKeyUnit {
                    unit: hi,
                    down: true,
                },
                UnicodeKeyUnit {
                    unit: lo,
                    down: true,
                },
                UnicodeKeyUnit {
                    unit: hi,
                    down: false,
                },
                UnicodeKeyUnit {
                    unit: lo,
                    down: false,
                },
            ]);
        }
    }
    batches
}

/// Maps stream-space `(x, y)` on `monitor` (size `stream_w × stream_h`) to normalized
/// `0..=65535` coordinates for `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn normalize_virtual_desktop(
    stream_x: i32,
    stream_y: i32,
    stream_w: u32,
    stream_h: u32,
    monitor: Rect,
    virtual_desktop: Rect,
) -> (i32, i32) {
    let sw = stream_w.max(1) as f64;
    let sh = stream_h.max(1) as f64;
    let gx = monitor.x as f64 + (stream_x as f64) * (monitor.w.max(1) as f64) / sw;
    let gy = monitor.y as f64 + (stream_y as f64) * (monitor.h.max(1) as f64) / sh;
    let rx = gx - virtual_desktop.x as f64;
    let ry = gy - virtual_desktop.y as f64;
    let vw = virtual_desktop.w.max(1) as f64;
    let vh = virtual_desktop.h.max(1) as f64;
    let nx = ((rx + 0.5) * 65536.0 / vw).floor().clamp(0.0, 65535.0) as i32;
    let ny = ((ry + 0.5) * 65536.0 / vh).floor().clamp(0.0, 65535.0) as i32;
    (nx, ny)
}

/// Converts protocol wheel deltas (`PROTOCOL.md` §5: `dy > 0` scrolls down, `dx > 0` scrolls right,
/// 120 = one notch) into Win32 `(hwheel_data, vwheel_data)` where vertical sign is inverted.
pub fn win32_wheel_deltas(dx: i32, dy: i32) -> (i32, i32) {
    (dx.clamp(-4800, 4800), dy.saturating_neg().clamp(-4800, 4800))
}

/// Per-session held key & button tracker so `rel` and disconnect never leave stuck modifiers.
/// Also tracks UIPI input blocks (when an elevated window has focus in per-user mode) and
/// routes `SendInput` through a windowless input-desktop worker thread when running as `SYSTEM`.
#[derive(Debug, Default)]
pub struct SessionInputState {
    held_keys: HashSet<String>,
    held_buttons: HashSet<u8>,
    uipi_warning_pending: bool,
    last_uipi_warning: Option<std::time::Instant>,
    last_uipi_probe: Option<std::time::Instant>,
}

impl SessionInputState {
    pub fn new() -> Self {
        Self::default()
    }

    fn note_inject_result(&mut self, ok: bool, discrete: bool) {
        // When running as Administrator or LocalSystem Service, UIPI does not block elevated windows.
        if crate::service::is_running_as_admin() {
            return;
        }
        // Win32 SendInput often still returns the full event count even when UIPI silently drops
        // input destined for an elevated foreground window; therefore probe the foreground window
        // on discrete user actions (throttled to every 2 s) as well as on explicit failures.
        if ok && !discrete {
            return;
        }
        if self.uipi_warning_pending {
            return;
        }
        if self
            .last_uipi_warning
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(15))
        {
            return;
        }
        if ok
            && self
                .last_uipi_probe
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2))
        {
            return;
        }
        self.last_uipi_probe = Some(std::time::Instant::now());
        if crate::service::is_foreground_window_elevated() {
            self.uipi_warning_pending = true;
        }
    }

    /// Returns `true` (rate-limited to once every 15 s) when Win32 `SendInput` is blocked by UIPI
    /// because an Administrator window has foreground focus while running in per-user mode.
    pub fn take_uipi_warning(&mut self) -> bool {
        if self.uipi_warning_pending {
            self.uipi_warning_pending = false;
            self.last_uipi_warning = Some(std::time::Instant::now());
            return true;
        }
        false
    }

    fn is_ctrl_alt_held(&self) -> bool {
        let ctrl = self.held_keys.contains("ControlLeft") || self.held_keys.contains("ControlRight");
        let alt = self.held_keys.contains("AltLeft") || self.held_keys.contains("AltRight");
        ctrl && alt
    }

    pub fn key(&mut self, code: &str, down: bool) {
        let Some(action) = code_to_key_action(code) else {
            return;
        };
        if down {
            if code == "Delete" && self.is_ctrl_alt_held() && crate::service::is_running_as_system()
            {
                // Release held Ctrl/Alt before switching to Winlogon so modifiers don't stick.
                self.release_all();
                if crate::service::send_sas_if_system() {
                    return;
                }
            }
            self.held_keys.insert(code.to_string());
        } else {
            self.held_keys.remove(code);
        }
        let ok = inject_key(action, down);
        self.note_inject_result(ok, down);
    }

    pub fn text(&mut self, s: &str) {
        if s.is_empty() || s.len() > darpan_core::protocol::MAX_TYPED_TEXT {
            return;
        }
        for batch in encode_unicode_batches(s) {
            let ok = inject_unicode_batch(&batch);
            self.note_inject_result(ok, true);
        }
    }

    pub fn mouse_move(&mut self, stream_x: i32, stream_y: i32, stream_w: u32, stream_h: u32, mon: Rect) {
        let vdesk = virtual_desktop_rect();
        let (nx, ny) = normalize_virtual_desktop(stream_x, stream_y, stream_w, stream_h, mon, vdesk);
        let ok = inject_mouse_move(nx, ny);
        self.note_inject_result(ok, false);
    }

    pub fn mouse_button(
        &mut self,
        button: u8,
        down: bool,
        pos: Option<(i32, i32)>,
        stream_w: u32,
        stream_h: u32,
        mon: Rect,
    ) {
        if button > 4 {
            return;
        }
        if let Some((x, y)) = pos {
            self.mouse_move(x, y, stream_w, stream_h, mon);
        }
        if down {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        let ok = inject_mouse_button(button, down);
        self.note_inject_result(ok, down);
    }

    pub fn wheel(&mut self, dx: i32, dy: i32) {
        let (hx, vy) = win32_wheel_deltas(dx, dy);
        if vy != 0 {
            let ok = inject_wheel(false, vy);
            self.note_inject_result(ok, true);
        }
        if hx != 0 {
            let ok = inject_wheel(true, hx);
            self.note_inject_result(ok, true);
        }
    }

    /// Releases every currently held key and mouse button (called on `rel` and disconnect).
    pub fn release_all(&mut self) {
        for code in self.held_keys.drain() {
            if let Some(action) = code_to_key_action(&code) {
                inject_key(action, false);
            }
        }
        for btn in self.held_buttons.drain() {
            inject_mouse_button(btn, false);
        }
    }
}

impl Drop for SessionInputState {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(windows)]
pub fn virtual_desktop_rect() -> Rect {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        }
    }
}

#[cfg(not(windows))]
pub fn virtual_desktop_rect() -> Rect {
    Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    }
}

#[cfg(windows)]
fn send_inputs_checked(inputs: Vec<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>) -> bool {
    use std::sync::{mpsc, Mutex, OnceLock};
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT};

    if inputs.is_empty() {
        return true;
    }
    if !crate::service::is_running_as_system() {
        return unsafe {
            SendInput(&inputs, core::mem::size_of::<INPUT>() as i32) == inputs.len() as u32
        };
    }

    // In LocalSystem Windows Service mode, enqueue SendInput onto a dedicated windowless thread so
    // `SetThreadDesktop(OpenInputDesktop(...))` follows Default <-> Winlogon (UAC / Lock Screen)
    // without blocking Tokio async workers and with 0% idle CPU when no input arrives.
    static INPUT_TX: OnceLock<Mutex<mpsc::SyncSender<Vec<INPUT>>>> = OnceLock::new();
    let tx_mutex = INPUT_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Vec<INPUT>>(64);
        let _ = std::thread::Builder::new()
            .name("darpan-sys-input".into())
            .spawn(move || {
                while let Ok(batch) = rx.recv() {
                    if crate::service::sync_thread_to_input_desktop()
                        != crate::service::InputDesktop::Unavailable
                    {
                        unsafe {
                            let _ = SendInput(&batch, core::mem::size_of::<INPUT>() as i32);
                        }
                    }
                }
            });
        Mutex::new(tx)
    });
    tx_mutex.lock().unwrap().try_send(inputs).is_ok()
}

#[cfg(windows)]
pub fn inject_key(action: KeyAction, down: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VIRTUAL_KEY,
    };
    let (vk, scan, mut flags) = match action {
        KeyAction::Scancode { scan, extended } => {
            let mut f = KEYEVENTF_SCANCODE;
            if extended {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            (VIRTUAL_KEY(0), scan, f)
        }
        KeyAction::VirtualKey(vk) => (VIRTUAL_KEY(vk), 0, KEYBD_EVENT_FLAGS(0)),
    };
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_checked(vec![input])
}

#[cfg(not(windows))]
pub fn inject_key(_action: KeyAction, _down: bool) -> bool {
    true
}

#[cfg(windows)]
pub fn inject_unicode_batch(batch: &[UnicodeKeyUnit]) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
        VIRTUAL_KEY,
    };
    if batch.is_empty() {
        return true;
    }
    let inputs: Vec<INPUT> = batch
        .iter()
        .map(|u| {
            let mut flags = KEYEVENTF_UNICODE;
            if !u.down {
                flags |= KEYEVENTF_KEYUP;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: u.unit,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        })
        .collect();
    send_inputs_checked(inputs)
}

#[cfg(not(windows))]
pub fn inject_unicode_batch(_batch: &[UnicodeKeyUnit]) -> bool {
    true
}

#[cfg(windows)]
pub fn inject_mouse_move(nx: i32, ny: i32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_checked(vec![input])
}

#[cfg(not(windows))]
pub fn inject_mouse_move(_nx: i32, _ny: i32) -> bool {
    true
}

#[cfg(windows)]
pub fn inject_mouse_button(button: u8, down: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    };
    const XBUTTON1: u32 = 0x0001;
    const XBUTTON2: u32 = 0x0002;
    let (flags, data) = match (button, down) {
        (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (0, false) => (MOUSEEVENTF_LEFTUP, 0),
        (1, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (1, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (3, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
        (3, false) => (MOUSEEVENTF_XUP, XBUTTON1),
        (4, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
        (4, false) => (MOUSEEVENTF_XUP, XBUTTON2),
        _ => return false,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_checked(vec![input])
}

#[cfg(not(windows))]
pub fn inject_mouse_button(_button: u8, _down: bool) -> bool {
    true
}

#[cfg(windows)]
pub fn inject_wheel(horizontal: bool, delta: i32) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_checked(vec![input])
}

#[cfg(not(windows))]
pub fn inject_wheel(_horizontal: bool, _delta: i32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use darpan_core::input::scancode_to_code;

    #[test]
    fn roundtrip_matches_darpan_core_scancode_table() {
        let codes = [
            "KeyA", "KeyZ", "Digit0", "Digit9", "F1", "F12", "F24", "Escape", "Backquote",
            "Minus", "Equal", "Backspace", "Tab", "BracketLeft", "BracketRight", "Backslash",
            "CapsLock", "Semicolon", "Quote", "Enter", "ShiftLeft", "ShiftRight", "Comma",
            "Period", "Slash", "ControlLeft", "ControlRight", "MetaLeft", "MetaRight",
            "AltLeft", "AltRight", "Space", "ContextMenu", "IntlBackslash", "IntlRo", "IntlYen",
            "Insert", "Delete", "Home", "End", "PageUp", "PageDown", "ArrowUp", "ArrowDown",
            "ArrowLeft", "ArrowRight", "PrintScreen", "ScrollLock", "NumLock", "NumpadDivide",
            "NumpadMultiply", "NumpadSubtract", "NumpadAdd", "NumpadEnter", "NumpadDecimal",
            "NumpadEqual", "NumpadComma", "Numpad0", "Numpad9", "AudioVolumeMute",
            "AudioVolumeDown", "AudioVolumeUp", "MediaPlayPause", "MediaStop", "MediaTrackNext",
            "MediaTrackPrevious", "Lang1", "Lang2", "KanaMode", "Convert", "NonConvert",
        ];
        for code in codes {
            let act = code_to_key_action(code)
                .unwrap_or_else(|| panic!("missing mapping for {code}"));
            match act {
                KeyAction::Scancode { scan, extended } => {
                    assert_eq!(
                        scancode_to_code(scan, extended),
                        Some(code),
                        "roundtrip mismatch for {code}"
                    );
                }
                KeyAction::VirtualKey(_) => panic!("unexpected VK for {code}"),
            }
        }
        // Critical Pause exception
        assert_eq!(
            code_to_key_action("Pause"),
            Some(KeyAction::VirtualKey(VK_PAUSE_CODE))
        );
        assert_eq!(code_to_key_action("UnknownFutureKey"), None);
    }

    #[test]
    fn unicode_surrogate_pair_batching() {
        let batches = encode_unicode_batches("A😀");
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[0][0], UnicodeKeyUnit { unit: 'A' as u16, down: true });
        assert_eq!(batches[0][1], UnicodeKeyUnit { unit: 'A' as u16, down: false });

        // U+1F600 -> D83D DE00
        assert_eq!(batches[1].len(), 4);
        assert_eq!(batches[1][0], UnicodeKeyUnit { unit: 0xD83D, down: true });
        assert_eq!(batches[1][1], UnicodeKeyUnit { unit: 0xDE00, down: true });
        assert_eq!(batches[1][2], UnicodeKeyUnit { unit: 0xD83D, down: false });
        assert_eq!(batches[1][3], UnicodeKeyUnit { unit: 0xDE00, down: false });

        // Nepali digit three (U+0969) and Devanagari phrase preserve exact UTF-16 code units.
        let nep = encode_unicode_batches("३");
        assert_eq!(nep.len(), 1);
        assert_eq!(
            nep[0],
            vec![
                UnicodeKeyUnit { unit: 0x0969, down: true },
                UnicodeKeyUnit { unit: 0x0969, down: false },
            ]
        );
        let phrase = encode_unicode_batches("कक्षा ३");
        assert_eq!(phrase.len(), "कक्षा ३".chars().count());
        assert_eq!(phrase.last().unwrap()[0].unit, 0x0969);
    }

    #[test]
    fn virtual_desktop_normalization_handles_negative_secondary_monitor() {
        // Left secondary monitor at (-1920, 0, 1920x1080), primary at (0, 0, 1920x1080)
        let vdesk = Rect { x: -1920, y: 0, w: 3840, h: 1080 };
        let left_mon = Rect { x: -1920, y: 0, w: 1920, h: 1080 };
        let right_mon = Rect { x: 0, y: 0, w: 1920, h: 1080 };

        let (lx, ly) = normalize_virtual_desktop(0, 0, 1920, 1080, left_mon, vdesk);
        assert!(lx < 20 && ly < 40);

        let (rx, ry) = normalize_virtual_desktop(960, 540, 1920, 1080, right_mon, vdesk);
        // 3/4 across total width (49152), 1/2 height (32768)
        assert!((rx - 49152).abs() <= 40, "rx={rx}");
        assert!((ry - 32768).abs() <= 40, "ry={ry}");

        // Inverted vertical wheel sign
        assert_eq!(win32_wheel_deltas(120, 120), (120, -120));
        assert_eq!(win32_wheel_deltas(0, -240), (0, 240));
    }
}
