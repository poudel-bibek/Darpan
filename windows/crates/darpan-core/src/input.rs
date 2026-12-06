//! Win32 hardware scancode → W3C `KeyboardEvent.code` mapping (`PROTOCOL.md` §10),
//! AltGr (`LCtrl`+`RAlt`) and `0xE0`/`0xE1` handling, held-key & focus-loss tracking,
//! mouse/wheel conversion, and viewer pointer geometry.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// One `key` message to send over `/ws`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: &'static str,
    pub down: bool,
    pub cmd: bool,
}

impl KeyEvent {
    pub const fn new(code: &'static str, down: bool) -> Self {
        Self {
            code,
            down,
            cmd: false,
        }
    }
}

/// Raw Win32 keyboard input fields (`WM_INPUT` `RAWKEYBOARD` or `WM_KEYDOWN` lParam).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawKeyInput {
    /// Hardware PS/2 Set 1 make code (low 7–8 bits).
    pub scancode: u16,
    /// `RI_KEY_E0` (or `lParam` bit 24 extended flag).
    pub extended: bool,
    /// `RI_KEY_E1` (Pause/Break prefix).
    pub extended_e1: bool,
    /// `true` for key press / auto-repeat, `false` for key release (`RI_KEY_BREAK`).
    pub down: bool,
    /// Event timestamp in milliseconds (used to pair Windows synthetic `LCtrl`+`RAlt` AltGr).
    pub timestamp_ms: u32,
}

