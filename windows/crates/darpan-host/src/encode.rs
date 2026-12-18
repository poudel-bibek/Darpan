//! Media Foundation H.264 encoder engine (`MfH264Encoder` HW async MFT via `IMFDXGIDeviceManager`
//! + D3D11 4-surface NV12 ring pool, automatic SW sync MFT fallback `CLSID_CMSH264EncoderMFT`,
//! RAII COM/MF teardown ordering, Annex-B SPS/PPS safety, and `SyntheticEncoder` for Linux/CI
//! protocol tests) (`PROTOCOL.md` §3.2; `#87 §3`).

use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;
use std::time::Instant;

use darpan_core::annexb::{nal_type, split, split_pictures};

/// One encoded H.264 Annex-B access unit ready for `VideoHeader::frame()`.
#[derive(Debug, Clone)]
pub struct EncodedAu {
    pub data: Vec<u8>,
    pub is_key: bool,
    pub is_refresh: bool,
    pub capture_us: u64,
    pub enc_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// Server 2025 without `Server-Media-Foundation` (`REGDB_E_CLASSNOTREG` / codec missing).
    CodecNotRegistered(String),
    Other(String),
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CodecNotRegistered(m) => write!(f, "MF codec unavailable: {m}"),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

pub trait VideoEncoder: Send {
    /// Encodes one top-down BGRA frame and returns all produced Annex-B access units (preserving
    /// every AU emitted by pipelined HW/SW MFTs so no IDR/P frame is ever dropped).
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: usize,
        capture_us: u64,
        force_key: bool,
    ) -> Result<Vec<EncodedAu>, EncodeError>;
    fn set_bitrate(&mut self, kbps: u32);
    fn enc_name(&self) -> &'static str;
    fn api_name(&self) -> &'static str;
    /// Human-readable encoder detail for `host.log` (never contains personal data).
    fn detail(&self) -> String {
        format!("{}/{}", self.enc_name(), self.api_name())
    }
    /// Optional stop flag so async HW MFT waits abort promptly on disconnect/shutdown.
    fn set_stop_flag(&mut self, _stop: Arc<AtomicBool>) {}
}

/// Validates BGRA pixel slice & row stride before reading or uploading to D3D11 (`#129 P0 #4`).
pub fn validate_bgra_bounds(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
) -> Result<(usize, usize), EncodeError> {
    let w = (width & !1) as usize;
    let h = (height & !1) as usize;
    if w == 0 || h == 0 {
        return Err(EncodeError::Other("zero video dimensions".into()));
    }
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| EncodeError::Other("row_bytes overflow".into()))?;
    if stride < row_bytes {
        return Err(EncodeError::Other(format!(
            "BGRA stride {stride} < row_bytes {row_bytes}"
        )));
    }
    let min_len = (h - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or_else(|| EncodeError::Other("BGRA size overflow".into()))?;
    if bgra.len() < min_len {
        return Err(EncodeError::Other(format!(
            "BGRA buffer too small: {} < {min_len}",
            bgra.len()
        )));
    }
    Ok((w, h))
}

/// Converts top-down BGRA (`width × height`, `stride >= width * 4`) to BT.709 limited-range
/// NV12 (`Y` 16..235, `UV` 16..240) with even dimensions (`width & !1`, `height & !1`).
pub fn bgra_to_nv12_bt709(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    dst: &mut Vec<u8>,
) -> Result<(), EncodeError> {
    let (w, h) = validate_bgra_bounds(bgra, width, height, stride)?;
    let y_size = w * h;
    let uv_size = y_size / 2;
    dst.resize(y_size + uv_size, 0);
    let (y_plane, uv_plane) = dst.split_at_mut(y_size);

    // BT.709 studio-swing fixed-point (scaled by 256, chroma sums strictly 0 for neutral grey):
    // Y  =  16 + ( 47*R + 157*G +  16*B + 128) >> 8
    // Cb = 128 + (-26*R -  86*G + 112*B + 128) >> 8
    // Cr = 128 + (112*R - 102*G -  10*B + 128) >> 8
    for row in 0..h {
        let src_row = &bgra[row * stride..row * stride + w * 4];
        let y_row = &mut y_plane[row * w..(row + 1) * w];
        for col in 0..w {
            let p = col * 4;
            let b = src_row[p] as i32;
            let g = src_row[p + 1] as i32;
            let r = src_row[p + 2] as i32;
            let y = 16 + ((47 * r + 157 * g + 16 * b + 128) >> 8);
            y_row[col] = y.clamp(16, 235) as u8;
        }
    }

    for row in (0..h).step_by(2) {
        let r0 = &bgra[row * stride..row * stride + w * 4];
        let r1 = &bgra[(row + 1) * stride..(row + 1) * stride + w * 4];
        let uv_row = &mut uv_plane[(row / 2) * w..(row / 2 + 1) * w];
        for col in (0..w).step_by(2) {
            let p0 = col * 4;
            let p1 = p0 + 4;
            let b = (r0[p0] as i32 + r0[p1] as i32 + r1[p0] as i32 + r1[p1] as i32 + 2) >> 2;
            let g = (r0[p0 + 1] as i32
                + r0[p1 + 1] as i32
                + r1[p0 + 1] as i32
                + r1[p1 + 1] as i32
                + 2)
                >> 2;
            let r = (r0[p0 + 2] as i32
                + r0[p1 + 2] as i32
                + r1[p0 + 2] as i32
                + r1[p1 + 2] as i32
                + 2)
                >> 2;
            let cb = 128 + ((-26 * r - 86 * g + 112 * b + 128) >> 8);
            let cr = 128 + ((112 * r - 102 * g - 10 * b + 128) >> 8);
            uv_row[col] = cb.clamp(16, 240) as u8;
            uv_row[col + 1] = cr.clamp(16, 240) as u8;
        }
    }
    Ok(())
}

/// Computes luma PSNR (dB) between two Y planes of equal dimensions (`0..=255`).
pub fn luma_psnr(ref_y: &[u8], test_y: &[u8]) -> f64 {
    let n = ref_y.len().min(test_y.len());
    if n == 0 {
        return 0.0;
    }
    let mse: f64 = ref_y[..n]
        .iter()
        .zip(&test_y[..n])
        .map(|(&a, &b)| {
            let d = a as f64 - b as f64;
            d * d
        })
        .sum::<f64>()
        / (n as f64);
    if mse <= 1e-9 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// Inspects an Annex-B access unit, caches SPS/PPS, detects IDR, and prepends cached SPS+PPS
/// whenever a keyframe omits them (`#87 §3.2`).
#[derive(Debug, Default)]
pub struct AnnexBParamGuard {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl AnnexBParamGuard {
    pub fn seed_from_sequence_header(&mut self, blob: &[u8]) {
        for r in split(blob) {
            let t = blob[r.start] & 0x1F;
            if t == nal_type::SPS {
                self.sps = Some(blob[r].to_vec());
            } else if t == nal_type::PPS {
                self.pps = Some(blob[r].to_vec());
            }
        }
    }

    pub fn normalize(&mut self, au: Vec<u8>, clean_point_hint: bool) -> (Vec<u8>, bool) {
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_idr = false;
        for r in split(&au) {
            match au[r.start] & 0x1F {
                nal_type::SPS => {
                    has_sps = true;
                    self.sps = Some(au[r].to_vec());
                }
                nal_type::PPS => {
                    has_pps = true;
                    self.pps = Some(au[r].to_vec());
                }
                nal_type::IDR => has_idr = true,
                _ => {}
            }
        }
        let is_key = has_idr || clean_point_hint;
        if is_key && (!has_sps || !has_pps) {
            if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                let mut out = Vec::with_capacity(8 + sps.len() + pps.len() + au.len());
                if !has_sps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(sps);
                }
                if !has_pps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(pps);
                }
                out.extend_from_slice(&au);
                return (out, true);
            }
        }
        (au, is_key)
    }
}

