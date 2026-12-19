//! Damage-driven Windows screen capture (`DxgiCapture` → `GdiCapture` + `PrintWindow` →
//! `SyntheticCapture`) and client-drawn cursor RGBA/PNG conversion (`PROTOCOL.md` §4; `#87 §2`;
//! `#94 §2`).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::input::Rect;
use crate::now_us;

/// One captured BGRA frame plus optional cursor update.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    /// Top-down 32-bit BGRA pixels (`height * stride` bytes), empty when `changed == false`.
    pub bgra: Vec<u8>,
    pub capture_us: u64,
    pub changed: bool,
    pub cursor: Option<CursorUpdate>,
}

/// Cursor update to forward over `/ws` (`PROTOCOL.md` §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorUpdate {
    Hidden,
    Shape {
        id: u32,
        w: u32,
        h: u32,
        hx: u32,
        hy: u32,
        /// Base64-encoded RGBA PNG bytes (sent at most once per session per `id`).
        png_b64: String,
    },
    Cached {
        id: u32,
    },
}

/// Typed capture errors mapped from DXGI / Win32 HRESULTs for clean recovery (`#87 §2.1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    /// Mode/DPI/DWM/UAC switch (`DXGI_ERROR_ACCESS_LOST`): recreate duplication from fresh factory.
    AccessLost,
    /// UAC Secure Desktop or Lock Screen (`E_ACCESSDENIED`): pause at 0% CPU and emit notice.
    AccessDenied,
    /// RDP / fast-user-switch disconnect (`DXGI_ERROR_SESSION_DISCONNECTED`).
    SessionDisconnected,
    /// Adapter/display does not support Desktop Duplication (`DXGI_ERROR_UNSUPPORTED` / no outputs).
    Unsupported(String),
    Other(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessLost => write!(f, "DXGI_ERROR_ACCESS_LOST"),
            Self::AccessDenied => write!(f, "E_ACCESSDENIED (secure desktop / lock screen)"),
            Self::SessionDisconnected => write!(f, "DXGI_ERROR_SESSION_DISCONNECTED"),
            Self::Unsupported(m) => write!(f, "unsupported capture backend: {m}"),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

/// Unified screen capture trait implemented by DXGI, GDI/`PrintWindow`, and Synthetic sources.
pub trait CaptureSource: Send {
    /// Waits up to `timeout_ms` for the next damaged frame or cursor change.
    /// Returns `Ok(None)` on idle timeout (0 bandwidth).
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError>;
    fn dimensions(&self) -> (u32, u32);
    fn backend_name(&self) -> &'static str;
}

/// DXGI pointer shape type constants (`DXGI_OUTDUPL_POINTER_SHAPE_TYPE`).
pub const POINTER_SHAPE_MONOCHROME: u32 = 0x1;
pub const POINTER_SHAPE_COLOR: u32 = 0x2;
pub const POINTER_SHAPE_MASKED_COLOR: u32 = 0x4;

/// Converts DXGI `GetFramePointerShape` pixel buffers into RGBA pixels (`#87 §2.1`).
/// - `MONOCHROME` (`0x1`): top `h` rows AND mask, bottom `h` rows XOR mask; `(1,1)` gets opaque
///   black with 1 px white halo so I-beam cursors remain legible on dark and light surfaces.
/// - `COLOR` (`0x2`): 32 bpp BGRA → RGBA.
/// - `MASKED_COLOR` (`0x4`): `A == 0x00` means opaque replace `(R,G,B,255)`; `A == 0xFF` means XOR
///   (`RGB == 0` → transparent, else high-contrast opaque).
pub fn decode_pointer_shape_rgba(
    shape_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    data: &[u8],
) -> Option<(u32, u32, Vec<u8>)> {
    if width == 0 || height == 0 || pitch == 0 || width > 1024 || height > 2048 {
        return None;
    }
    match shape_type {
        POINTER_SHAPE_MONOCHROME => {
            let actual_h = height / 2;
            let w = width as usize;
            let h = actual_h as usize;
            let p = pitch as usize;
            if actual_h == 0 || p < w.div_ceil(8) || data.len() < (height as usize).saturating_mul(p) {
                return None;
            }
            let mut rgba = vec![0u8; w * h * 4];
            let mut xor_mask = vec![false; w * h];
            for y in 0..h {
                for x in 0..w {
                    let byte_idx = x / 8;
                    let bit = 0x80u8 >> (x & 7);
                    let and_bit = (data[y * p + byte_idx] & bit) != 0;
                    let xor_bit = (data[(y + h) * p + byte_idx] & bit) != 0;
                    let off = (y * w + x) * 4;
                    match (and_bit, xor_bit) {
                        (true, false) => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 0]),
                        (false, false) => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 255]),
                        (false, true) => rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]),
                        (true, true) => {
                            rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 255]);
                            xor_mask[y * w + x] = true;
                        }
                    }
                }
            }
            for y in 0..h {
                for x in 0..w {
                    let off = (y * w + x) * 4;
                    if rgba[off + 3] != 0 {
                        continue;
                    }
                    let mut near_xor = false;
                    for dy in -1isize..=1 {
                        for dx in -1isize..=1 {
                            if dx == 0 && dy == 0 {
                                continue;
                            }
                            let nx = x as isize + dx;
                            let ny = y as isize + dy;
                            if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                                if xor_mask[ny as usize * w + nx as usize] {
                                    near_xor = true;
                                }
                            }
                        }
                    }
                    if near_xor {
                        rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
            }
            Some((width, actual_h, rgba))
        }
        POINTER_SHAPE_COLOR => {
            let w = width as usize;
            let h = height as usize;
            let p = pitch as usize;
            if p < w * 4 || data.len() < h.saturating_mul(p) {
                return None;
            }
            let mut rgba = vec![0u8; w * h * 4];
            for y in 0..h {
                let row = &data[y * p..y * p + w * 4];
                let dst = &mut rgba[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let s = x * 4;
                    dst[s] = row[s + 2];
                    dst[s + 1] = row[s + 1];
                    dst[s + 2] = row[s];
                    dst[s + 3] = row[s + 3];
                }
            }
            Some((width, height, rgba))
        }
        POINTER_SHAPE_MASKED_COLOR => {
            let w = width as usize;
            let h = height as usize;
            let p = pitch as usize;
            if p < w * 4 || data.len() < h.saturating_mul(p) {
                return None;
            }
            let mut rgba = vec![0u8; w * h * 4];
            for y in 0..h {
                let row = &data[y * p..y * p + w * 4];
                let dst = &mut rgba[y * w * 4..(y + 1) * w * 4];
                for x in 0..w {
                    let s = x * 4;
                    let (b, g, r, a) = (row[s], row[s + 1], row[s + 2], row[s + 3]);
                    if a == 0x00 {
                        dst[s] = r;
                        dst[s + 1] = g;
                        dst[s + 2] = b;
                        dst[s + 3] = 255;
                    } else if r == 0 && g == 0 && b == 0 {
                        dst[s..s + 4].copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        dst[s] = r;
                        dst[s + 1] = g;
                        dst[s + 2] = b;
                        dst[s + 3] = 255;
                    }
                }
            }
            Some((width, height, rgba))
        }
        _ => None,
    }
}