/// Maps a Win32 Set 1 hardware scancode (`scancode`, `extended` = `0xE0`) to its W3C
/// `KeyboardEvent.code` accepted by `PROTOCOL.md` §10.
///
/// Note: `0xE1` sequences (Pause) are handled by [`KeyboardTracker`]; standalone `0x45`
/// maps to `NumLock`.
pub fn scancode_to_code(scancode: u16, extended: bool) -> Option<&'static str> {
    if extended {
        match scancode {
            0x10 => Some("MediaTrackPrevious"),
            0x19 => Some("MediaTrackNext"),
            0x1C => Some("NumpadEnter"),
            0x1D => Some("ControlRight"),
            0x20 => Some("AudioVolumeMute"),
            0x22 => Some("MediaPlayPause"),
            0x24 => Some("MediaStop"),
            0x2E => Some("AudioVolumeDown"),
            0x30 => Some("AudioVolumeUp"),
            0x35 => Some("NumpadDivide"),
            0x37 => Some("PrintScreen"),
            0x38 => Some("AltRight"),
            0x45 => Some("NumLock"),
            0x46 => Some("Pause"), // Ctrl+Break
            0x47 => Some("Home"),
            0x48 => Some("ArrowUp"),
            0x49 => Some("PageUp"),
            0x4B => Some("ArrowLeft"),
            0x4D => Some("ArrowRight"),
            0x4F => Some("End"),
            0x50 => Some("ArrowDown"),
            0x51 => Some("PageDown"),
            0x52 => Some("Insert"),
            0x53 => Some("Delete"),
            0x5B => Some("MetaLeft"),
            0x5C => Some("MetaRight"),
            0x5D => Some("ContextMenu"),
            _ => None,
        }
    } else {
        match scancode {
            0x01 => Some("Escape"),
            0x02 => Some("Digit1"),
            0x03 => Some("Digit2"),
            0x04 => Some("Digit3"),
            0x05 => Some("Digit4"),
            0x06 => Some("Digit5"),
            0x07 => Some("Digit6"),
            0x08 => Some("Digit7"),
            0x09 => Some("Digit8"),
            0x0A => Some("Digit9"),
            0x0B => Some("Digit0"),
            0x0C => Some("Minus"),
            0x0D => Some("Equal"),
            0x0E => Some("Backspace"),
            0x0F => Some("Tab"),
            0x10 => Some("KeyQ"),
            0x11 => Some("KeyW"),
            0x12 => Some("KeyE"),
            0x13 => Some("KeyR"),
            0x14 => Some("KeyT"),
            0x15 => Some("KeyY"),
            0x16 => Some("KeyU"),
            0x17 => Some("KeyI"),
            0x18 => Some("KeyO"),
            0x19 => Some("KeyP"),
            0x1A => Some("BracketLeft"),
            0x1B => Some("BracketRight"),
            0x1C => Some("Enter"),
            0x1D => Some("ControlLeft"),
            0x1E => Some("KeyA"),
            0x1F => Some("KeyS"),
            0x20 => Some("KeyD"),
            0x21 => Some("KeyF"),
            0x22 => Some("KeyG"),
            0x23 => Some("KeyH"),
            0x24 => Some("KeyJ"),
            0x25 => Some("KeyK"),
            0x26 => Some("KeyL"),
            0x27 => Some("Semicolon"),
            0x28 => Some("Quote"),
            0x29 => Some("Backquote"),
            0x2A => Some("ShiftLeft"),
            0x2B => Some("Backslash"),
            0x2C => Some("KeyZ"),
            0x2D => Some("KeyX"),
            0x2E => Some("KeyC"),
            0x2F => Some("KeyV"),
            0x30 => Some("KeyB"),
            0x31 => Some("KeyN"),
            0x32 => Some("KeyM"),
            0x33 => Some("Comma"),
            0x34 => Some("Period"),
            0x35 => Some("Slash"),
            0x36 => Some("ShiftRight"),
            0x37 => Some("NumpadMultiply"),
            0x38 => Some("AltLeft"),
            0x39 => Some("Space"),
            0x3A => Some("CapsLock"),
            0x3B => Some("F1"),
            0x3C => Some("F2"),
            0x3D => Some("F3"),
            0x3E => Some("F4"),
            0x3F => Some("F5"),
            0x40 => Some("F6"),
            0x41 => Some("F7"),
            0x42 => Some("F8"),
            0x43 => Some("F9"),
            0x44 => Some("F10"),
            0x45 => Some("NumLock"),
            0x46 => Some("ScrollLock"),
            0x47 => Some("Numpad7"),
            0x48 => Some("Numpad8"),
            0x49 => Some("Numpad9"),
            0x4A => Some("NumpadSubtract"),
            0x4B => Some("Numpad4"),
            0x4C => Some("Numpad5"),
            0x4D => Some("Numpad6"),
            0x4E => Some("NumpadAdd"),
            0x4F => Some("Numpad1"),
            0x50 => Some("Numpad2"),
            0x51 => Some("Numpad3"),
            0x52 => Some("Numpad0"),
            0x53 => Some("NumpadDecimal"),
            0x54 => Some("PrintScreen"), // Alt+PrintScreen (SysRq)
            0x56 => Some("IntlBackslash"),
            0x57 => Some("F11"),
            0x58 => Some("F12"),
            0x59 => Some("NumpadEqual"),
            0x64 => Some("F13"),
            0x65 => Some("F14"),
            0x66 => Some("F15"),
            0x67 => Some("F16"),
            0x68 => Some("F17"),
            0x69 => Some("F18"),
            0x6A => Some("F19"),
            0x6B => Some("F20"),
            0x6C => Some("F21"),
            0x6D => Some("F22"),
            0x6E => Some("F23"),
            0x70 => Some("KanaMode"),
            0x71 | 0xF1 => Some("Lang2"),
            0x72 | 0xF2 => Some("Lang1"),
            0x73 => Some("IntlRo"),
            0x76 => Some("F24"),
            0x79 => Some("Convert"),
            0x7B => Some("NonConvert"),
            0x7D => Some("IntlYen"),
            0x7E => Some("NumpadComma"),
            _ => None,
        }
    }
}

/// Stateful Win32 keyboard translator and held-key tracker.
///
/// Handles:
/// * `0xE1 0x1D` + `0x45` Pause sequence without leaking a stray `ControlLeft`.
/// * Fake `0xE0 0x2A` / `0xE0 0x36` legacy shift prefixes emitted around PrintScreen/nav keys.
/// * Windows AltGr injection: pressing physical Right Alt on AltGr layouts injects a synthetic
///   `ControlLeft` with the same timestamp right before `AltRight`. When detected, the synthetic
///   `ControlLeft` is rolled back (never left stuck on the host) and `AltRight` is sent cleanly.
/// * Auto-repeat (`d: true` repeated while held) and unmatched key-up suppression.
/// * Focus-loss release via [`reset`](Self::reset) (returning `true` when caller should send `rel`).
#[derive(Debug, Default)]
pub struct KeyboardTracker {
    held: HashSet<&'static str>,
    expect_pause_45: Option<bool>,
    /// Timestamp of the last `ControlLeft` press (for same-timestamp Windows AltGr detection).
    last_lctrl_down_ms: Option<u32>,
    /// True while AltGr suppressed a synthetic `ControlLeft` that Windows will later release.
    altgr_active: bool,
}