/// Real Annex-B H.264 fixture (15 KB) embedded for cross-platform `--synthetic` protocol E2E tests.
const SYNTHETIC_FIXTURE_H264: &[u8] =
    include_bytes!("../../../../linux/tools/fixtures/vulkan-640x360.h264");

/// Emits valid Annex-B H.264 access units from the embedded fixture (for Linux/CI `--synthetic`).
pub struct SyntheticEncoder {
    pictures: Vec<Vec<u8>>,
    guard: AnnexBParamGuard,
    idx: usize,
    bitrate_kbps: u32,
}

impl SyntheticEncoder {
    pub fn new(bitrate_kbps: u32) -> Self {
        let mut pictures = split_pictures(SYNTHETIC_FIXTURE_H264);
        if pictures.is_empty() {
            pictures.push(SYNTHETIC_FIXTURE_H264.to_vec());
        }
        let mut guard = AnnexBParamGuard::default();
        guard.seed_from_sequence_header(SYNTHETIC_FIXTURE_H264);
        Self {
            pictures,
            guard,
            idx: 0,
            bitrate_kbps,
        }
    }
}

impl VideoEncoder for SyntheticEncoder {
    fn encode_bgra(
        &mut self,
        _bgra: &[u8],
        _stride: usize,
        capture_us: u64,
        force_key: bool,
    ) -> Result<Vec<EncodedAu>, EncodeError> {
        let t0 = Instant::now();
        if force_key {
            self.idx = 0;
        }
        let raw = self.pictures[self.idx % self.pictures.len()].clone();
        self.idx = self.idx.wrapping_add(1);
        let (data, is_key) = self.guard.normalize(raw, force_key);
        Ok(vec![EncodedAu {
            data,
            is_key,
            is_refresh: false,
            capture_us,
            enc_ms: t0.elapsed().as_secs_f64() * 1000.0,
        }])
    }

    fn set_bitrate(&mut self, kbps: u32) {
        self.bitrate_kbps = kbps;
    }

    fn enc_name(&self) -> &'static str {
        "mf"
    }

    fn api_name(&self) -> &'static str {
        "software"
    }
}

/// Opens the best available H.264 encoder: Media Foundation HW → SW on Windows, or
/// `SyntheticEncoder` when `synthetic` is true (or on non-Windows hosts).
pub fn open_video_encoder(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    synthetic: bool,
) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    open_video_encoder_with_diag(width, height, fps, bitrate_kbps, synthetic).map(|(enc, _)| enc)
}

/// Same as `open_video_encoder`, also returning any HW-encoder init error string when
/// falling back to software so callers can record it in `host.log`.
pub fn open_video_encoder_with_diag(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    synthetic: bool,
) -> Result<(Box<dyn VideoEncoder>, Option<String>), EncodeError> {
    if synthetic {
        return Ok((Box::new(SyntheticEncoder::new(bitrate_kbps)), None));
    }
    #[cfg(windows)]
    {
        match MfH264Encoder::new(width, height, fps, bitrate_kbps, true) {
            Ok(hw) => Ok((Box::new(hw), None)),
            Err(hw_err) => {
                let sw = MfH264Encoder::new(width, height, fps, bitrate_kbps, false)?;
                Ok((Box::new(sw), Some(hw_err.to_string())))
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (width, height, fps);
        Ok((Box::new(SyntheticEncoder::new(bitrate_kbps)), None))
    }
}

/// Opens software Media Foundation encoder explicitly (for mid-stream HW fallback).
pub fn open_software_video_encoder(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<Box<dyn VideoEncoder>, EncodeError> {
    #[cfg(windows)]
    {
        Ok(Box::new(MfH264Encoder::new(
            width,
            height,
            fps,
            bitrate_kbps,
            false,
        )?))
    }
    #[cfg(not(windows))]
    {
        let _ = (width, height, fps);
        Ok(Box::new(SyntheticEncoder::new(bitrate_kbps)))
    }
}

/// Probes Media Foundation HW & SW H.264 encoder availability for `--doctor`.
pub fn probe_mf_encoders() -> (Vec<String>, Vec<String>) {
    #[cfg(windows)]
    {
        use windows::Win32::Media::MediaFoundation::{
            MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
            MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFMediaType_Video,
        };
        use windows::Win32::System::Com::CoTaskMemFree;

        let mut hw = Vec::new();
        let mut sw = Vec::new();
        let Ok(_mf_com) = MfComGuard::start() else {
            return (hw, sw);
        };
        unsafe {
            let in_t = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_t = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            for (flags, dest) in [
                (MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, &mut hw),
                (MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, &mut sw),
            ] {
                let mut ptr = core::ptr::null_mut();
                let mut count = 0u32;
                if MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    Some(&in_t),
                    Some(&out_t),
                    &mut ptr,
                    &mut count,
                )
                .is_ok()
                    && !ptr.is_null()
                {
                    let slice = core::slice::from_raw_parts_mut(ptr, count as usize);
                    for slot in slice.iter_mut() {
                        if let Some(act) = slot.take() {
                            let mut name_buf = [0u16; 128];
                            let mut got = 0u32;
                            let label = if act
                                .GetString(
                                    &MFT_FRIENDLY_NAME_Attribute,
                                    &mut name_buf,
                                    Some(&mut got),
                                )
                                .is_ok()
                            {
                                String::from_utf16_lossy(&name_buf[..(got as usize).min(128)])
                            } else {
                                "H.264 MFT".to_string()
                            };
                            dest.push(label);
                        }
                    }
                    CoTaskMemFree(Some(ptr as *const core::ffi::c_void));
                }
            }
        }
        (hw, sw)
    }
    #[cfg(not(windows))]
    {
        (vec![], vec!["synthetic (non-Windows)".into()])
    }
}

/// Real Media Foundation H.264 encode→decode round-trip test for `--self-test` on Windows.
/// Encodes synthetic BGRA frames with `MfH264Encoder`, decodes with `CLSID_CMSH264DecoderMFT`,
/// and returns `(luma_psnr_db, encoder_api_name)`.
pub fn self_test_mf_roundtrip() -> Result<(f64, &'static str), EncodeError> {
    #[cfg(windows)]
    {
        mf_windows_self_test_roundtrip()
    }
    #[cfg(not(windows))]
    {
        let bgra = crate::capture::render_synthetic_bgra(640, 360, 0);
        let mut nv12 = Vec::new();
        bgra_to_nv12_bt709(&bgra, 640, 360, 640 * 4, &mut nv12)?;
        let mut enc = SyntheticEncoder::new(8000);
        let aus = enc.encode_bgra(&bgra, 640 * 4, 0, true)?;
        let au = aus
            .first()
            .ok_or_else(|| EncodeError::Other("synthetic encoder returned 0 AUs".into()))?;
        if !au.is_key {
            return Err(EncodeError::Other("first AU not marked key".into()));
        }
        let parsed = darpan_core::annexb::access_unit(&au.data);
        if parsed.sps.is_none() || parsed.pps.is_none() || !parsed.has_idr {
            return Err(EncodeError::Other("missing SPS/PPS/IDR".into()));
        }
        Ok((99.0, "synthetic"))
    }
}

// ========================================================================= Windows Media Foundation

#[cfg(windows)]
const CLSID_CMSH264_ENCODER_MFT: windows_core::GUID =
    windows_core::GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);

#[cfg(windows)]
const CLSID_CMSH264_DECODER_MFT: windows_core::GUID =
    windows_core::GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

#[cfg(windows)]
const NV12_POOL_SIZE: usize = 8;

#[cfg(windows)]
const ASYNC_MFT_EVENT_TIMEOUT: Duration = Duration::from_millis(1500);

#[cfg(windows)]
enum PullStatus {
    Sample(Vec<u8>, bool),
    NeedMoreInput,
    StreamChange,
}

/// RAII COM + Media Foundation guard. MUST be declared as the LAST field of any struct owning
/// COM/MF interfaces (or FIRST local in any function scope) so every COM/MF object drops BEFORE
/// `MFShutdown()` and `CoUninitialize()` (`#129 P0 #2`).
#[cfg(windows)]
struct MfComGuard {
    com_started: bool,
    mf_started: bool,
}

#[cfg(windows)]
impl MfComGuard {
    fn start() -> Result<Self, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION};
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        let com_started = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let mut guard = Self {
            com_started,
            mf_started: false,
        };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| {
            if is_codec_missing_hr(e.code()) {
                EncodeError::CodecNotRegistered(format!("MFStartup: {e}"))
            } else {
                EncodeError::Other(format!("MFStartup: {e}"))
            }
        })?;
        guard.mf_started = true;
        Ok(guard)
    }
}

