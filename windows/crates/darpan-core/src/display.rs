//! Display modes, `res.fit` sizing, multi-monitor metadata, `InEffect` diagnostics, and per-computer
//! viewer preferences (`PROTOCOL.md` §3, §8).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::input::ScaleMode;

/// A remote screen resolution (`modes`, `res`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayMode {
    pub w: u32,
    pub h: u32,
}

impl DisplayMode {
    pub const fn new(w: u32, h: u32) -> Self {
        Self { w, h }
    }

    /// Remote resolution that best fills a window of `(width, height)` device pixels: must fit,
    /// and area counts less the more the aspect ratio differs.
    pub fn best_for(window_w: f64, window_h: f64, modes: &[DisplayMode]) -> Option<DisplayMode> {
        if window_w <= 0.0 || window_h <= 0.0 || !window_w.is_finite() || !window_h.is_finite() {
            return None;
        }
        let ar = window_w / window_h;
        let mut best = None;
        let mut best_score = -1.0f64;
        for &m in modes {
            if m.w == 0 || m.h == 0 || (m.w as f64) > window_w || (m.h as f64) > window_h {
                continue;
            }
            let diff = ((m.w as f64 / m.h as f64) - ar).abs().min(0.9);
            let score = (m.w as f64 * m.h as f64) * (1.0 - diff);
            if score > best_score {
                best_score = score;
                best = Some(m);
            }
        }
        best
    }
}

impl fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{}", self.w, self.h)
    }
}

/// One active host monitor from `modes.monitors` (`PROTOCOL.md` multi-monitor extension).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    #[serde(default)]
    pub primary: bool,
}

/// The host's desktop made exactly the viewer's size, drawn at a GNOME scale (`res.fit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Fit {
    pub w: u32,
    pub h: u32,
    /// Scale percentage (e.g., 100, 125, 150, 175, 200).
    pub scale: u16,
}

impl Fit {
    /// Host limit: 640×480 min, 4096 max side (H.264), both sides scaled down together.
    pub const MAX_SIDE: u32 = 4096;
    pub const MIN_WIDTH: u32 = 640;
    pub const MIN_HEIGHT: u32 = 480;
    pub const STANDARD_SCALES: [u16; 5] = [100, 125, 150, 175, 200];

    pub const fn new(w: u32, h: u32, scale: u16) -> Self {
        Self { w, h, scale }
    }

    /// Rounds device-pixel view dimensions down to even numbers; returns `None` below 640×480.
    pub fn request(width_px: f64, height_px: f64, scale: u16) -> Option<Self> {
        if !width_px.is_finite() || !height_px.is_finite() || width_px < 0.0 || height_px < 0.0 {
            return None;
        }
        let w = (width_px as u32) / 2 * 2;
        let h = (height_px as u32) / 2 * 2;
        if w >= Self::MIN_WIDTH && h >= Self::MIN_HEIGHT {
            Some(Self { w, h, scale })
        } else {
            None
        }
    }

    /// Whether `fitted` (what the host made) answers this request, accounting for `MAX_SIDE`.
    pub fn is_answered_by(&self, fitted: Option<Fit>) -> bool {
        let Some(f) = fitted else {
            return false;
        };
        if f.scale != self.scale {
            return false;
        }
        let longest = self.w.max(self.h).max(1) as f64;
        let k = (Self::MAX_SIDE as f64 / longest).min(1.0);
        let expect_w = ((self.w as f64 * k) as u32) / 2 * 2;
        let expect_h = ((self.h as f64 * k) as u32) / 2 * 2;
        f.w == expect_w && f.h == expect_h
    }

    /// Maps a Windows/Retina backing scale factor (e.g. `1.0`, `1.25`, `1.5`, `1.75`, `2.0`)
    /// to its closest standard percentage bucket for per-DPI memory and defaults.
    pub fn dpi_bucket(backing_scale: f64) -> u16 {
        let pct = (backing_scale.clamp(1.0, 2.5) * 100.0).round() as i32;
        *Self::STANDARD_SCALES
            .iter()
            .min_by_key(|&&s| (s as i32 - pct).abs())
            .unwrap_or(&100)
    }

    /// Picks the scale to request: viewer's explicit choice if offered, else natural scale for
    /// `backing_scale` (100/125/150/175/200 % if offered, falling back to 200 % for >= 1.75x or
    /// 100 % for < 1.75x), else the first offered scale; `None` if `offered` is empty.
    pub fn scale(chosen: u16, backing_scale: f64, offered: &[u16]) -> Option<u16> {
        if offered.is_empty() {
            return None;
        }
        if chosen > 0 && offered.contains(&chosen) {
            return Some(chosen);
        }
        let exact_bucket = Self::dpi_bucket(backing_scale);
        if offered.contains(&exact_bucket) {
            return Some(exact_bucket);
        }
        let fallback = if backing_scale >= 1.75 { 200 } else { 100 };
        if offered.contains(&fallback) {
            return Some(fallback);
        }
        offered.first().copied()
    }
}

