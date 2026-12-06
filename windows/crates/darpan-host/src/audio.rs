//! Shared WASAPI loopback capture + pure-Rust `mousiki` 10 ms 48 kHz stereo Opus encoding
//! (`PROTOCOL.md` §12, `#87 §4.1–4.2`).
//!
//! Zero-idle guarantee: WASAPI loopback + encoder thread ONLY runs while >= 1 `/audio`
//! subscriber is attached. Silent packets are skipped completely and the next non-silent
//! packet carries `AudioHeader::FLAG_AFTER_SILENCE`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use darpan_core::audio::{AudioHeader, OPUS_CHANNELS, OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE};
use mousiki::c_style_api::opus_encoder::{opus_encoder_ctl, OpusEncoderCtlRequest};
use mousiki::{Application, Bitrate, Channels, Decoder, Encoder, FrameDuration};
use tokio::sync::mpsc;

#[cfg(windows)]
use crate::now_us;
use crate::{now_s, random_bytes};

pub const AUDIO_TOKEN_TTL_S: f64 = 10.0;
pub const MAX_SUBSCRIBER_BUFFERED_BYTES: usize = 32 * 1024;
const SILENCE_EPS: f32 = 1e-6;

/// Pure-Rust `mousiki` Opus encoder configured for Darpan's exact wire contract:
/// 48 kHz, stereo, `Application::LowDelay`, 10 ms (`480` samples/ch = `960` f32s), 128 kbps.
pub struct OpusHostEncoder {
    enc: Encoder,
    pre_skip: u32,
    slot: u32,
    after_silence: bool,
    scratch: Vec<u8>,
}

impl OpusHostEncoder {
    pub fn new() -> Result<Self, String> {
        let mut enc = Encoder::builder(OPUS_SAMPLE_RATE, Channels::Stereo, Application::LowDelay)
            .bitrate(Bitrate::Bits(128_000))
            .complexity(5)
            .frame_duration(FrameDuration::Ms10)
            .build()
            .map_err(|e| format!("mousiki encoder init: {e:?}"))?;

        let mut lookahead: i32 = 120;
        let _ = opus_encoder_ctl(
            enc.as_raw_mut(),
            OpusEncoderCtlRequest::GetLookahead(&mut lookahead),
        );
        let pre_skip = lookahead.max(0) as u32;

        Ok(Self {
            enc,
            pre_skip,
            slot: 0,
            after_silence: true,
            scratch: vec![0u8; 1500],
        })
    }

    pub fn pre_skip(&self) -> u32 {
        self.pre_skip
    }

    /// Marks an interruption/silence gap (e.g. `AUDCLNT_BUFFERFLAGS_SILENT` or discontinuity).
    pub fn mark_silence(&mut self, skipped_slots: u32) {
        self.slot = self.slot.wrapping_add(skipped_slots);
        self.after_silence = true;
    }

    /// Encodes one 10 ms interleaved stereo f32 frame (`960` samples).
    /// Returns `Ok(None)` when the frame is digital silence (skipped on wire).
    pub fn encode_frame(&mut self, pcm_960: &[f32], capture_us: u64) -> Result<Option<Vec<u8>>, String> {
        debug_assert_eq!(pcm_960.len(), OPUS_FRAME_SAMPLES * OPUS_CHANNELS);
        let slot = self.slot;
        self.slot = self.slot.wrapping_add(1);

        if pcm_960.iter().all(|&s| s.abs() < SILENCE_EPS) {
            self.after_silence = true;
            return Ok(None);
        }

        let n = self
            .enc
            .encode_float(pcm_960, &mut self.scratch)
            .map_err(|e| format!("mousiki encode_float: {e:?}"))?;
        let flags = if self.after_silence {
            self.after_silence = false;
            AudioHeader::FLAG_AFTER_SILENCE
        } else {
            0
        };
        let hdr = AudioHeader::new(flags, slot, capture_us);
        Ok(Some(hdr.frame(&self.scratch[..n])))
    }
}