#[cfg(windows)]
impl Drop for MfComGuard {
    fn drop(&mut self) {
        use windows::Win32::Media::MediaFoundation::MFShutdown;
        use windows::Win32::System::Com::CoUninitialize;
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.com_started {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Wrapper sending `END_OF_STREAM` / `END_STREAMING` / `IMFShutdown::Shutdown` on drop BEFORE
/// releasing the `IMFTransform` COM pointer and BEFORE `MfComGuard` tears down MF/COM.
#[cfg(windows)]
struct MftHandle {
    mft: windows::Win32::Media::MediaFoundation::IMFTransform,
    streaming: bool,
}

#[cfg(windows)]
impl Drop for MftHandle {
    fn drop(&mut self) {
        use windows::Win32::Media::MediaFoundation::{
            IMFShutdown, MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
        };
        use windows_core::Interface;
        unsafe {
            if self.streaming {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            }
            if let Ok(sd) = self.mft.cast::<IMFShutdown>() {
                let _ = sd.Shutdown();
            }
        }
    }
}

#[cfg(windows)]
struct GpuColorConverter {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    ctx: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    video_dev: windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice,
    video_ctx: windows::Win32::Graphics::Direct3D11::ID3D11VideoContext,
    vp: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessor,
    bgra_tex: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    in_view: windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorInputView,
    /// Ring pool of NV12 render targets so VideoProcessorBlt never overwrites a texture in flight.
    nv12_pool: Vec<(
        windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        windows::Win32::Graphics::Direct3D11::ID3D11VideoProcessorOutputView,
    )>,
    pool_idx: usize,
    dxgi_mgr: windows::Win32::Media::MediaFoundation::IMFDXGIDeviceManager,
}

#[cfg(windows)]
impl GpuColorConverter {
    fn new(width: u32, height: u32, preferred_luid: Option<u64>) -> Result<Self, String> {
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Multithread, ID3D11VideoContext, ID3D11VideoContext1,
            ID3D11VideoDevice, D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
            DXGI_ADAPTER_FLAG_SOFTWARE,
        };
        use windows::Win32::Media::MediaFoundation::MFCreateDXGIDeviceManager;
        use windows_core::Interface;

        // Match the HW MFT's MFT_ENUM_ADAPTER_LUID on hybrid-GPU systems (#129 P1 #15).
        let matched_adapter: Option<IDXGIAdapter> = preferred_luid.and_then(|luid_u64| {
            let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok()?;
            let mut idx = 0u32;
            while let Ok(a1) = unsafe { factory.EnumAdapters1(idx) } {
                idx += 1;
                if let Ok(desc) = unsafe { a1.GetDesc1() } {
                    let aluid = ((desc.AdapterLuid.HighPart as u32 as u64) << 32)
                        | (desc.AdapterLuid.LowPart as u64);
                    if aluid == luid_u64 {
                        return a1.cast::<IDXGIAdapter>().ok();
                    }
                }
            }
            None
        });

        let levels = [D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut ctx = None;
        unsafe {
            let (adapter_ref, drv_type) = match matched_adapter.as_ref() {
                Some(a) => (Some(a), D3D_DRIVER_TYPE_UNKNOWN),
                None => (None, D3D_DRIVER_TYPE_HARDWARE),
            };
            D3D11CreateDevice(
                adapter_ref,
                drv_type,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        }
        let (Some(device), Some(ctx)) = (device, ctx) else {
            return Err("D3D11CreateDevice returned null".into());
        };
        // Reject Microsoft Basic Render Driver (WARP) masquerading as hardware.
        if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
            if let Ok(adapter) = unsafe { dxgi_dev.GetAdapter() } {
                if let Ok(a1) = adapter.cast::<IDXGIAdapter1>() {
                    if let Ok(desc) = unsafe { a1.GetDesc1() } {
                        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                            return Err("software WARP adapter rejected for HW MFT".into());
                        }
                    }
                }
            }
        }
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let video_dev: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| format!("ID3D11VideoDevice: {e}"))?;
        let video_ctx: ID3D11VideoContext = ctx
            .cast()
            .map_err(|e| format!("ID3D11VideoContext: {e}"))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let vp_enum = unsafe { video_dev.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
        let vp = unsafe { video_dev.CreateVideoProcessor(&vp_enum, 0) }
            .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

        if let Ok(vctx1) = video_ctx.cast::<ID3D11VideoContext1>() {
            unsafe {
                vctx1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                vctx1.VideoProcessorSetOutputColorSpace1(
                    &vp,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
            }
        }

        // BindFlags=0 is required by ID3D11VideoDevice::CreateVideoProcessorInputView on Intel & NVIDIA
        // (D3D11_BIND_SHADER_RESOURCE-only triggers 0x80070057 E_INVALIDARG). UpdateSubresource works
        // on D3D11_USAGE_DEFAULT textures with BindFlags=0.
        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut bgra_tex = None;
        unsafe { device.CreateTexture2D(&bgra_desc, None, Some(&mut bgra_tex)) }
            .map_err(|e| format!("CreateTexture2D bgra: {e}"))?;
        let bgra_tex = bgra_tex.ok_or("null bgra_tex")?;

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: Default::default(),
            },
        };
        let mut in_view = None;
        unsafe {
            video_dev.CreateVideoProcessorInputView(&bgra_tex, &vp_enum, &in_desc, Some(&mut in_view))
        }
        .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
        let in_view = in_view.ok_or("null in_view")?;

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_NV12,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..bgra_desc
        };
        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: Default::default(),
            },
        };
        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SIZE);
        for _ in 0..NV12_POOL_SIZE {
            let mut nv12_tex = None;
            unsafe { device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex)) }
                .map_err(|e| format!("CreateTexture2D nv12: {e}"))?;
            let nv12_tex = nv12_tex.ok_or("null nv12_tex")?;
            let mut out_view = None;
            unsafe {
                video_dev.CreateVideoProcessorOutputView(
                    &nv12_tex,
                    &vp_enum,
                    &out_desc,
                    Some(&mut out_view),
                )
            }
            .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
            let out_view = out_view.ok_or("null out_view")?;
            nv12_pool.push((nv12_tex, out_view));
        }

        let mut token = 0u32;
        let mut dxgi_mgr = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut dxgi_mgr) }
            .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
        let dxgi_mgr = dxgi_mgr.ok_or("null dxgi_mgr")?;
        unsafe { dxgi_mgr.ResetDevice(&device, token) }
            .map_err(|e| format!("ResetDevice: {e}"))?;

        Ok(Self {
            device,
            ctx,
            video_dev,
            video_ctx,
            vp,
            bgra_tex,
            in_view,
            nv12_pool,
            pool_idx: 0,
            dxgi_mgr,
        })
    }

    fn convert_to_mf_sample(
        &mut self,
        bgra: &[u8],
        stride: usize,
        sample_time_100ns: i64,
        sample_dur_100ns: i64,
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFSample, String> {
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Texture2D, D3D11_VIDEO_PROCESSOR_STREAM,
        };
        use windows::Win32::Media::MediaFoundation::{
            IMF2DBuffer, MFCreateDXGISurfaceBuffer, MFCreateSample,
        };
        use windows_core::Interface;

        let _ = (&self.device, &self.video_dev);
        let idx = self.pool_idx;
        self.pool_idx = (self.pool_idx + 1) % self.nv12_pool.len();
        let (ref nv12_tex, ref out_view) = self.nv12_pool[idx];

        unsafe {
            self.ctx.UpdateSubresource(
                &self.bgra_tex,
                0,
                None,
                bgra.as_ptr() as *const core::ffi::c_void,
                stride as u32,
                0,
            );
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: core::mem::ManuallyDrop::new(Some(self.in_view.clone())),
                ..Default::default()
            }];
            let blt_res = self
                .video_ctx
                .VideoProcessorBlt(&self.vp, out_view, 0, &streams);
            core::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            blt_res.map_err(|e| format!("VideoProcessorBlt: {e}"))?;
            // Submit queued GPU copy/CSC commands before handing the NV12 texture to an async HW MFT.
            self.ctx.Flush();

            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)
                .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?;
            // Mandatory per #87 §3.1: DXGI surface buffers start with CurrentLength == 0.
            let b2d: IMF2DBuffer = buf.cast().map_err(|e| format!("IMF2DBuffer cast: {e}"))?;
            let len = b2d
                .GetContiguousLength()
                .map_err(|e| format!("GetContiguousLength: {e}"))?;
            buf.SetCurrentLength(len)
                .map_err(|e| format!("SetCurrentLength: {e}"))?;

            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("AddBuffer: {e}"))?;
            sample
                .SetSampleTime(sample_time_100ns)
                .map_err(|e| format!("SetSampleTime: {e}"))?;
            sample
                .SetSampleDuration(sample_dur_100ns)
                .map_err(|e| format!("SetSampleDuration: {e}"))?;
            Ok(sample)
        }
    }
}