impl fmt::Display for Fit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}×{}", self.w, self.h)
    }
}

/// Active H.264 stream parameters announced by `{"t":"stream",...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    pub id: u16,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub encoder: String,
    /// `444` for High 4:4:4 Predictive, otherwise `420`.
    pub chroma: u16,
    /// `"vulkan"`, `"cuda"`, `"software"`, or `None` on pre-1.4.1 hosts.
    pub api: Option<String>,
}

impl StreamInfo {
    pub fn new(
        id: u16,
        width: u32,
        height: u32,
        fps: u16,
        encoder: impl Into<String>,
        chroma: u16,
        api: Option<String>,
    ) -> Self {
        Self {
            id,
            width,
            height,
            fps,
            encoder: encoder.into(),
            chroma,
            api,
        }
    }
}

/// Host display & multi-monitor state announced by `{"t":"modes",...}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modes {
    pub output: Option<String>,
    pub current: Option<DisplayMode>,
    pub native: Option<DisplayMode>,
    pub modes: Vec<DisplayMode>,
    pub changed: bool,
    pub fit_scales: Vec<u16>,
    pub fitted: Option<Fit>,
    pub monitors: Vec<MonitorInfo>,
    /// Active monitor selection: a monitor name (e.g. `"DP-0"`) or `"all"`.
    pub monitor: Option<String>,
}

/// Human-readable "In effect" summary comparing the active stream against the viewer's choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InEffect {
    pub picture: String,
    pub colour: String,
    pub encoding: String,
    pub bitrate: Option<String>,
    /// Chosen settings that are not currently in effect (e.g., GPU memory fallback).
    pub notes: Vec<String>,
}

impl InEffect {
    /// Host gives 4:4:4 from this bitrate ceiling up to a viewer advertising `h264-444`.
    pub const FULL_COLOUR_KBPS: u32 = 25_000;

    pub fn new(
        s: &StreamInfo,
        target_kbps: Option<f64>,
        chosen_kbps: u32,
        full_gpu: bool,
        decodes_full_colour: bool,
    ) -> Self {
        let software = s.api.as_deref() == Some("software")
            || (s.api.is_none() && s.encoder == "x264");
        let shown_fps = if software { s.fps.min(30) } else { s.fps };
        let picture = format!("{}×{}, {} fps", s.width, s.height, shown_fps);
        let colour = if s.chroma == 444 {
            "Full colour (4:4:4)".to_string()
        } else {
            "Standard colour (4:2:0)".to_string()
        };
        let encoding = match s.api.as_deref() {
            Some("cuda") => "On the GPU, using more of it (CUDA)".to_string(),
            Some("vulkan") => "On the GPU (Vulkan)".to_string(),
            _ if software => "On the processor (no GPU)".to_string(),
            _ => "On the GPU".to_string(),
        };
        let bitrate = target_kbps.and_then(|t| {
            if !(t > 0.0) || !t.is_finite() {
                return None;
            }
            let now = format!("{:.1} Mbit/s now", t / 1000.0);
            if chosen_kbps > 0 && t < (chosen_kbps as f64) * 0.9 {
                Some(format!("{now}, below the {} chosen", chosen_kbps / 1000))
            } else {
                Some(now)
            }
        });
        let mut notes = Vec::new();
        if software {
            notes.push(
                "The Linux computer is encoding on its processor: its GPU isn't available right now."
                    .to_string(),
            );
        }
        if full_gpu && s.api.as_deref() == Some("vulkan") {
            notes.push("More GPU isn't in use right now.".to_string());
        }
        if decodes_full_colour
            && chosen_kbps >= Self::FULL_COLOUR_KBPS
            && s.chroma != 444
            && !software
        {
            notes.push("Full colour isn't in use right now.".to_string());
        }
        Self {
            picture,
            colour,
            encoding,
            bitrate,
            notes,
        }
    }
}