impl KeyboardTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_idle(&self) -> bool {
        self.held.is_empty()
    }

    pub fn is_held(&self, code: &str) -> bool {
        self.held.contains(code)
    }

    /// Translates one raw Win32 key event into zero or more protocol `key` events.
    pub fn process(&mut self, input: RawKeyInput) -> Vec<KeyEvent> {
        let mut out = Vec::new();

        // Pause arrives as two events: (0x1D, E1) followed by (0x45, no E1).
        if input.extended_e1 && input.scancode == 0x1D {
            self.expect_pause_45 = Some(input.down);
            return out;
        }
        if let Some(expected_down) = self.expect_pause_45.take() {
            if input.scancode == 0x45 && !input.extended && !input.extended_e1 {
                self.emit("Pause", expected_down && input.down, &mut out);
                return out;
            }
        }

        // Ignore synthetic extended fake-shift prefixes (0xE0 0x2A / 0xE0 0x36) and 0xFF overrun.
        if input.scancode == 0xFF || (input.extended && matches!(input.scancode, 0x2A | 0x36)) {
            return out;
        }

        let Some(code) = scancode_to_code(input.scancode, input.extended) else {
            return out;
        };

        // AltGr detection: on Windows international layouts, pressing AltGr sends synthetic
        // ControlLeft down + AltRight down with identical timestamps, and ControlLeft up + AltRight up.
        if code == "ControlLeft" {
            if input.down {
                if self.altgr_active {
                    // Auto-repeat of synthetic ControlLeft while AltGr is held: ignore.
                    return out;
                }
                self.last_lctrl_down_ms = Some(input.timestamp_ms);
            } else {
                self.last_lctrl_down_ms = None;
                if self.altgr_active {
                    // Release of the synthetic ControlLeft that paired with AltGr.
                    self.altgr_active = false;
                    return out;
                }
            }
        } else if code == "AltRight" {
            if input.down {
                if self.last_lctrl_down_ms == Some(input.timestamp_ms)
                    && self.held.contains("ControlLeft")
                {
                    // Roll back the synthetic ControlLeft immediately before pressing AltRight.
                    self.held.remove("ControlLeft");
                    out.push(KeyEvent::new("ControlLeft", false));
                    self.altgr_active = true;
                    self.last_lctrl_down_ms = None;
                }
            } else if !self.held.contains("ControlLeft") {
                // AltRight up ends AltGr state even if Windows sends AltRight up before LCtrl up.
                // Keep altgr_active cleared only if LCtrl wasn't already pending, or clear it safely:
                // if LCtrl up arrives next, !held.contains("ControlLeft") ignores it cleanly anyway.
                self.altgr_active = false;
            }
        } else if input.down {
            // Any other key pressed clears the AltGr pairing window.
            self.last_lctrl_down_ms = None;
        }

        self.emit(code, input.down, &mut out);
        out
    }

    fn emit(&mut self, code: &'static str, down: bool, out: &mut Vec<KeyEvent>) {
        if down {
            // Auto-repeat sends another d:true (the host synthesizes repeat).
            self.held.insert(code);
            out.push(KeyEvent::new(code, true));
        } else if self.held.remove(code) {
            out.push(KeyEvent::new(code, false));
        }
    }

    /// Clears all held keys (on focus loss / disconnect). Returns `true` if any key was held
    /// so the caller knows to send `{"t":"rel"}`.
    pub fn reset(&mut self) -> bool {
        let had_held = !self.held.is_empty();
        self.held.clear();
        self.expect_pause_45 = None;
        self.last_lctrl_down_ms = None;
        self.altgr_active = false;
        had_held
    }

    /// Releases every currently held key explicitly as `KeyEvent(code, false)` in deterministic
    /// order, and resets state.
    pub fn release_all_events(&mut self) -> Vec<KeyEvent> {
        let mut codes: Vec<&'static str> = self.held.drain().collect();
        codes.sort_unstable();
        self.expect_pause_45 = None;
        self.last_lctrl_down_ms = None;
        self.altgr_active = false;
        codes.into_iter().map(|c| KeyEvent::new(c, false)).collect()
    }

    /// Builds a toolbar shortcut sequence: press in order, release in reverse.
    pub fn combo(codes: &[&'static str]) -> Vec<KeyEvent> {
        let mut out = Vec::with_capacity(codes.len() * 2);
        for &c in codes {
            out.push(KeyEvent::new(c, true));
        }
        for &c in codes.iter().rev() {
            out.push(KeyEvent::new(c, false));
        }
        out
    }
}