#[cfg(windows)]
struct ConfiguredMft {
    event_gen: Option<windows::Win32::Media::MediaFoundation::IMFMediaEventGenerator>,
    codec_api: Option<windows::Win32::Media::MediaFoundation::ICodecAPI>,
    mft_handle: MftHandle,
    gpu_conv: Option<GpuColorConverter>,
    provides_samples: bool,
    output_buf_size: u32,
    guard: AnnexBParamGuard,
}

#[cfg(windows)]
pub struct MfH264Encoder {
    // Field drop order is critical (#129 P0 #2): all COM/MF interfaces drop BEFORE `_mf_com`!
    event_gen: Option<windows::Win32::Media::MediaFoundation::IMFMediaEventGenerator>,
    codec_api: Option<windows::Win32::Media::MediaFoundation::ICodecAPI>,
    mft_handle: MftHandle,
    gpu_conv: Option<GpuColorConverter>,
    width: u32,
    height: u32,
    fps: u32,
    frame_count: u64,
    pending_inputs: u32,
    is_hw: bool,
    friendly_name: String,
    provides_samples: bool,
    output_buf_size: u32,
    nv12_scratch: Vec<u8>,
    guard: AnnexBParamGuard,
    stop_flag: Option<Arc<AtomicBool>>,
    _mf_com: MfComGuard,
}

#[cfg(windows)]
unsafe impl Send for MfH264Encoder {}

#[cfg(windows)]
fn is_codec_missing_hr(code: windows_core::HRESULT) -> bool {
    let raw = code.0 as u32;
    matches!(raw, 0x8004_0154 | 0xC00D_5212 | 0xC00D_36D5)
}

#[cfg(windows)]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[cfg(windows)]
fn variant_bool(v: bool) -> windows::Win32::System::Variant::VARIANT {
    windows::Win32::System::Variant::VARIANT::from(v)
}

#[cfg(windows)]
fn variant_u32(v: u32) -> windows::Win32::System::Variant::VARIANT {
    windows::Win32::System::Variant::VARIANT::from(v)
}

#[cfg(windows)]
fn apply_low_latency_codec_api(
    api: &windows::Win32::Media::MediaFoundation::ICodecAPI,
    bps: u32,
    fps: u32,
) {
    use windows::Win32::Media::MediaFoundation::{
        eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
        CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVLowLatencyMode,
    };
    unsafe {
        if api
            .SetValue(&CODECAPI_AVLowLatencyMode, &variant_bool(true))
            .is_err()
        {
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &variant_u32(1));
        }
        if api
            .SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &variant_u32(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32),
            )
            .is_err()
        {
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
        }
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bps));
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &variant_u32(fps * 300));
    }
}