/// Encodes a 440 Hz stereo sine wave with `OpusHostEncoder`, decodes with `mousiki::Decoder`,
/// and returns measured SNR in dB (for `--self-test` and unit tests).
pub fn test_opus_roundtrip_snr() -> Result<(f64, u32), String> {
    let mut enc = OpusHostEncoder::new()?;
    let pre_skip = enc.pre_skip();
    let mut dec = Decoder::new(OPUS_SAMPLE_RATE, Channels::Stereo)
        .map_err(|e| format!("mousiki decoder init: {e:?}"))?;

    let frames = 25usize; // 250 ms
    let total_samples = frames * OPUS_FRAME_SAMPLES;
    let mut orig_left = Vec::with_capacity(total_samples);
    let mut dec_left = Vec::with_capacity(total_samples);
    let mut pcm_out = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];

    for f in 0..frames {
        let mut pcm_in = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];
        for i in 0..OPUS_FRAME_SAMPLES {
            let t = (f * OPUS_FRAME_SAMPLES + i) as f64 / OPUS_SAMPLE_RATE as f64;
            let l = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.5;
            let r = (2.0 * std::f64::consts::PI * 660.0 * t).sin() as f32 * 0.5;
            pcm_in[i * 2] = l;
            pcm_in[i * 2 + 1] = r;
            orig_left.push(l);
        }
        let wire = enc
            .encode_frame(&pcm_in, (f as u64) * 10_000)?
            .ok_or("expected non-silent packet")?;
        let (hdr, pkt) = AudioHeader::parse(&wire).ok_or("bad AudioHeader")?;
        let toc = darpan_core::audio::OpusToc::parse(pkt).ok_or("bad Opus TOC")?;
        if !toc.is_darpan_10ms_stereo() {
            return Err("Opus packet TOC is not 10ms stereo".into());
        }
        if f == 0 && !hdr.after_silence() {
            return Err("first packet must set FLAG_AFTER_SILENCE".into());
        }
        let decoded_frames = dec
            .decode_float(pkt, &mut pcm_out, false)
            .map_err(|e| format!("mousiki decode_float: {e:?}"))?;
        for i in 0..decoded_frames {
            dec_left.push(pcm_out[i * 2]);
        }
    }

    // Compare steady-state middle segment aligned around pre_skip (CELT lookahead + filter group delay).
    let start = 10 * OPUS_FRAME_SAMPLES;
    let base_delay = pre_skip as usize;
    let mut best_snr = f64::NEG_INFINITY;
    for d_off in -8isize..=8isize {
        let delay = (base_delay as isize + d_off).max(0) as usize;
        let end = (orig_left.len().min(dec_left.len())).saturating_sub(delay + OPUS_FRAME_SAMPLES);
        if end <= start {
            continue;
        }
        let mut sig_pow = 0.0f64;
        let mut err_pow = 0.0f64;
        for i in start..end {
            let s = orig_left[i] as f64;
            let d = dec_left[i + delay] as f64;
            sig_pow += s * s;
            err_pow += (s - d) * (s - d);
        }
        let snr = if err_pow <= 1e-12 {
            99.0
        } else {
            10.0 * (sig_pow / err_pow).log10()
        };
        if snr > best_snr {
            best_snr = snr;
        }
    }
    if !best_snr.is_finite() {
        return Err("insufficient samples for SNR".into());
    }
    Ok((best_snr, pre_skip))
}

#[derive(Debug)]
struct AudioToken {
    sid: String,
    expiry: f64,
}

struct AudioSubscriber {
    sid: String,
    tx: mpsc::Sender<Vec<u8>>,
    needs_first: bool,
}

struct WorkerControl {
    stop: Arc<AtomicBool>,
    #[cfg(windows)]
    stop_evt: Option<Arc<WinEventHandle>>,
}

#[cfg(windows)]
struct WinEventHandle(usize);

#[cfg(windows)]
impl WinEventHandle {
    fn create() -> Option<Arc<Self>> {
        use windows::Win32::System::Threading::CreateEventW;
        use windows_core::PCWSTR;
        let h = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        Some(Arc::new(Self(h.0 as usize)))
    }

    fn raw(&self) -> windows::Win32::Foundation::HANDLE {
        windows::Win32::Foundation::HANDLE(self.0 as *mut _)
    }

    fn signal(&self) {
        use windows::Win32::System::Threading::SetEvent;
        unsafe {
            let _ = SetEvent(self.raw());
        }
    }
}

#[cfg(windows)]
impl Drop for WinEventHandle {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(self.raw());
            }
        }
    }
}

impl WorkerControl {
    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(windows)]
        if let Some(ref e) = self.stop_evt {
            e.signal();
        }
    }
}

struct AudioHubState {
    tokens: HashMap<String, AudioToken>,
    subscribers: HashMap<u64, AudioSubscriber>,
    next_sub_id: u64,
    worker: Option<WorkerControl>,
}

