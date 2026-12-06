//! Pure-Rust Opus (`mousiki`) 10 ms 48 kHz stereo audio decoder, jitter buffer, and
//! event-driven shared-mode WASAPI audio output with automatic `NullSink` fallback on headless VMs.

use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use darpan_core::audio::{
    skipped_silent_frames, AudioHeader, JitterBuffer, OpusToc, OPUS_CHANNELS, OPUS_FRAME_SAMPLES,
    OPUS_SAMPLE_RATE,
};
use futures_util::{SinkExt, StreamExt};
use mousiki::{Channels, Decoder};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use windows::core::HRESULT;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::net::{connect_websocket, Socks5Config};

const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);
const AUDCLNT_E_SERVICE_NOT_RUNNING: HRESULT = HRESULT(0x8889_0010_u32 as i32);

fn is_no_audio_hresult(hr: HRESULT) -> bool {
    hr == E_NOTFOUND || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
}

/// Shared audio queue synchronized via a `Condvar` (0 Hz idle wait) with a single monotonic epoch.
pub struct AudioQueue {
    inner: Mutex<AudioQueueInner>,
    wake: Condvar,
    pub epoch: Instant,
}

struct AudioQueueInner {
    jb: JitterBuffer,
    stopped: bool,
}

impl AudioQueue {
    pub fn new(sample_rate: f64) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(AudioQueueInner {
                jb: JitterBuffer::new(sample_rate),
                stopped: false,
            }),
            wake: Condvar::new(),
            epoch: Instant::now(),
        })
    }

    pub fn now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    pub fn push_with(&self, f: impl FnOnce(&mut JitterBuffer) -> bool) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let pushed = f(&mut g.jb);
        if pushed {
            self.wake.notify_all();
        }
        pushed
    }

    pub fn pull_interleaved(&self, out: &mut [f32]) {
        if let Ok(mut g) = self.inner.lock() {
            g.jb.pull_interleaved(out);
        }
    }

    pub fn signal_stop(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.stopped = true;
            self.wake.notify_all();
        }
    }

    fn is_stopped(&self) -> bool {
        self.inner.lock().map(|g| g.stopped).unwrap_or(true)
    }

    /// Blocks at 0 Hz until audio data arrives or `signal_stop()` is called.
    /// Returns `false` if stopped.
    fn wait_for_audio(&self) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        while !g.stopped && g.jb.stats().depth <= 0.0 {
            let Ok(next) = self.wake.wait(g) else {
                return false;
            };
            g = next;
        }
        !g.stopped
    }
}

/// Pluggable audio render backend (`WasapiSink` in desktop use, `NullSink` when no device exists).
pub trait AudioSink: Send {
    fn start(&mut self, queue: Arc<AudioQueue>) -> Result<(), String>;
    fn stop(&mut self);
}