#[cfg(windows)]
impl MfH264Encoder {
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        prefer_hw: bool,
    ) -> Result<Self, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            IMFActivate, IMFTransform, MFMediaType_Video, MFTEnumEx, MFVideoFormat_H264,
            MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID,
            MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
            MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER,
        };

        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        let fps = fps.clamp(1, 120);
        let bps = (bitrate_kbps.max(500)) * 1000;

        // RAII guard ensures MFShutdown + CoUninitialize on ANY early `?` error path!
        let mf_com = MfComGuard::start()?;

        let in_t = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let out_t = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let enum_flags = if prefer_hw {
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
        } else {
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
        };

        let mut candidates: Vec<(IMFActivate, String, Option<u64>)> = Vec::new();
        unsafe {
            let mut ptr = core::ptr::null_mut();
            let mut count = 0u32;
            if MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                enum_flags,
                Some(&in_t),
                Some(&out_t),
                &mut ptr,
                &mut count,
            )
            .is_ok()
                && !ptr.is_null()
            {
                let slice = core::slice::from_raw_parts_mut(ptr, count as usize);
                for slot in slice.iter_mut() {
                    if let Some(act) = slot.take() {
                        let mut name_buf = [0u16; 128];
                        let mut got = 0u32;
                        let name = if act
                            .GetString(
                                &MFT_FRIENDLY_NAME_Attribute,
                                &mut name_buf,
                                Some(&mut got),
                            )
                            .is_ok()
                        {
                            String::from_utf16_lossy(&name_buf[..(got as usize).min(128)])
                        } else if prefer_hw {
                            "H.264 HW MFT".to_string()
                        } else {
                            "H.264 SW MFT".to_string()
                        };
                        let adapter_luid = act.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                        candidates.push((act, name, adapter_luid));
                    }
                }
                CoTaskMemFree(Some(ptr as *const core::ffi::c_void));
            }
        }

        let mut init_errors: Vec<String> = Vec::new();
        for (act, friendly_name, adapter_luid) in candidates {
            let mft = match unsafe { act.ActivateObject::<IMFTransform>() } {
                Ok(m) => m,
                Err(e) => {
                    init_errors.push(format!("{friendly_name} ActivateObject: {e}"));
                    continue;
                }
            };
            match Self::configure_mft(mft, adapter_luid, w, h, fps, bps, prefer_hw) {
                Ok(cfg) => {
                    return Ok(Self {
                        event_gen: cfg.event_gen,
                        codec_api: cfg.codec_api,
                        mft_handle: cfg.mft_handle,
                        gpu_conv: cfg.gpu_conv,
                        width: w,
                        height: h,
                        fps,
                        frame_count: 0,
                        pending_inputs: 0,
                        is_hw: prefer_hw,
                        friendly_name,
                        provides_samples: cfg.provides_samples,
                        output_buf_size: cfg.output_buf_size,
                        nv12_scratch: Vec::new(),
                        guard: cfg.guard,
                        stop_flag: None,
                        _mf_com: mf_com,
                    });
                }
                Err(e) => {
                    init_errors.push(format!("{friendly_name}: {e}"));
                }
            }
        }

        if !prefer_hw {
            let mft = match unsafe {
                CoCreateInstance::<_, IMFTransform>(
                    &CLSID_CMSH264_ENCODER_MFT,
                    None,
                    CLSCTX_INPROC_SERVER,
                )
            } {
                Ok(m) => m,
                Err(e) => {
                    return Err(if is_codec_missing_hr(e.code()) {
                        EncodeError::CodecNotRegistered(format!("CMSH264EncoderMFT: {e}"))
                    } else {
                        EncodeError::Other(format!("CMSH264EncoderMFT: {e}"))
                    });
                }
            };
            let cfg = Self::configure_mft(mft, None, w, h, fps, bps, false)?;
            return Ok(Self {
                event_gen: cfg.event_gen,
                codec_api: cfg.codec_api,
                mft_handle: cfg.mft_handle,
                gpu_conv: cfg.gpu_conv,
                width: w,
                height: h,
                fps,
                frame_count: 0,
                pending_inputs: 0,
                is_hw: false,
                friendly_name: "CMSH264EncoderMFT".to_string(),
                provides_samples: cfg.provides_samples,
                output_buf_size: cfg.output_buf_size,
                nv12_scratch: Vec::new(),
                guard: cfg.guard,
                stop_flag: None,
                _mf_com: mf_com,
            });
        }

        if init_errors.is_empty() {
            Err(EncodeError::CodecNotRegistered(
                "no HW H.264 encoder MFT".into(),
            ))
        } else {
            Err(EncodeError::Other(init_errors.join("; ")))
        }
    }

    fn configure_mft(
        mft: windows::Win32::Media::MediaFoundation::IMFTransform,
        adapter_luid: Option<u64>,
        w: u32,
        h: u32,
        fps: u32,
        bps: u32,
        prefer_hw: bool,
    ) -> Result<ConfiguredMft, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            eAVEncH264VProfile_High, eAVEncH264VProfile_Main, ICodecAPI, IMFMediaEventGenerator,
            IMFMediaType, MFCreateMediaType, MFMediaType_Video, MFNominalRange_16_235,
            MFVideoChromaSubsampling_MPEG2, MFVideoFormat_H264, MFVideoFormat_NV12,
            MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
            MFVideoTransferMatrix_BT709, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MF_LOW_LATENCY,
            MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
            MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
            MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_CHROMA_SITING, MF_MT_VIDEO_NOMINAL_RANGE,
            MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
            MF_TRANSFORM_ASYNC_UNLOCK,
        };
        use windows_core::Interface;

        let mut mft_handle = MftHandle {
            mft,
            streaming: false,
        };

        // 1) Unlock async MFT first if MF_TRANSFORM_ASYNC != 0
        let mut is_async = false;
        let mut d3d11_aware = false;
        if let Ok(attrs) = unsafe { mft_handle.mft.GetAttributes() } {
            if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                unsafe {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }
                is_async = true;
            }
            if unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) != 0 {
                d3d11_aware = true;
            }
            unsafe {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }

        // Fail cleanly instead of silently calling sync ProcessInput on an async MFT (#129 P0 #3).
        let event_gen = if is_async {
            let eg = mft_handle.mft.cast::<IMFMediaEventGenerator>().map_err(|e| {
                EncodeError::Other(format!("async MFT missing IMFMediaEventGenerator: {e}"))
            })?;
            Some(eg)
        } else {
            None
        };

        // 2) Wire IMFDXGIDeviceManager + D3D11 BGRA->NV12 VideoProcessor for HW MFT
        let mut gpu_conv = None;
        let mut gpu_err: Option<String> = None;
        if prefer_hw && d3d11_aware {
            match GpuColorConverter::new(w, h, adapter_luid) {
                Ok(conv) => {
                    let unk: windows_core::IUnknown = conv
                        .dxgi_mgr
                        .cast()
                        .map_err(|e| EncodeError::Other(format!("dxgi_mgr cast IUnknown: {e}")))?;
                    match unsafe {
                        mft_handle
                            .mft
                            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, unk.as_raw() as usize)
                    } {
                        Ok(()) => gpu_conv = Some(conv),
                        Err(e) => gpu_err = Some(format!("MFT_MESSAGE_SET_D3D_MANAGER: {e}")),
                    }
                }
                Err(e) => gpu_err = Some(e),
            }
        }
        if prefer_hw && gpu_conv.is_none() {
            let detail = gpu_err.unwrap_or_else(|| {
                if !d3d11_aware {
                    "MFT not D3D11-aware".into()
                } else {
                    "failed to bind hardware D3D11 device manager".into()
                }
            });
            return Err(EncodeError::Other(detail));
        }

        // 3) Configure ICodecAPI low-latency parameters
        let codec_api = mft_handle.mft.cast::<ICodecAPI>().ok();
        if let Some(ref api) = codec_api {
            apply_low_latency_codec_api(api, bps, fps);
        }

        // 4) Output type (H.264) BEFORE input type (NV12)
        let make_out_type = |profile: u32| -> Result<IMFMediaType, EncodeError> {
            unsafe {
                let mt = MFCreateMediaType().map_err(|e| EncodeError::Other(e.to_string()))?;
                let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
                let _ = mt.SetUINT32(&MF_MT_AVG_BITRATE, bps);
                let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(w, h));
                let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1));
                let _ = mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
                let _ = mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
                let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
                let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
                let _ = mt.SetUINT32(
                    &MF_MT_VIDEO_CHROMA_SITING,
                    MFVideoChromaSubsampling_MPEG2.0 as u32,
                );
                Ok(mt)
            }
        };

        let out_high = make_out_type(eAVEncH264VProfile_High.0 as u32)?;
        if unsafe { mft_handle.mft.SetOutputType(0, &out_high, 0) }.is_err() {
            let out_main = make_out_type(eAVEncH264VProfile_Main.0 as u32)?;
            unsafe { mft_handle.mft.SetOutputType(0, &out_main, 0) }
                .map_err(|e| EncodeError::Other(format!("SetOutputType(H264): {e}")))?;
        }

        let in_type = unsafe {
            let mt = MFCreateMediaType().map_err(|e| EncodeError::Other(e.to_string()))?;
            let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
            let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
            let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(w, h));
            let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1));
            let _ = mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1));
            let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            mt
        };
        unsafe { mft_handle.mft.SetInputType(0, &in_type, 0) }
            .map_err(|e| EncodeError::Other(format!("SetInputType(NV12): {e}")))?;

        // Re-apply low-latency / 0 B-frame settings after media types in case driver resets defaults.
        if let Some(ref api) = codec_api {
            apply_low_latency_codec_api(api, bps, fps);
        }

        let mut guard = AnnexBParamGuard::default();
        Self::seed_guard_from_mft(&mft_handle.mft, &mut guard);
        let (provides_samples, output_buf_size) = Self::query_output_stream_info(&mft_handle.mft)?;

        unsafe {
            let _ = mft_handle
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft_handle
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        mft_handle.streaming = true;

        Ok(ConfiguredMft {
            event_gen,
            codec_api,
            mft_handle,
            gpu_conv,
            provides_samples,
            output_buf_size,
            guard,
        })
    }

    fn seed_guard_from_mft(
        mft: &windows::Win32::Media::MediaFoundation::IMFTransform,
        guard: &mut AnnexBParamGuard,
    ) {
        use windows::Win32::Media::MediaFoundation::MF_MT_MPEG_SEQUENCE_HEADER;
        if let Ok(cur_out) = unsafe { mft.GetOutputCurrentType(0) } {
            if let Ok(blob_len) = unsafe { cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) } {
                if blob_len > 0 && blob_len < 4096 {
                    let mut seq = vec![0u8; blob_len as usize];
                    if unsafe { cur_out.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut seq, None) }
                        .is_ok()
                    {
                        guard.seed_from_sequence_header(&seq);
                    }
                }
            }
        }
    }

    fn query_output_stream_info(
        mft: &windows::Win32::Media::MediaFoundation::IMFTransform,
    ) -> Result<(bool, u32), EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        };
        let out_info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|e| EncodeError::Other(format!("GetOutputStreamInfo: {e}")))?;
        let provides_samples = (out_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32)
            != 0;
        let output_buf_size = out_info.cbSize.max(512 * 1024);
        Ok((provides_samples, output_buf_size))
    }

    fn renegotiate_output_type(&mut self) -> Result<(), EncodeError> {
        use windows::Win32::Media::MediaFoundation::{MFVideoFormat_H264, MF_MT_SUBTYPE};
        let mut idx = 0u32;
        while let Ok(mt) = unsafe { self.mft_handle.mft.GetOutputAvailableType(0, idx) } {
            idx += 1;
            if unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_H264) {
                unsafe { self.mft_handle.mft.SetOutputType(0, &mt, 0) }
                    .map_err(|e| EncodeError::Other(format!("renegotiate SetOutputType: {e}")))?;
                let (ps, bs) = Self::query_output_stream_info(&self.mft_handle.mft)?;
                self.provides_samples = ps;
                self.output_buf_size = bs;
                Self::seed_guard_from_mft(&self.mft_handle.mft, &mut self.guard);
                return Ok(());
            }
        }
        Err(EncodeError::Other(
            "MF_E_TRANSFORM_STREAM_CHANGE: no H.264 output type available".into(),
        ))
    }

    fn poll_next_event(
        &self,
        ev_gen: &windows::Win32::Media::MediaFoundation::IMFMediaEventGenerator,
        timeout: Duration,
    ) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaEvent, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
        };

        let deadline = Instant::now() + timeout;
        let mut spins = 0u32;
        loop {
            if self
                .stop_flag
                .as_ref()
                .is_some_and(|s| s.load(Ordering::Acquire))
            {
                return Err(EncodeError::Other("encoder stopped".into()));
            }
            match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => return Ok(ev),
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= deadline {
                        return Err(EncodeError::Other(format!(
                            "async MFT GetEvent timed out after {} ms",
                            timeout.as_millis()
                        )));
                    }
                    if spins < 4 {
                        spins += 1;
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                Err(e) => return Err(EncodeError::Other(format!("GetEvent: {e}"))),
            }
        }
    }

    fn pull_one_output(&mut self) -> Result<PullStatus, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            MFCreateMemoryBuffer, MFCreateSample, MFSampleExtension_CleanPoint,
            MFT_OUTPUT_DATA_BUFFER, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        };

        let is_async = self.event_gen.is_some();
        for _ in 0..4 {
            let sample_opt = if self.provides_samples {
                None
            } else {
                unsafe {
                    let s = MFCreateSample().map_err(|e| EncodeError::Other(e.to_string()))?;
                    let b = MFCreateMemoryBuffer(self.output_buf_size)
                        .map_err(|e| EncodeError::Other(e.to_string()))?;
                    let _ = s.AddBuffer(&b);
                    Some(s)
                }
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: core::mem::ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: core::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.mft_handle.mft.ProcessOutput(0, &mut out_buf, &mut status) };
            let sample = unsafe { core::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _events = unsafe { core::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

            if let Err(e) = res {
                if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(PullStatus::NeedMoreInput);
                }
                if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    self.renegotiate_output_type()?;
                    // Async HW MFTs (e.g. Intel QSV) require waiting for the next
                    // METransformHaveOutput before calling ProcessOutput again (an immediate
                    // synchronous retry returns E_UNEXPECTED 0x8000FFFF).
                    if is_async {
                        return Ok(PullStatus::StreamChange);
                    }
                    continue;
                }
                return Err(EncodeError::Other(format!("ProcessOutput: {e}")));
            }

            let Some(sample) = sample else {
                return Ok(PullStatus::NeedMoreInput);
            };
            let clean_point =
                unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let buf = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| EncodeError::Other(format!("ConvertToContiguousBuffer: {e}")))?;
            let mut ptr = core::ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut cur_len)) }
                .map_err(|e| EncodeError::Other(format!("IMFMediaBuffer::Lock: {e}")))?;
            let data = if !ptr.is_null() && cur_len > 0 {
                unsafe { core::slice::from_raw_parts(ptr, cur_len as usize).to_vec() }
            } else {
                Vec::new()
            };
            unsafe {
                let _ = buf.Unlock();
            }
            if data.is_empty() {
                return Ok(PullStatus::NeedMoreInput);
            }
            return Ok(PullStatus::Sample(data, clean_point));
        }
        Ok(PullStatus::NeedMoreInput)
    }

    /// Drains any buffered access units from the encoder (used by `--self-test`).
    fn drain(&mut self) -> Result<Vec<Vec<u8>>, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            METransformDrainComplete, METransformHaveOutput, MFT_MESSAGE_COMMAND_DRAIN,
        };
        let mut out = Vec::new();
        unsafe {
            let _ = self.mft_handle.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        if let Some(ev_gen) = self.event_gen.clone() {
            for _ in 0..32 {
                let Ok(ev) = self.poll_next_event(&ev_gen, Duration::from_millis(500)) else {
                    break;
                };
                let Ok(ev_type) = (unsafe { ev.GetType() }) else {
                    break;
                };
                if ev_type == METransformHaveOutput.0 as u32 {
                    if let PullStatus::Sample(raw, clean) = self.pull_one_output()? {
                        let (data, _) = self.guard.normalize(raw, clean);
                        out.push(data);
                    }
                } else if ev_type == METransformDrainComplete.0 as u32 {
                    break;
                }
            }
        } else {
            while let PullStatus::Sample(raw, clean) = self.pull_one_output()? {
                let (data, _) = self.guard.normalize(raw, clean);
                out.push(data);
            }
        }
        Ok(out)
    }
}