/// Encodes an RGBA cursor image as a compact PNG.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(out)
}

/// Deduplicates cursor shapes by SHA-256 hash into monotonic `id >= 1` (`PROTOCOL.md` §4).
/// Shared across capture recreations within a session so IDs never collide with `sent_cursor_ids`.
#[derive(Debug, Default)]
pub struct CursorCache {
    next_id: u32,
    by_hash: HashMap<[u8; 32], (u32, u32, u32, u32, u32, String)>,
    last_id: u32,
    visible: bool,
}

impl CursorCache {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            by_hash: HashMap::new(),
            last_id: 0,
            visible: true,
        }
    }

    pub fn on_visibility(&mut self, visible: bool) -> Option<CursorUpdate> {
        if visible == self.visible {
            return None;
        }
        self.visible = visible;
        if !visible {
            Some(CursorUpdate::Hidden)
        } else if self.last_id != 0 {
            Some(CursorUpdate::Cached { id: self.last_id })
        } else {
            None
        }
    }

    pub fn on_shape(
        &mut self,
        w: u32,
        h: u32,
        hx: u32,
        hy: u32,
        rgba: &[u8],
    ) -> Option<CursorUpdate> {
        let mut hasher = Sha256::new();
        hasher.update(w.to_le_bytes());
        hasher.update(h.to_le_bytes());
        hasher.update(hx.to_le_bytes());
        hasher.update(hy.to_le_bytes());
        hasher.update(rgba);
        let key: [u8; 32] = hasher.finalize().into();

        if let Some(&(id, _, _, _, _, _)) = self.by_hash.get(&key) {
            self.last_id = id;
            self.visible = true;
            return Some(CursorUpdate::Cached { id });
        }

        let png = encode_rgba_png(w, h, rgba)?;
        let png_b64 = B64.encode(&png);
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1).max(1);
        self.last_id = id;
        self.visible = true;
        if self.by_hash.len() > 256 {
            self.by_hash.clear();
        }
        self.by_hash.insert(key, (id, w, h, hx, hy, png_b64.clone()));
        Some(CursorUpdate::Shape {
            id,
            w,
            h,
            hx,
            hy,
            png_b64,
        })
    }

    /// Returns the full shape definition for the current cursor (for newly connected sessions).
    pub fn current_shape(&self) -> Option<CursorUpdate> {
        if !self.visible {
            return Some(CursorUpdate::Hidden);
        }
        self.by_hash
            .values()
            .find(|(id, ..)| *id == self.last_id)
            .map(|&(id, w, h, hx, hy, ref png_b64)| CursorUpdate::Shape {
                id,
                w,
                h,
                hx,
                hy,
                png_b64: png_b64.clone(),
            })
    }
}

/// Generates a deterministic crisp BGRA test pattern (colour bars + 1 px lines + moving sweep)
/// strictly for `--self-test` and `--synthetic` headless CI E2E.
pub fn render_synthetic_bgra(width: u32, height: u32, frame_idx: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut bgra = vec![0u8; w * h * 4];
    let sweep = ((frame_idx as usize) * 19) % w.max(1);

    for y in 0..h {
        let row = &mut bgra[y * w * 4..(y + 1) * w * 4];
        let band = (y * 4) / h.max(1);
        for x in 0..w {
            let (mut b, mut g, mut r) = match band {
                0 => (42u8, 32u8, 28u8),
                1 => {
                    let grad = ((x * 200) / w.max(1)) as u8 + 30;
                    (grad, 120u8, 220u8.saturating_sub(grad / 2))
                }
                2 => (240u8, 240u8, 244u8),
                _ => (240u8, 91u8, 62u8), // Darpan mirror-cobalt accent bar
            };
            if x % 32 == 0 || y % 32 == 0 {
                r = 250;
                g = 250;
                b = 255;
            }
            if x.abs_diff(sweep) < 8 {
                r = 255;
                g = 220;
                b = 40;
            }
            let off = x * 4;
            row[off] = b;
            row[off + 1] = g;
            row[off + 2] = r;
            row[off + 3] = 255;
        }
    }
    bgra
}

/// Deterministic cross-platform capture source for `--self-test` and `--synthetic` CI E2E.
pub struct SyntheticCapture {
    width: u32,
    height: u32,
    frame_idx: u32,
    cursor_sent: bool,
    cursors: Arc<Mutex<CursorCache>>,
}

impl SyntheticCapture {
    pub fn new(width: u32, height: u32, cursors: Arc<Mutex<CursorCache>>) -> Self {
        Self {
            width: (width & !1).max(64),
            height: (height & !1).max(64),
            frame_idx: 0,
            cursor_sent: false,
            cursors,
        }
    }
}

impl CaptureSource for SyntheticCapture {
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError> {
        if self.frame_idx > 0 && timeout_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(16) as u64));
        }
        let bgra = render_synthetic_bgra(self.width, self.height, self.frame_idx);
        self.frame_idx = self.frame_idx.wrapping_add(1);
        let cursor = if !self.cursor_sent {
            self.cursor_sent = true;
            let mut rgba = vec![0u8; 8 * 8 * 4];
            for y in 0..8usize {
                for x in 0..=y {
                    let o = (y * 8 + x) * 4;
                    rgba[o..o + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
            self.cursors.lock().unwrap().on_shape(8, 8, 0, 0, &rgba)
        } else {
            None
        };
        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            stride: (self.width as usize) * 4,
            bgra,
            capture_us: now_us(),
            changed: true,
            cursor,
        }))
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn backend_name(&self) -> &'static str {
        "synthetic"
    }
}

/// Fast 64-bit word comparison to skip unchanged frames in GDI/`PrintWindow` capture.
pub fn frames_equal_u64(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let chunks_a = a.chunks_exact(8);
    let chunks_b = b.chunks_exact(8);
    let rem_a = chunks_a.remainder();
    let rem_b = chunks_b.remainder();
    for (ca, cb) in chunks_a.zip(chunks_b) {
        if u64::from_ne_bytes(ca.try_into().unwrap()) != u64::from_ne_bytes(cb.try_into().unwrap()) {
            return false;
        }
    }
    rem_a == rem_b
}

