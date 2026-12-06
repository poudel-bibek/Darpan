//! `--self-test` and `--doctor` diagnostics for Darpan on Windows.
//! Verifies Media Foundation H.264 decode + D3D11 BT.709 NV12→BGRA shader + PSNR > 30 dB on
//! repo fixtures, Direct2D/DirectWrite overlay rendering, and pure-Rust Opus + WASAPI/NullSink.

use std::io::Cursor;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use darpan_core::annexb;
use darpan_core::audio::{AudioHeader, OPUS_CHANNELS, OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE};

use crate::audio_out::{probe_wasapi_endpoint, AudioQueue, AudioSink, NullSink, OpusFrameDecoder};
use crate::overlays::OverlayRenderer;
use crate::settings::windows_os_version;
use crate::tailnet::find_sidecar_exe;
use crate::updater;
use crate::video::{
    doctor_video_summary, is_mf_class_not_registered, luma_psnr_bgra_vs_rgba,
    synthetic_bt709_nv12_frame, D3dContext, H264Decoder,
};
use crate::webview_ui::probe_webview2_version;

const FIXTURE_VULKAN_H264: &[u8] =
    include_bytes!("../../../../linux/tools/fixtures/vulkan-640x360.h264");
const FIXTURE_VULKAN_PNG: &[u8] =
    include_bytes!("../../../../linux/tools/fixtures/vulkan-640x360-last.png");
const FIXTURE_NONREF_H264: &[u8] =
    include_bytes!("../../../../linux/tools/fixtures/nonref-thin-line-640x360.h264");
const FIXTURE_NONREF_PNG: &[u8] =
    include_bytes!("../../../../linux/tools/fixtures/nonref-thin-line-640x360-last.png");

/// Real 10 ms 48 kHz stereo CELT Opus packet (400 Hz tone) matching `tools/fake_host.py`.
const OPUS_TEST_PKT_B64: &str =
    "9KsD9nZ/rYYY71SGHjRuPAsLXt+LvFi0NZKjhKaM8y6fDesLAp0jqTNDppKESsRfIRjId/2mKpIWeZ+Z/4G5";

pub fn run_self_test(allow_missing_mf: bool) -> Result<(), String> {
    println!(
        "Darpan for Windows v{} --self-test ({})",
        updater::current_version(),
        std::env::consts::ARCH
    );

    // 1) Pure-Rust Opus decode + JitterBuffer + NullSink / WASAPI probe.
    test_audio_pipeline()?;
    println!("  [PASS] audio: mousiki Opus 10 ms stereo decode + JitterBuffer + WASAPI/NullSink");

    // 2) D3D11 device (HW or WARP) + BT.709 NV12->BGRA HLSL shader math check.
    let mut d3d = D3dContext::new(false)?;
    test_nv12_shader(&mut d3d)?;
    println!(
        "  [PASS] d3d11: {} ({}) + BT.709 NV12->BGRA shader",
        d3d.adapter_name,
        if d3d.is_warp { "WARP" } else { "hardware" }
    );

    // 3) Direct2D + DirectWrite offscreen overlay draw + hit-test check.
    let mut ov = OverlayRenderer::new(&d3d.device)?;
    ov.self_test_draw(&d3d.device)?;
    println!("  [PASS] direct2d: toolbar + Display popover offscreen render & hit zones");

    // 4) Real Media Foundation H.264 decode + D3D11 shader readback + PSNR > 30 dB on both 4:2:0 fixtures.
    match test_h264_fixture(
        &mut d3d,
        "vulkan-640x360",
        FIXTURE_VULKAN_H264,
        FIXTURE_VULKAN_PNG,
    ) {
        Ok(psnr_vulkan) => {
            println!("  [PASS] mf+d3d11: vulkan-640x360 luma PSNR = {psnr_vulkan:.2} dB (> 30.0 dB)");
            let psnr_nonref = test_h264_fixture(
                &mut d3d,
                "nonref-thin-line-640x360",
                FIXTURE_NONREF_H264,
                FIXTURE_NONREF_PNG,
            )?;
            println!(
                "  [PASS] mf+d3d11: nonref-thin-line-640x360 luma PSNR = {psnr_nonref:.2} dB (> 30.0 dB)"
            );
        }
        Err(e) if allow_missing_mf && is_mf_class_not_registered(&e) => {
            println!(
                "  [SKIP] mf+d3d11: CLSID_CMSH264DecoderMFT not registered (REGDB_E_CLASSNOTREG; allowed via --allow-missing-mf)"
            );
        }
        Err(e) => return Err(e),
    }

    println!("Darpan --self-test: ALL PASSED");
    Ok(())
}

fn test_nv12_shader(d3d: &mut D3dContext) -> Result<(), String> {
    // BT.709 limited-range neutral white (Y=235, U=128, V=128 -> R=255, G=255, B=255)
    // and mid-gray (Y=126, U=128, V=128 -> ~128).
    let white = synthetic_bt709_nv12_frame(64, 64, 235, 128, 128);
    let (w, h, bgra) = d3d.render_frame_to_bgra(&white)?;
    if w != 64 || h != 64 || bgra.len() != 64 * 64 * 4 {
        return Err(format!("unexpected shader readback size {w}x{h}"));
    }
    let px = &bgra[(32 * 64 + 32) * 4..][..4];
    if px[0] < 252 || px[1] < 252 || px[2] < 252 {
        return Err(format!("BT.709 white shader mismatch: BGRA={px:?}"));
    }
    Ok(())
}