#[cfg(windows)]
impl VideoEncoder for MfH264Encoder {
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: usize,
        capture_us: u64,
        force_key: bool,
    ) -> Result<Vec<EncodedAu>, EncodeError> {
        use windows::Win32::Media::MediaFoundation::{
            CODECAPI_AVEncVideoForceKeyFrame, MFCreateMemoryBuffer, MFCreateSample,
            METransformHaveOutput, METransformNeedInput,
        };

        // P0 #4: Validate BGRA dimensions & stride BEFORE touching GPU or CPU conversion!
        validate_bgra_bounds(bgra, self.width, self.height, stride)?;

        let t0 = Instant::now();
        if force_key || self.frame_count == 0 {
            if let Some(ref api) = self.codec_api {
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
                }
            }
        }

        let dur_100ns = (10_000_000i64) / (self.fps.max(1) as i64);
        let ts_100ns = (self.frame_count as i64) * dur_100ns;
        self.frame_count += 1;

        let sample = if let Some(ref mut conv) = self.gpu_conv {
            conv.convert_to_mf_sample(bgra, stride, ts_100ns, dur_100ns)
                .map_err(EncodeError::Other)?
        } else {
            bgra_to_nv12_bt709(bgra, self.width, self.height, stride, &mut self.nv12_scratch)?;
            unsafe {
                let buf = MFCreateMemoryBuffer(self.nv12_scratch.len() as u32)
                    .map_err(|e| EncodeError::Other(e.to_string()))?;
                let mut dst = core::ptr::null_mut();
                buf.Lock(&mut dst, None, None)
                    .map_err(|e| EncodeError::Other(e.to_string()))?;
                core::ptr::copy_nonoverlapping(
                    self.nv12_scratch.as_ptr(),
                    dst,
                    self.nv12_scratch.len(),
                );
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(self.nv12_scratch.len() as u32);
                let s = MFCreateSample().map_err(|e| EncodeError::Other(e.to_string()))?;
                let _ = s.AddBuffer(&buf);
                let _ = s.SetSampleTime(ts_100ns);
                let _ = s.SetSampleDuration(dur_100ns);
                s
            }
        };

        let mut produced: Vec<(Vec<u8>, bool)> = Vec::new();

        if let Some(ev_gen) = self.event_gen.clone() {
            // P0 #3: Preserve persistent pending_inputs across calls so 2-deep HW pipelines never deadlock.
            let mut fed = false;
            if self.pending_inputs > 0 {
                self.pending_inputs -= 1;
                unsafe { self.mft_handle.mft.ProcessInput(0, &sample, 0) }
                    .map_err(|e| EncodeError::Other(format!("ProcessInput: {e}")))?;
                fed = true;
            }
            for _ in 0..64 {
                let ev = self.poll_next_event(&ev_gen, ASYNC_MFT_EVENT_TIMEOUT)?;
                let ev_type = unsafe { ev.GetType() }
                    .map_err(|e| EncodeError::Other(format!("IMFMediaEvent::GetType: {e}")))?;
                if ev_type == METransformNeedInput.0 as u32 {
                    if !fed {
                        unsafe { self.mft_handle.mft.ProcessInput(0, &sample, 0) }
                            .map_err(|e| EncodeError::Other(format!("ProcessInput: {e}")))?;
                        fed = true;
                    } else {
                        self.pending_inputs = self.pending_inputs.saturating_add(1);
                        // Return immediately so the capture worker can supply the next frame when a
                        // multi-frame async HW MFT requests another input before its first output.
                        break;
                    }
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    match self.pull_one_output()? {
                        PullStatus::Sample(raw, clean) => {
                            produced.push((raw, clean));
                            if fed {
                                break;
                            }
                        }
                        PullStatus::StreamChange | PullStatus::NeedMoreInput => {}
                    }
                }
            }
        } else {
            unsafe { self.mft_handle.mft.ProcessInput(0, &sample, 0) }
                .map_err(|e| EncodeError::Other(format!("ProcessInput: {e}")))?;
            while let PullStatus::Sample(raw, clean) = self.pull_one_output()? {
                produced.push((raw, clean));
            }
        }

        let enc_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut out_aus = Vec::with_capacity(produced.len());
        for (raw_au, clean_hint) in produced {
            let (data, is_key) = self.guard.normalize(raw_au, clean_hint);
            out_aus.push(EncodedAu {
                data,
                is_key,
                is_refresh: false,
                capture_us,
                enc_ms,
            });
        }
        Ok(out_aus)
    }

    fn set_bitrate(&mut self, kbps: u32) {
        use windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonMeanBitRate;
        if let Some(ref api) = self.codec_api {
            let bps = kbps.max(500) * 1000;
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bps));
            }
        }
    }

    fn enc_name(&self) -> &'static str {
        "mf"
    }

    fn api_name(&self) -> &'static str {
        if self.is_hw {
            "mf"
        } else {
            "software"
        }
    }

    fn detail(&self) -> String {
        format!("{} ({})", self.api_name(), self.friendly_name)
    }

    fn set_stop_flag(&mut self, stop: Arc<AtomicBool>) {
        self.stop_flag = Some(stop);
    }
}