/// Opens the best available capture backend for `monitor_name` / `rect`:
/// `SyntheticCapture` if `synthetic`, else `DxgiCapture` → `GdiCapture` fallback on Windows.
/// Preserves transient `AccessDenied`/`AccessLost`/`SessionDisconnected` instead of
/// permanently downgrading to GDI.
pub fn open_capture_source(
    monitor_name: &str,
    rect: Rect,
    synthetic: bool,
    cursors: Arc<Mutex<CursorCache>>,
) -> Result<Box<dyn CaptureSource>, CaptureError> {
    if synthetic {
        return Ok(Box::new(SyntheticCapture::new(
            rect.w.max(64) as u32,
            rect.h.max(64) as u32,
            cursors,
        )));
    }
    #[cfg(windows)]
    {
        open_capture_source_with_diag(monitor_name, rect, synthetic, cursors).map(|(src, _)| src)
    }
    #[cfg(not(windows))]
    {
        let _ = monitor_name;
        Ok(Box::new(SyntheticCapture::new(
            rect.w.max(64) as u32,
            rect.h.max(64) as u32,
            cursors,
        )))
    }
}

/// Same as `open_capture_source`, also returning any DXGI fallback diagnostic string for `host.log`.
pub fn open_capture_source_with_diag(
    monitor_name: &str,
    rect: Rect,
    synthetic: bool,
    cursors: Arc<Mutex<CursorCache>>,
) -> Result<(Box<dyn CaptureSource>, Option<String>), CaptureError> {
    if synthetic {
        return Ok((
            Box::new(SyntheticCapture::new(
                rect.w.max(64) as u32,
                rect.h.max(64) as u32,
                cursors,
            )),
            None,
        ));
    }
    #[cfg(windows)]
    {
        let mut dxgi_fallback: Option<String> = None;
        if monitor_name != "all" {
            match DxgiCapture::open_for_output(monitor_name, Arc::clone(&cursors)) {
                Ok(dxgi) => return Ok((Box::new(dxgi), None)),
                Err(
                    e @ (CaptureError::AccessDenied
                    | CaptureError::AccessLost
                    | CaptureError::SessionDisconnected),
                ) => return Err(e),
                Err(e) => {
                    // Fall through to GDI capture on RDP / Basic Display Adapter / KMDOD.
                    dxgi_fallback = Some(e.to_string());
                }
            }
        }
        return Ok((Box::new(GdiCapture::new_screen(rect)?), dxgi_fallback));
    }
    #[cfg(not(windows))]
    {
        let _ = monitor_name;
        Ok((
            Box::new(SyntheticCapture::new(
                rect.w.max(64) as u32,
                rect.h.max(64) as u32,
                cursors,
            )),
            None,
        ))
    }
}

/// Takes a one-shot GDI `BitBlt` desktop snapshot for `rect`.
/// Used when a freshly opened DXGI duplication sits on a static desktop (`LastPresentTime == 0`)
/// so a newly connected viewer receives a real initial keyframe instead of waiting indefinitely.
pub fn grab_screen_snapshot(rect: Rect, synthetic: bool) -> Result<CapturedFrame, CaptureError> {
    if synthetic {
        return Err(CaptureError::Unsupported("synthetic".into()));
    }
    #[cfg(windows)]
    {
        let gdi = GdiCapture::new_screen(rect)?;
        let bgra = gdi.grab_once()?;
        let width = gdi.rect.w as u32;
        let height = gdi.rect.h as u32;
        Ok(CapturedFrame {
            width,
            height,
            stride: (width as usize) * 4,
            bgra,
            capture_us: now_us(),
            changed: true,
            cursor: None,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = rect;
        Err(CaptureError::Unsupported("non-windows".into()))
    }
}

/// Returns `true` when the interactive input desktop is currently accessible (`OpenInputDesktop`).
/// Used to auto-clear a sticky `desktop_locked` flag if an unlock or desktop-switch event was missed.
pub fn probe_input_desktop_accessible() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::System::StationsAndDesktops::{
            CloseDesktop, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
        };
        match unsafe {
            OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0001))
        } {
            Ok(desk) => {
                unsafe {
                    let _ = CloseDesktop(desk);
                }
                true
            }
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Probes DXGI adapters and attached outputs for `--doctor` (never misclassifies WARP as HW GPU).
pub fn probe_dxgi_adapters() -> Vec<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
        };
        let mut lines = Vec::new();
        let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
            return vec!["CreateDXGIFactory1 failed".into()];
        };
        let mut i = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
            i += 1;
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            let name_len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..name_len]);
            let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
            let mut outputs = Vec::new();
            let mut j = 0u32;
            while let Ok(out) = unsafe { adapter.EnumOutputs(j) } {
                j += 1;
                if let Ok(od) = unsafe { out.GetDesc() } {
                    let olen = od
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(od.DeviceName.len());
                    let oname = String::from_utf16_lossy(&od.DeviceName[..olen]);
                    let r = od.DesktopCoordinates;
                    outputs.push(format!(
                        "{oname} ({}x{} at {},{})",
                        r.right - r.left,
                        r.bottom - r.top,
                        r.left,
                        r.top
                    ));
                }
            }
            let kind = if is_sw { "software/WARP" } else { "hardware" };
            let out_str = if outputs.is_empty() {
                "0 outputs".to_string()
            } else {
                outputs.join(", ")
            };
            lines.push(format!(
                "{name} [{kind}, VRAM {} MiB]: {out_str}",
                desc.DedicatedVideoMemory / (1024 * 1024)
            ));
        }
        lines
    }
    #[cfg(not(windows))]
    {
        vec!["non-Windows platform (DXGI inactive)".into()]
    }
}