/// Per-computer viewer preferences (JSON-serializable, sanitized on load).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerPrefs {
    pub scale: ScaleMode,
    /// Chosen bitrate ceiling in kbit/s (one of `QUALITIES`).
    pub quality: u32,
    pub fps: u16,
    /// Allow host CUDA NVENC ("full" GPU mode).
    pub full_gpu: bool,
    pub scroll_speed: f64,
    pub invert_scroll: bool,
    pub show_stats: bool,
    /// Forward Windows system shortcuts (`Alt+Tab`, `Win+...`) via low-level keyboard hook.
    pub capture_system_keys: bool,
    pub sound: bool,
    /// Pause video with a frosted scrim after 15 s while the viewer window is unfocused.
    pub pause_when_inactive: bool,
    /// Per-DPI fit scale memory: maps DPI bucket (e.g. `100`, `125`, `150`, `175`, `200`) to
    /// the viewer's chosen remote GNOME scale %.
    pub fit_scale_by_dpi: BTreeMap<u16, u16>,
    /// Last selected host monitor (`"all"` or monitor name like `"DP-0"`).
    pub monitor: Option<String>,
}

impl Default for ViewerPrefs {
    fn default() -> Self {
        Self {
            scale: ScaleMode::Fit,
            quality: 15_000,
            fps: 60,
            full_gpu: false,
            scroll_speed: 1.0,
            invert_scroll: false,
            show_stats: false,
            capture_system_keys: false,
            sound: true,
            pause_when_inactive: true,
            fit_scale_by_dpi: BTreeMap::new(),
            monitor: None,
        }
    }
}

impl ViewerPrefs {
    pub const QUALITIES: [u32; 4] = [6_000, 15_000, 30_000, 50_000];
    pub const FRAME_RATES: [u16; 3] = [30, 60, 120];

    /// Maps a saved or legacy bitrate to the nearest supported choice.
    pub fn sanitize_quality(q: u32) -> u32 {
        match q {
            6_000 | 15_000 | 30_000 | 50_000 => q,
            3_000 => 6_000,
            20_000 => 30_000,
            _ => 15_000,
        }
    }

    /// Clamps and validates all fields after loading from JSON/disk.
    pub fn sanitized(mut self) -> Self {
        self.quality = Self::sanitize_quality(self.quality);
        if !Self::FRAME_RATES.contains(&self.fps) {
            self.fps = 60;
        }
        self.scroll_speed = if self.scroll_speed.is_finite() {
            self.scroll_speed.clamp(0.25, 3.0)
        } else {
            1.0
        };
        self.fit_scale_by_dpi
            .retain(|&dpi, scale| (50..=400).contains(&dpi) && (50..=400).contains(scale));
        if self.monitor.as_deref().is_some_and(str::is_empty) {
            self.monitor = None;
        }
        self
    }

    /// Parses a JSON object tolerating missing, unknown, or out-of-range fields.
    pub fn from_json_value(v: &serde_json::Value) -> Self {
        let mut p = Self::default();
        let Some(obj) = v.as_object() else {
            return p;
        };
        if let Some(s) = obj.get("scale").and_then(|x| x.as_str()) {
            if let Some(m) = ScaleMode::from_str_name(s) {
                p.scale = m;
            }
        }
        if let Some(q) = obj.get("quality").and_then(|x| x.as_u64()) {
            p.quality = Self::sanitize_quality(q.min(u32::MAX as u64) as u32);
        }
        if let Some(f) = obj.get("fps").and_then(|x| x.as_u64()) {
            if let Ok(f16) = u16::try_from(f) {
                if Self::FRAME_RATES.contains(&f16) {
                    p.fps = f16;
                }
            }
        }
        if let Some(b) = obj
            .get("full_gpu")
            .or_else(|| obj.get("fullGPU"))
            .and_then(|x| x.as_bool())
        {
            p.full_gpu = b;
        }
        if let Some(s) = obj
            .get("scroll_speed")
            .or_else(|| obj.get("scrollSpeed"))
            .and_then(|x| x.as_f64())
        {
            if s.is_finite() {
                p.scroll_speed = s.clamp(0.25, 3.0);
            }
        }
        if let Some(b) = obj
            .get("invert_scroll")
            .or_else(|| obj.get("invertScroll"))
            .and_then(|x| x.as_bool())
        {
            p.invert_scroll = b;
        }
        if let Some(b) = obj
            .get("show_stats")
            .or_else(|| obj.get("showStats"))
            .and_then(|x| x.as_bool())
        {
            p.show_stats = b;
        }
        if let Some(b) = obj
            .get("capture_system_keys")
            .or_else(|| obj.get("captureSystemKeys"))
            .and_then(|x| x.as_bool())
        {
            p.capture_system_keys = b;
        }
        if let Some(b) = obj.get("sound").and_then(|x| x.as_bool()) {
            p.sound = b;
        }
        if let Some(b) = obj
            .get("pause_when_inactive")
            .or_else(|| obj.get("pauseWhenInactive"))
            .and_then(|x| x.as_bool())
        {
            p.pause_when_inactive = b;
        }
        if let Some(map) = obj.get("fit_scale_by_dpi").and_then(|x| x.as_object()) {
            for (k, val) in map {
                if let (Ok(dpi), Some(sc)) = (k.parse::<u16>(), val.as_u64()) {
                    if let Ok(sc16) = u16::try_from(sc) {
                        if (50..=400).contains(&dpi) && (50..=400).contains(&sc16) {
                            p.fit_scale_by_dpi.insert(dpi, sc16);
                        }
                    }
                }
            }
        }
        if let Some(m) = obj.get("monitor").and_then(|x| x.as_str()) {
            if !m.is_empty() {
                p.monitor = Some(m.to_string());
            }
        }
        p
    }

