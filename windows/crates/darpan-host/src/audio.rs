//! Shared WASAPI loopback capture + pure-Rust `mousiki` 10 ms 48 kHz stereo Opus encoding
//! (`PROTOCOL.md` §12, `#87 §4.1–4.2`).
//!
//! Zero-idle guarantee: WASAPI loopback + encoder thread ONLY runs while >= 1 `/audio`
//! subscriber is attached. Silent packets are skipped completely and the next non-silent
//! packet carries `AudioHeader::FLAG_AFTER_SILENCE`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(windows))]
use std::sync::Condvar;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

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
    #[cfg(not(windows))]
    stop_cv: Arc<(Mutex<bool>, Condvar)>,
}

#[cfg(windows)]
struct WinEventHandle(usize);

#[cfg(windows)]
impl WinEventHandle {
    fn create(manual_reset: bool) -> Option<Arc<Self>> {
        use windows::Win32::System::Threading::CreateEventW;
        use windows_core::PCWSTR;
        let h = unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.ok()?;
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

#[cfg(windows)]
struct ComGuard(bool);

#[cfg(windows)]
impl ComGuard {
    fn init_mta() -> Self {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        Self(ok)
    }
}

#[cfg(windows)]
impl Drop for ComGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Com::CoUninitialize;
        if self.0 {
            unsafe {
                CoUninitialize();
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
        #[cfg(not(windows))]
        {
            let (lock, cv) = &*self.stop_cv;
            let mut stopped = lock.lock().unwrap();
            *stopped = true;
            cv.notify_all();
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
    /// Serializes worker teardown/startup so two WASAPI threads never overlap.
    /// Lock order is strictly `worker_join` -> `state` (and `state` is always dropped before `join()`).
    worker_join: Mutex<Option<JoinHandle<()>>>,
    state: Mutex<AudioHubState>,
}

impl AudioHub {
    pub fn new(synthetic: bool) -> Arc<Self> {
        let pre_skip = OpusHostEncoder::new().map(|e| e.pre_skip()).unwrap_or(120);
        Arc::new(Self {
            synthetic,
            pre_skip,
            worker_join: Mutex::new(None),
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
        let mut wj = self.worker_join.lock().unwrap();
        let (id, sid, rx, need_spawn) = {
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
            st.subscribers.insert(
                id,
                AudioSubscriber {
                    sid: tok.sid.clone(),
                    tx,
                    needs_first: true,
                },
            );
            let need_spawn = st.worker.is_none();
            (id, tok.sid, rx, need_spawn)
        };

        if need_spawn {
            // Join any previously retiring worker before spawning a fresh WASAPI thread.
            if let Some(prev) = wj.take() {
                if prev.thread().id() != std::thread::current().id() {
                    let _ = prev.join();
                }
            }
            let mut st = self.state.lock().unwrap();
            if !st.subscribers.is_empty() && st.worker.is_none() {
                let stop = Arc::new(AtomicBool::new(false));
                #[cfg(windows)]
                let stop_evt = WinEventHandle::create(true);
                #[cfg(not(windows))]
                let stop_cv = Arc::new((Mutex::new(false), Condvar::new()));
                let ctrl = WorkerControl {
                    stop: Arc::clone(&stop),
                    #[cfg(windows)]
                    stop_evt: stop_evt.clone(),
                    #[cfg(not(windows))]
                    stop_cv: Arc::clone(&stop_cv),
                };
                let hub = Arc::clone(self);
                let spawn_res = std::thread::Builder::new()
                    .name("darpan-audio".into())
                    .spawn(move || {
                        #[cfg(windows)]
                        run_audio_capture_loop(hub, stop, stop_evt);
                        #[cfg(not(windows))]
                        run_audio_capture_loop(hub, stop, stop_cv);
                    });
                match spawn_res {
                    Ok(handle) => {
                        st.worker = Some(ctrl);
                        *wj = Some(handle);
                    }
                    Err(_) => {
                        st.worker = None;
                    }
                }
            }
        }
        Some((id, sid, rx))
    }

    pub fn unsubscribe(&self, sub_id: u64) {
        let mut wj = self.worker_join.lock().unwrap();
        let stop_ctrl = {
            let mut st = self.state.lock().unwrap();
            st.subscribers.remove(&sub_id);
            if st.subscribers.is_empty() {
                st.worker.take()
            } else {
                None
            }
        };
        if let Some(w) = stop_ctrl {
            w.signal_stop();
            if let Some(handle) = wj.take() {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }

    pub fn forget_session(&self, sid: &str) {
        let mut wj = self.worker_join.lock().unwrap();
        let stop_ctrl = {
            let mut st = self.state.lock().unwrap();
            st.tokens.retain(|_, v| v.sid != sid);
            st.subscribers.retain(|_, sub| sub.sid != sid);
            if st.subscribers.is_empty() {
                st.worker.take()
            } else {
                None
            }
        };
        if let Some(w) = stop_ctrl {
            w.signal_stop();
            if let Some(handle) = wj.take() {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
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

impl Drop for AudioHub {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(w) = st.worker.take() {
                w.signal_stop();
            }
        }
        if let Ok(mut wj) = self.worker_join.lock() {
            if let Some(handle) = wj.take() {
                if handle.thread().id() != std::thread::current().id() {
                    let _ = handle.join();
                }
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
fn run_audio_capture_loop(
    hub: Arc<AudioHub>,
    stop: Arc<AtomicBool>,
    stop_cv: Arc<(Mutex<bool>, Condvar)>,
) {
    let _ = hub.synthetic;
    let (lock, cv) = &*stop_cv;
    let mut stopped = lock.lock().unwrap();
    while !*stopped && !stop.load(Ordering::Acquire) {
        stopped = cv.wait(stopped).unwrap();
    }
}

/// Probes default WASAPI render endpoint availability for `--doctor`.
pub fn probe_wasapi_loopback() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
        // `_com` is declared first so every COM interface drops strictly BEFORE `CoUninitialize()`.
        let _com = ComGuard::init_mta();
        let res = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .and_then(|en| en.GetDefaultAudioEndpoint(eRender, eConsole))
        };
        match res {
            Ok(_) => "WASAPI default render endpoint available (loopback ready)".to_string(),
            Err(e) => format!("no WASAPI default render endpoint ({e})"),
        }
    }
    #[cfg(not(windows))]
    {
        "non-Windows platform (WASAPI inactive)".to_string()
    }
}

/// Sample layout decoded by the fallback (non-AUTOCONVERTPCM) WASAPI mix path.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PcmSampleFormat {
    F32,
    I16,
    I24Packed,
    I32,
}

#[cfg(any(windows, test))]
impl PcmSampleFormat {
    pub(crate) fn bytes_per_sample(self) -> usize {
        match self {
            Self::F32 | Self::I32 => 4,
            Self::I24Packed => 3,
            Self::I16 => 2,
        }
    }
}

/// Accumulates sub-10 ms silent frame counts with exact rational arithmetic so
/// short silent bursts advance `OpusHostEncoder::slot` without drift or truncation loss.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct SilentSlotTracker {
    accum_num: u64,
}

#[cfg(any(windows, test))]
impl SilentSlotTracker {
    pub(crate) fn reset(&mut self) {
        self.accum_num = 0;
    }

    pub(crate) fn add_silent_frames(&mut self, num_frames: u32, src_rate: u32) -> u32 {
        let rate = src_rate.max(1) as u64;
        let denom = rate * OPUS_FRAME_SAMPLES as u64;
        self.accum_num = self
            .accum_num
            .saturating_add((num_frames as u64).saturating_mul(OPUS_SAMPLE_RATE as u64));
        let slots = (self.accum_num / denom) as u32;
        self.accum_num %= denom;
        slots
    }
}

/// Linear fallback resampler carrying continuous fractional phase and previous stereo
/// sample across WASAPI buffers so non-48 kHz devices don't click or drift at chunk edges.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct FallbackResampler {
    phase: f64,
    prev: [f32; 2],
    has_prev: bool,
}

#[cfg(any(windows, test))]
impl FallbackResampler {
    pub(crate) fn reset(&mut self) {
        self.phase = 0.0;
        self.prev = [0.0, 0.0];
        self.has_prev = false;
    }

    pub(crate) fn push_pcm_bytes(
        &mut self,
        bytes: &[u8],
        frames: usize,
        channels: usize,
        src_rate: u32,
        fmt: PcmSampleFormat,
        out: &mut Vec<f32>,
    ) {
        let bps = fmt.bytes_per_sample();
        let frame_bytes = channels.saturating_mul(bps);
        if frames == 0 || channels == 0 || frame_bytes == 0 {
            return;
        }
        let avail_frames = frames.min(bytes.len() / frame_bytes);
        if avail_frames == 0 {
            return;
        }
        let mut stereo = Vec::with_capacity(avail_frames * 2);
        for f in 0..avail_frames {
            let base = f * frame_bytes;
            let l = read_pcm_sample(&bytes[base..base + bps], fmt);
            let r = if channels >= 2 {
                read_pcm_sample(&bytes[base + bps..base + 2 * bps], fmt)
            } else {
                l
            };
            stereo.push(l);
            stereo.push(r);
        }
        self.push_stereo(&stereo, src_rate, out);
    }

    pub(crate) fn push_stereo(&mut self, stereo: &[f32], src_rate: u32, out: &mut Vec<f32>) {
        let frames = stereo.len() / 2;
        if frames == 0 {
            return;
        }
        if src_rate == OPUS_SAMPLE_RATE {
            out.extend_from_slice(&stereo[..frames * 2]);
            self.prev = [stereo[(frames - 1) * 2], stereo[(frames - 1) * 2 + 1]];
            self.has_prev = true;
            self.phase = 0.0;
            return;
        }
        if !self.has_prev {
            self.prev = [stereo[0], stereo[1]];
            self.has_prev = true;
            self.phase = 0.0;
        }
        let step = (src_rate.max(8000) as f64) / (OPUS_SAMPLE_RATE as f64);
        let limit = (frames - 1) as f64;
        while self.phase < limit {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = if idx < 0 {
                self.prev
            } else {
                let i = idx as usize;
                [stereo[i * 2], stereo[i * 2 + 1]]
            };
            let s1 = if idx + 1 < 0 {
                self.prev
            } else {
                let i = (idx + 1) as usize;
                [stereo[i * 2], stereo[i * 2 + 1]]
            };
            out.push(s0[0] * (1.0 - frac) + s1[0] * frac);
            out.push(s0[1] * (1.0 - frac) + s1[1] * frac);
            self.phase += step;
        }
        self.prev = [stereo[(frames - 1) * 2], stereo[(frames - 1) * 2 + 1]];
        self.phase -= frames as f64;
    }
}

#[cfg(any(windows, test))]
#[inline]
fn read_pcm_sample(b: &[u8], fmt: PcmSampleFormat) -> f32 {
    match fmt {
        PcmSampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        PcmSampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32_768.0,
        PcmSampleFormat::I24Packed => {
            let raw = ((b[0] as u32) << 8) | ((b[1] as u32) << 16) | ((b[2] as u32) << 24);
            (raw as i32) as f32 / 2_147_483_648.0
        }
        PcmSampleFormat::I32 => {
            i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
        }
    }
}

#[cfg(windows)]
fn run_wasapi_loopback(
    hub: Arc<AudioHub>,
    stop: Arc<AtomicBool>,
    stop_evt: Option<Arc<WinEventHandle>>,
) {
    use windows::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
        IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDCLNT_S_BUFFER_EMPTY, DEVICE_STATE,
        WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
    use windows::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};
    use windows_core::{implement, HRESULT, PCWSTR, Result as WinResult};

    const E_NOTFOUND_HR: HRESULT = HRESULT(0x8007_0490_u32 as i32);

    #[implement(IMMNotificationClient)]
    struct DeviceNotify {
        evt: Arc<WinEventHandle>,
    }

    impl IMMNotificationClient_Impl for DeviceNotify_Impl {
        fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
            Ok(())
        }
        fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
            // Do not tear down active loopback when an unrelated audio endpoint is plugged in.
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
                self.evt.signal();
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

    fn wait_retry(stop_evt: Option<&WinEventHandle>, dev_evt: &WinEventHandle, timeout_ms: u32) {
        unsafe {
            if let Some(se) = stop_evt {
                let _ = WaitForMultipleObjects(&[se.raw(), dev_evt.raw()], false, timeout_ms);
            } else {
                let capped = if timeout_ms == INFINITE {
                    250
                } else {
                    timeout_ms.min(250)
                };
                let _ = WaitForMultipleObjects(&[dev_evt.raw()], false, capped);
            }
        }
    }

    fn is_parkable_audio_error(hr: HRESULT) -> bool {
        hr == E_NOTFOUND_HR || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
    }

    let Ok(mut encoder) = OpusHostEncoder::new() else {
        return;
    };

    // `_com` is declared first so every COM interface (`enumerator`, `notify`, `device`,
    // `client`, `capture`) is guaranteed to drop BEFORE `CoUninitialize()`.
    let _com = ComGuard::init_mta();
    let Some(dev_evt) = WinEventHandle::create(false) else {
        return;
    };
    let Some(sample_evt) = WinEventHandle::create(false) else {
        return;
    };

    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        return;
    };

    let notify: IMMNotificationClient = DeviceNotify {
        evt: Arc::clone(&dev_evt),
    }
    .into();
    let _ = unsafe { enumerator.RegisterEndpointNotificationCallback(&notify) };

    let mut fifo: Vec<f32> = Vec::with_capacity(OPUS_FRAME_SAMPLES * OPUS_CHANNELS * 4);
    let mut resampler = FallbackResampler::default();
    let mut silent_tracker = SilentSlotTracker::default();

    while !stop.load(Ordering::Acquire) {
        let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(d) => d,
            Err(e) => {
                // Headless CI / no audio device / audio service stopped: park at 0 Hz until stop or default device arrival.
                let wait_ms = if is_parkable_audio_error(e.code()) {
                    INFINITE
                } else {
                    250
                };
                wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
                continue;
            }
        };
        let client = match unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) } {
            Ok(c) => c,
            Err(e) => {
                let wait_ms = if is_parkable_audio_error(e.code()) {
                    INFINITE
                } else {
                    250
                };
                wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
                continue;
            }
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
        let mut src_fmt = PcmSampleFormat::F32;

        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                200_000, // 20 ms
                0,
                &fmt_ext.Format as *const WAVEFORMATEX,
                None,
            )
        };

        if let Err(init_err) = init_res {
            if is_parkable_audio_error(init_err.code()) {
                wait_retry(stop_evt.as_deref(), &dev_evt, INFINITE);
                continue;
            }
            // Fallback to native mix format without AUTOCONVERTPCM.
            let mix_ptr = match unsafe { client.GetMixFormat() } {
                Ok(p) if !p.is_null() => p,
                Err(e) => {
                    let wait_ms = if is_parkable_audio_error(e.code()) {
                        INFINITE
                    } else {
                        250
                    };
                    wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
                    continue;
                }
                Ok(_) => {
                    wait_retry(stop_evt.as_deref(), &dev_evt, 250);
                    continue;
                }
            };
            let (classified_fmt, ch, rate) = unsafe {
                let mix = core::ptr::read_unaligned(mix_ptr);
                let ch = mix.nChannels.max(1) as usize;
                let rate = mix.nSamplesPerSec.max(8000);
                let bits = mix.wBitsPerSample;
                let is_ext = mix.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 && mix.cbSize >= 22;
                let (is_float, is_pcm) = if mix.wFormatTag == 3 {
                    (true, false)
                } else if mix.wFormatTag == 1 {
                    (false, true)
                } else if is_ext {
                    let ext = core::ptr::read_unaligned(mix_ptr as *const WAVEFORMATEXTENSIBLE);
                    let sf = ext.SubFormat;
                    (
                        sf == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
                        sf == KSDATAFORMAT_SUBTYPE_PCM,
                    )
                } else {
                    (false, false)
                };
                let parsed = if is_float && bits == 32 {
                    Some(PcmSampleFormat::F32)
                } else if is_pcm && bits == 16 {
                    Some(PcmSampleFormat::I16)
                } else if is_pcm && bits == 24 {
                    Some(PcmSampleFormat::I24Packed)
                } else if is_pcm && bits == 32 {
                    Some(PcmSampleFormat::I32)
                } else {
                    None
                };
                (parsed, ch, rate)
            };

            let Some(parsed_fmt) = classified_fmt else {
                unsafe {
                    CoTaskMemFree(Some(mix_ptr as *const core::ffi::c_void));
                }
                wait_retry(stop_evt.as_deref(), &dev_evt, 250);
                continue;
            };
            src_channels = ch;
            src_rate = rate;
            src_fmt = parsed_fmt;

            let init2 = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    200_000,
                    0,
                    mix_ptr,
                    None,
                )
            };
            unsafe {
                CoTaskMemFree(Some(mix_ptr as *const core::ffi::c_void));
            }
            if let Err(e) = init2 {
                let wait_ms = if is_parkable_audio_error(e.code()) {
                    INFINITE
                } else {
                    250
                };
                wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
                continue;
            }
        }

        if let Err(e) = unsafe { client.SetEventHandle(sample_evt.raw()) } {
            let wait_ms = if is_parkable_audio_error(e.code()) {
                INFINITE
            } else {
                250
            };
            wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
            continue;
        }
        let capture = match unsafe { client.GetService::<IAudioCaptureClient>() } {
            Ok(c) => c,
            Err(e) => {
                let wait_ms = if is_parkable_audio_error(e.code()) {
                    INFINITE
                } else {
                    250
                };
                wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
                continue;
            }
        };
        if let Err(e) = unsafe { client.Start() } {
            let wait_ms = if is_parkable_audio_error(e.code()) {
                INFINITE
            } else {
                250
            };
            wait_retry(stop_evt.as_deref(), &dev_evt, wait_ms);
            continue;
        }

        fifo.clear();
        resampler.reset();
        silent_tracker.reset();
        encoder.mark_silence(0);

        'capture: while !stop.load(Ordering::Acquire) {
            let w = unsafe {
                if let Some(ref se) = stop_evt {
                    let handles = [se.raw(), dev_evt.raw(), sample_evt.raw()];
                    WaitForMultipleObjects(&handles, false, INFINITE)
                } else {
                    let handles = [dev_evt.raw(), sample_evt.raw()];
                    WaitForMultipleObjects(&handles, false, 100)
                }
            };
            if w == WAIT_FAILED {
                break 'capture;
            }
            if stop_evt.is_some() {
                if w == WAIT_OBJECT_0 {
                    // stop_evt signaled
                    break 'capture;
                }
                if w.0 == WAIT_OBJECT_0.0 + 1 {
                    // Default render console device changed — reopen cleanly.
                    break 'capture;
                }
            } else if w == WAIT_OBJECT_0 {
                break 'capture;
            }

            loop {
                let pkt_len = match unsafe { capture.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) if e.code() == AUDCLNT_S_BUFFER_EMPTY => break,
                    Err(_) => break 'capture,
                };
                if pkt_len == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = core::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut buf_flags: u32 = 0;
                match unsafe {
                    capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                } {
                    Ok(()) => {}
                    Err(e) if e.code() == AUDCLNT_S_BUFFER_EMPTY => break,
                    Err(_) => break 'capture,
                }
                let capture_us = now_us();
                let is_silent = (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                let is_disc =
                    (buf_flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0;

                if is_silent || data_ptr.is_null() || num_frames == 0 {
                    if unsafe { capture.ReleaseBuffer(num_frames) }.is_err() {
                        break 'capture;
                    }
                    if num_frames == 0 {
                        break;
                    }
                    fifo.clear();
                    resampler.reset();
                    let skipped = silent_tracker.add_silent_frames(num_frames, src_rate);
                    encoder.mark_silence(skipped);
                    continue;
                }

                silent_tracker.reset();
                if is_disc {
                    fifo.clear();
                    resampler.reset();
                    encoder.mark_silence(0);
                }

                let frame_bytes = src_channels.saturating_mul(src_fmt.bytes_per_sample());
                let byte_len = (num_frames as usize).saturating_mul(frame_bytes);
                let raw_bytes = unsafe { core::slice::from_raw_parts(data_ptr as *const u8, byte_len) };
                resampler.push_pcm_bytes(
                    raw_bytes,
                    num_frames as usize,
                    src_channels,
                    src_rate,
                    src_fmt,
                    &mut fifo,
                );
                if unsafe { capture.ReleaseBuffer(num_frames) }.is_err() {
                    break 'capture;
                }

                let frame_floats = OPUS_FRAME_SAMPLES * OPUS_CHANNELS;
                while fifo.len() >= frame_floats {
                    let frame: Vec<f32> = fifo.drain(..frame_floats).collect();
                    if let Ok(Some(pkt)) = encoder.encode_frame(&frame, capture_us) {
                        hub.broadcast_packet(pkt);
                    }
                }
            }
        }
        let _ = unsafe { client.Stop() };
        let _ = unsafe { WaitForMultipleObjects(&[dev_evt.raw()], false, 0) };
    }

    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&notify) };
    // `notify` and `enumerator` drop here, strictly BEFORE `_com` calls `CoUninitialize()`.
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

    #[test]
    fn pcm_decode_supports_unaligned_f32_i16_i24_and_i32_formats() {
        let mut resampler = FallbackResampler::default();
        let mut out = Vec::new();

        // 1-byte leading pad ensures every sample read is misaligned for f32/i16/i32.
        let mut buf = vec![0xAAu8];
        buf.extend_from_slice(&0.5f32.to_le_bytes());
        buf.extend_from_slice(&(-0.25f32).to_le_bytes());
        resampler.push_pcm_bytes(&buf[1..], 1, 2, OPUS_SAMPLE_RATE, PcmSampleFormat::F32, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.25).abs() < 1e-6);

        out.clear();
        let mut buf16 = vec![0xBBu8];
        buf16.extend_from_slice(&16384i16.to_le_bytes());
        buf16.extend_from_slice(&(-16384i16).to_le_bytes());
        resampler.push_pcm_bytes(&buf16[1..], 1, 2, OPUS_SAMPLE_RATE, PcmSampleFormat::I16, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-4);
        assert!((out[1] + 0.5).abs() < 1e-4);

        // 24-bit packed signed PCM: +0x400000 (+0.5) and -0x800000 (-1.0)
        out.clear();
        let buf24 = [0xCCu8, 0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        resampler.push_pcm_bytes(
            &buf24[1..],
            1,
            2,
            OPUS_SAMPLE_RATE,
            PcmSampleFormat::I24Packed,
            &mut out,
        );
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 1.0).abs() < 1e-5);

        // 32-bit integer PCM (also covers 24-in-32 MSB-aligned WASAPI mix buffers)
        out.clear();
        let mut buf32 = vec![0xDDu8];
        buf32.extend_from_slice(&((1i32 << 30).to_le_bytes()));
        buf32.extend_from_slice(&(i32::MIN.to_le_bytes()));
        resampler.push_pcm_bytes(&buf32[1..], 1, 2, OPUS_SAMPLE_RATE, PcmSampleFormat::I32, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 1.0).abs() < 1e-5);
    }

    #[test]
    fn fallback_resampler_preserves_continuous_phase_across_chunks() {
        let mut resampler = FallbackResampler::default();
        let mut out = Vec::new();
        // 1.0 second of 44.1 kHz linear ramp split into 100 chunks of 441 frames.
        let total_in = 44_100usize;
        for chunk in 0..100 {
            let mut stereo = Vec::with_capacity(441 * 2);
            for i in 0..441 {
                let idx = chunk * 441 + i;
                let v = idx as f32 / total_in as f32;
                stereo.push(v);
                stereo.push(-v);
            }
            resampler.push_stereo(&stereo, 44_100, &mut out);
        }
        let out_frames = out.len() / 2;
        assert!(
            (47_998..=48_001).contains(&out_frames),
            "expected ~48000 resampled frames, got {out_frames}"
        );
        // Verify smooth monotonicity across all chunk boundaries (no click/step jumps).
        for f in 1..out_frames {
            let dl = out[f * 2] - out[(f - 1) * 2];
            assert!(dl >= -1e-6 && dl < 0.001, "discontinuity at frame {f}: dl={dl}");
        }
        resampler.reset();
    }

    #[test]
    fn silent_slot_tracker_accumulates_sub_10ms_bursts_without_loss() {
        let mut t = SilentSlotTracker::default();
        // Ten 3 ms (144-frame @ 48 kHz) silent packets = 30 ms = exactly 3 slots.
        let mut total_slots = 0u32;
        for _ in 0..10 {
            total_slots += t.add_silent_frames(144, 48_000);
        }
        assert_eq!(total_slots, 3);
        t.reset();
        // 100 chunks of 441 frames @ 44.1 kHz = 1.0 s = exactly 100 slots.
        let mut total_44k = 0u32;
        for _ in 0..100 {
            total_44k += t.add_silent_frames(441, 44_100);
        }
        assert_eq!(total_44k, 100);
    }
}