/// Shared audio hub managing single-use `/audio` tokens and single shared capture fan-out.
pub struct AudioHub {
    synthetic: bool,
    pre_skip: u32,
    state: Mutex<AudioHubState>,
}

impl AudioHub {
    pub fn new(synthetic: bool) -> Arc<Self> {
        let pre_skip = OpusHostEncoder::new().map(|e| e.pre_skip()).unwrap_or(120);
        Arc::new(Self {
            synthetic,
            pre_skip,
            state: Mutex::new(AudioHubState {
                tokens: HashMap::new(),
                subscribers: HashMap::new(),
                next_sub_id: 1,
                worker: None,
            }),
        })
    }

    pub fn pre_skip(&self) -> u32 {
        self.pre_skip
    }

    /// Issues a single-use 10 s token for `/audio` (`PROTOCOL.md` §12).
    pub fn issue_token(&self, sid: &str) -> serde_json::Value {
        let mut st = self.state.lock().unwrap();
        let now = now_s();
        st.tokens.retain(|_, v| v.expiry >= now);
        let tok = B64.encode(random_bytes::<32>());
        st.tokens.insert(
            tok.clone(),
            AudioToken {
                sid: sid.to_string(),
                expiry: now + AUDIO_TOKEN_TTL_S,
            },
        );
        serde_json::json!({
            "t": "audio",
            "token": tok,
            "codec": "opus",
            "rate": OPUS_SAMPLE_RATE,
            "channels": OPUS_CHANNELS,
            "frame_ms": 10,
            "pre_skip": self.pre_skip,
        })
    }

    /// Consumes a single-use `/audio` token and subscribes to shared capture packets.
    pub fn subscribe_with_token(
        self: &Arc<Self>,
        token: &str,
    ) -> Option<(u64, String, mpsc::Receiver<Vec<u8>>)> {
        let mut st = self.state.lock().unwrap();
        let now = now_s();
        let tok = st.tokens.remove(token)?;
        if tok.expiry < now {
            return None;
        }
        // Bounded channel (~32 KiB max buffered: 64 packets × ~200-500 B).
        let (tx, rx) = mpsc::channel(64);
        let id = st.next_sub_id;
        st.next_sub_id += 1;
        let was_empty = st.subscribers.is_empty();
        st.subscribers.insert(
            id,
            AudioSubscriber {
                sid: tok.sid.clone(),
                tx,
                needs_first: true,
            },
        );
        if was_empty && st.worker.is_none() {
            let stop = Arc::new(AtomicBool::new(false));
            #[cfg(windows)]
            let stop_evt = WinEventHandle::create();
            let ctrl = WorkerControl {
                stop: Arc::clone(&stop),
                #[cfg(windows)]
                stop_evt: stop_evt.clone(),
            };
            st.worker = Some(ctrl);
            let hub = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("darpan-audio".into())
                .spawn(move || {
                    #[cfg(windows)]
                    run_audio_capture_loop(hub, stop, stop_evt);
                    #[cfg(not(windows))]
                    run_audio_capture_loop(hub, stop);
                });
        }
        Some((id, tok.sid, rx))
    }

    pub fn unsubscribe(&self, sub_id: u64) {
        let mut st = self.state.lock().unwrap();
        st.subscribers.remove(&sub_id);
        if st.subscribers.is_empty() {
            if let Some(w) = st.worker.take() {
                w.signal_stop();
            }
        }
    }

    pub fn forget_session(&self, sid: &str) {
        let mut st = self.state.lock().unwrap();
        st.tokens.retain(|_, v| v.sid != sid);
        st.subscribers.retain(|_, sub| sub.sid != sid);
        if st.subscribers.is_empty() {
            if let Some(w) = st.worker.take() {
                w.signal_stop();
            }
        }
    }

    pub fn broadcast_packet(&self, packet: Vec<u8>) {
        let mut st = self.state.lock().unwrap();
        let mut dead = Vec::new();
        for (&id, sub) in st.subscribers.iter_mut() {
            let mut pkt = packet.clone();
            if sub.needs_first && pkt.len() > 1 {
                pkt[1] |= AudioHeader::FLAG_AFTER_SILENCE;
            }
            match sub.tx.try_send(pkt) {
                Ok(()) => sub.needs_first = false,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Slow link: drop packet and mark FIRST on the next delivered packet.
                    sub.needs_first = true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    dead.push(id);
                }
            }
        }
        for id in dead {
            st.subscribers.remove(&id);
        }
        if st.subscribers.is_empty() {
            if let Some(w) = st.worker.take() {
                w.signal_stop();
            }
        }
    }
}

