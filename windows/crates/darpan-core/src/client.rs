//! Deterministic Darpan v1 session state machine (`PROTOCOL.md`).
//!
//! Covers sign-in (fresh password or `SavedKey`), reconnect/backoff, credit-ack flow control,
//! decode-error recovery & `kf` rate limiting, watchdog/ping cadence (2 s streaming, 10 s paused),
//! pause/resume (`start`/`stop`), monitor switching, sleep/wake/screens-off, and stats counters.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;

use crate::annexb;
use crate::auth::{self, SavedKey};
use crate::clock::ClockSync;
use crate::display::{DisplayMode, Modes, StreamInfo};
use crate::files::FilesAccess;
use crate::protocol::{close_code, Incoming, Msg, VideoHeader, MAX_TEXT_MESSAGE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Connecting,
    Connected,
    Reconnecting { restarting: bool },
    Failed(Failure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    NeedPassword,
    WrongPassword { retry: u32 },
    Locked { retry: u32 },
    NoPassword,
    Busy,
    PasswordChanged,
    SavedKeyExpired,
    Denied,
    Unreachable(Option<String>),
    Offline,
    Tls(String),
    Kicked(Option<String>),
    ProtocolError(String),
}

impl Failure {
    pub fn retry_after(&self) -> Option<u32> {
        match *self {
            Self::WrongPassword { retry } | Self::Locked { retry } if retry > 0 => Some(retry),
            _ => None,
        }
    }

    pub fn wants_password(&self) -> bool {
        matches!(
            self,
            Self::NeedPassword
                | Self::WrongPassword { .. }
                | Self::PasswordChanged
                | Self::SavedKeyExpired
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub sid: String,
    pub host_name: Option<String>,
    pub screen: Option<DisplayMode>,
    pub encoder: Option<String>,
    pub gpu: Option<String>,
    pub url: Option<String>,
    pub caps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorUpdate {
    pub id: i32,
    pub png: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub hot_x: i32,
    pub hot_y: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HostStats {
    pub fps: f64,
    pub kbps: f64,
    pub capture_ms: f64,
    pub encode_ms: f64,
    pub target_kbps: f64,
    pub rtt: f64,
    pub queue_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionStats {
    pub stream: Option<StreamInfo>,
    pub fps: f64,
    pub mbps: f64,
    pub rtt: Option<f64>,
    pub latency: Option<f64>,
    pub decode_ms: f64,
    pub host: Option<HostStats>,
    pub hardware_decoder: bool,
    pub frames_total: u64,
}

/// Decoded video frame metadata handed to the platform video decoder.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodeJob {
    pub header: VideoHeader,
    pub submitted_ms: f64,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub avcc: Vec<u8>,
}

/// Side effects emitted by [`SessionEngine`] for the transport / UI shell to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    StateChanged(State),
    OpenSocket { initial: bool },
    CloseSocket,
    ScheduleReconnect { delay_ms: u64 },
    SendText(String),
    Welcome(Welcome),
    Authenticated(SavedKey),
    ForgetKey,
    Stream(StreamInfo),
    Screen(DisplayMode),
    Cursor(CursorUpdate),
    Clipboard { text: String, initial: bool },
    Modes(Modes),
    Notice { text: String, error: bool },
    Files(FilesAccess),
    AudioToken { token: String, pre_skip: u32 },
    CloseAudio,
    DecodeVideo(DecodeJob),
    ResetDecoder,
}

/// Computes exponential reconnect backoff matching `Client.swift:550`:
/// `min(10.0, 0.4 * 2^min(retry, 10))` seconds, returned in milliseconds.
pub fn reconnect_delay_ms(retry: u32) -> u64 {
    let exp = retry.min(10);
    let secs = (0.4 * (1u32 << exp) as f64).min(10.0);
    (secs * 1000.0).round() as u64
}

pub struct SessionEngine {
    client_name: String,
    caps: Vec<String>,
    state: State,
    password: Option<String>,
    saved_key: Option<SavedKey>,
    key_is_new: bool,
    used_password: bool,
    ever_connected: bool,
    authed: bool,
    hello_seen: bool,
    hello_host: Option<String>,
    denied_with: Option<Failure>,
    bye_reason: Option<String>,
    host_restarting: bool,
    retry: u32,
    asleep: bool,
    screens_off: bool,
    reconnect_held: bool,
    last_inbound_ms: f64,
    last_ping_ms: f64,

    want_video: bool,
    streaming: bool,
    fps: u16,
    bitrate: u32,
    full_gpu: bool,
    stream: Option<StreamInfo>,
    need_key: bool,
    need_key_since_ms: f64,
    last_key_request_ms: f64,
    last_decode_error_ms: f64,
    decode_errors: Vec<f64>,
    warned_decoder: bool,
    last_stop_ms: f64,
    inflight_frames: u32,

    clip_seen: bool,
    want_audio: bool,
    host_has_audio: bool,
    audio_toast: bool,

    clock: ClockSync,
    stats_since_ms: f64,
    frames: u64,
    bytes: u64,
    frames_total: u64,
    decode_ms: f64,
    latency: Option<f64>,
    host_stats: Option<HostStats>,
    hardware_decoder: bool,
}

impl SessionEngine {
    pub const PING_STREAMING_MS: f64 = 2_000.0;
    pub const PING_PAUSED_MS: f64 = 10_000.0;
    pub const WATCHDOG_STREAMING_MS: f64 = 6_000.0;
    pub const WATCHDOG_PAUSED_MS: f64 = 30_000.0;

    pub fn new(client_name: impl Into<String>, caps: Vec<String>) -> Self {
        Self {
            client_name: client_name.into(),
            caps,
            state: State::Idle,
            password: None,
            saved_key: None,
            key_is_new: false,
            used_password: false,
            ever_connected: false,
            authed: false,
            hello_seen: false,
            hello_host: None,
            denied_with: None,
            bye_reason: None,
            host_restarting: false,
            retry: 0,
            asleep: false,
            screens_off: false,
            reconnect_held: false,
            last_inbound_ms: 0.0,
            last_ping_ms: -1e9,
            want_video: false,
            streaming: false,
            fps: 60,
            bitrate: 0,
            full_gpu: false,
            stream: None,
            need_key: true,
            need_key_since_ms: 0.0,
            last_key_request_ms: -1e9,
            last_decode_error_ms: -1e9,
            decode_errors: Vec::new(),
            warned_decoder: false,
            last_stop_ms: -1e9,
            inflight_frames: 0,
            clip_seen: false,
            want_audio: false,
            host_has_audio: false,
            audio_toast: false,
            clock: ClockSync::new(),
            stats_since_ms: 0.0,
            frames: 0,
            bytes: 0,
            frames_total: 0,
            decode_ms: 0.0,
            latency: None,
            host_stats: None,
            hardware_decoder: false,
        }
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn is_authenticated(&self) -> bool {
        self.authed
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    pub fn inflight_frames(&self) -> u32 {
        self.inflight_frames
    }

    pub fn current_ping_interval_ms(&self) -> f64 {
        if self.want_video {
            Self::PING_STREAMING_MS
        } else {
            Self::PING_PAUSED_MS
        }
    }

    pub fn connect(&mut self, password: Option<String>, saved: Option<SavedKey>) -> Vec<Action> {
        let mut out = Vec::new();
        self.password = password;
        self.saved_key = saved;
        self.key_is_new = false;
        self.ever_connected = false;
        self.retry = 0;
        self.host_restarting = false;
        self.asleep = false;
        self.reconnect_held = false;
        self.set_state(State::Connecting, &mut out);
        self.begin_attempt(true, &mut out);
        out
    }

    pub fn disconnect(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        self.ever_connected = false;
        self.asleep = false;
        self.reconnect_held = false;
        self.host_restarting = false;
        self.retry = 0;
        self.password = None;
        self.teardown(&mut out);
        self.set_state(State::Idle, &mut out);
        out
    }

    pub fn on_socket_open(&mut self, now_ms: f64) {
        self.last_inbound_ms = now_ms;
    }

    /// Handles a WebSocket text frame.
    pub fn on_text(&mut self, data: &[u8], now_ms: f64) -> Vec<Action> {
        let mut out = Vec::new();
        self.last_inbound_ms = now_ms;
        if data.len() > MAX_TEXT_MESSAGE {
            return out;
        }
        let Some(m) = Incoming::parse(data) else {
            return out;
        };
        match m.msg_type.as_str() {
            "hello" => self.on_hello(&m, &mut out),
            "ok" => self.on_ok(&m, now_ms, &mut out),
            "denied" => self.on_denied(&m, &mut out),
            "bye" => self.bye_reason = m.string("reason").map(str::to_string),
            "stream" => self.on_stream(&m, now_ms, &mut out),
            "pong" => {
                if let (Some(c), Some(s)) = (m.f64("c"), m.f64("s")) {
                    self.clock.pong(c, s, now_ms);
                }
            }
            "stats" => {
                self.host_stats = Some(HostStats {
                    fps: m.f64("fps").unwrap_or(0.0),
                    kbps: m.f64("kbps").unwrap_or(0.0),
                    capture_ms: m.f64("cap_ms").unwrap_or(0.0),
                    encode_ms: m.f64("enc_ms").unwrap_or(0.0),
                    target_kbps: m.f64("br").unwrap_or(0.0),
                    rtt: m.f64("rtt").unwrap_or(0.0),
                    queue_ms: m.f64("q").unwrap_or(0.0),
                });
            }
            "cur" => {
                if let Some(id) = m.i64("id").and_then(|v| i32::try_from(v).ok()) {
                    out.push(Action::Cursor(CursorUpdate {
                        id,
                        png: m.base64("png"),
                        width: m.u32("w").unwrap_or(0),
                        height: m.u32("h").unwrap_or(0),
                        hot_x: m.i64("hx").unwrap_or(0) as i32,
                        hot_y: m.i64("hy").unwrap_or(0) as i32,
                    }));
                }
            }
            "clip" => {
                if let Some(text) = m.string("text") {
                    let initial = !self.clip_seen;
                    self.clip_seen = true;
                    out.push(Action::Clipboard {
                        text: text.to_string(),
                        initial,
                    });
                }
            }
            "modes" => {
                out.push(Action::Modes(m.parse_modes_message()));
            }
            "screen" => {
                if let (Some(w), Some(h)) = (m.u32("w"), m.u32("h")) {
                    if w > 0 && h > 0 {
                        out.push(Action::Screen(DisplayMode::new(w, h)));
                    }
                }
            }
            "notice" => {
                if let Some(text) = m.string("text") {
                    if !text.is_empty() {
                        out.push(Action::Notice {
                            text: text.to_string(),
                            error: m.string("level") == Some("error"),
                        });
                    }
                }
            }
            "fs" => {
                if let (Some(token), Some(home)) = (m.string("token"), m.string("home")) {
                    out.push(Action::Files(FilesAccess {
                        token: token.to_string(),
                        home: home.to_string(),
                        inbox: m.string("inbox").unwrap_or(home).to_string(),
                    }));
                }
            }
            "audio" => {
                if self.authed && self.want_audio {
                    if let Some(token) = m.string("token") {
                        out.push(Action::AudioToken {
                            token: token.to_string(),
                            pre_skip: m.u32("pre_skip").unwrap_or(120),
                        });
                    } else if m.string("error").is_some() && !self.audio_toast {
                        self.audio_toast = true;
                        out.push(Action::Notice {
                            text: "No sound from the remote computer right now.".to_string(),
                            error: false,
                        });
                    }
                }
            }
            _ => {}
        }
        out
    }

    /// Handles an incoming binary VIDEO frame (`0x01`).
    ///
    /// Frames from superseded stream IDs are discarded without ack; frames arriving while paused
    /// or while waiting for a keyframe are acked immediately so flow control never stalls; valid
    /// frames produce `Action::DecodeVideo` and must be completed via [`on_frame_decoded`].
    pub fn on_video_frame(&mut self, data: &[u8], now_ms: f64) -> Vec<Action> {
        let mut out = Vec::new();
        self.last_inbound_ms = now_ms;
        let Some((hdr, payload)) = VideoHeader::parse(data) else {
            return out;
        };
        let Some(ref st) = self.stream else {
            return out;
        };
        if hdr.stream != st.id {
            return out;
        }
        self.bytes += data.len() as u64;

        if !self.want_video {
            out.push(Action::SendText(Msg::ack(hdr.stream, hdr.seq)));
            if !self.streaming && now_ms - self.last_stop_ms > 1000.0 {
                self.last_stop_ms = now_ms;
                out.push(Action::SendText(Msg::STOP.to_string()));
            }
            return out;
        }

        let au = annexb::access_unit(payload);
        if self.need_key {
            let valid_key = hdr.is_key() && au.sps.is_some() && au.pps.is_some() && !au.avcc.is_empty();
            if !valid_key {
                out.push(Action::SendText(Msg::ack(hdr.stream, hdr.seq)));
                self.request_keyframe(false, now_ms, &mut out);
                return out;
            }
            self.need_key = false;
        } else if au.avcc.is_empty() {
            out.push(Action::SendText(Msg::ack(hdr.stream, hdr.seq)));
            return out;
        }

        self.inflight_frames = self.inflight_frames.saturating_add(1);
        out.push(Action::DecodeVideo(DecodeJob {
            header: hdr,
            submitted_ms: now_ms,
            sps: au.sps,
            pps: au.pps,
            avcc: au.avcc,
        }));
        out
    }

    /// Reports completion of a [`DecodeJob`], emitting the protocol credit `ack` and updating
    /// latency/decode statistics (or triggering keyframe recovery on error).
    /// Callbacks for a superseded stream ID are ignored so an aborted old job cannot reset
    /// the current stream.
    pub fn on_frame_decoded(
        &mut self,
        header: VideoHeader,
        submitted_ms: f64,
        now_ms: f64,
        ok: bool,
        hardware: bool,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        self.inflight_frames = self.inflight_frames.saturating_sub(1);
        if self.stream.as_ref().map(|s| s.id) != Some(header.stream) {
            return out;
        }
        if ok {
            self.frames += 1;
            self.frames_total += 1;
            self.hardware_decoder = hardware;
            let ms = (now_ms - submitted_ms).max(0.0);
            self.decode_ms = if self.frames_total == 1 {
                ms
            } else {
                self.decode_ms * 0.9 + ms * 0.1
            };
            if !header.is_refresh() {
                if let Some(l) = self.clock.latency(header.capture_us, now_ms) {
                    self.latency = Some(l);
                }
            }
        }
        if self.authed {
            out.push(Action::SendText(Msg::ack(header.stream, header.seq)));
            if !ok {
                self.on_decode_error(now_ms, &mut out);
            }
        }
        out
    }

    /// Toggles streaming (`start` / `stop`). Minimised/hidden windows should pass `false`.
    pub fn set_video_active(&mut self, on: bool, now_ms: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if self.want_video == on {
            return out;
        }
        self.want_video = on;
        if !self.authed {
            return out;
        }
        if on && !self.streaming {
            self.send_start(&mut out);
        } else if !on && self.streaming {
            self.streaming = false;
            self.last_stop_ms = now_ms;
            out.push(Action::SendText(Msg::STOP.to_string()));
        }
        out
    }

    pub fn set_video_params(&mut self, fps: u16, bitrate: u32, full_gpu: bool) -> Vec<Action> {
        let mut out = Vec::new();
        let f = fps.clamp(1, 120);
        let changed_fps = f != self.fps;
        let changed_bitrate = bitrate != self.bitrate;
        let changed_gpu = full_gpu != self.full_gpu;
        self.fps = f;
        self.bitrate = bitrate;
        self.full_gpu = full_gpu;
        if changed_bitrate {
            self.host_stats = None;
        }
        if self.streaming && (changed_fps || changed_bitrate || changed_gpu) {
            out.push(Action::SendText(Msg::cfg(
                changed_fps.then_some(f),
                changed_bitrate.then_some(bitrate),
                changed_gpu.then_some(full_gpu),
            )));
        }
        out
    }

    pub fn set_audio(&mut self, on: bool) -> Vec<Action> {
        let mut out = Vec::new();
        if self.want_audio == on {
            return out;
        }
        self.want_audio = on;
        if !self.authed || !self.host_has_audio {
            return out;
        }
        if !on {
            out.push(Action::CloseAudio);
        }
        out.push(Action::SendText(Msg::audio(on)));
        out
    }

    pub fn select_monitor(&mut self, name: &str) -> Vec<Action> {
        if self.authed {
            vec![Action::SendText(Msg::monitor(name))]
        } else {
            Vec::new()
        }
    }

    /// Periodic timer tick: enforces the watchdog and sends `ping` at 2 s (streaming) or 10 s (paused).
    pub fn tick(&mut self, now_ms: f64) -> Vec<Action> {
        let mut out = Vec::new();
        if !self.authed {
            return out;
        }
        let watchdog = if self.want_video {
            Self::WATCHDOG_STREAMING_MS
        } else {
            Self::WATCHDOG_PAUSED_MS
        };
        if now_ms - self.last_inbound_ms > watchdog {
            return self.on_closed(None, None);
        }
        if now_ms - self.last_ping_ms >= self.current_ping_interval_ms() {
            self.last_ping_ms = now_ms;
            out.push(Action::SendText(Msg::ping(now_ms)));
        }
        out
    }

    /// Handles socket closure or transport failure.
    pub fn on_closed(&mut self, code: Option<u16>, error: Option<Failure>) -> Vec<Action> {
        let mut out = Vec::new();
        let was_authed = self.authed;
        let hello_seen = self.hello_seen;
        let denied = self.denied_with.take();
        let bye = self.bye_reason.take();
        self.teardown(&mut out);

        if let Some(f) = denied {
            self.set_state(State::Failed(f), &mut out);
            return out;
        }
        match code {
            Some(close_code::KICKED) => {
                self.set_state(State::Failed(Failure::Kicked(bye)), &mut out);
                return out;
            }
            Some(close_code::RESTARTING) => {
                self.host_restarting = true;
                self.schedule_reconnect(&mut out);
                return out;
            }
            Some(close_code::AUTH_FAILED) => {
                self.set_state(State::Failed(Failure::Denied), &mut out);
                return out;
            }
            Some(close_code::BUSY) => {
                self.set_state(State::Failed(Failure::Busy), &mut out);
                return out;
            }
            Some(c @ (close_code::PROTOCOL_ERROR | close_code::AUTH_TIMEOUT | 1002 | 1003 | 1007 | 1009)) => {
                self.set_state(
                    State::Failed(Failure::ProtocolError(format!("closed with code {c}"))),
                    &mut out,
                );
                return out;
            }
            _ => {}
        }

        if self.ever_connected {
            self.schedule_reconnect(&mut out);
        } else if let Some(err) = error {
            self.set_state(State::Failed(err), &mut out);
        } else {
            let detail = if was_authed || hello_seen {
                Some("the connection closed".to_string())
            } else {
                None
            };
            self.set_state(State::Failed(Failure::Unreachable(detail)), &mut out);
        }
        out
    }

    /// Fires when the scheduled reconnect timer elapses.
    pub fn on_reconnect_timer(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        if self.asleep {
            return out;
        }
        if self.screens_off {
            self.reconnect_held = true;
            return out;
        }
        self.begin_attempt(false, &mut out);
        out
    }

    pub fn sleep(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        if self.asleep || self.state == State::Idle {
            return out;
        }
        self.asleep = true;
        self.teardown(&mut out);
        if self.ever_connected {
            self.set_state(State::Reconnecting { restarting: false }, &mut out);
        }
        out
    }

    pub fn screens_slept(&mut self) {
        self.screens_off = true;
    }

    pub fn wake(&mut self, now_ms: f64) -> Vec<Action> {
        let mut out = Vec::new();
        let held = self.reconnect_held;
        self.screens_off = false;
        self.reconnect_held = false;
        if self.asleep || held {
            self.asleep = false;
            self.retry = 0;
            self.begin_attempt(!self.ever_connected, &mut out);
            return out;
        }
        if self.authed {
            self.last_inbound_ms = now_ms;
            self.last_ping_ms = now_ms;
            out.push(Action::SendText(Msg::ping(now_ms)));
        }
        out
    }

    pub fn take_stats(&mut self, now_ms: f64) -> SessionStats {
        let dt = (now_ms - self.stats_since_ms).max(1.0) / 1000.0;
        let fps = self.frames as f64 / dt;
        let mbps = (self.bytes as f64) * 8.0 / dt / 1e6;
        self.frames = 0;
        self.bytes = 0;
        self.stats_since_ms = now_ms;
        SessionStats {
            stream: self.stream.clone(),
            fps,
            mbps,
            rtt: self.clock.rtt(),
            latency: self.latency,
            decode_ms: self.decode_ms,
            host: self.host_stats.clone(),
            hardware_decoder: self.hardware_decoder,
            frames_total: self.frames_total,
        }
    }

    // ---- internals ----

    fn begin_attempt(&mut self, initial: bool, out: &mut Vec<Action>) {
        self.hello_seen = false;
        self.denied_with = None;
        self.bye_reason = None;
        out.push(Action::OpenSocket { initial });
    }

    fn set_state(&mut self, s: State, out: &mut Vec<Action>) {
        if self.state != s {
            self.state = s.clone();
            out.push(Action::StateChanged(s));
        }
    }

    fn teardown(&mut self, out: &mut Vec<Action>) {
        out.push(Action::CloseSocket);
        out.push(Action::ResetDecoder);
        out.push(Action::CloseAudio);
        self.authed = false;
        self.streaming = false;
        self.stream = None;
        self.need_key = true;
        self.inflight_frames = 0;
        self.host_has_audio = false;
        self.audio_toast = false;
    }

    fn schedule_reconnect(&mut self, out: &mut Vec<Action>) {
        self.set_state(
            State::Reconnecting {
                restarting: self.host_restarting,
            },
            out,
        );
        if self.screens_off {
            self.reconnect_held = true;
            return;
        }
        let delay_ms = reconnect_delay_ms(self.retry);
        self.retry = self.retry.saturating_add(1);
        out.push(Action::ScheduleReconnect { delay_ms });
    }

    fn fail(&mut self, f: Failure, out: &mut Vec<Action>) {
        self.teardown(out);
        self.set_state(State::Failed(f), out);
    }

    fn on_hello(&mut self, m: &Incoming, out: &mut Vec<Action>) {
        if self.hello_seen {
            return;
        }
        self.hello_seen = true;
        self.hello_host = m.string("host").map(str::to_string);
        let Some(kdf) = m.object("kdf") else {
            self.fail(Failure::ProtocolError("unsupported sign-in".into()), out);
            return;
        };
        if kdf.string("alg").unwrap_or("pbkdf2-sha256") != "pbkdf2-sha256" {
            self.fail(Failure::ProtocolError("unsupported sign-in".into()), out);
            return;
        }
        let (Some(salt_text), Some(iter), Some(nonce)) =
            (kdf.string("salt"), kdf.u32("iter"), m.base64("nonce"))
        else {
            self.fail(Failure::ProtocolError("unsupported sign-in".into()), out);
            return;
        };
        let Ok(salt) = B64.decode(salt_text) else {
            self.fail(Failure::ProtocolError("unsupported sign-in".into()), out);
            return;
        };
        if nonce.len() < 16 {
            self.fail(Failure::ProtocolError("unsupported sign-in".into()), out);
            return;
        }

        let key_bytes: Vec<u8> = if let Some(pw) = self.password.take() {
            match auth::derive_key(&pw, &salt, iter) {
                Ok(k) => {
                    let kv = k.to_vec();
                    self.saved_key = Some(SavedKey::new(kv.clone(), salt_text, iter));
                    self.key_is_new = true;
                    self.used_password = true;
                    kv
                }
                Err(_) => {
                    self.fail(
                        Failure::ProtocolError("unsafe sign-in parameters".into()),
                        out,
                    );
                    return;
                }
            }
        } else if let Some(saved) = &self.saved_key {
            if saved.salt != salt_text || saved.iter != iter {
                self.saved_key = None;
                out.push(Action::ForgetKey);
                self.fail(Failure::PasswordChanged, out);
                return;
            }
            self.used_password = false;
            saved.key.clone()
        } else {
            self.fail(Failure::NeedPassword, out);
            return;
        };

        let p = auth::proof(&key_bytes, &nonce);
        let cap_refs: Vec<&str> = self.caps.iter().map(String::as_str).collect();
        out.push(Action::SendText(Msg::auth(&p, &self.client_name, &cap_refs)));
    }

    fn on_ok(&mut self, m: &Incoming, now_ms: f64, out: &mut Vec<Action>) {
        if !self.hello_seen || self.authed {
            return;
        }
        self.authed = true;
        self.ever_connected = true;
        self.retry = 0;
        self.host_restarting = false;
        self.clip_seen = false;
        self.clock = ClockSync::new();
        self.stats_since_ms = now_ms;
        self.frames = 0;
        self.bytes = 0;
        self.frames_total = 0;
        self.decode_ms = 0.0;
        self.latency = None;
        self.host_stats = None;
        self.last_inbound_ms = now_ms;

        let screen = m.object("screen").and_then(|o| {
            let (w, h) = (o.u32("w")?, o.u32("h")?);
            (w > 0 && h > 0).then_some(DisplayMode::new(w, h))
        });
        let caps = m.string_list("caps");
        self.host_has_audio = caps.iter().any(|c| c == "audio");

        out.push(Action::Welcome(Welcome {
            sid: m.string("sid").unwrap_or("").to_string(),
            host_name: self.hello_host.clone(),
            screen,
            encoder: m.string("enc").map(str::to_string),
            gpu: m.string("gpu").map(str::to_string),
            url: m.string("url").map(str::to_string),
            caps,
        }));
        if self.key_is_new {
            self.key_is_new = false;
            if let Some(k) = self.saved_key.clone() {
                out.push(Action::Authenticated(k));
            }
        }
        self.set_state(State::Connected, out);
        self.last_ping_ms = now_ms;
        out.push(Action::SendText(Msg::ping(now_ms)));
        if self.want_video {
            self.send_start(out);
        }
        if self.want_audio && self.host_has_audio {
            out.push(Action::SendText(Msg::audio(true)));
        }
    }

    fn on_denied(&mut self, m: &Incoming, out: &mut Vec<Action>) {
        let retry = m.u32("retry").unwrap_or(0);
        self.denied_with = Some(match m.string("reason") {
            Some("password") => {
                self.saved_key = None;
                if self.used_password {
                    Failure::WrongPassword { retry }
                } else {
                    out.push(Action::ForgetKey);
                    Failure::SavedKeyExpired
                }
            }
            Some("locked") => Failure::Locked { retry },
            Some("no_password") => Failure::NoPassword,
            Some("busy") => Failure::Busy,
            _ => Failure::Denied,
        });
    }

    fn on_stream(&mut self, m: &Incoming, now_ms: f64, out: &mut Vec<Action>) {
        let Some(info) = m.parse_stream_message(self.fps) else {
            return;
        };
        self.stream = Some(info.clone());
        self.need_key = true;
        self.need_key_since_ms = now_ms;
        out.push(Action::ResetDecoder);
        out.push(Action::Stream(info));
    }

    fn send_start(&mut self, out: &mut Vec<Action>) {
        self.streaming = true;
        out.push(Action::SendText(Msg::start(
            self.fps,
            self.bitrate,
            self.full_gpu,
        )));
    }

    fn on_decode_error(&mut self, now_ms: f64, out: &mut Vec<Action>) {
        if now_ms - self.last_decode_error_ms > 250.0 {
            self.decode_errors.retain(|&t| now_ms - t < 10_000.0);
            self.decode_errors.push(now_ms);
            if self.decode_errors.len() > 6 && !self.warned_decoder {
                self.warned_decoder = true;
                out.push(Action::Notice {
                    text: "The video keeps failing to decode. Still trying…".to_string(),
                    error: true,
                });
            }
        }
        self.last_decode_error_ms = now_ms;
        if !self.need_key {
            self.need_key_since_ms = now_ms;
        }
        self.need_key = true;
        out.push(Action::ResetDecoder);
        self.request_keyframe(true, now_ms, out);
    }

    fn request_keyframe(&mut self, urgent: bool, now_ms: f64, out: &mut Vec<Action>) {
        if !urgent && now_ms - self.need_key_since_ms < 300.0 {
            return;
        }
        if now_ms - self.last_key_request_ms < 1000.0 {
            return;
        }
        self.last_key_request_ms = now_ms;
        out.push(Action::SendText(Msg::KF.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SALT_B64: &str = "c2FsdHNhbHRzYWx0c2FsdA==";
    const TEST_NONCE_B64: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    fn hello_json(iter: u32) -> Vec<u8> {
        format!(
            r#"{{"t":"hello","proto":1,"app":"darpan","ver":"1.4.10","host":"workstation","kdf":{{"alg":"pbkdf2-sha256","salt":"{TEST_SALT_B64}","iter":{iter}}},"nonce":"{TEST_NONCE_B64}"}}"#
        )
        .into_bytes()
    }

    fn ok_json() -> Vec<u8> {
        br#"{"t":"ok","sid":"abc","screen":{"w":2560,"h":1440},"codecs":["h264"],"caps":["clip","res","fs","audio"],"enc":"nvenc","gpu":"RTX"}"#.to_vec()
    }

    fn connect_and_auth(eng: &mut SessionEngine) -> SavedKey {
        let salt = B64.decode(TEST_SALT_B64).unwrap();
        let key = auth::derive_key("correct horse battery", &salt, 200_000).unwrap();
        let saved = SavedKey::new(key.to_vec(), TEST_SALT_B64, 200_000);
        let acts = eng.connect(None, Some(saved.clone()));
        assert!(acts.contains(&Action::OpenSocket { initial: true }));
        eng.on_socket_open(1000.0);
        let acts = eng.on_text(&hello_json(200_000), 1005.0);
        let auth_msg = acts
            .iter()
            .find_map(|a| match a {
                Action::SendText(t) => Some(t.as_str()),
                _ => None,
            })
            .expect("auth sent");
        let parsed = Incoming::parse(auth_msg.as_bytes()).unwrap();
        assert_eq!(
            parsed.string("proof"),
            Some("AG+vUe6kdYyGhR8kh0ntx1CxNRsbCrdjnHuzYug1Sgg=")
        );
        assert_eq!(parsed.string_list("caps"), vec!["monitors"]);
        let acts = eng.on_text(&ok_json(), 1010.0);
        assert!(acts.contains(&Action::StateChanged(State::Connected)));
        assert!(eng.is_authenticated());
        saved
    }

    #[test]
    fn backoff_watchdog_pause_resume_and_reconnect() {
        assert_eq!(reconnect_delay_ms(0), 400);
        assert_eq!(reconnect_delay_ms(1), 800);
        assert_eq!(reconnect_delay_ms(2), 1600);
        assert_eq!(reconnect_delay_ms(5), 10_000);
        assert_eq!(reconnect_delay_ms(20), 10_000);

        let mut eng = SessionEngine::new("Darpan for Windows", vec!["monitors".into()]);
        let _ = eng.set_video_active(true, 0.0);
        connect_and_auth(&mut eng);
        assert!(eng.is_streaming());
        assert_eq!(eng.current_ping_interval_ms(), 2_000.0);

        // Pause slows ping interval to 10 s and sends stop.
        let acts = eng.set_video_active(false, 2000.0);
        assert!(acts.contains(&Action::SendText(Msg::STOP.to_string())));
        assert!(!eng.is_streaming());
        assert_eq!(eng.current_ping_interval_ms(), 10_000.0);

        // At 15 s while paused, still alive (watchdog is 30 s when paused), sends 10 s ping.
        let acts = eng.tick(15_000.0);
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::SendText(s) if s.contains(r#""t":"ping""#))));
        assert_eq!(eng.state(), &State::Connected);

        // Resume sends start, watchdog tightens back to 6 s.
        let acts = eng.set_video_active(true, 16_000.0);
        assert!(acts
            .iter()
            .any(|a| matches!(a, Action::SendText(s) if s.contains(r#""t":"start""#))));
        eng.on_text(br#"{"t":"pong","c":15000,"s":20000000}"#, 16_010.0);
        // 7 s silence -> watchdog drops and schedules reconnect.
        let acts = eng.tick(23_500.0);
        assert!(acts.contains(&Action::ScheduleReconnect { delay_ms: 400 }));
        assert_eq!(
            eng.state(),
            &State::Reconnecting { restarting: false }
        );

        // 4004 restart sets restarting=true; 4003 kicked fails without reconnect.
        eng.on_reconnect_timer();
        eng.on_text(&hello_json(200_000), 24_000.0);
        eng.on_text(&ok_json(), 24_010.0);
        let acts = eng.on_closed(Some(close_code::RESTARTING), None);
        assert_eq!(eng.state(), &State::Reconnecting { restarting: true });
        assert!(acts.contains(&Action::ScheduleReconnect { delay_ms: 400 }));

        eng.on_reconnect_timer();
        eng.on_text(&hello_json(200_000), 25_000.0);
        eng.on_text(&ok_json(), 25_010.0);
        eng.on_text(br#"{"t":"bye","reason":"host user clicked disconnect"}"#, 25_100.0);
        let _ = eng.on_closed(Some(close_code::KICKED), None);
        assert_eq!(
            eng.state(),
            &State::Failed(Failure::Kicked(Some(
                "host user clicked disconnect".into()
            )))
        );
    }

    #[test]
    fn video_credit_acks_keyframe_gating_and_screens_off_hold() {
        let mut eng = SessionEngine::new("Darpan for Windows", vec!["monitors".into()]);
        let _ = eng.set_video_active(true, 0.0);
        connect_and_auth(&mut eng);
        let acts = eng.on_text(
            br#"{"t":"stream","id":2,"codec":"h264","w":640,"h":360,"fps":60,"enc":"nvenc","api":"vulkan","chroma":420}"#,
            1100.0,
        );
        assert!(acts.contains(&Action::ResetDecoder));

        // Frame from stale stream id 1 is silently dropped (no ack).
        let stale = VideoHeader::new(VideoHeader::FLAG_KEY, 1, 0, 1000)
            .frame(&[0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 0, 0, 0, 1, 0x65, 9]);
        assert!(eng.on_video_frame(&stale, 1110.0).is_empty());

        // Delta before keyframe is skipped + acked; after 300 ms requests kf.
        let delta = VideoHeader::new(0, 2, 0, 1000).frame(&[0, 0, 0, 1, 0x41, 1, 2]);
        let acts = eng.on_video_frame(&delta, 1500.0);
        assert!(acts.contains(&Action::SendText(Msg::ack(2, 0))));
        assert!(acts.contains(&Action::SendText(Msg::KF.to_string())));

        // Valid keyframe with SPS+PPS is submitted; ack sent ONLY on on_frame_decoded.
        let key_hdr = VideoHeader::new(VideoHeader::FLAG_KEY, 2, 1, 2000);
        let key_frame = key_hdr
            .frame(&[0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 0, 0, 0, 1, 0x65, 9]);
        let acts = eng.on_video_frame(&key_frame, 1510.0);
        assert_eq!(eng.inflight_frames(), 1);
        assert!(!acts
            .iter()
            .any(|a| matches!(a, Action::SendText(s) if s.contains(r#""t":"ack""#))));
        assert!(acts.iter().any(|a| matches!(a, Action::DecodeVideo(_))));

        let acts = eng.on_frame_decoded(key_hdr, 1510.0, 1514.0, true, true);
        assert_eq!(eng.inflight_frames(), 0);
        assert!(acts.contains(&Action::SendText(Msg::ack(2, 1))));

        // Screens-off holds reconnect until wake().
        eng.screens_slept();
        let acts = eng.on_closed(None, None);
        assert!(!acts
            .iter()
            .any(|a| matches!(a, Action::ScheduleReconnect { .. })));
        let acts = eng.wake(5000.0);
        assert!(acts.contains(&Action::OpenSocket { initial: false }));

        // Explicit disconnect clears reconnect lifecycle so sleep/wake never reopen Idle.
        eng.screens_slept();
        let _ = eng.on_closed(None, None);
        let _ = eng.disconnect();
        assert_eq!(eng.state(), &State::Idle);
        assert!(eng.wake(6000.0).is_empty());
        assert!(eng.sleep().is_empty());
        assert!(eng.wake(7000.0).is_empty());
        assert_eq!(eng.state(), &State::Idle);
    }

    #[test]
    fn saved_key_salt_change_emits_forget_key_and_password_changed() {
        let mut eng = SessionEngine::new("Darpan for Windows", vec![]);
        let saved = SavedKey::new(vec![1; 32], "b2xkLXNhbHQ=", 200_000);
        eng.connect(None, Some(saved));
        let acts = eng.on_text(&hello_json(200_000), 100.0);
        assert!(acts.contains(&Action::ForgetKey));
        assert_eq!(eng.state(), &State::Failed(Failure::PasswordChanged));
    }

    #[test]
    fn decode_error_burst_events_and_denied_reasons() {
        let mut eng = SessionEngine::new("Darpan for Windows", vec!["monitors".into()]);
        let _ = eng.set_video_active(true, 0.0);
        connect_and_auth(&mut eng);

        // Initial vs subsequent clipboard.
        let a1 = eng.on_text(br#"{"t":"clip","text":"first"}"#, 1020.0);
        assert!(a1.contains(&Action::Clipboard {
            text: "first".into(),
            initial: true,
        }));
        let a2 = eng.on_text(br#"{"t":"clip","text":"second"}"#, 1030.0);
        assert!(a2.contains(&Action::Clipboard {
            text: "second".into(),
            initial: false,
        }));

        // Monitor switch message.
        assert_eq!(
            eng.select_monitor("HDMI-1"),
            vec![Action::SendText(r#"{"name":"HDMI-1","t":"monitor"}"#.into())]
        );

        // Announce stream 1; a stale decode error from stream 99 must be ignored completely.
        eng.on_text(
            br#"{"t":"stream","id":1,"codec":"h264","w":640,"h":360,"fps":60,"enc":"nvenc","api":"vulkan","chroma":420}"#,
            1100.0,
        );
        let stale_hdr = VideoHeader::new(0, 99, 0, 1000);
        assert!(eng.on_frame_decoded(stale_hdr, 1105.0, 1110.0, false, true).is_empty());

        // 7 decode error bursts spaced 300 ms apart trigger decoder warning notice; kf rate-limited.
        let hdr = VideoHeader::new(0, 1, 0, 1000);
        let mut kf_count = 0;
        let mut warned = false;
        for i in 0..7 {
            let t = 2000.0 + i as f64 * 300.0;
            let acts = eng.on_frame_decoded(hdr, t - 2.0, t, false, true);
            if acts.contains(&Action::SendText(Msg::KF.into())) {
                kf_count += 1;
            }
            if acts.iter().any(|a| matches!(a, Action::Notice { error: true, .. })) {
                warned = true;
            }
        }
        assert!(warned, "7 decode bursts should emit an error notice");
        assert!(kf_count <= 3, "kf must be rate-limited to 1/s (got {kf_count})");

        // Denied reasons map accurately.
        let mut eng2 = SessionEngine::new("Darpan for Windows", vec![]);
        eng2.connect(Some("wrong".into()), None);
        eng2.on_text(&hello_json(200_000), 10.0);
        eng2.on_text(br#"{"t":"denied","reason":"locked","retry":30}"#, 20.0);
        eng2.on_closed(Some(close_code::AUTH_FAILED), None);
        assert_eq!(eng2.state(), &State::Failed(Failure::Locked { retry: 30 }));
        assert_eq!(Failure::Locked { retry: 30 }.retry_after(), Some(30));
    }
}