#[cfg(windows)]
fn extract_nv12_luma(
    sample: &windows::Win32::Media::MediaFoundation::IMFSample,
    dec: &windows::Win32::Media::MediaFoundation::IMFTransform,
    w: usize,
    h: usize,
) -> Option<Vec<u8>> {
    use windows::Win32::Media::MediaFoundation::{IMF2DBuffer, MF_MT_DEFAULT_STRIDE};
    use windows_core::Interface;

    let buf = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
    // Prefer IMF2DBuffer::Lock2D to respect GPU/decoder row pitch accurately (#129 P1 #15).
    if let Ok(b2d) = buf.cast::<IMF2DBuffer>() {
        let mut scan0 = core::ptr::null_mut();
        let mut pitch: i32 = 0;
        if unsafe { b2d.Lock2D(&mut scan0, &mut pitch) }.is_ok() {
            let mut out = vec![0u8; w * h];
            if !scan0.is_null() && pitch.unsigned_abs() as usize >= w {
                for y in 0..h {
                    unsafe {
                        let row_ptr = scan0.offset((y as isize) * (pitch as isize));
                        core::ptr::copy_nonoverlapping(row_ptr, out.as_mut_ptr().add(y * w), w);
                    }
                }
                unsafe {
                    let _ = b2d.Unlock2D();
                }
                return Some(out);
            }
            unsafe {
                let _ = b2d.Unlock2D();
            }
        }
    }

    let default_stride = unsafe { dec.GetOutputCurrentType(0) }
        .ok()
        .and_then(|mt| unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }.ok())
        .map(|u| (u as i32).unsigned_abs() as usize)
        .filter(|&s| s >= w)
        .unwrap_or(w);

    let mut p = core::ptr::null_mut();
    let mut clen = 0u32;
    unsafe { buf.Lock(&mut p, None, Some(&mut clen)) }.ok()?;
    let need = (h - 1) * default_stride + w;
    let res = if !p.is_null() && (clen as usize) >= need {
        let mut out = vec![0u8; w * h];
        for y in 0..h {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    p.add(y * default_stride),
                    out.as_mut_ptr().add(y * w),
                    w,
                );
            }
        }
        Some(out)
    } else {
        None
    };
    unsafe {
        let _ = buf.Unlock();
    }
    res
}