/// Returns the first non-software DXGI hardware GPU description string (for `ok.gpu`).
pub fn primary_gpu_name() -> Option<String> {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
        };
        let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok()?;
        let mut i = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
            i += 1;
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                if is_sw {
                    continue;
                }
                let len = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..len])
                    .trim()
                    .to_string();
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Copies a mapped DXGI BGRA surface into upright desktop orientation according to
/// `DXGI_OUTDUPL_DESC.Rotation` (`0`, `90`, `180`, or `270` degrees clockwise).
#[cfg(any(windows, test))]
pub(crate) fn copy_bgra_with_rotation(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_pitch: usize,
    rot_deg: u16,
) -> (u32, u32, usize, Vec<u8>) {
    let (dst_w, dst_h) = match rot_deg {
        90 | 270 => (src_h, src_w),
        _ => (src_w, src_h),
    };
    let dst_stride = dst_w * 4;
    let mut dst = vec![0u8; dst_h * dst_stride];
    match rot_deg {
        90 => {
            for dy in 0..dst_h {
                let sx = dy;
                for dx in 0..dst_w {
                    let sy = src_h - 1 - dx;
                    let s_off = sy * src_pitch + sx * 4;
                    let d_off = dy * dst_stride + dx * 4;
                    dst[d_off..d_off + 4].copy_from_slice(&src[s_off..s_off + 4]);
                }
            }
        }
        180 => {
            for dy in 0..dst_h {
                let sy = src_h - 1 - dy;
                for dx in 0..dst_w {
                    let sx = src_w - 1 - dx;
                    let s_off = sy * src_pitch + sx * 4;
                    let d_off = dy * dst_stride + dx * 4;
                    dst[d_off..d_off + 4].copy_from_slice(&src[s_off..s_off + 4]);
                }
            }
        }
        270 => {
            for dy in 0..dst_h {
                let sx = src_w - 1 - dy;
                for dx in 0..dst_w {
                    let sy = dx;
                    let s_off = sy * src_pitch + sx * 4;
                    let d_off = dy * dst_stride + dx * 4;
                    dst[d_off..d_off + 4].copy_from_slice(&src[s_off..s_off + 4]);
                }
            }
        }
        _ => {
            for y in 0..src_h {
                let s_off = y * src_pitch;
                let d_off = y * dst_stride;
                dst[d_off..d_off + dst_stride].copy_from_slice(&src[s_off..s_off + dst_stride]);
            }
        }
    }
    (dst_w as u32, dst_h as u32, dst_stride, dst)
}

// ========================================================================= Windows DXGI Capture

#[cfg(windows)]
pub struct DxgiCapture {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    dup: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    width: u32,
    height: u32,
    rotation_deg: u16,
    pointer_buf: Vec<u8>,
    cursors: Arc<Mutex<CursorCache>>,
}

#[cfg(windows)]
unsafe impl Send for DxgiCapture {}

#[cfg(windows)]
impl DxgiCapture {
    fn create_staging(
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        width: u32,
        height: u32,
        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ) -> Result<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, CaptureError> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

        let st_desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&st_desc, None, Some(&mut staging)) }
            .map_err(|e| CaptureError::Other(format!("CreateTexture2D staging: {e}")))?;
        staging.ok_or_else(|| CaptureError::Other("null staging tex".into()))
    }

    pub fn open_for_output(
        target_device_name: &str,
        cursors: Arc<Mutex<CursorCache>>,
    ) -> Result<Self, CaptureError> {
        use windows::Win32::Foundation::E_ACCESSDENIED;
        use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
        };
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, DXGI_ADAPTER_FLAG_SOFTWARE,
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED,
        };
        use windows_core::Interface;

        let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
            .map_err(|e| CaptureError::Unsupported(format!("CreateDXGIFactory1: {e}")))?;

        let mut ai = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(ai) } {
            ai += 1;
            let is_sw = unsafe { adapter.GetDesc1() }
                .map(|d| (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0)
                .unwrap_or(false);
            let mut oi = 0u32;
            while let Ok(output) = unsafe { adapter.EnumOutputs(oi) } {
                oi += 1;
                let Ok(od) = (unsafe { output.GetDesc() }) else {
                    continue;
                };
                if !od.AttachedToDesktop.as_bool() {
                    continue;
                }
                let olen = od
                    .DeviceName
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(od.DeviceName.len());
                let oname = String::from_utf16_lossy(&od.DeviceName[..olen]);
                if !target_device_name.is_empty() && oname != target_device_name {
                    continue;
                }
                // Hybrid-GPU affinity: create ID3D11Device on the exact adapter owning this output.
                let flags = if is_sw {
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT
                } else {
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
                };
                let levels = [D3D_FEATURE_LEVEL_11_0];
                let mut device = None;
                let mut context = None;
                let hr = unsafe {
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        windows::Win32::Foundation::HMODULE::default(),
                        flags,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                };
                let (Some(device), Some(context)) = (hr.ok().and(device), context) else {
                    return Err(CaptureError::Unsupported(
                        "D3D11CreateDevice on adapter failed".into(),
                    ));
                };
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    unsafe {
                        let _ = mt.SetMultithreadProtected(true);
                    }
                }
                let out1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| CaptureError::Unsupported(format!("IDXGIOutput1 cast: {e}")))?;
                let dup = unsafe { out1.DuplicateOutput(&device) }.map_err(|e| {
                    let code = e.code();
                    if code == E_ACCESSDENIED {
                        CaptureError::AccessDenied
                    } else if code == DXGI_ERROR_ACCESS_LOST {
                        CaptureError::AccessLost
                    } else if code == DXGI_ERROR_SESSION_DISCONNECTED {
                        CaptureError::SessionDisconnected
                    } else if code == DXGI_ERROR_UNSUPPORTED {
                        CaptureError::Unsupported("DuplicateOutput DXGI_ERROR_UNSUPPORTED".into())
                    } else {
                        CaptureError::Unsupported(format!("DuplicateOutput: {e}"))
                    }
                })?;

                // Size staging surface from dup.GetDesc().ModeDesc and capture logical desktop
                // orientation from dup_desc.Rotation (handles 90°/180°/270° rotated displays).
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270,
                    DXGI_MODE_ROTATION_ROTATE90,
                };
                let dup_desc = unsafe { dup.GetDesc() };
                let rotation_deg = match dup_desc.Rotation {
                    r if r == DXGI_MODE_ROTATION_ROTATE90 => 90,
                    r if r == DXGI_MODE_ROTATION_ROTATE180 => 180,
                    r if r == DXGI_MODE_ROTATION_ROTATE270 => 270,
                    _ => 0,
                };
                let raw_w = dup_desc
                    .ModeDesc
                    .Width
                    .max((od.DesktopCoordinates.right - od.DesktopCoordinates.left).max(1) as u32);
                let raw_h = dup_desc
                    .ModeDesc
                    .Height
                    .max((od.DesktopCoordinates.bottom - od.DesktopCoordinates.top).max(1) as u32);
                let staging =
                    Self::create_staging(&device, raw_w, raw_h, dup_desc.ModeDesc.Format)?;
                let (width, height) = if rotation_deg == 90 || rotation_deg == 270 {
                    (raw_h, raw_w)
                } else {
                    (raw_w, raw_h)
                };

                return Ok(Self {
                    device,
                    context,
                    dup,
                    staging: Some(staging),
                    width,
                    height,
                    rotation_deg,
                    pointer_buf: Vec::new(),
                    cursors,
                });
            }
        }
        Err(CaptureError::Unsupported(format!(
            "no DXGI output matched {target_device_name}"
        )))
    }
}