/// Mouse button mapping to `PROTOCOL.md` §5 DOM numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

impl MouseButton {
    pub const fn protocol_id(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
            Self::Back => 3,
            Self::Forward => 4,
        }
    }

    /// Maps an index where 0=left, 1=right, 2=middle, 3=back, 4=forward (Mac/NS order)
    /// or Win32 XBUTTON (1=back, 2=forward).
    pub const fn from_win32_xbutton(xbutton: u16) -> Option<Self> {
        match xbutton {
            1 => Some(Self::Back),
            2 => Some(Self::Forward),
            _ => None,
        }
    }
}

/// Accumulates fractional scroll deltas into `PROTOCOL.md` §5 `wh` units (1/120 notch).
///
/// On Windows:
/// * `WM_MOUSEWHEEL` `delta > 0` means scroll UP (away from user) → `PROTOCOL.md` `dy < 0`, so
///   vertical deltas are negated.
/// * `WM_MOUSEHWHEEL` `delta > 0` means scroll RIGHT → `PROTOCOL.md` `dx > 0` (same sign).
#[derive(Debug, Clone)]
pub struct WheelAccumulator {
    pub speed: f64,
    pub invert: bool,
    rx: f64,
    ry: f64,
}

impl Default for WheelAccumulator {
    fn default() -> Self {
        Self::new(1.0, false)
    }
}

impl WheelAccumulator {
    pub fn new(speed: f64, invert: bool) -> Self {
        Self {
            speed,
            invert,
            rx: 0.0,
            ry: 0.0,
        }
    }

    /// Feeds Windows `WM_MOUSEWHEEL` (`delta_y`, 120 = 1 notch up) and `WM_MOUSEHWHEEL`
    /// (`delta_x`, 120 = 1 notch right), returning `(dx, dy)` in protocol 1/120-notch units.
    pub fn add_win32(&mut self, delta_x: f64, delta_y: f64) -> Option<(i32, i32)> {
        if !delta_x.is_finite() || !delta_y.is_finite() {
            return None;
        }
        let k = self.speed * if self.invert { -1.0 } else { 1.0 };
        self.rx += delta_x * k;
        self.ry -= delta_y * k;
        let dx = self.rx.trunc() as i32;
        let dy = self.ry.trunc() as i32;
        if dx == 0 && dy == 0 {
            return None;
        }
        self.rx -= dx as f64;
        self.ry -= dy as f64;
        Some((dx, dy))
    }