/// No-op sink for headless CI runners or systems without an audio output endpoint.
pub struct NullSink {
    queue: Option<Arc<AudioQueue>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl NullSink {
    pub fn new() -> Self {
        Self {
            queue: None,
            handle: None,
        }
    }
}

impl AudioSink for NullSink {
    fn start(&mut self, queue: Arc<AudioQueue>) -> Result<(), String> {
        self.stop();
        self.queue = Some(Arc::clone(&queue));
        self.handle = Some(std::thread::spawn(move || {
            let mut scratch = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];
            while queue.wait_for_audio() {
                drain_null_until_idle(&queue, &mut scratch);
            }
        }));
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(q) = self.queue.take() {
            q.signal_stop();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for NullSink {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Event-driven shared-mode WASAPI render sink that sleeps on a `Condvar` at 0 Hz when silent,
/// renders via `SetEventHandle`, and releases the endpoint after 2 seconds of silence.
pub struct WasapiSink {
    queue: Option<Arc<AudioQueue>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WasapiSink {
    pub fn new() -> Self {
        Self {
            queue: None,
            handle: None,
        }
    }
}

impl AudioSink for WasapiSink {
    fn start(&mut self, queue: Arc<AudioQueue>) -> Result<(), String> {
        self.stop();
        self.queue = Some(Arc::clone(&queue));
        self.handle = Some(std::thread::spawn(move || {
            let _ = run_wasapi_loop(queue);
        }));
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(q) = self.queue.take() {
            q.signal_stop();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WasapiSink {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_wasapi_loop(queue: Arc<AudioQueue>) -> Result<(), String> {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let res = run_wasapi_inner(queue);
    if com_ok {
        unsafe { CoUninitialize() };
    }
    res
}

fn run_wasapi_inner(queue: Arc<AudioQueue>) -> Result<(), String> {
    let mut null_scratch = vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS];

    // Sleep at 0 Hz on Condvar until audio actually arrives; release endpoint after 2 s silence.
    while queue.wait_for_audio() {
        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => e,
                Err(_) => {
                    drain_null_until_idle(&queue, &mut null_scratch);
                    continue;
                }
            };
        let device = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(d) => d,
            Err(e) if is_no_audio_hresult(e.code()) => {
                drain_null_until_idle(&queue, &mut null_scratch);
                continue;
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
        };
        let client: IAudioClient = match unsafe { device.Activate(CLSCTX_ALL, None) } {
            Ok(c) => c,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
        };

        let wf = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: OPUS_CHANNELS as u16,
                nSamplesPerSec: OPUS_SAMPLE_RATE,
                nAvgBytesPerSec: OPUS_SAMPLE_RATE * (OPUS_CHANNELS as u32) * 4,
                nBlockAlign: (OPUS_CHANNELS as u16) * 4,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 0x3, // FRONT_LEFT | FRONT_RIGHT
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };

        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 30 ms buffer duration in 100-ns units.
        if unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                300_000,
                0,
                (&wf.Format) as *const WAVEFORMATEX,
                None,
            )
        }
        .is_err()
        {
            drain_null_until_idle(&queue, &mut null_scratch);
            continue;
        }

        let event: HANDLE = match unsafe { CreateEventW(None, false, false, None) } {
            Ok(h) => h,
            Err(_) => continue,
        };
        if unsafe { client.SetEventHandle(event) }.is_err() {
            unsafe {
                let _ = CloseHandle(event);
            }
            continue;
        }
        let buf_frames = unsafe { client.GetBufferSize() }.unwrap_or(1440);
        let render: IAudioRenderClient = match unsafe { client.GetService() } {
            Ok(r) => r,
            Err(_) => {
                unsafe {
                    let _ = CloseHandle(event);
                }
                continue;
            }
        };

        // Pre-fill initial silence and start event-driven rendering.
        if let Ok(dst) = unsafe { render.GetBuffer(buf_frames) } {
            unsafe {
                ptr::write_bytes(dst, 0, (buf_frames as usize) * OPUS_CHANNELS * 4);
                let _ = render.ReleaseBuffer(buf_frames, 0);
            }
        }
        if unsafe { client.Start() }.is_err() {
            unsafe {
                let _ = CloseHandle(event);
            }
            continue;
        }

        let mut scratch = vec![0.0f32; (buf_frames as usize) * OPUS_CHANNELS];
        while !queue.is_stopped() {
            let wait = unsafe { WaitForSingleObject(event, 100) };
            if wait != WAIT_OBJECT_0 {
                let now_ms = queue.now_ms();
                let idle = queue
                    .inner
                    .lock()
                    .map(|g| g.jb.idle_ms(now_ms) > 2000.0)
                    .unwrap_or(true);
                if idle {
                    break;
                }
                continue;
            }
            let padding = match unsafe { client.GetCurrentPadding() } {
                Ok(p) => p,
                Err(_) => break,
            };
            let avail = buf_frames.saturating_sub(padding);
            if avail == 0 {
                continue;
            }
            let sample_count = (avail as usize) * OPUS_CHANNELS;
            if scratch.len() < sample_count {
                scratch.resize(sample_count, 0.0);
            }
            let now_ms = queue.now_ms();
            let should_sleep = if let Ok(mut g) = queue.inner.lock() {
                g.jb.pull_interleaved(&mut scratch[..sample_count]);
                g.jb.idle_ms(now_ms) > 2000.0 && g.jb.stats().depth <= 0.0
            } else {
                true
            };

            if let Ok(dst) = unsafe { render.GetBuffer(avail) } {
                unsafe {
                    ptr::copy_nonoverlapping(
                        scratch.as_ptr().cast::<u8>(),
                        dst,
                        sample_count * 4,
                    );
                    if render.ReleaseBuffer(avail, 0).is_err() {
                        break;
                    }
                }
            } else {
                break;
            }
            if should_sleep {
                break;
            }
        }

        unsafe {
            let _ = client.Stop();
            let _ = CloseHandle(event);
        }
    }
    Ok(())
}

fn drain_null_until_idle(queue: &Arc<AudioQueue>, scratch: &mut [f32]) {
    while !queue.is_stopped() {
        std::thread::sleep(Duration::from_millis(10));
        let empty = queue
            .inner
            .lock()
            .map(|mut g| {
                g.jb.pull_interleaved(scratch);
                g.jb.stats().depth <= 0.0
            })
            .unwrap_or(true);
        if empty {
            break;
        }
    }
}

/// Decodes Darpan 10 ms 48 kHz stereo Opus frames into interleaved f32 PCM (`960` samples / frame).
pub struct OpusFrameDecoder {
    dec: Decoder,
    last_seq: Option<u32>,
    pcm: Vec<f32>,
}

impl OpusFrameDecoder {
    pub fn new() -> Result<Self, String> {
        let dec = Decoder::new(OPUS_SAMPLE_RATE, Channels::Stereo)
            .map_err(|e| format!("mousiki Opus decoder init: {e:?}"))?;
        Ok(Self {
            dec,
            last_seq: None,
            pcm: vec![0.0f32; OPUS_FRAME_SAMPLES * OPUS_CHANNELS],
        })
    }

    pub fn push_wire_packet(&mut self, data: &[u8], now_ms: f64, jb: &mut JitterBuffer) -> bool {
        let Some((hdr, payload)) = AudioHeader::parse(data) else {
            return false;
        };
        let Some(toc) = OpusToc::parse(payload) else {
            return false;
        };
        if !toc.is_darpan_10ms_stereo() {
            return false;
        }

        let after_silence = hdr.after_silence();
        let skipped = if after_silence {
            skipped_silent_frames(self.last_seq, hdr.seq)
        } else {
            // Conceal up to 2 lost packets inside a continuous talkspurt via Opus PLC.
            if let Some(prev) = self.last_seq {
                let gap = hdr.seq.wrapping_sub(prev).saturating_sub(1);
                if gap > 0 && gap <= 2 {
                    for _ in 0..gap {
                        if let Ok(frames) = self.dec.conceal_float(&mut self.pcm) {
                            let n = frames * OPUS_CHANNELS;
                            jb.push(&self.pcm[..n], false, 0, now_ms);
                        }
                    }
                }
            }
            0
        };
        self.last_seq = Some(hdr.seq);

        match self.dec.decode_float(payload, &mut self.pcm, false) {
            Ok(frames) if frames > 0 => {
                let n = frames * OPUS_CHANNELS;
                jb.push(&self.pcm[..n], after_silence, skipped, now_ms);
                true
            }
            _ => false,
        }
    }
}

/// Manages the `/audio` WebSocket stream and playback sink for one viewer session.
pub struct AudioSession {
    cancel_tx: Option<oneshot::Sender<()>>,
    sink: Box<dyn AudioSink>,
}

impl AudioSession {
    pub fn start(
        rt: &tokio::runtime::Handle,
        audio_url: String,
        token: String,
        socks: Option<Socks5Config>,
        use_null_sink: bool,
    ) -> Self {
        let queue = AudioQueue::new(OPUS_SAMPLE_RATE as f64);
        let mut sink: Box<dyn AudioSink> = if use_null_sink {
            Box::new(NullSink::new())
        } else {
            Box::new(WasapiSink::new())
        };
        let _ = sink.start(Arc::clone(&queue));

        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        rt.spawn(async move {
            let Ok(mut dec) = OpusFrameDecoder::new() else {
                return;
            };
            let Ok(mut ws) = connect_websocket(&audio_url, socks.as_ref()).await else {
                return;
            };
            let auth = serde_json::json!({ "t": "auth", "token": token }).to_string();
            if ws.send(Message::Text(auth.into())).await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    _ = &mut cancel_rx => {
                        let _ = ws.close(None).await;
                        break;
                    }
                    msg = ws.next() => {
                        match msg {
                            Some(Ok(Message::Binary(bin))) => {
                                // Use the single shared queue epoch so WASAPI idle_ms is exact.
                                let now_ms = queue.now_ms();
                                queue.push_with(|jb| dec.push_wire_packet(&bin, now_ms, jb));
                            }
                            Some(Ok(Message::Text(_))) | Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                            _ => break,
                        }
                    }
                }
            }
        });

        Self {
            cancel_tx: Some(cancel_tx),
            sink,
        }
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
        self.sink.stop();
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Probes WASAPI default render endpoint for `--doctor` and `--self-test`.
pub fn probe_wasapi_endpoint() -> (bool, String) {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let result = (|| -> (bool, String) {
        let Ok(en) = (unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }) else {
            return (
                false,
                "IMMDeviceEnumerator unavailable (NullSink fallback)".to_string(),
            );
        };
        match unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) } {
            Ok(_) => (true, "default WASAPI render endpoint present".to_string()),
            Err(e) if is_no_audio_hresult(e.code()) => (
                false,
                "no audio render device/service present (NullSink fallback active)".to_string(),
            ),
            Err(e) => (false, format!("WASAPI probe error ({e}); NullSink fallback")),
        }
    })();
    if com_ok {
        unsafe { CoUninitialize() };
    }
    result
}