    /// Remembers the user's chosen remote scale % for the current display's DPI scale factor.
    pub fn remember_fit_scale(&mut self, backing_scale: f64, remote_scale: u16) {
        if (50..=400).contains(&remote_scale) {
            self.fit_scale_by_dpi
                .insert(Fit::dpi_bucket(backing_scale), remote_scale);
        }
    }

    /// Resolves the preferred remote scale % for `backing_scale` given host `offered` scales.
    pub fn fit_scale_for(&self, backing_scale: f64, offered: &[u16]) -> Option<u16> {
        let chosen = self
            .fit_scale_by_dpi
            .get(&Fit::dpi_bucket(backing_scale))
            .copied()
            .unwrap_or(0);
        Fit::scale(chosen, backing_scale, offered)
    }

    /// Migrates a single global preferences object to per-computer entries.
    pub fn migrate_global<'a>(
        global: &serde_json::Value,
        origins: impl IntoIterator<Item = &'a str>,
    ) -> BTreeMap<String, ViewerPrefs> {
        let base = Self::from_json_value(global);
        origins
            .into_iter()
            .map(|o| (o.to_string(), base.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn best_display_mode_matches_mac_vectors() {
        let modes = [
            DisplayMode::new(3840, 2160),
            DisplayMode::new(2560, 1440),
            DisplayMode::new(1920, 1200),
            DisplayMode::new(1920, 1080),
            DisplayMode::new(1280, 720),
        ];
        assert_eq!(
            DisplayMode::best_for(1920.0, 1200.0, &modes),
            Some(DisplayMode::new(1920, 1200))
        );
        assert_eq!(
            DisplayMode::best_for(2560.0, 1600.0, &modes),
            Some(DisplayMode::new(2560, 1440))
        );
        assert_eq!(
            DisplayMode::best_for(2000.0, 1125.0, &modes),
            Some(DisplayMode::new(1920, 1080))
        );
        assert_eq!(DisplayMode::best_for(100.0, 100.0, &modes), None);
    }

    #[test]
    fn fit_request_answer_and_scale_selection() {
        assert_eq!(
            Fit::request(3360.0, 2100.0, 200),
            Some(Fit::new(3360, 2100, 200))
        );
        assert_eq!(
            Fit::request(2559.0, 1441.0, 200),
            Some(Fit::new(2558, 1440, 200))
        );
        assert_eq!(Fit::request(600.0, 400.0, 100), None);

        assert!(Fit::new(3360, 2100, 200).is_answered_by(Some(Fit::new(3360, 2100, 200))));
        assert!(!Fit::new(3360, 2100, 200).is_answered_by(Some(Fit::new(3360, 2100, 100))));
        assert!(!Fit::new(3360, 2100, 200).is_answered_by(None));
        assert!(Fit::new(6016, 3384, 200).is_answered_by(Some(Fit::new(4096, 2304, 200))));
        assert!(!Fit::new(3024, 1890, 200).is_answered_by(Some(Fit::new(3024, 1964, 200))));

        // Mac & Windows DPI scales.
        assert_eq!(Fit::scale(0, 2.0, &[100, 200]), Some(200));
        assert_eq!(Fit::scale(0, 1.0, &[100, 200]), Some(100));
        assert_eq!(Fit::scale(100, 2.0, &[100, 200]), Some(100));
        assert_eq!(Fit::scale(150, 2.0, &[100, 200]), Some(200));
        assert_eq!(Fit::scale(0, 2.0, &[]), None);

        // Windows fractional DPI (125%, 150%, 175%) with full offered list.
        let all = Fit::STANDARD_SCALES;
        assert_eq!(Fit::scale(0, 1.25, &all), Some(125));
        assert_eq!(Fit::scale(0, 1.5, &all), Some(150));
        assert_eq!(Fit::scale(0, 1.75, &all), Some(175));
    }

    #[test]
    fn in_effect_matches_mac_vectors() {
        let s = |chroma, api: Option<&str>, enc: &str| {
            StreamInfo::new(1, 2560, 1440, 60, enc, chroma, api.map(str::to_string))
        };

        let max = InEffect::new(&s(444, Some("cuda"), "nvenc"), Some(50_000.0), 50_000, true, true);
        assert_eq!(max.picture, "2560×1440, 60 fps");
        assert_eq!(max.colour, "Full colour (4:4:4)");
        assert_eq!(max.encoding, "On the GPU, using more of it (CUDA)");
        assert_eq!(max.bitrate.as_deref(), Some("50.0 Mbit/s now"));
        assert!(max.notes.is_empty());

        let short = InEffect::new(
            &s(420, Some("vulkan"), "nvenc"),
            Some(21_000.0),
            50_000,
            true,
            true,
        );
        assert_eq!(short.encoding, "On the GPU (Vulkan)");
        assert_eq!(
            short.bitrate.as_deref(),
            Some("21.0 Mbit/s now, below the 50 chosen")
        );
        assert_eq!(
            short.notes,
            vec![
                "More GPU isn't in use right now.",
                "Full colour isn't in use right now.",
            ]
        );

        let balanced = InEffect::new(
            &s(420, Some("vulkan"), "nvenc"),
            Some(15_000.0),
            15_000,
            false,
            true,
        );
        assert!(balanced.notes.is_empty());

        let soft = InEffect::new(&s(420, Some("software"), "x264"), None, 30_000, true, true);
        assert_eq!(soft.encoding, "On the processor (no GPU)");
        assert_eq!(soft.picture, "2560×1440, 30 fps");
        assert_eq!(soft.bitrate, None);
        assert_eq!(soft.notes.len(), 1);

        let old = InEffect::new(&s(420, None, "nvenc"), Some(12_000.0), 30_000, false, false);
        assert_eq!(old.encoding, "On the GPU");
        assert!(old.notes.is_empty());

        let x264_old = InEffect::new(&s(420, None, "x264"), None, 15_000, false, true);
        assert_eq!(x264_old.encoding, "On the processor (no GPU)");
    }

    #[test]
    fn viewer_prefs_defaults_sanitization_and_per_dpi_memory() {
        let d = ViewerPrefs::default();
        assert_eq!(ViewerPrefs::from_json_value(&json!({})), d);
        assert_eq!(d.scale, ScaleMode::Fit);
        assert_eq!(d.quality, 15_000);
        assert_eq!(d.fps, 60);
        assert!(!d.full_gpu);
        assert_eq!(d.scroll_speed, 1.0);
        assert!(!d.invert_scroll);
        assert!(!d.show_stats);
        assert!(!d.capture_system_keys);
        assert!(d.sound);
        assert!(d.pause_when_inactive);
        assert!(
            !ViewerPrefs::from_json_value(&json!({"pauseWhenInactive": false})).pause_when_inactive
        );

        let odd = ViewerPrefs::from_json_value(&json!({
            "fps": 45,
            "scrollSpeed": 9.0,
            "quality": 3000,
            "scale": "zoom",
        }));
        assert_eq!(odd.fps, 60);
        assert_eq!(odd.scroll_speed, 3.0);
        assert_eq!(odd.quality, 6_000);
        assert_eq!(odd.scale, ScaleMode::Fit);
        assert_eq!(ViewerPrefs::from_json_value(&json!({"quality": 0})).quality, 15_000);

        let mut p = ViewerPrefs::default();
        p.remember_fit_scale(1.5, 125);
        p.remember_fit_scale(2.0, 175);
        assert_eq!(p.fit_scale_for(1.5, &Fit::STANDARD_SCALES), Some(125));
        assert_eq!(p.fit_scale_for(2.0, &Fit::STANDARD_SCALES), Some(175));
        assert_eq!(p.fit_scale_for(1.25, &Fit::STANDARD_SCALES), Some(125));

        let roundtrip: ViewerPrefs =
            serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(roundtrip.sanitized(), p);

        let migrated = ViewerPrefs::migrate_global(
            &json!({"quality": 50000, "sound": false}),
            ["https://a.example.ts.net", "https://b.example.ts.net"],
        );
        assert_eq!(migrated.len(), 2);
        assert!(migrated.values().all(|v| v.quality == 50_000 && !v.sound));
    }
}