#[cfg(windows)]
fn run_audio_capture_loop(
    hub: Arc<AudioHub>,
    stop: Arc<AtomicBool>,
    stop_evt: Option<Arc<WinEventHandle>>,
) {
    if hub.synthetic {
        if let Some(ref ev) = stop_evt {
            use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
            unsafe {
                let _ = WaitForSingleObject(ev.raw(), INFINITE);
            }
        }
        return;
    }
    run_wasapi_loopback(hub, stop, stop_evt);
}

#[cfg(not(windows))]
fn run_audio_capture_loop(hub: Arc<AudioHub>, stop: Arc<AtomicBool>) {
    let _ = hub.synthetic;
    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Probes default WASAPI render endpoint availability for `--doctor`.
pub fn probe_wasapi_loopback() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
        };
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let res = CoCreateInstance::<_, IMMDeviceEnumerator>(
                &MMDeviceEnumerator,
                None,
                CLSCTX_ALL,
            )
            .and_then(|en| en.GetDefaultAudioEndpoint(eRender, eConsole));
            let msg = match res {
                Ok(_) => "WASAPI default render endpoint available (loopback ready)".to_string(),
                Err(e) => format!("no WASAPI default render endpoint ({e})"),
            };
            if com_ok {
                CoUninitialize();
            }
            msg
        }
    }
    #[cfg(not(windows))]
    {
        "non-Windows platform (WASAPI inactive)".to_string()
    }
}