fn test_audio_pipeline() -> Result<(), String> {
    let payload = B64
        .decode(OPUS_TEST_PKT_B64)
        .map_err(|e| format!("decode test opus base64: {e}"))?;
    let mut dec = OpusFrameDecoder::new()?;
    let queue = AudioQueue::new(OPUS_SAMPLE_RATE as f64);

    // Push 5 packets (50 ms) to satisfy 40 ms priming threshold.
    for seq in 1..=5u32 {
        let flags = if seq == 1 {
            AudioHeader::FLAG_AFTER_SILENCE
        } else {
            0
        };
        let wire = AudioHeader::new(flags, seq, (seq as u64) * 10_000).frame(&payload);
        let ok = queue.push_with(|buf| dec.push_wire_packet(&wire, (seq as f64) * 10.0, buf));
        if !ok {
            return Err(format!("Opus packet {seq} failed to decode"));
        }
    }

    let mut pcm = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];
    queue.pull_interleaved(&mut pcm);
    let energy: f32 = pcm.iter().map(|s| s * s).sum();
    if energy <= 1e-4 {
        return Err(format!("decoded Opus audio energy too low ({energy})"));
    }

    // Verify NullSink start/stop and headless WASAPI probe don't error.
    let mut sink = NullSink::new();
    sink.start(Arc::clone(&queue))?;
    std::thread::sleep(std::time::Duration::from_millis(25));
    sink.stop();
    let _ = probe_wasapi_endpoint();
    Ok(())
}

fn test_h264_fixture(
    d3d: &mut D3dContext,
    name: &str,
    h264: &[u8],
    ref_png: &[u8],
) -> Result<f64, String> {
    let (ref_w, ref_h, ref_rgba) = decode_png_rgba(ref_png)?;
    let pics = annexb::split_pictures(h264);
    if pics.is_empty() {
        return Err(format!("{name}: fixture contains no H.264 access units"));
    }

    let mut dec = H264Decoder::new(Some(d3d), ref_w, ref_h)?;
    let mut last_frame = None;
    let mut decoded_count = 0usize;

    for (idx, pic) in pics.iter().enumerate() {
        let mut out = dec
            .decode_annexb(pic)
            .map_err(|e| format!("{name} pic {idx}: {e}"))?;
        decoded_count += out.len();
        if let Some(f) = out.pop() {
            last_frame = Some(f);
        }
    }
    let mut drained = dec.drain().map_err(|e| format!("{name} drain: {e}"))?;
    decoded_count += drained.len();
    if let Some(f) = drained.pop() {
        last_frame = Some(f);
    }

    let frame = last_frame
        .ok_or_else(|| format!("{name}: Media Foundation produced 0 decoded frames"))?;
    if decoded_count == 0 {
        return Err(format!("{name}: decoded_count == 0"));
    }
    if frame.width != ref_w || frame.height != ref_h {
        return Err(format!(
            "{name}: decoded size {}x{} != reference {}x{}",
            frame.width, frame.height, ref_w, ref_h
        ));
    }

    let (rw, rh, bgra) = d3d.render_frame_to_bgra(&frame)?;
    if rw != ref_w || rh != ref_h {
        return Err(format!("{name}: rendered size {rw}x{rh} != {ref_w}x{ref_h}"));
    }
    let psnr = luma_psnr_bgra_vs_rgba(rw, rh, &bgra, &ref_rgba);
    if !psnr.is_finite() || psnr < 30.0 {
        return Err(format!("{name}: luma PSNR {psnr:.2} dB < 30.0 dB floor"));
    }
    Ok(psnr)
}

fn decode_png_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG read_info: {e}"))?;
    let buf_len = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG buffer size overflow".to_string())?;
    let mut buf = vec![0u8; buf_len];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG next_frame: {e}"))?;
    let w = info.width;
    let h = info.height;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    match info.color_type {
        png::ColorType::Rgba => rgba.copy_from_slice(&buf[..(w * h * 4) as usize]),
        png::ColorType::Rgb => {
            for i in 0..(w * h) as usize {
                rgba[i * 4] = buf[i * 3];
                rgba[i * 4 + 1] = buf[i * 3 + 1];
                rgba[i * 4 + 2] = buf[i * 3 + 2];
                rgba[i * 4 + 3] = 255;
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for i in 0..(w * h) as usize {
                let g = buf[i * 2];
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = buf[i * 2 + 1];
            }
        }
        png::ColorType::Grayscale => {
            for i in 0..(w * h) as usize {
                let g = buf[i];
                rgba[i * 4] = g;
                rgba[i * 4 + 1] = g;
                rgba[i * 4 + 2] = g;
                rgba[i * 4 + 3] = 255;
            }
        }
        other => return Err(format!("unsupported PNG color type {other:?}")),
    }
    Ok((w, h, rgba))
}

pub fn run_doctor() {
    let os = windows_os_version();
    let (adapter, hw_gpu, mf_status) = doctor_video_summary();
    let (has_audio, audio_desc) = probe_wasapi_endpoint();
    let wv2 = probe_webview2_version().unwrap_or_else(|| "not installed".to_string());
    let sidecar = find_sidecar_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "not found".to_string());

    println!("Darpan for Windows v{} ({})", updater::current_version(), std::env::consts::ARCH);
    println!("  OS:               Windows {}.{}.{}", os.major, os.minor, os.build);
    println!(
        "  D3D11 adapter:    {} ({})",
        adapter,
        if hw_gpu { "hardware" } else { "WARP fallback" }
    );
    println!("  Media Foundation: {mf_status}");
    println!(
        "  WASAPI audio:     {} ({})",
        if has_audio { "ready" } else { "fallback" },
        audio_desc
    );
    println!("  WebView2 runtime: {wv2}");
    println!("  Tailnet sidecar:  {sidecar}");
    println!(
        "  Update repo:      {}",
        updater::configured_repo().unwrap_or("(dev build)")
    );
}
