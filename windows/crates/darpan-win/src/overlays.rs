//! Pure Direct2D + DirectWrite viewer HUD overlays drawn directly on the DXGI backbuffer.
//! Zero WebView2 / Chromium overhead while streaming.

use darpan_core::client::SessionStats;
use darpan_core::display::{InEffect, Modes, ViewerPrefs};
use darpan_core::input::ScaleMode;
use windows::core::{w, Interface};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopoverKind {
    None,
    Display,
    Keys,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayAction {
    ToggleDisplay,
    ToggleKeys,
    OpenFiles,
    ToggleSound,
    ToggleStats,
    Disconnect,
    FitThisWindow,
    SetFitScale(u16),
    SetScaleMode(ScaleMode),
    SelectMonitor(String),
    SetQuality(u32),
    SetFps(u16),
    ToggleFullGpu,
    TogglePauseWhenInactive,
    ResumeFromInactive,
    ToggleCaptureSystemKeys,
    SendShortcut(&'static [&'static str]),
}

#[derive(Debug, Clone)]
struct HitZone {
    rect: [f32; 4], // [x0, y0, x1, y1] in DIPs
    action: OverlayAction,
}

#[derive(Debug, Clone)]
pub struct OverlayState {
    pub title: String,
    pub connected: bool,
    pub paused_inactive: bool,
    pub reconnecting_label: Option<String>,
    pub toolbar_visible: bool,
    pub popover: PopoverKind,
    pub prefs: ViewerPrefs,
    pub modes: Option<Modes>,
    pub stats: Option<SessionStats>,
    pub toast: Option<(String, bool)>, // (text, is_error)
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            title: "Darpan".to_string(),
            connected: false,
            paused_inactive: false,
            reconnecting_label: None,
            toolbar_visible: true,
            popover: PopoverKind::None,
            prefs: ViewerPrefs::default(),
            modes: None,
            stats: None,
            toast: None,
        }
    }
}

pub struct OverlayRenderer {
    _d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    ctx: ID2D1DeviceContext,
    _dw_factory: IDWriteFactory,
    font_label: IDWriteTextFormat,
    font_bold: IDWriteTextFormat,
    font_small: IDWriteTextFormat,
    brush_bg: ID2D1SolidColorBrush,
    brush_card: ID2D1SolidColorBrush,
    brush_border: ID2D1SolidColorBrush,
    brush_accent: ID2D1SolidColorBrush,
    brush_text: ID2D1SolidColorBrush,
    brush_muted: ID2D1SolidColorBrush,
    brush_good: ID2D1SolidColorBrush,
    brush_err: ID2D1SolidColorBrush,
    brush_scrim: ID2D1SolidColorBrush,
    hits: Vec<HitZone>,
}

impl OverlayRenderer {
    pub fn new(d3d_device: &ID3D11Device) -> Result<Self, String> {
        let d2d_factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(|e| format!("D2D1CreateFactory: {e}"))?;
        let dxgi_device: IDXGIDevice = d3d_device
            .cast()
            .map_err(|e| format!("IDXGIDevice cast: {e}"))?;
        let d2d_device = unsafe { d2d_factory.CreateDevice(&dxgi_device) }
            .map_err(|e| format!("ID2D1Factory1::CreateDevice: {e}"))?;
        let ctx = unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
            .map_err(|e| format!("ID2D1Device::CreateDeviceContext: {e}"))?;

        let dw_factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(|e| format!("DWriteCreateFactory: {e}"))?;

        let font_label = make_text_format(&dw_factory, 12.5, false, true)?;
        let font_bold = make_text_format(&dw_factory, 12.5, true, false)?;
        let font_small = make_text_format(&dw_factory, 11.0, false, false)?;

        let brush_bg = make_brush(&ctx, 0.09, 0.10, 0.13, 0.88)?;
        let brush_card = make_brush(&ctx, 0.14, 0.16, 0.21, 0.94)?;
        let brush_border = make_brush(&ctx, 1.0, 1.0, 1.0, 0.14)?;
        let brush_accent = make_brush(&ctx, 0.28, 0.55, 0.98, 0.95)?;
        let brush_text = make_brush(&ctx, 0.95, 0.96, 0.98, 1.0)?;
        let brush_muted = make_brush(&ctx, 0.72, 0.75, 0.81, 1.0)?;
        let brush_good = make_brush(&ctx, 0.30, 0.80, 0.48, 1.0)?;
        let brush_err = make_brush(&ctx, 0.93, 0.35, 0.37, 0.95)?;
        let brush_scrim = make_brush(&ctx, 0.04, 0.05, 0.07, 0.72)?;

        Ok(Self {
            _d2d_factory: d2d_factory,
            _d2d_device: d2d_device,
            ctx,
            _dw_factory: dw_factory,
            font_label,
            font_bold,
            font_small,
            brush_bg,
            brush_card,
            brush_border,
            brush_accent,
            brush_text,
            brush_muted,
            brush_good,
            brush_err,
            brush_scrim,
            hits: Vec::new(),
        })
    }