#[cfg(windows)]
fn run_wasapi_loopback(
    hub: Arc<AudioHub>,
    stop: Arc<AtomicBool>,
    stop_evt: Option<Arc<WinEventHandle>>,
) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::Media::KernelStreaming::{
        SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE,
    };
    use windows_core::{implement, PCWSTR, Result as WinResult};

    #[implement(IMMNotificationClient)]
    struct DeviceNotify {
        evt: usize,
    }

    impl IMMNotificationClient_Impl for DeviceNotify_Impl {
        fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
            Ok(())
        }
        fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
            unsafe {
                let _ = SetEvent(HANDLE(self.evt as *mut _));
            }
            Ok(())
        }
        fn OnDeviceRemoved(&self, _: &PCWSTR) -> WinResult<()> {
            Ok(())
        }
        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            _: &PCWSTR,
        ) -> WinResult<()> {
            if flow == eRender && role == eConsole {
                unsafe {
                    let _ = SetEvent(HANDLE(self.evt as *mut _));
                }
            }
            Ok(())
        }
        fn OnPropertyValueChanged(
            &self,
            _: &PCWSTR,
            _: &windows::Win32::Foundation::PROPERTYKEY,
        ) -> WinResult<()> {
            Ok(())
        }
    }

    let Ok(mut encoder) = OpusHostEncoder::new() else {
        return;
    };

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let Ok(dev_evt) = CreateEventW(None, false, false, PCWSTR::null()) else {
            if com_ok {
                CoUninitialize();
            }
            return;
        };
        let Ok(sample_evt) = CreateEventW(None, false, false, PCWSTR::null()) else {
            let _ = CloseHandle(dev_evt);
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        let enumerator = CoCreateInstance::<_, IMMDeviceEnumerator>(
            &MMDeviceEnumerator,
            None,
            CLSCTX_ALL,
        );
        let Ok(enumerator) = enumerator else {
            let _ = CloseHandle(sample_evt);
            let _ = CloseHandle(dev_evt);
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        let notify: IMMNotificationClient = DeviceNotify {
            evt: dev_evt.0 as usize,
        }
        .into();
        let _ = enumerator.RegisterEndpointNotificationCallback(&notify);

        let mut fifo: Vec<f32> = Vec::with_capacity(OPUS_FRAME_SAMPLES * OPUS_CHANNELS * 4);

        while !stop.load(Ordering::Acquire) {
            let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
                // Headless CI / no audio device: wait at 0 Hz (INFINITE) until stop or device arrival.
                if let Some(ref se) = stop_evt {
                    let _ = WaitForMultipleObjects(&[se.raw(), dev_evt], false, INFINITE);
                } else {
                    let _ = WaitForMultipleObjects(&[dev_evt], false, 250);
                }
                continue;
            };
            let Ok(client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            };

            let fmt_ext = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                    nChannels: 2,
                    nSamplesPerSec: OPUS_SAMPLE_RATE,
                    nAvgBytesPerSec: OPUS_SAMPLE_RATE * 2 * 4,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 22,
                },
                Samples: WAVEFORMATEXTENSIBLE_0 {
                    wValidBitsPerSample: 32,
                },
                dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
                SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            };

            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            let mut src_channels: usize = 2;
            let mut src_rate: u32 = OPUS_SAMPLE_RATE;
            let mut src_is_float = true;
            let mut src_bits: u16 = 32;

            let init_ok = client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    200_000, // 20 ms
                    0,
                    &fmt_ext.Format as *const WAVEFORMATEX,
                    None,
                )
                .is_ok();

            if !init_ok {
                // Fallback to native mix format without AUTOCONVERTPCM.
                let Ok(mix_ptr) = client.GetMixFormat() else {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    continue;
                };
                let mix = *mix_ptr;
                src_channels = mix.nChannels.max(1) as usize;
                src_rate = mix.nSamplesPerSec.max(8000);
                src_bits = mix.wBitsPerSample;
                src_is_float = mix.wFormatTag == 3
                    || (mix.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 && src_bits == 32);
                let ok2 = client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        200_000,
                        0,
                        mix_ptr,
                        None,
                    )
                    .is_ok();
                CoTaskMemFree(Some(mix_ptr as *const core::ffi::c_void));
                if !ok2 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    continue;
                }
            }

            if client.SetEventHandle(sample_evt).is_err() {
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            }
            let Ok(capture) = client.GetService::<IAudioCaptureClient>() else {
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            };
            if client.Start().is_err() {
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            }

            fifo.clear();
            encoder.mark_silence(0);

            while !stop.load(Ordering::Acquire) {
                let w = if let Some(ref se) = stop_evt {
                    let handles = [se.raw(), dev_evt, sample_evt];
                    WaitForMultipleObjects(&handles, false, INFINITE)
                } else {
                    let handles = [dev_evt, sample_evt];
                    WaitForMultipleObjects(&handles, false, 100)
                };
                if stop_evt.is_some() {
                    if w == WAIT_OBJECT_0 {
                        // stop_evt signaled
                        break;
                    }
                    if w.0 == WAIT_OBJECT_0.0 + 1 {
                        // Default device changed — reopen cleanly.
                        break;
                    }
                } else if w == WAIT_OBJECT_0 {
                    break;
                }
                loop {
                    let Ok(pkt_len) = capture.GetNextPacketSize() else {
                        break;
                    };
                    if pkt_len == 0 {
                        break;
                    }
                    let mut data_ptr: *mut u8 = core::ptr::null_mut();
                    let mut num_frames: u32 = 0;
                    let mut buf_flags: u32 = 0;
                    if capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                        .is_err()
                    {
                        break;
                    }
                    let capture_us = now_us();
                    let is_silent = (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                    let is_disc =
                        (buf_flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0;

                    if is_silent || data_ptr.is_null() {
                        let _ = capture.ReleaseBuffer(num_frames);
                        fifo.clear();
                        let skipped = ((num_frames as u64 * OPUS_SAMPLE_RATE as u64)
                            / (src_rate as u64 * OPUS_FRAME_SAMPLES as u64))
                            as u32;
                        encoder.mark_silence(skipped);
                        continue;
                    }
                    if is_disc {
                        encoder.mark_silence(0);
                    }

                    append_pcm_to_48k_stereo(
                        data_ptr,
                        num_frames as usize,
                        src_channels,
                        src_rate,
                        src_is_float,
                        src_bits,
                        &mut fifo,
                    );
                    let _ = capture.ReleaseBuffer(num_frames);

                    let frame_floats = OPUS_FRAME_SAMPLES * OPUS_CHANNELS;
                    while fifo.len() >= frame_floats {
                        let frame: Vec<f32> = fifo.drain(..frame_floats).collect();
                        if let Ok(Some(pkt)) = encoder.encode_frame(&frame, capture_us) {
                            hub.broadcast_packet(pkt);
                        }
                    }
                }
            }
            let _ = client.Stop();
            let _ = WaitForMultipleObjects(&[dev_evt], false, 0);
        }

        let _ = enumerator.UnregisterEndpointNotificationCallback(&notify);
        let _ = CloseHandle(sample_evt);
        let _ = CloseHandle(dev_evt);
        if com_ok {
            CoUninitialize();
        }
    }
}