#[cfg(windows)]
fn mf_windows_self_test_roundtrip() -> Result<(f64, &'static str), EncodeError> {
    use windows::Win32::Media::MediaFoundation::{
        IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
        MFVideoFormat_H264, MFVideoFormat_NV12, MFT_MESSAGE_COMMAND_DRAIN,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

    let (w, h) = (640u32, 360u32);
    let mut ref_lumas: Vec<Vec<u8>> = Vec::new();
    let mut encoded_aus: Vec<Vec<u8>> = Vec::new();
    let api_name = {
        let mut enc = MfH264Encoder::new(w, h, 30, 6000, true)
            .or_else(|_| MfH264Encoder::new(w, h, 30, 6000, false))?;
        let api = enc.api_name();
        for i in 0..4u32 {
            let bgra = crate::capture::render_synthetic_bgra(w, h, i);
            let mut nv12 = Vec::new();
            bgra_to_nv12_bt709(&bgra, w, h, (w as usize) * 4, &mut nv12)?;
            ref_lumas.push(nv12[..(w * h) as usize].to_vec());
            for au in enc.encode_bgra(&bgra, (w as usize) * 4, (i as u64) * 33_333, i == 0)? {
                encoded_aus.push(au.data);
            }
        }
        // Drain any buffered AUs from pipelined encoders (#129 P1 #15).
        encoded_aus.extend(enc.drain()?);
        api
    };

    if encoded_aus.is_empty() {
        return Err(EncodeError::Other("MF encoder emitted 0 AUs".into()));
    }

    // RAII MfComGuard declared FIRST so all decoder COM/MF objects drop BEFORE MFShutdown!
    let _mf_com = MfComGuard::start()?;
    let decoded_lumas = {
        let dec = unsafe {
            CoCreateInstance::<_, IMFTransform>(
                &CLSID_CMSH264_DECODER_MFT,
                None,
                CLSCTX_INPROC_SERVER,
            )
        }
        .map_err(|e| {
            if is_codec_missing_hr(e.code()) {
                EncodeError::CodecNotRegistered(format!("CMSH264DecoderMFT: {e}"))
            } else {
                EncodeError::Other(format!("CMSH264DecoderMFT: {e}"))
            }
        })?;

        unsafe {
            let in_mt = MFCreateMediaType().map_err(|e| EncodeError::Other(e.to_string()))?;
            let _ = in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
            let _ = in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(w, h));
            dec.SetInputType(0, &in_mt, 0)
                .map_err(|e| EncodeError::Other(format!("dec SetInputType: {e}")))?;

            let mut idx = 0u32;
            while let Ok(out_mt) = dec.GetOutputAvailableType(0, idx) {
                idx += 1;
                if out_mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    let _ = dec.SetOutputType(0, &out_mt, 0);
                    break;
                }
            }
            let _ = dec.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        let mut out_lumas: Vec<Vec<u8>> = Vec::new();
        let pull_dec = |dec: &IMFTransform, out_vec: &mut Vec<Vec<u8>>| {
            loop {
                let info = match unsafe { dec.GetOutputStreamInfo(0) } {
                    Ok(i) => i,
                    Err(_) => break,
                };
                let provides = (info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32)
                    != 0;
                let sample_opt = if provides {
                    None
                } else {
                    unsafe {
                        let s = MFCreateSample().ok();
                        if let (Some(ref sample), Ok(buf)) =
                            (&s, MFCreateMemoryBuffer(info.cbSize.max(w * h * 3 / 2)))
                        {
                            let _ = sample.AddBuffer(&buf);
                        }
                        s
                    }
                };
                let mut ob = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: core::mem::ManuallyDrop::new(sample_opt),
                    dwStatus: 0,
                    pEvents: core::mem::ManuallyDrop::new(None),
                }];
                let mut st = 0u32;
                let r = unsafe { dec.ProcessOutput(0, &mut ob, &mut st) };
                let samp = unsafe { core::mem::ManuallyDrop::take(&mut ob[0].pSample) };
                let _ev = unsafe { core::mem::ManuallyDrop::take(&mut ob[0].pEvents) };
                match r {
                    Ok(()) => {
                        if let Some(s) = samp {
                            if let Some(y) = extract_nv12_luma(&s, dec, w as usize, h as usize) {
                                out_vec.push(y);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => unsafe {
                        let mut j = 0u32;
                        while let Ok(omt) = dec.GetOutputAvailableType(0, j) {
                            j += 1;
                            if omt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                                let _ = dec.SetOutputType(0, &omt, 0);
                                break;
                            }
                        }
                    },
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(_) => break,
                }
            }
        };

        for (i, au) in encoded_aus.iter().enumerate() {
            unsafe {
                let buf = MFCreateMemoryBuffer(au.len() as u32)
                    .map_err(|e| EncodeError::Other(e.to_string()))?;
                let mut p = core::ptr::null_mut();
                buf.Lock(&mut p, None, None)
                    .map_err(|e| EncodeError::Other(e.to_string()))?;
                core::ptr::copy_nonoverlapping(au.as_ptr(), p, au.len());
                let _ = buf.Unlock();
                let _ = buf.SetCurrentLength(au.len() as u32);
                let s = MFCreateSample().map_err(|e| EncodeError::Other(e.to_string()))?;
                let _ = s.AddBuffer(&buf);
                let _ = s.SetSampleTime((i as i64) * 333_333);
                let _ = dec.ProcessInput(0, &s, 0);
            }
            pull_dec(&dec, &mut out_lumas);
        }
        unsafe {
            let _ = dec.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        pull_dec(&dec, &mut out_lumas);
        out_lumas
    };

    if decoded_lumas.is_empty() {
        return Err(EncodeError::Other("MF decoder returned 0 frames".into()));
    }
    let best_psnr = decoded_lumas
        .iter()
        .zip(ref_lumas.iter())
        .map(|(d, r)| luma_psnr(r, d))
        .fold(0.0f64, f64::max);
    Ok((best_psnr, api_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_bounds_and_sps_pps_guard_work() {
        let bgra = crate::capture::render_synthetic_bgra(64, 64, 0);
        let mut nv12 = Vec::new();
        bgra_to_nv12_bt709(&bgra, 64, 64, 64 * 4, &mut nv12).unwrap();
        assert_eq!(nv12.len(), 64 * 64 * 3 / 2);
        assert!(nv12[..64 * 64].iter().all(|&y| (16..=235).contains(&y)));
        assert!(nv12[64 * 64..].iter().all(|&uv| (16..=240).contains(&uv)));
        assert_eq!(luma_psnr(&nv12[..64 * 64], &nv12[..64 * 64]), 99.0);

        // Neutral grey yields exact Cb=128, Cr=128
        let grey = vec![128u8; 4 * 4 * 4];
        let mut g_nv12 = Vec::new();
        bgra_to_nv12_bt709(&grey, 4, 4, 16, &mut g_nv12).unwrap();
        assert!(g_nv12[16..].iter().all(|&c| c == 128));

        // Short buffer / small stride rejected safely (no panic/UB)
        assert!(bgra_to_nv12_bt709(&[], 64, 64, 64 * 4, &mut nv12).is_err());
        assert!(bgra_to_nv12_bt709(&bgra, 64, 64, 16, &mut nv12).is_err());

        // Guard prepends cached SPS/PPS when IDR lacks them
        let mut guard = AnnexBParamGuard::default();
        guard.seed_from_sequence_header(&[
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F, 0, 0, 0, 1, 0x68, 0xCE,
        ]);
        let bare_idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84];
        let (norm, is_key) = guard.normalize(bare_idr, true);
        assert!(is_key);
        let au = darpan_core::annexb::access_unit(&norm);
        assert!(au.sps.is_some() && au.pps.is_some() && au.has_idr);
    }
}