    pub fn reset(&mut self) {
        self.rx = 0.0;
        self.ry = 0.0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScaleMode {
    Fit,
    Actual,
}

impl ScaleMode {
    pub fn from_str_name(s: &str) -> Option<Self> {
        match s {
            "fit" => Some(Self::Fit),
            "actual" => Some(Self::Actual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size2D {
    pub width: f64,
    pub height: f64,
}

impl Size2D {
    pub const fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point2D {
    pub x: f64,
    pub y: f64,
}

impl Point2D {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect2D {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect2D {
    pub const ZERO: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };
}

/// Computes the video rectangle inside the viewer and maps view coordinates to stream pixels.
/// Matches `VideoGeometry` in `mac/Sources/DarpanCore/Input.swift`.
pub struct VideoGeometry;

impl VideoGeometry {
    pub fn video_rect(
        mode: ScaleMode,
        stream: Size2D,
        bounds: Size2D,
        backing_scale: f64,
        pointer: Option<Point2D>,
    ) -> Rect2D {
        if stream.width <= 0.0
            || stream.height <= 0.0
            || bounds.width <= 0.0
            || bounds.height <= 0.0
            || !stream.width.is_finite()
            || !stream.height.is_finite()
            || !bounds.width.is_finite()
            || !bounds.height.is_finite()
        {
            return Rect2D::ZERO;
        }
        let scale = if backing_scale.is_finite() && backing_scale >= 1.0 {
            backing_scale
        } else {
            1.0
        };
        match mode {
            ScaleMode::Fit => {
                let s = (bounds.width / stream.width).min(bounds.height / stream.height);
                let w = (stream.width * s * scale).floor().max(1.0) / scale;
                let h = (stream.height * s * scale).floor().max(1.0) / scale;
                let x = ((bounds.width - w) / 2.0 * scale).round() / scale;
                let y = ((bounds.height - h) / 2.0 * scale).round() / scale;
                Rect2D {
                    x,
                    y,
                    width: w,
                    height: h,
                }
            }
            ScaleMode::Actual => {
                let w = stream.width / scale;
                let h = stream.height / scale;
                let origin = |content: f64, view: f64, p: Option<f64>| -> f64 {
                    if content <= view {
                        ((view - content) / 2.0 * scale).round() / scale
                    } else {
                        let f = (p.unwrap_or(view / 2.0) / view).clamp(0.0, 1.0);
                        (-(content - view) * f * scale).round() / scale
                    }
                };
                Rect2D {
                    x: origin(w, bounds.width, pointer.map(|p| p.x)),
                    y: origin(h, bounds.height, pointer.map(|p| p.y)),
                    width: w,
                    height: h,
                }
            }
        }
    }

    /// Maps a view point `p` inside `video_rect` to clamped stream pixel coordinates.
    pub fn stream_point(
        p: Point2D,
        video_rect: Rect2D,
        stream_width: u32,
        stream_height: u32,
    ) -> (u32, u32) {
        if video_rect.width <= 0.0
            || video_rect.height <= 0.0
            || stream_width == 0
            || stream_height == 0
        {
            return (0, 0);
        }
        let fx = ((p.x - video_rect.x) * (stream_width as f64) / video_rect.width).floor();
        let fy = ((p.y - video_rect.y) * (stream_height as f64) / video_rect.height).floor();
        let x = if fx.is_finite() {
            fx.clamp(0.0, (stream_width - 1) as f64) as u32
        } else {
            0
        };
        let y = if fy.is_finite() {
            fy.clamp(0.0, (stream_height - 1) as f64) as u32
        } else {
            0
        };
        (x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_protocol_codes() -> HashSet<String> {
        let mut s: HashSet<String> = [
            "Escape",
            "Backquote",
            "Minus",
            "Equal",
            "Backspace",
            "Tab",
            "BracketLeft",
            "BracketRight",
            "Backslash",
            "CapsLock",
            "Semicolon",
            "Quote",
            "Enter",
            "ShiftLeft",
            "ShiftRight",
            "Comma",
            "Period",
            "Slash",
            "ControlLeft",
            "ControlRight",
            "MetaLeft",
            "MetaRight",
            "AltLeft",
            "AltRight",
            "Space",
            "ContextMenu",
            "IntlBackslash",
            "IntlRo",
            "IntlYen",
            "Insert",
            "Delete",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "PrintScreen",
            "ScrollLock",
            "Pause",
            "NumLock",
            "NumpadDivide",
            "NumpadMultiply",
            "NumpadSubtract",
            "NumpadAdd",
            "NumpadEnter",
            "NumpadDecimal",
            "NumpadEqual",
            "NumpadComma",
            "AudioVolumeMute",
            "AudioVolumeDown",
            "AudioVolumeUp",
            "MediaPlayPause",
            "MediaStop",
            "MediaTrackNext",
            "MediaTrackPrevious",
            "Lang1",
            "Lang2",
            "KanaMode",
            "Convert",
            "NonConvert",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        for c in 'A'..='Z' {
            s.insert(format!("Key{c}"));
        }
        for d in 0..=9 {
            s.insert(format!("Digit{d}"));
            s.insert(format!("Numpad{d}"));
        }
        for f in 1..=24 {
            s.insert(format!("F{f}"));
        }
        s
    }

    #[test]
    fn all_win32_scancodes_map_to_valid_protocol_section_10_codes() {
        let valid = valid_protocol_codes();
        let mut produced = HashSet::new();
        for extended in [false, true] {
            for sc in 0u16..=0xFF {
                if let Some(code) = scancode_to_code(sc, extended) {
                    assert!(
                        valid.contains(code),
                        "scancode 0x{sc:02x} (e0={extended}) -> {code} not in PROTOCOL.md §10"
                    );
                    produced.insert(code.to_string());
                }
            }
        }
        for c in 'A'..='Z' {
            assert!(produced.contains(&format!("Key{c}")), "missing Key{c}");
        }
        for d in 0..=9 {
            assert!(produced.contains(&format!("Digit{d}")), "missing Digit{d}");
            assert!(
                produced.contains(&format!("Numpad{d}")),
                "missing Numpad{d}"
            );
        }
        for f in 1..=24 {
            assert!(produced.contains(&format!("F{f}")), "missing F{f}");
        }
        assert_eq!(scancode_to_code(0x1E, false), Some("KeyA"));
        assert_eq!(scancode_to_code(0x1C, false), Some("Enter"));
        assert_eq!(scancode_to_code(0x1C, true), Some("NumpadEnter"));
        assert_eq!(scancode_to_code(0x0E, false), Some("Backspace"));
        assert_eq!(scancode_to_code(0x53, true), Some("Delete"));
        assert_eq!(scancode_to_code(0x48, true), Some("ArrowUp"));
        assert_eq!(scancode_to_code(0x5B, true), Some("MetaLeft"));
        assert_eq!(scancode_to_code(0x5C, true), Some("MetaRight"));
    }

    #[test]
    fn keyboard_tracker_handles_e1_pause_altgr_repeat_and_focus_loss() {
        let mut kb = KeyboardTracker::new();
        let ev = |sc, e0, e1, down, ts| RawKeyInput {
            scancode: sc,
            extended: e0,
            extended_e1: e1,
            down,
            timestamp_ms: ts,
        };

        // Pause (E1 1D + 45) must not emit ControlLeft.
        assert_eq!(kb.process(ev(0x1D, false, true, true, 10)), vec![]);
        assert_eq!(
            kb.process(ev(0x45, false, false, true, 10)),
            vec![KeyEvent::new("Pause", true)]
        );
        assert_eq!(kb.process(ev(0x1D, false, true, false, 20)), vec![]);
        assert_eq!(
            kb.process(ev(0x45, false, false, false, 20)),
            vec![KeyEvent::new("Pause", false)]
        );
        assert!(kb.is_idle());

        // Fake E0 2A shift prefix before PrintScreen is ignored.
        assert_eq!(kb.process(ev(0x2A, true, false, true, 30)), vec![]);
        assert_eq!(
            kb.process(ev(0x37, true, false, true, 30)),
            vec![KeyEvent::new("PrintScreen", true)]
        );
        assert_eq!(
            kb.process(ev(0x37, true, false, false, 40)),
            vec![KeyEvent::new("PrintScreen", false)]
        );
        assert_eq!(kb.process(ev(0x2A, true, false, false, 40)), vec![]);
        assert!(kb.is_idle());

        // Windows AltGr: synthetic LCtrl down + RAlt down with same timestamp rolls back LCtrl.
        assert_eq!(
            kb.process(ev(0x1D, false, false, true, 100)),
            vec![KeyEvent::new("ControlLeft", true)]
        );
        assert_eq!(
            kb.process(ev(0x38, true, false, true, 100)),
            vec![
                KeyEvent::new("ControlLeft", false),
                KeyEvent::new("AltRight", true),
            ]
        );
        assert!(!kb.is_held("ControlLeft"));
        assert!(kb.is_held("AltRight"));
        // Synthetic LCtrl repeat & release ignored while AltGr is active.
        assert_eq!(kb.process(ev(0x1D, false, false, true, 150)), vec![]);
        assert_eq!(kb.process(ev(0x1D, false, false, false, 200)), vec![]);
        assert_eq!(
            kb.process(ev(0x38, true, false, false, 200)),
            vec![KeyEvent::new("AltRight", false)]
        );
        assert!(kb.is_idle());

        // Real LCtrl held earlier + RAlt pressed later (different timestamp): both stay held.
        assert_eq!(
            kb.process(ev(0x1D, false, false, true, 300)),
            vec![KeyEvent::new("ControlLeft", true)]
        );
        assert_eq!(
            kb.process(ev(0x38, true, false, true, 350)),
            vec![KeyEvent::new("AltRight", true)]
        );
        assert!(kb.is_held("ControlLeft") && kb.is_held("AltRight"));

        // Focus loss: release_all_events releases both cleanly.
        let rel = kb.release_all_events();
        assert_eq!(
            rel,
            vec![
                KeyEvent::new("AltRight", false),
                KeyEvent::new("ControlLeft", false),
            ]
        );
        assert!(kb.is_idle());
        assert!(!kb.reset());

        // Auto-repeat & unmatched key-up.
        assert_eq!(
            kb.process(ev(0x20, false, false, true, 400)),
            vec![KeyEvent::new("KeyD", true)]
        );
        assert_eq!(
            kb.process(ev(0x20, false, false, true, 430)),
            vec![KeyEvent::new("KeyD", true)]
        );
        assert_eq!(
            kb.process(ev(0x20, false, false, false, 460)),
            vec![KeyEvent::new("KeyD", false)]
        );
        assert_eq!(kb.process(ev(0x20, false, false, false, 470)), vec![]);

        assert_eq!(
            KeyboardTracker::combo(&["ControlLeft", "AltLeft", "KeyT"]),
            vec![
                KeyEvent::new("ControlLeft", true),
                KeyEvent::new("AltLeft", true),
                KeyEvent::new("KeyT", true),
                KeyEvent::new("KeyT", false),
                KeyEvent::new("AltLeft", false),
                KeyEvent::new("ControlLeft", false),
            ]
        );
    }

    #[test]
    fn wheel_mouse_and_pointer_geometry() {
        let mut w = WheelAccumulator::default();
        // Win32 WM_MOUSEWHEEL +120 = scroll up -> protocol dy = -120.
        assert_eq!(w.add_win32(0.0, 120.0), Some((0, -120)));
        // Win32 WM_MOUSEWHEEL -120 = scroll down -> protocol dy = +120.
        assert_eq!(w.add_win32(0.0, -120.0), Some((0, 120)));
        // Win32 WM_MOUSEHWHEEL +120 = scroll right -> protocol dx = +120.
        assert_eq!(w.add_win32(120.0, 0.0), Some((120, 0)));

        // Fractional carryover with speed scaling.
        let mut slow = WheelAccumulator::new(0.25, false);
        assert_eq!(slow.add_win32(0.0, -2.0), None); // +0.5
        assert_eq!(slow.add_win32(0.0, -2.0), Some((0, 1))); // +1.0 -> 1

        let mut inv = WheelAccumulator::new(2.0, true);
        assert_eq!(inv.add_win32(0.0, -10.0), Some((0, -20)));

        assert_eq!(MouseButton::Left.protocol_id(), 0);
        assert_eq!(MouseButton::Middle.protocol_id(), 1);
        assert_eq!(MouseButton::Right.protocol_id(), 2);
        assert_eq!(MouseButton::from_win32_xbutton(1).map(MouseButton::protocol_id), Some(3));
        assert_eq!(MouseButton::from_win32_xbutton(2).map(MouseButton::protocol_id), Some(4));
        assert_eq!(MouseButton::from_win32_xbutton(3), None);

        // Pointer geometry (exact Mac test vectors).
        let r = VideoGeometry::video_rect(
            ScaleMode::Fit,
            Size2D::new(2560.0, 1440.0),
            Size2D::new(1000.0, 700.0),
            2.0,
            None,
        );
        assert_eq!(r.width, 1000.0);
        assert_eq!(r.height, 562.5);
        assert_eq!(r.y, 69.0);
        assert_eq!(
            VideoGeometry::stream_point(Point2D::new(500.0, 69.0 + 281.25), r, 2560, 1440),
            (1280, 720)
        );
        assert_eq!(
            VideoGeometry::stream_point(Point2D::new(-5.0, 10.0), r, 2560, 1440),
            (0, 0)
        );
        assert_eq!(
            VideoGeometry::stream_point(Point2D::new(1000.0, 700.0), r, 2560, 1440),
            (2559, 1439)
        );

        let bounds = Size2D::new(1000.0, 800.0);
        for x in [0.0, 250.0, 500.0, 999.0] {
            let a = VideoGeometry::video_rect(
                ScaleMode::Actual,
                Size2D::new(2560.0, 1440.0),
                bounds,
                2.0,
                Some(Point2D::new(x, 400.0)),
            );
            assert_eq!(a.width, 1280.0);
            assert_eq!(a.y, 40.0);
            let q = VideoGeometry::stream_point(Point2D::new(x, 400.0), a, 2560, 1440);
            assert!((q.0 as i32 - (x * 2.56) as i32).abs() <= 1);
        }
    }
}