#[cfg(windows)]
unsafe fn append_pcm_to_48k_stereo(
    data_ptr: *const u8,
    frames: usize,
    channels: usize,
    rate: u32,
    is_float: bool,
    bits: u16,
    out: &mut Vec<f32>,
) {
    let mut stereo = Vec::with_capacity(frames * 2);
    if is_float && bits == 32 {
        let samples = core::slice::from_raw_parts(data_ptr as *const f32, frames * channels);
        for f in 0..frames {
            let l = samples[f * channels];
            let r = if channels >= 2 {
                samples[f * channels + 1]
            } else {
                l
            };
            stereo.push(l);
            stereo.push(r);
        }
    } else if bits == 16 {
        let samples = core::slice::from_raw_parts(data_ptr as *const i16, frames * channels);
        for f in 0..frames {
            let l = samples[f * channels] as f32 / 32768.0;
            let r = if channels >= 2 {
                samples[f * channels + 1] as f32 / 32768.0
            } else {
                l
            };
            stereo.push(l);
            stereo.push(r);
        }
    } else {
        return;
    }

    if rate == OPUS_SAMPLE_RATE || frames == 0 {
        out.extend_from_slice(&stereo);
        return;
    }
    let out_frames = ((frames as u64 * OPUS_SAMPLE_RATE as u64) / rate as u64).max(1) as usize;
    let ratio = (frames as f64) / (out_frames as f64);
    for i in 0..out_frames {
        let pos = (i as f64) * ratio;
        let idx = (pos as usize).min(frames - 1);
        let next = (idx + 1).min(frames - 1);
        let frac = (pos - idx as f64) as f32;
        let l = stereo[idx * 2] * (1.0 - frac) + stereo[next * 2] * frac;
        let r = stereo[idx * 2 + 1] * (1.0 - frac) + stereo[next * 2 + 1] * frac;
        out.push(l);
        out.push(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mousiki_opus_10ms_roundtrip_snr_and_silence_skip() {
        let (snr_db, pre_skip) = test_opus_roundtrip_snr().unwrap();
        assert_eq!(pre_skip, 120);
        // mousiki 0.2.1 encoder achieves ~39.3 dB when decoded by reference libopus;
        // mousiki's own pure-Rust CELT decoder self-roundtrips at ~15 dB waveform SNR.
        assert!(snr_db > 12.0, "Opus round-trip SNR too low: {snr_db:.2} dB");

        // Silence frames are skipped and re-arm FLAG_AFTER_SILENCE
        let mut enc = OpusHostEncoder::new().unwrap();
        let silent = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];
        assert!(enc.encode_frame(&silent, 1000).unwrap().is_none());
        let mut tone = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];
        for i in 0..OPUS_FRAME_SAMPLES {
            let v = ((i as f32) * 0.1).sin() * 0.4;
            tone[i * 2] = v;
            tone[i * 2 + 1] = v;
        }
        let pkt = enc.encode_frame(&tone, 2000).unwrap().unwrap();
        let (hdr, _) = AudioHeader::parse(&pkt).unwrap();
        assert_eq!(hdr.seq, 1);
        assert!(hdr.after_silence());

        // AudioHub token single-use + slow-subscriber drop sets FLAG_AFTER_SILENCE
        let hub = AudioHub::new(true);
        let tok_msg = hub.issue_token("s1");
        let tok = tok_msg["token"].as_str().unwrap().to_string();
        let (sub_id, sid, mut rx) = hub.subscribe_with_token(&tok).unwrap();
        assert_eq!(sid, "s1");
        assert!(hub.subscribe_with_token(&tok).is_none()); // single-use
        for i in 0..70u32 {
            hub.broadcast_packet(AudioHeader::new(0, i, (i as u64) * 10_000).frame(&[0xFC, 0x00]));
        }
        // Drain channel, then broadcast one more packet -> must carry FLAG_AFTER_SILENCE!
        while rx.try_recv().is_ok() {}
        hub.broadcast_packet(AudioHeader::new(0, 70, 700_000).frame(&[0xFC, 0x00]));
        let recovered = rx.try_recv().unwrap();
        let (rhdr, _) = AudioHeader::parse(&recovered).unwrap();
        assert_eq!(rhdr.seq, 70);
        assert!(rhdr.after_silence());
        hub.unsubscribe(sub_id);
    }
}