#[cfg(windows)]
impl CaptureSource for DxgiCapture {
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError> {
        use windows::Win32::Foundation::E_ACCESSDENIED;
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Texture2D, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
        };
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA, DXGI_ERROR_SESSION_DISCONNECTED,
            DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        };
        use windows_core::Interface;

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        let acq = unsafe { self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) };
        if let Err(e) = acq {
            // NEVER call ReleaseFrame on timeout or error!
            let code = e.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            if code == DXGI_ERROR_ACCESS_LOST {
                return Err(CaptureError::AccessLost);
            }
            if code == E_ACCESSDENIED {
                return Err(CaptureError::AccessDenied);
            }
            if code == DXGI_ERROR_SESSION_DISCONNECTED {
                return Err(CaptureError::SessionDisconnected);
            }
            return Err(CaptureError::Other(format!("AcquireNextFrame: {e}")));
        }

        let capture_us = now_us();
        let mut cursor_update = None;

        if info.LastMouseUpdateTime != 0 {
            let visible = info.PointerPosition.Visible.as_bool();
            if !visible {
                cursor_update = self.cursors.lock().unwrap().on_visibility(false);
            } else if info.PointerShapeBufferSize > 0 {
                let need = info.PointerShapeBufferSize as usize;
                if self.pointer_buf.len() < need {
                    self.pointer_buf.resize(need, 0);
                }
                let mut req: u32 = 0;
                let mut pinfo = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                let mut ptr_res = unsafe {
                    self.dup.GetFramePointerShape(
                        self.pointer_buf.len() as u32,
                        self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                        &mut req,
                        &mut pinfo,
                    )
                };
                if let Err(ref e) = ptr_res {
                    if e.code() == DXGI_ERROR_MORE_DATA && req > 0 {
                        self.pointer_buf.resize(req as usize, 0);
                        ptr_res = unsafe {
                            self.dup.GetFramePointerShape(
                                req,
                                self.pointer_buf.as_mut_ptr() as *mut core::ffi::c_void,
                                &mut req,
                                &mut pinfo,
                            )
                        };
                    }
                }
                if ptr_res.is_ok() {
                    let valid_len = (req as usize).min(self.pointer_buf.len());
                    if let Some((cw, ch, rgba)) = decode_pointer_shape_rgba(
                        pinfo.Type,
                        pinfo.Width,
                        pinfo.Height,
                        pinfo.Pitch,
                        &self.pointer_buf[..valid_len],
                    ) {
                        cursor_update = self.cursors.lock().unwrap().on_shape(
                            cw,
                            ch,
                            pinfo.HotSpot.x.max(0) as u32,
                            pinfo.HotSpot.y.max(0) as u32,
                            &rgba,
                        );
                    }
                }
            } else {
                cursor_update = self.cursors.lock().unwrap().on_visibility(true);
            }
        }

        let pixels_changed = info.LastPresentTime != 0;
        let mut bgra = Vec::new();
        let mut frame_w = self.width;
        let mut frame_h = self.height;
        let mut stride = (frame_w as usize) * 4;
        let mut read_failed = false;

        if pixels_changed {
            if let Some(dxgi_res) = res.take() {
                if let Ok(tex) = dxgi_res.cast::<ID3D11Texture2D>() {
                    let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { tex.GetDesc(&mut tex_desc) };
                    let raw_w = tex_desc.Width.max(1);
                    let raw_h = tex_desc.Height.max(1);
                    let raw_stride = (raw_w as usize) * 4;

                    let need_recreate = self.staging.as_ref().is_none_or(|st| {
                        let mut sd = D3D11_TEXTURE2D_DESC::default();
                        unsafe { st.GetDesc(&mut sd) };
                        sd.Width != raw_w || sd.Height != raw_h || sd.Format != tex_desc.Format
                    });
                    if need_recreate {
                        match Self::create_staging(&self.device, raw_w, raw_h, tex_desc.Format) {
                            Ok(st) => {
                                self.staging = Some(st);
                            }
                            Err(_) => read_failed = true,
                        }
                    }

                    if !read_failed {
                        if let Some(ref staging) = self.staging {
                            unsafe {
                                self.context.CopyResource(staging, &tex);
                            }
                            drop(tex);
                            drop(dxgi_res);

                            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                            if unsafe {
                                self.context
                                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                            }
                            .is_ok()
                            {
                                let src_pitch = mapped.RowPitch as usize;
                                if mapped.pData.is_null() || src_pitch < raw_stride {
                                    read_failed = true;
                                } else {
                                    let src_bytes = unsafe {
                                        core::slice::from_raw_parts(
                                            mapped.pData as *const u8,
                                            (raw_h as usize - 1) * src_pitch + raw_stride,
                                        )
                                    };
                                    let (out_w, out_h, out_stride, out_bgra) =
                                        copy_bgra_with_rotation(
                                            src_bytes,
                                            raw_w as usize,
                                            raw_h as usize,
                                            src_pitch,
                                            self.rotation_deg,
                                        );
                                    frame_w = out_w;
                                    frame_h = out_h;
                                    stride = out_stride;
                                    bgra = out_bgra;
                                    self.width = out_w;
                                    self.height = out_h;
                                }
                                unsafe {
                                    self.context.Unmap(staging, 0);
                                }
                            } else {
                                read_failed = true;
                            }
                        } else {
                            read_failed = true;
                        }
                    }
                } else {
                    read_failed = true;
                }
            } else {
                read_failed = true;
            }
        } else {
            drop(res);
        }

        unsafe {
            let _ = self.dup.ReleaseFrame();
        }

        // P0 #5: NEVER return changed=true with an empty bgra buffer.
        if read_failed {
            return Err(CaptureError::AccessLost);
        }
        if !pixels_changed && cursor_update.is_none() {
            return Ok(None);
        }
        Ok(Some(CapturedFrame {
            width: frame_w,
            height: frame_h,
            stride,
            bgra,
            capture_us,
            changed: pixels_changed,
            cursor: cursor_update,
        }))
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn backend_name(&self) -> &'static str {
        "dxgi"
    }
}

// ========================================================================= Windows GDI + PrintWindow

#[cfg(windows)]
pub struct GdiCapture {
    rect: Rect,
    target_hwnd: Option<usize>,
    draw_cursor: bool,
    prev_bgra: Vec<u8>,
    has_prev: bool,
}