    pub fn hit_test(&self, dip_x: f32, dip_y: f32) -> Option<OverlayAction> {
        for zone in self.hits.iter().rev() {
            if dip_x >= zone.rect[0]
                && dip_x <= zone.rect[2]
                && dip_y >= zone.rect[1]
                && dip_y <= zone.rect[3]
            {
                return Some(zone.action.clone());
            }
        }
        None
    }

    /// Draws the active overlays directly onto `backbuffer` using DIPs scaled by `dpi`.
    pub fn draw(
        &mut self,
        backbuffer: &ID3D11Texture2D,
        width_px: u32,
        height_px: u32,
        dpi: f32,
        state: &OverlayState,
    ) -> Result<(), String> {
        self.hits.clear();
        let dpi = dpi.max(96.0);
        let scale = dpi / 96.0;
        let w = (width_px as f32) / scale;
        let h = (height_px as f32) / scale;

        let surface: IDXGISurface = backbuffer
            .cast()
            .map_err(|e| format!("backbuffer->IDXGISurface: {e}"))?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        let target = unsafe { self.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props)) }
            .map_err(|e| format!("CreateBitmapFromDxgiSurface: {e}"))?;

        unsafe {
            self.ctx.SetDpi(dpi, dpi);
            self.ctx.SetTarget(&target);
            self.ctx.BeginDraw();
        }

        if state.paused_inactive && state.reconnecting_label.is_none() {
            self.draw_inactive_scrim(w, h);
        }

        if state.toolbar_visible || state.popover != PopoverKind::None {
            self.draw_toolbar(w, state);
            match state.popover {
                PopoverKind::Display => self.draw_display_popover(w, state),
                PopoverKind::Keys => self.draw_keys_popover(w, state),
                PopoverKind::None => {}
            }
        }

        if state.prefs.show_stats {
            if let Some(stats) = &state.stats {
                self.draw_stats_chip(w, stats);
            }
        }

        if let Some(msg) = &state.reconnecting_label {
            self.draw_toast(w, h, msg, false);
        } else if let Some((msg, is_err)) = &state.toast {
            self.draw_toast(w, h, msg, *is_err);
        }

        let end_res = unsafe { self.ctx.EndDraw(None, None) };
        unsafe {
            self.ctx.SetTarget(None);
        }
        end_res.map_err(|e| format!("D2D EndDraw: {e}"))
    }

    fn draw_toolbar(&mut self, view_w: f32, state: &OverlayState) {
        let pill_w = 540.0f32.min((view_w - 24.0).max(240.0));
        let pill_h = 36.0f32;
        let x0 = ((view_w - pill_w) * 0.5).max(8.0);
        let y0 = 10.0f32;

        self.fill_rounded([x0, y0, x0 + pill_w, y0 + pill_h], 18.0, &self.brush_bg);
        self.stroke_rounded([x0, y0, x0 + pill_w, y0 + pill_h], 18.0, &self.brush_border);

        // Status indicator dot + host title on left.
        let dot_brush = if state.connected {
            &self.brush_good
        } else {
            &self.brush_err
        };
        self.fill_rounded([x0 + 12.0, y0 + 14.0, x0 + 20.0, y0 + 22.0], 4.0, dot_brush);
        let title_end = (x0 + pill_w - 360.0).max(x0 + 80.0);
        self.draw_text(
            &state.title,
            [x0 + 26.0, y0, title_end, y0 + pill_h],
            &self.font_bold,
            &self.brush_text,
        );

        let buttons: [(&str, f32, bool, OverlayAction); 6] = [
            ("Display", 62.0, state.popover == PopoverKind::Display, OverlayAction::ToggleDisplay),
            ("Keys", 48.0, state.popover == PopoverKind::Keys, OverlayAction::ToggleKeys),
            ("Files", 48.0, false, OverlayAction::OpenFiles),
            (
                if state.prefs.sound { "Sound" } else { "Muted" },
                54.0,
                state.prefs.sound,
                OverlayAction::ToggleSound,
            ),
            ("Stats", 48.0, state.prefs.show_stats, OverlayAction::ToggleStats),
            ("Leave", 54.0, false, OverlayAction::Disconnect),
        ];

        let mut bx = x0 + pill_w - 10.0;
        for (label, bw, active, action) in buttons.into_iter().rev() {
            bx -= bw;
            let rect = [bx, y0 + 5.0, bx + bw, y0 + pill_h - 5.0];
            let bg = if active { &self.brush_accent } else { &self.brush_card };
            self.fill_rounded(rect, 11.0, bg);
            self.draw_text(label, rect, &self.font_label, &self.brush_text);
            self.hits.push(HitZone { rect, action });
            bx -= 6.0;
        }
    }

    fn draw_display_popover(&mut self, view_w: f32, state: &OverlayState) {
        let pw = 332.0f32;
        let x0 = ((view_w - pw) * 0.5).max(12.0);
        let y0 = 54.0f32;
        let mut cy = y0 + 12.0;

        // Precompute height cleanly based on available sections.
        let has_monitors = state
            .modes
            .as_ref()
            .is_some_and(|m| m.monitors.len() > 1);
        let ph = if has_monitors { 370.0 } else { 320.0 };

        self.fill_rounded([x0, y0, x0 + pw, y0 + ph], 12.0, &self.brush_bg);
        self.stroke_rounded([x0, y0, x0 + pw, y0 + ph], 12.0, &self.brush_border);

        // Fit & Scale row
        self.draw_text("Display", [x0 + 14.0, cy, x0 + pw - 14.0, cy + 18.0], &self.font_bold, &self.brush_text);
        cy += 22.0;

        let fit_rect = [x0 + 14.0, cy, x0 + 144.0, cy + 26.0];
        let fit_active = state.modes.as_ref().and_then(|m| m.fitted).is_some();
        self.fill_rounded(fit_rect, 7.0, if fit_active { &self.brush_accent } else { &self.brush_card });
        self.draw_text("This window", fit_rect, &self.font_label, &self.brush_text);
        self.hits.push(HitZone { rect: fit_rect, action: OverlayAction::FitThisWindow });

        let actual_rect = [x0 + 152.0, cy, x0 + 236.0, cy + 26.0];
        let is_actual = state.prefs.scale == ScaleMode::Actual;
        self.fill_rounded(actual_rect, 7.0, if is_actual { &self.brush_accent } else { &self.brush_card });
        self.draw_text("Actual 1:1", actual_rect, &self.font_label, &self.brush_text);
        self.hits.push(HitZone {
            rect: actual_rect,
            action: OverlayAction::SetScaleMode(if is_actual { ScaleMode::Fit } else { ScaleMode::Actual }),
        });
        cy += 34.0;

        // Size scale chips (100..200%)
        let scales = state
            .modes
            .as_ref()
            .filter(|m| !m.fit_scales.is_empty())
            .map(|m| m.fit_scales.as_slice())
            .unwrap_or(&[100, 125, 150, 175, 200]);
        let current_scale = state.modes.as_ref().and_then(|m| m.fitted).map(|f| f.scale);
        let mut sx = x0 + 14.0;
        for &sc in scales.iter().take(5) {
            let r = [sx, cy, sx + 56.0, cy + 24.0];
            let active = current_scale == Some(sc);
            self.fill_rounded(r, 6.0, if active { &self.brush_accent } else { &self.brush_card });
            self.draw_text(&format!("{sc}%"), r, &self.font_label, &self.brush_text);
            self.hits.push(HitZone { rect: r, action: OverlayAction::SetFitScale(sc) });
            sx += 61.0;
        }
        cy += 32.0;

        // Multi-monitor picker (when host exposes >1 monitor)
        if let Some(modes) = &state.modes {
            if modes.monitors.len() > 1 {
                self.draw_text("Monitor", [x0 + 14.0, cy, x0 + pw - 14.0, cy + 16.0], &self.font_small, &self.brush_muted);
                cy += 18.0;
                let mut mx = x0 + 14.0;
                for mon in modes.monitors.iter().take(3) {
                    let r = [mx, cy, mx + 72.0, cy + 24.0];
                    let active = modes.monitor.as_deref() == Some(mon.name.as_str());
                    self.fill_rounded(r, 6.0, if active { &self.brush_accent } else { &self.brush_card });
                    self.draw_text(&mon.name, r, &self.font_label, &self.brush_text);
                    self.hits.push(HitZone {
                        rect: r,
                        action: OverlayAction::SelectMonitor(mon.name.clone()),
                    });
                    mx += 76.0;
                }
                let all_r = [mx, cy, (mx + 64.0).min(x0 + pw - 14.0), cy + 24.0];
                let all_active = modes.monitor.as_deref() == Some("all");
                self.fill_rounded(all_r, 6.0, if all_active { &self.brush_accent } else { &self.brush_card });
                self.draw_text("All", all_r, &self.font_label, &self.brush_text);
                self.hits.push(HitZone {
                    rect: all_r,
                    action: OverlayAction::SelectMonitor("all".to_string()),
                });
                cy += 32.0;
            }
        }

        // Quality presets
        self.draw_text("Quality", [x0 + 14.0, cy, x0 + pw - 14.0, cy + 16.0], &self.font_small, &self.brush_muted);
        cy += 18.0;
        let qualities: [(&str, u32); 4] = [
            ("6M", 6_000),
            ("15M", 15_000),
            ("30M", 30_000),
            ("50M", 50_000),
        ];
        let mut qx = x0 + 14.0;
        for (lbl, q) in qualities {
            let r = [qx, cy, qx + 71.0, cy + 24.0];
            let active = state.prefs.quality == q;
            self.fill_rounded(r, 6.0, if active { &self.brush_accent } else { &self.brush_card });
            self.draw_text(lbl, r, &self.font_label, &self.brush_text);
            self.hits.push(HitZone { rect: r, action: OverlayAction::SetQuality(q) });
            qx += 77.0;
        }
        cy += 32.0;

        // Frame rate + More GPU
        let mut fx = x0 + 14.0;
        for fps in [30u16, 60, 120] {
            let r = [fx, cy, fx + 58.0, cy + 24.0];
            let active = state.prefs.fps == fps;
            self.fill_rounded(r, 6.0, if active { &self.brush_accent } else { &self.brush_card });
            self.draw_text(&format!("{fps} fps"), r, &self.font_label, &self.brush_text);
            self.hits.push(HitZone { rect: r, action: OverlayAction::SetFps(fps) });
            fx += 63.0;
        }
        let gpu_r = [fx + 4.0, cy, x0 + pw - 14.0, cy + 24.0];
        self.fill_rounded(
            gpu_r,
            6.0,
            if state.prefs.full_gpu { &self.brush_accent } else { &self.brush_card },
        );
        self.draw_text("More GPU", gpu_r, &self.font_label, &self.brush_text);
        self.hits.push(HitZone { rect: gpu_r, action: OverlayAction::ToggleFullGpu });
        cy += 32.0;

        // Power-saving pause when unfocused
        let pause_r = [x0 + 14.0, cy, x0 + pw - 14.0, cy + 24.0];
        let pause_on = state.prefs.pause_when_inactive;
        self.fill_rounded(
            pause_r,
            6.0,
            if pause_on { &self.brush_accent } else { &self.brush_card },
        );
        self.draw_text(
            if pause_on {
                "Pause video when inactive (15 s): On"
            } else {
                "Pause video when inactive (15 s): Off"
            },
            pause_r,
            &self.font_label,
            &self.brush_text,
        );
        self.hits.push(HitZone {
            rect: pause_r,
            action: OverlayAction::TogglePauseWhenInactive,
        });
        cy += 32.0;

        // "In effect" readout via darpan_core::display::InEffect
        if let Some(stream) = state.stats.as_ref().and_then(|s| s.stream.as_ref()) {
            let host_kbps = state
                .stats
                .as_ref()
                .and_then(|s| s.host.as_ref())
                .map(|h| h.kbps);
            let ie = InEffect::new(
                stream,
                host_kbps,
                state.prefs.quality,
                state.prefs.full_gpu,
                false, // v1 Windows advertises universal 4:2:0 decode
            );
            let summary = format!("In effect: {} · {}", ie.picture, ie.encoding);
            self.draw_text(&summary, [x0 + 14.0, cy, x0 + pw - 14.0, cy + 18.0], &self.font_small, &self.brush_muted);
            cy += 18.0;
            let detail = match &ie.bitrate {
                Some(b) => format!("{} · {b}", ie.colour),
                None => ie.colour.clone(),
            };
            self.draw_text(&detail, [x0 + 14.0, cy, x0 + pw - 14.0, cy + 18.0], &self.font_small, &self.brush_muted);
        }
    }

    fn draw_inactive_scrim(&mut self, view_w: f32, view_h: f32) {
        let full = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: view_w,
            bottom: view_h,
        };
        unsafe {
            self.ctx.FillRectangle(&full, &self.brush_scrim);
        }
        let pw = 290.0f32.min((view_w - 24.0).max(160.0));
        let ph = 38.0f32;
        let x0 = ((view_w - pw) * 0.5).max(8.0);
        let y0 = ((view_h - ph) * 0.5).max(54.0);
        let pill = [x0, y0, x0 + pw, y0 + ph];
        self.fill_rounded(pill, 19.0, &self.brush_card);
        self.stroke_rounded(pill, 19.0, &self.brush_border);
        self.draw_text(
            "Paused in background — click to resume",
            pill,
            &self.font_label,
            &self.brush_text,
        );
        self.hits.push(HitZone {
            rect: [0.0, 0.0, view_w, view_h],
            action: OverlayAction::ResumeFromInactive,
        });
    }

    fn draw_keys_popover(&mut self, view_w: f32, state: &OverlayState) {
        let pw = 256.0f32;
        let ph = 186.0f32;
        let x0 = ((view_w - pw) * 0.5).max(12.0);
        let y0 = 54.0f32;

        self.fill_rounded([x0, y0, x0 + pw, y0 + ph], 12.0, &self.brush_bg);
        self.stroke_rounded([x0, y0, x0 + pw, y0 + ph], 12.0, &self.brush_border);

        let mut cy = y0 + 12.0;
        let cap_r = [x0 + 12.0, cy, x0 + pw - 12.0, cy + 28.0];
        self.fill_rounded(
            cap_r,
            7.0,
            if state.prefs.capture_system_keys {
                &self.brush_accent
            } else {
                &self.brush_card
            },
        );
        self.draw_text(
            if state.prefs.capture_system_keys {
                "Windows keys captured (Ctrl+Alt+Shift+Esc)"
            } else {
                "Capture Windows keys (Win / Alt+Tab)"
            },
            cap_r,
            &self.font_small,
            &self.brush_text,
        );
        self.hits.push(HitZone {
            rect: cap_r,
            action: OverlayAction::ToggleCaptureSystemKeys,
        });
        cy += 36.0;

        static SUPER_KEYS: &[&str] = &["MetaLeft"];
        static CAD_KEYS: &[&str] = &["ControlLeft", "AltLeft", "Delete"];
        static TERM_KEYS: &[&str] = &["ControlLeft", "AltLeft", "KeyT"];
        static LOCK_KEYS: &[&str] = &["MetaLeft", "KeyL"];

        let shortcuts: [(&str, &'static [&'static str]); 4] = [
            ("Send Super (Linux menu)", SUPER_KEYS),
            ("Send Ctrl + Alt + T (Terminal)", TERM_KEYS),
            ("Send Super + L (Lock Linux)", LOCK_KEYS),
            ("Send Ctrl + Alt + Del", CAD_KEYS),
        ];
        for (lbl, seq) in shortcuts {
            let r = [x0 + 12.0, cy, x0 + pw - 12.0, cy + 26.0];
            self.fill_rounded(r, 6.0, &self.brush_card);
            self.draw_text(lbl, r, &self.font_label, &self.brush_text);
            self.hits.push(HitZone {
                rect: r,
                action: OverlayAction::SendShortcut(seq),
            });
            cy += 32.0;
        }
    }

    fn draw_stats_chip(&self, view_w: f32, stats: &SessionStats) {
        let chip_w = 248.0f32;
        let chip_h = 54.0f32;
        let x0 = (view_w - chip_w - 12.0).max(8.0);
        let y0 = 54.0f32;
        self.fill_rounded([x0, y0, x0 + chip_w, y0 + chip_h], 10.0, &self.brush_bg);
        self.stroke_rounded([x0, y0, x0 + chip_w, y0 + chip_h], 10.0, &self.brush_border);

        let res = stats
            .stream
            .as_ref()
            .map(|s| format!("{}×{}", s.width, s.height))
            .unwrap_or_else(|| "—".to_string());
        let line1 = format!(
            "{res} · {:.0} fps · {:.1} Mb/s · {}",
            stats.fps,
            stats.mbps,
            if stats.hardware_decoder { "HW" } else { "SW" }
        );
        let rtt = stats
            .rtt
            .map(|r| format!("{r:.1} ms"))
            .unwrap_or_else(|| "—".to_string());
        let lat = stats
            .latency
            .map(|l| format!("{l:.1} ms"))
            .unwrap_or_else(|| "—".to_string());
        let line2 = format!("RTT {rtt} · E2E {lat} · dec {:.1} ms", stats.decode_ms);

        self.draw_text(&line1, [x0 + 10.0, y0 + 6.0, x0 + chip_w - 10.0, y0 + 26.0], &self.font_small, &self.brush_text);
        self.draw_text(&line2, [x0 + 10.0, y0 + 28.0, x0 + chip_w - 10.0, y0 + 48.0], &self.font_small, &self.brush_muted);
    }

    fn draw_toast(&self, view_w: f32, view_h: f32, text: &str, is_error: bool) {
        let tw = 380.0f32.min((view_w - 32.0).max(160.0));
        let th = 34.0f32;
        let x0 = (view_w - tw) * 0.5;
        let y0 = (view_h - th - 18.0).max(60.0);
        let bg = if is_error { &self.brush_err } else { &self.brush_bg };
        self.fill_rounded([x0, y0, x0 + tw, y0 + th], 10.0, bg);
        self.stroke_rounded([x0, y0, x0 + tw, y0 + th], 10.0, &self.brush_border);
        self.draw_text(text, [x0 + 12.0, y0, x0 + tw - 12.0, y0 + th], &self.font_label, &self.brush_text);
    }

    fn fill_rounded(&self, r: [f32; 4], radius: f32, brush: &ID2D1SolidColorBrush) {
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r[0],
                top: r[1],
                right: r[2],
                bottom: r[3],
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { self.ctx.FillRoundedRectangle(&rr, brush) };
    }

    fn stroke_rounded(&self, r: [f32; 4], radius: f32, brush: &ID2D1SolidColorBrush) {
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r[0],
                top: r[1],
                right: r[2],
                bottom: r[3],
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { self.ctx.DrawRoundedRectangle(&rr, brush, 1.0, None) };
    }

    fn draw_text(
        &self,
        text: &str,
        r: [f32; 4],
        format: &IDWriteTextFormat,
        brush: &ID2D1SolidColorBrush,
    ) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let rect = D2D_RECT_F {
            left: r[0],
            top: r[1],
            right: r[2],
            bottom: r[3],
        };
        unsafe {
            self.ctx.DrawText(
                &wide,
                format,
                &rect,
                brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Offscreen Direct2D + DirectWrite smoke check for `--self-test`.
    pub fn self_test_draw(&mut self, d3d_device: &ID3D11Device) -> Result<(), String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 640,
            Height: 360,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { d3d_device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .map_err(|e| format!("D2D self-test texture: {e}"))?;
        let tex = tex.ok_or_else(|| "D2D self-test texture None".to_string())?;
        let mut st = OverlayState::default();
        st.connected = true;
        st.toolbar_visible = true;
        st.popover = PopoverKind::Display;
        self.draw(&tex, 640, 360, 96.0, &st)?;
        if self.hits.is_empty() {
            return Err("D2D overlay generated zero hit targets".to_string());
        }
        Ok(())
    }
}

fn make_brush(
    ctx: &ID2D1DeviceContext,
    r: f32,
    g: f32,
    b: f32,
    a: f32,
) -> Result<ID2D1SolidColorBrush, String> {
    let color = D2D1_COLOR_F { r, g, b, a };
    unsafe { ctx.CreateSolidColorBrush(&color, None) }
        .map_err(|e| format!("CreateSolidColorBrush: {e}"))
}

fn make_text_format(
    dw: &IDWriteFactory,
    size: f32,
    bold: bool,
    centered: bool,
) -> Result<IDWriteTextFormat, String> {
    let fmt = unsafe {
        dw.CreateTextFormat(
            w!("Segoe UI"),
            None,
            if bold {
                DWRITE_FONT_WEIGHT_SEMI_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            },
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("en-US"),
        )
    }
    .map_err(|e| format!("CreateTextFormat: {e}"))?;
    unsafe {
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetTextAlignment(if centered {
            DWRITE_TEXT_ALIGNMENT_CENTER
        } else {
            DWRITE_TEXT_ALIGNMENT_LEADING
        });
    }
    Ok(fmt)
}