#[cfg(windows)]
impl GdiCapture {
    pub fn new_screen(rect: Rect) -> Result<Self, CaptureError> {
        Ok(Self {
            rect: Rect {
                x: rect.x,
                y: rect.y,
                w: rect.w.max(2),
                h: rect.h.max(2),
            },
            target_hwnd: None,
            draw_cursor: false,
            prev_bgra: Vec::new(),
            has_prev: false,
        })
    }

    /// Screen capture for the `Winlogon` secure desktop (UAC / Lock Screen) with the Win32
    /// cursor composited into the frame so remote viewers can see and click UAC prompts.
    pub fn new_secure_desktop(rect: Rect) -> Result<Self, CaptureError> {
        let mut cap = Self::new_screen(rect)?;
        cap.draw_cursor = true;
        Ok(cap)
    }

    /// Captures a specific visible `HWND` via `PrintWindow(..., PW_RENDERFULLCONTENT)` (`#94 §1`).
    pub fn new_window(hwnd_raw: usize, width: u32, height: u32) -> Result<Self, CaptureError> {
        Ok(Self {
            rect: Rect {
                x: 0,
                y: 0,
                w: (width as i32).max(2),
                h: (height as i32).max(2),
            },
            target_hwnd: Some(hwnd_raw),
            draw_cursor: false,
            prev_bgra: Vec::new(),
            has_prev: false,
        })
    }

    /// Single synchronous capture of either the desktop (`BitBlt`) or a painted `HWND`
    /// (`PrintWindow` with `PW_RENDERFULLCONTENT = 0x2`).
    pub fn grab_once(&self) -> Result<Vec<u8>, CaptureError> {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Gdi::{
            BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
            ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
            DIB_RGB_COLORS, SRCCOPY,
        };
        use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};

        const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;

        let w = self.rect.w;
        let h = self.rect.h;
        unsafe {
            let src_dc = GetDC(None);
            if src_dc.is_invalid() {
                return Err(CaptureError::AccessDenied);
            }
            let mem_dc = CreateCompatibleDC(Some(src_dc));
            if mem_dc.is_invalid() {
                ReleaseDC(None, src_dc);
                return Err(CaptureError::Other("CreateCompatibleDC failed".into()));
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
            let bmp = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| {
                    let _ = DeleteDC(mem_dc);
                    ReleaseDC(None, src_dc);
                    CaptureError::Other(format!("CreateDIBSection: {e}"))
                })?;
            let old = SelectObject(mem_dc, bmp.into());

            let mut ok = if let Some(hwnd_raw) = self.target_hwnd {
                PrintWindow(
                    HWND(hwnd_raw as *mut _),
                    mem_dc,
                    PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT),
                )
                .as_bool()
            } else {
                let blt_ok = BitBlt(
                    mem_dc,
                    0,
                    0,
                    w,
                    h,
                    Some(src_dc),
                    self.rect.x,
                    self.rect.y,
                    SRCCOPY | CAPTUREBLT,
                )
                .is_ok();
                if blt_ok && self.draw_cursor {
                    use windows::Win32::UI::WindowsAndMessaging::{
                        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING,
                        DI_NORMAL, HICON, ICONINFO,
                    };
                    let mut ci = CURSORINFO {
                        cbSize: core::mem::size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetCursorInfo(&mut ci).is_ok()
                        && (ci.flags.0 & CURSOR_SHOWING.0) != 0
                        && !ci.hCursor.0.is_null()
                    {
                        let hicon = HICON(ci.hCursor.0);
                        let mut hot_x = 0i32;
                        let mut hot_y = 0i32;
                        let mut ii = ICONINFO::default();
                        if GetIconInfo(hicon, &mut ii).is_ok() {
                            hot_x = ii.xHotspot as i32;
                            hot_y = ii.yHotspot as i32;
                            if !ii.hbmMask.0.is_null() {
                                let _ = DeleteObject(ii.hbmMask.into());
                            }
                            if !ii.hbmColor.0.is_null() {
                                let _ = DeleteObject(ii.hbmColor.into());
                            }
                        }
                        let cx = ci.ptScreenPos.x - self.rect.x - hot_x;
                        let cy = ci.ptScreenPos.y - self.rect.y - hot_y;
                        let _ = DrawIconEx(mem_dc, cx, cy, hicon, 0, 0, 0, None, DI_NORMAL);
                    }
                }
                blt_ok
            };

            let _ = GdiFlush();
            let byte_len = (w as usize) * (h as usize) * 4;
            let mut out = vec![0u8; byte_len];
            if ok && !bits.is_null() {
                core::ptr::copy_nonoverlapping(bits as *const u8, out.as_mut_ptr(), byte_len);
            }
            // On headless Windows 11 DWM runners where PW_RENDERFULLCONTENT has no live compositor
            // commit yet, fall back to synchronous WM_PRINT (flags = 0) so HWND capture succeeds.
            if let Some(hwnd_raw) = self.target_hwnd {
                if !ok || out.iter().all(|&b| b == 0) {
                    if PrintWindow(HWND(hwnd_raw as *mut _), mem_dc, PRINT_WINDOW_FLAGS(0))
                        .as_bool()
                    {
                        let _ = GdiFlush();
                        if !bits.is_null() {
                            core::ptr::copy_nonoverlapping(
                                bits as *const u8,
                                out.as_mut_ptr(),
                                byte_len,
                            );
                        }
                        ok = true;
                    }
                }
            }

            SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, src_dc);

            if !ok {
                return Err(CaptureError::Other("GDI BitBlt/PrintWindow failed".into()));
            }
            Ok(out)
        }
    }
}

#[cfg(windows)]
impl CaptureSource for GdiCapture {
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError> {
        if self.has_prev && timeout_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(16) as u64));
        }
        let bgra = self.grab_once()?;
        let capture_us = now_us();
        if self.has_prev && frames_equal_u64(&self.prev_bgra, &bgra) {
            return Ok(None);
        }
        self.prev_bgra = bgra.clone();
        self.has_prev = true;
        let width = self.rect.w as u32;
        let height = self.rect.h as u32;
        Ok(Some(CapturedFrame {
            width,
            height,
            stride: (width as usize) * 4,
            bgra,
            capture_us,
            changed: true,
            cursor: None,
        }))
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.rect.w as u32, self.rect.h as u32)
    }

    fn backend_name(&self) -> &'static str {
        if self.target_hwnd.is_some() {
            "gdi-printwindow"
        } else if self.draw_cursor {
            "gdi-winlogon"
        } else {
            "gdi"
        }
    }
}

/// Captures the Windows Secure Desktop (`Winlogon` — UAC prompts and Lock / Sign-in Screen)
/// from a dedicated, completely windowless thread with zero prior COM / D3D11 / Media Foundation
/// state.
///
/// Running on a fresh isolated thread guarantees `SetThreadDesktop(OpenInputDesktop(...))`
/// attaches cleanly to `Winlogon` instead of failing with `ERROR_BUSY` on the encoder thread.
/// Once attached to `Winlogon`, tries DXGI Desktop Duplication first (captures Windows 11 DWM /
/// XAML `LogonUI` PIN screen & UAC prompts at full speed) and falls back automatically to GDI
/// `BitBlt` + cursor compositing if DXGI is unavailable on `Winlogon`.
#[cfg(windows)]
pub struct SecureDesktopCapture {
    rect: Rect,
    state: Arc<(Mutex<SecureCapState>, std::sync::Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
struct SecureCapState {
    latest_pixels: Option<CapturedFrame>,
    pending_cursors: std::collections::VecDeque<CursorUpdate>,
    stopped: bool,
}

#[cfg(windows)]
impl SecureCapState {
    fn publish(&mut self, mut frame: CapturedFrame) {
        if let Some(cur) = frame.cursor.take() {
            // Preserve every CursorUpdate::Shape definition without clobbering pixel frames.
            if self.pending_cursors.len() >= 32 {
                self.pending_cursors.pop_front();
            }
            self.pending_cursors.push_back(cur);
        }
        if frame.changed {
            self.latest_pixels = Some(frame);
        }
    }

    fn take_next(&mut self, fallback_w: u32, fallback_h: u32) -> Option<CapturedFrame> {
        if let Some(mut f) = self.latest_pixels.take() {
            f.cursor = self.pending_cursors.pop_front();
            return Some(f);
        }
        self.pending_cursors.pop_front().map(|cur| CapturedFrame {
            width: fallback_w,
            height: fallback_h,
            stride: 0,
            bgra: Vec::new(),
            capture_us: now_us(),
            changed: false,
            cursor: Some(cur),
        })
    }

    fn has_pending(&self) -> bool {
        self.latest_pixels.is_some() || !self.pending_cursors.is_empty()
    }
}

#[cfg(windows)]
impl SecureDesktopCapture {
    pub fn start(
        monitor_name: String,
        rect: Rect,
        cursors: Arc<Mutex<CursorCache>>,
    ) -> Self {
        let clamped = Rect {
            x: rect.x,
            y: rect.y,
            w: rect.w.max(2),
            h: rect.h.max(2),
        };
        let state = Arc::new((
            Mutex::new(SecureCapState {
                latest_pixels: None,
                pending_cursors: std::collections::VecDeque::new(),
                stopped: false,
            }),
            std::sync::Condvar::new(),
        ));
        let st_bg = Arc::clone(&state);
        let worker = std::thread::Builder::new()
            .name("darpan-winlogon-cap".into())
            .spawn(move || {
                // Attach this brand-new windowless thread to `Winlogon` BEFORE initializing DXGI or GDI.
                let _ = crate::service::sync_thread_to_input_desktop();

                // Prefer DXGI Desktop Duplication on `Winlogon` (captures Windows 11 XAML LogonUI
                // PIN screen & DWM UAC prompts natively); fall back to GDI BitBlt + cursor.
                let mut dxgi: Option<DxgiCapture> = if monitor_name != "all" {
                    DxgiCapture::open_for_output(&monitor_name, Arc::clone(&cursors)).ok()
                } else {
                    None
                };
                let mut gdi = GdiCapture::new_secure_desktop(clamped).ok();
                let mut empty_dxgi_polls: u32 = 0;
                let mut has_sent_any = false;
                let mut last_gen = crate::service::desktop_switch_gen();

                loop {
                    {
                        let guard = st_bg.0.lock().unwrap();
                        if guard.stopped {
                            break;
                        }
                    }

                    if let Some(ref mut d) = dxgi {
                        match d.next_frame(33) {
                            Ok(Some(f)) => {
                                if f.changed || f.cursor.is_some() {
                                    empty_dxgi_polls = 0;
                                    if f.changed {
                                        has_sent_any = true;
                                    }
                                    let mut guard = st_bg.0.lock().unwrap();
                                    guard.publish(f);
                                    st_bg.1.notify_all();
                                }
                                continue;
                            }
                            Ok(None) => {
                                if !has_sent_any {
                                    empty_dxgi_polls = empty_dxgi_polls.saturating_add(1);
                                    if empty_dxgi_polls >= 3 {
                                        // Static UAC / Lock screen right after switch: send a one-shot
                                        // GDI snapshot on this Winlogon thread so the viewer sees it immediately.
                                        empty_dxgi_polls = 0;
                                        if let Some(ref mut g) = gdi {
                                            if let Ok(bgra) = g.grab_once() {
                                                let width = clamped.w as u32;
                                                let height = clamped.h as u32;
                                                has_sent_any = true;
                                                let frame = CapturedFrame {
                                                    width,
                                                    height,
                                                    stride: (width as usize) * 4,
                                                    bgra,
                                                    capture_us: now_us(),
                                                    changed: true,
                                                    cursor: None,
                                                };
                                                let mut guard = st_bg.0.lock().unwrap();
                                                guard.publish(frame);
                                                st_bg.1.notify_all();
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            Err(_) => {
                                // DXGI lost access or unsupported on Winlogon: drop DXGI and use GDI.
                                dxgi = None;
                            }
                        }
                    }

                    // GDI fallback path on Winlogon (BitBlt + cursor compositing at ~30 fps).
                    let cur_gen = crate::service::desktop_switch_gen();
                    if cur_gen != last_gen {
                        let _ = crate::service::sync_thread_to_input_desktop();
                        last_gen = cur_gen;
                    }
                    if let Some(ref mut g) = gdi {
                        match g.grab_once() {
                            Ok(bgra) => {
                                let capture_us = now_us();
                                let changed = !has_sent_any
                                    || !g.has_prev
                                    || !frames_equal_u64(&g.prev_bgra, &bgra);
                                if changed {
                                    g.prev_bgra = bgra.clone();
                                    g.has_prev = true;
                                    has_sent_any = true;
                                    let width = clamped.w as u32;
                                    let height = clamped.h as u32;
                                    let frame = CapturedFrame {
                                        width,
                                        height,
                                        stride: (width as usize) * 4,
                                        bgra,
                                        capture_us,
                                        changed: true,
                                        cursor: None,
                                    };
                                    let mut guard = st_bg.0.lock().unwrap();
                                    guard.publish(frame);
                                    st_bg.1.notify_all();
                                }
                            }
                            Err(_) => {
                                let _ = crate::service::sync_thread_to_input_desktop();
                            }
                        }
                    }

                    let guard = st_bg.0.lock().unwrap();
                    if guard.stopped {
                        break;
                    }
                    let _ = st_bg
                        .1
                        .wait_timeout(guard, std::time::Duration::from_millis(33));
                }
            })
            .ok();
        Self {
            rect: clamped,
            state,
            worker,
        }
    }
}

#[cfg(windows)]
impl Drop for SecureDesktopCapture {
    fn drop(&mut self) {
        {
            let mut guard = self.state.0.lock().unwrap();
            guard.stopped = true;
            self.state.1.notify_all();
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[cfg(windows)]
impl CaptureSource for SecureDesktopCapture {
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError> {
        let (w, h) = self.dimensions();
        let mut guard = self.state.0.lock().unwrap();
        if let Some(f) = guard.take_next(w, h) {
            return Ok(Some(f));
        }
        if guard.stopped || timeout_ms == 0 {
            return Ok(None);
        }
        let (mut guard, _) = self
            .state
            .1
            .wait_timeout_while(guard, std::time::Duration::from_millis(timeout_ms as u64), |s| {
                !s.stopped && !s.has_pending()
            })
            .unwrap();
        Ok(guard.take_next(w, h))
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.rect.w as u32, self.rect.h as u32)
    }

    fn backend_name(&self) -> &'static str {
        "winlogon"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_shape_decoding_handles_monochrome_color_and_masked_color() {
        // 1) MONOCHROME 8x2 (stored as 8x4)
        let mut mono = vec![0u8; 4];
        mono[0] = 0b1000_0000;
        mono[1] = 0b1000_0000;
        mono[2] = 0b0000_0000;
        mono[3] = 0b1000_0000;
        let (w, h, rgba) =
            decode_pointer_shape_rgba(POINTER_SHAPE_MONOCHROME, 8, 4, 1, &mono).unwrap();
        assert_eq!((w, h), (8, 2));
        assert_eq!(&rgba[0..4], &[255, 255, 255, 255]);
        assert_eq!(&rgba[(8 * 4)..(8 * 4 + 4)], &[0, 0, 0, 255]);
        // Corrupt monochrome pitch < ceil(width/8) rejected safely
        assert!(decode_pointer_shape_rgba(POINTER_SHAPE_MONOCHROME, 16, 4, 1, &mono).is_none());

        // 2) COLOR BGRA -> RGBA
        let color = [10u8, 20, 30, 200];
        let (_, _, c_rgba) = decode_pointer_shape_rgba(POINTER_SHAPE_COLOR, 1, 1, 4, &color).unwrap();
        assert_eq!(c_rgba, vec![30, 20, 10, 200]);

        // 3) MASKED_COLOR
        let masked = [5u8, 6, 7, 0x00, 0, 0, 0, 0xFF];
        let (_, _, m_rgba) =
            decode_pointer_shape_rgba(POINTER_SHAPE_MASKED_COLOR, 2, 1, 8, &masked).unwrap();
        assert_eq!(&m_rgba[0..4], &[7, 6, 5, 255]);
        assert_eq!(&m_rgba[4..8], &[0, 0, 0, 0]);
    }

    #[test]
    fn cursor_cache_deduplicates_shapes() {
        let mut cache = CursorCache::new();
        let px = vec![255u8; 4 * 4 * 4];
        let u1 = cache.on_shape(4, 4, 1, 1, &px).unwrap();
        assert!(matches!(u1, CursorUpdate::Shape { id: 1, .. }));
        let u2 = cache.on_shape(4, 4, 1, 1, &px).unwrap();
        assert_eq!(u2, CursorUpdate::Cached { id: 1 });
        assert_eq!(cache.on_visibility(false), Some(CursorUpdate::Hidden));
        assert_eq!(
            cache.on_visibility(true),
            Some(CursorUpdate::Cached { id: 1 })
        );
    }

    #[test]
    fn synthetic_capture_produces_distinct_frames() {
        let cursors = Arc::new(Mutex::new(CursorCache::new()));
        let mut cap = SyntheticCapture::new(320, 180, cursors);
        let f1 = cap.next_frame(0).unwrap().unwrap();
        let f2 = cap.next_frame(0).unwrap().unwrap();
        assert_eq!((f1.width, f1.height), (320, 180));
        assert!(f1.cursor.is_some());
        assert!(f2.cursor.is_none());
        assert!(!frames_equal_u64(&f1.bgra, &f2.bgra));
    }

    #[test]
    fn copy_bgra_with_rotation_handles_all_orientations() {
        // 2x3 source (width=2, height=3) with 4 bytes of row padding (pitch=12):
        // Row 0: [1, 2]
        // Row 1: [3, 4]
        // Row 2: [5, 6]
        let mut src = vec![0u8; 3 * 12];
        let set = |buf: &mut [u8], x: usize, y: usize, id: u8| {
            let off = y * 12 + x * 4;
            buf[off..off + 4].copy_from_slice(&[id, 0, 0, 255]);
        };
        set(&mut src, 0, 0, 1);
        set(&mut src, 1, 0, 2);
        set(&mut src, 0, 1, 3);
        set(&mut src, 1, 1, 4);
        set(&mut src, 0, 2, 5);
        set(&mut src, 1, 2, 6);

        let ids = |buf: &[u8]| -> Vec<u8> { buf.chunks_exact(4).map(|c| c[0]).collect() };

        let (w0, h0, s0, b0) = copy_bgra_with_rotation(&src, 2, 3, 12, 0);
        assert_eq!((w0, h0, s0), (2, 3, 8));
        assert_eq!(ids(&b0), vec![1, 2, 3, 4, 5, 6]);

        // 90° CW: 3x2 -> Row 0: [5, 3, 1], Row 1: [6, 4, 2]
        let (w90, h90, s90, b90) = copy_bgra_with_rotation(&src, 2, 3, 12, 90);
        assert_eq!((w90, h90, s90), (3, 2, 12));
        assert_eq!(ids(&b90), vec![5, 3, 1, 6, 4, 2]);

        // 180°: 2x3 -> Row 0: [6, 5], Row 1: [4, 3], Row 2: [2, 1]
        let (w180, h180, s180, b180) = copy_bgra_with_rotation(&src, 2, 3, 12, 180);
        assert_eq!((w180, h180, s180), (2, 3, 8));
        assert_eq!(ids(&b180), vec![6, 5, 4, 3, 2, 1]);

        // 270° CW (90° CCW): 3x2 -> Row 0: [2, 4, 6], Row 1: [1, 3, 5]
        let (w270, h270, s270, b270) = copy_bgra_with_rotation(&src, 2, 3, 12, 270);
        assert_eq!((w270, h270, s270), (3, 2, 12));
        assert_eq!(ids(&b270), vec![2, 4, 6, 1, 3, 5]);
    }
}
