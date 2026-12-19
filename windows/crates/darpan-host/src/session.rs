//! `PROTOCOL.md` v1 session engine, delay-based AIMD `RateControl`, zero-queue credit pacing,
//! zero-idle capture/encode lifecycle, multi-monitor switching, delayed resolution restore,
//! legacy `fput` uploads, and `HostHub` shared state (`#81`, `#87`, `#94`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use darpan_core::protocol::{close_code, FileChunk, VideoHeader, MAX_BINARY_MESSAGE, MAX_TEXT_MESSAGE};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::audio::AudioHub;
use crate::auth::{AuthStore, RateLimiter};
use crate::capture::{
    grab_screen_snapshot, open_capture_source_with_diag, primary_gpu_name,
    probe_input_desktop_accessible, CaptureError, CaptureSource, CursorCache, CursorUpdate,
};
use crate::clipboard::ClipboardHub;
use crate::control::append_host_log;
use crate::display::DisplayManager;
use crate::encode::{open_software_video_encoder, open_video_encoder_with_diag, VideoEncoder};
use crate::fs_server::{place_legacy_fput, sanitize_fput_name, FsBackend, FsService};
use crate::input::{Rect, SessionInputState};
use crate::{hostname, now_s, now_us, random_bytes, unix_secs, HOST_VERSION};

pub const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
pub const AUDIO_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
pub const UNAUTHED_MAX: usize = 32;
pub const UNAUTHED_PER_SOURCE: usize = 4;
pub const MAX_UNAUTHED_TEXT: usize = 16 * 1024;
pub const MAX_AUDIO_AUTH_TEXT: usize = 4096;
pub const MAX_SESSIONS: usize = 8;
pub const MAX_LEGACY_UPLOADS: usize = 8;
pub const MAX_LEGACY_UPLOAD_SIZE: u64 = 64u64 << 30;
pub const WARM_HOLD: Duration = Duration::from_secs(15);
pub const RESTORE_AFTER_DISCONNECT: Duration = Duration::from_secs(10);
pub const RESTORE_AFTER_STOP: Duration = Duration::from_secs(300);
pub const KF_MIN_INTERVAL: Duration = Duration::from_secs(1);
const ACK_STALL_TIMEOUT_S: f64 = 2.0;

/// Delay-based AIMD rate controller ported directly from `linux/darpan/session.py:66-129`.
#[derive(Debug, Clone)]
pub struct RateControl {
    pub cap: u32,
    pub kbps: u32,
    pub floor: u32,
    pub fps: u32,
    win: VecDeque<(f64, f64)>,
    pub min_rtt: Option<f64>,
    pub q: f64,
    pub sent_bytes: u64,
    acks: u32,
    before_cut: u32,
    last: f64,
    calm_since: f64,
}

impl RateControl {
    const CALM_S: f64 = 3.0;

    pub fn new(start_kbps: u32, cap_kbps: u32, fps: u32) -> Self {
        let cap = cap_kbps.max(500);
        let kbps = start_kbps.min(cap).max(500);
        let now = now_s();
        Self {
            cap,
            kbps,
            floor: 1500.min(cap),
            fps: fps.clamp(1, 120),
            win: VecDeque::new(),
            min_rtt: None,
            q: 0.0,
            sent_bytes: 0,
            acks: 0,
            before_cut: kbps,
            last: now,
            calm_since: now,
        }
    }

    pub fn on_ack(&mut self, now: f64, rtt_s: f64, frame_bytes: usize) {
        while let Some(&(_, back_rtt)) = self.win.back() {
            if back_rtt >= rtt_s {
                self.win.pop_back();
            } else {
                break;
            }
        }
        self.win.push_back((now, rtt_s));
        while let Some(&(front_t, _)) = self.win.front() {
            if now - front_t > 10.0 {
                self.win.pop_front();
            } else {
                break;
            }
        }
        let min_rtt = self.win.front().map(|&(_, r)| r).unwrap_or(rtt_s);
        self.min_rtt = Some(min_rtt);
        let serial_s = (frame_bytes as f64) * 8.0 / ((self.kbps as f64) * 1000.0);
        let q = (rtt_s - min_rtt - serial_s).max(0.0);
        self.q += 0.25 * (q - self.q);
        self.acks = self.acks.saturating_add(1);
    }

    pub fn tick(&mut self, now: f64) -> Option<u32> {
        let dt = now - self.last;
        if dt < 0.5 {
            return None;
        }
        let used_kbps = (self.sent_bytes as f64) * 8.0 / dt / 1000.0;
        self.sent_bytes = 0;
        self.last = now;
        if self.acks == 0 {
            self.q = 0.0;
        }
        self.acks = 0;
        let old = self.kbps;
        if self.q >= 0.010 {
            self.calm_since = now;
        }
        if self.q > 0.045 {
            self.before_cut = self.kbps;
            self.kbps = self.floor.max(((self.kbps as f64) * 0.7) as u32);
        } else if self.q < 0.010 {
            if used_kbps > 0.6 * (self.kbps as f64) {
                self.kbps = self.cap.min(((self.kbps as f64) * 1.15) as u32 + 250);
            } else if now - self.calm_since >= Self::CALM_S {
                let target = self
                    .cap
                    .min(self.before_cut)
                    .min(((self.kbps as f64) * 1.15) as u32 + 250);
                self.kbps = self.kbps.max(target);
            }
        }
        if self.kbps != old {
            Some(self.kbps)
        } else {
            None
        }
    }

    pub fn window(&self) -> usize {
        match self.min_rtt {
            None => 4,
            Some(r) => ((r * (self.fps as f64)).ceil() as usize + 2).clamp(3, 12),
        }
    }
}

/// Tailscale serve state reflected in `/api/info`, `ok.url`, and `/ctl/status`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TailnetSnapshot {
    pub serve_state: String,
    pub serve_url: String,
    pub serve_error: String,
    pub serve_help_url: String,
    pub auth_url: String,
}

/// Public session summary exposed via `/ctl/status` & `/ctl/events` (`#81 §3`).
#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub sid: String,
    pub client: String,
    pub source: String,
    pub user: String,
    pub since: u64,
    pub watching: bool,
    pub fps: u32,
    pub kbps: u32,
}

#[derive(Debug, Clone)]
enum SessionCommand {
    SendText(String),
    Kick { code: u16, reason: String },
}

struct RegisteredSession {
    summary: SessionSummary,
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
}

/// Configuration for `HostHub`.
#[derive(Debug, Clone)]
pub struct HostConfig {
    pub synthetic: bool,
    pub synthetic_size: (u32, u32),
    pub data_dir: PathBuf,
    pub listening_port: u16,
    pub fs_backend: FsBackend,
}

#[derive(Default)]
struct UnauthedCounts {
    total: usize,
    per_source: HashMap<String, usize>,
}

/// Central host coordinator owned by `darpan-host`.
pub struct HostHub {
    pub cfg: HostConfig,
    pub auth: Mutex<AuthStore>,
    pub limiter: Mutex<RateLimiter>,
    pub fs: Arc<FsService>,
    pub audio: Arc<AudioHub>,
    pub clipboard: Arc<ClipboardHub>,
    pub display: Mutex<DisplayManager>,
    pub tailnet: Mutex<TailnetSnapshot>,
    tailnet_ctl: Mutex<Option<(String, String)>>,
    sessions: Mutex<HashMap<String, RegisteredSession>>,
    unauthed: Mutex<UnauthedCounts>,
    proxy_trusted: AtomicBool,
    next_stream_id: AtomicU16,
    desktop_locked: AtomicBool,
    sharing_paused: AtomicBool,
    gpu_name: Option<String>,
    enc_label: Mutex<String>,
    restore_gen: AtomicU32,
    ctl_notify_tx: broadcast::Sender<()>,
    tailnet_retry_tx: broadcast::Sender<()>,
    shutdown_tx: broadcast::Sender<()>,
    listening_port: AtomicU16,
}

impl HostHub {
    pub fn new(cfg: HostConfig, auth_store: AuthStore) -> Arc<Self> {
        let (ctl_notify_tx, _) = broadcast::channel(64);
        let (tailnet_retry_tx, _) = broadcast::channel(8);
        let (shutdown_tx, _) = broadcast::channel(8);
        let screen_state = cfg.data_dir.join("screen.json");
        let display = DisplayManager::new(cfg.synthetic, cfg.synthetic_size, screen_state);
        let fs = Arc::new(FsService::new(cfg.fs_backend.clone()));
        let audio = AudioHub::new(cfg.synthetic);
        let clipboard = ClipboardHub::new();
        let gpu_name = if cfg.synthetic {
            None
        } else {
            primary_gpu_name()
        };
        let port = cfg.listening_port;

        Arc::new(Self {
            cfg,
            auth: Mutex::new(auth_store),
            limiter: Mutex::new(RateLimiter::new()),
            fs,
            audio,
            clipboard,
            display: Mutex::new(display),
            tailnet: Mutex::new(TailnetSnapshot {
                serve_state: "off".to_string(),
                ..Default::default()
            }),
            tailnet_ctl: Mutex::new(None),
            sessions: Mutex::new(HashMap::new()),
            unauthed: Mutex::new(UnauthedCounts::default()),
            proxy_trusted: AtomicBool::new(false),
            next_stream_id: AtomicU16::new(1),
            desktop_locked: AtomicBool::new(false),
            sharing_paused: AtomicBool::new(false),
            gpu_name,
            enc_label: Mutex::new("mf".to_string()),
            restore_gen: AtomicU32::new(0),
            ctl_notify_tx,
            tailnet_retry_tx,
            shutdown_tx,
            listening_port: AtomicU16::new(port),
        })
    }

    /// Marks whether `darpan-net.exe` serve proxy is actively forwarding requests on loopback.
    pub fn set_proxy_trusted(&self, trusted: bool) {
        self.proxy_trusted.store(trusted, Ordering::Release);
    }

    pub fn is_proxy_trusted(&self) -> bool {
        self.proxy_trusted.load(Ordering::Acquire)
    }

    fn resolve_source_and_user(
        &self,
        peer_ip: Option<IpAddr>,
        headers: &HashMap<String, String>,
    ) -> (String, String) {
        let trust_proxy =
            peer_ip.map(|ip| ip.is_loopback()).unwrap_or(false) && self.is_proxy_trusted();
        let source = if trust_proxy {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.split(',').next())
                .map(|s| sanitize_header_text(s, 64))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| peer_ip.map(|p| p.to_string()).unwrap_or_else(|| "local".into()))
        } else {
            peer_ip
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".into())
        };
        let ts_user = if trust_proxy {
            headers
                .get("tailscale-user-name")
                .or_else(|| headers.get("tailscale-user-login"))
                .map(|s| sanitize_header_text(s, 120))
                .unwrap_or_default()
        } else {
            String::new()
        };
        (source, ts_user)
    }

    fn try_acquire_unauthed(self: &Arc<Self>, source: &str) -> Result<UnauthedGuard, &'static str> {
        let mut counts = self.unauthed.lock().unwrap();
        if counts.total >= UNAUTHED_MAX {
            return Err("busy");
        }
        let per = counts.per_source.entry(source.to_string()).or_insert(0);
        if *per >= UNAUTHED_PER_SOURCE {
            return Err("too many unauthed");
        }
        *per += 1;
        counts.total += 1;
        Ok(UnauthedGuard {
            hub: Arc::clone(self),
            source: source.to_string(),
            active: true,
        })
    }

    pub fn set_listening_port(&self, port: u16) {
        self.listening_port.store(port, Ordering::Release);
        self.notify_ctl();
    }

    pub fn listening_port(&self) -> u16 {
        self.listening_port.load(Ordering::Acquire)
    }

    pub fn subscribe_ctl(&self) -> broadcast::Receiver<()> {
        self.ctl_notify_tx.subscribe()
    }

    pub fn subscribe_tailnet_retry(&self) -> broadcast::Receiver<()> {
        self.tailnet_retry_tx.subscribe()
    }

    pub fn request_tailnet_retry(&self) {
        let _ = self.tailnet_retry_tx.send(());
    }

    pub fn set_sidecar_endpoint(&self, endpoint: Option<(String, String)>) {
        *self.tailnet_ctl.lock().unwrap() = endpoint;
    }

    pub fn sidecar_endpoint(&self) -> Option<(String, String)> {
        self.tailnet_ctl.lock().unwrap().clone()
    }

    pub fn subscribe_shutdown(&self) -> broadcast::Receiver<()> {
        self.shutdown_tx.subscribe()
    }

    pub fn notify_ctl(&self) {
        let _ = self.ctl_notify_tx.send(());
    }

    pub fn update_tailnet(&self, snap: TailnetSnapshot) {
        *self.tailnet.lock().unwrap() = snap;
        self.notify_ctl();
    }

    pub fn serve_url(&self) -> Option<String> {
        let u = self.tailnet.lock().unwrap().serve_url.clone();
        if u.is_empty() {
            None
        } else {
            Some(u)
        }
    }

    /// `GET /api/info` JSON matching `#81 §2` and `PROTOCOL.md` §1.
    pub fn api_info(&self) -> Value {
        json!({
            "app": "darpan",
            "ver": HOST_VERSION,
            "proto": 1,
            "host": hostname(),
            "url": self.serve_url(),
            "os": "windows",
        })
    }

    /// Builds `/ctl/status` & `/ctl/events` snapshot (`#81 §3`).
    pub fn ctl_status(&self, autostart: bool) -> Value {
        let tn = self.tailnet.lock().unwrap().clone();
        let has_password = self.auth.lock().unwrap().is_configured();
        let enc = self.enc_label.lock().unwrap().clone();
        let sessions: Vec<SessionSummary> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .map(|r| r.summary.clone())
            .collect();
        json!({
            "running": !self.is_sharing_paused(),
            "listening_port": self.listening_port(),
            "serve_state": tn.serve_state,
            "serve_url": tn.serve_url,
            "serve_error": tn.serve_error,
            "serve_help_url": tn.serve_help_url,
            "auth_url": tn.auth_url,
            "has_password": has_password,
            "autostart": autostart,
            "gpu": self.gpu_name,
            "enc": enc,
            "sessions": sessions,
        })
    }

    pub fn session_count(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    /// Disconnects one session (`Some(sid)`) or all sessions (`None`) with code `4003`.
    pub fn kick(&self, sid: Option<&str>, reason: &str) {
        let targets: Vec<mpsc::UnboundedSender<SessionCommand>> = {
            let map = self.sessions.lock().unwrap();
            match sid {
                Some(id) => map.get(id).map(|r| vec![r.cmd_tx.clone()]).unwrap_or_default(),
                None => map.values().map(|r| r.cmd_tx.clone()).collect(),
            }
        };
        for tx in targets {
            let _ = tx.send(SessionCommand::Kick {
                code: close_code::KICKED,
                reason: reason.to_string(),
            });
        }
    }

    /// Broadcasts a `notice` to every connected session.
    pub fn broadcast_notice(&self, level: &str, text: &str) {
        let msg = json!({ "t": "notice", "level": level, "text": text }).to_string();
        let targets: Vec<mpsc::UnboundedSender<SessionCommand>> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .map(|r| r.cmd_tx.clone())
            .collect();
        for tx in targets {
            let _ = tx.send(SessionCommand::SendText(msg.clone()));
        }
    }

    /// Appends a privacy-clean lifecycle/error line to `<data_dir>/host.log`.
    pub fn log(&self, msg: &str) {
        if !self.cfg.synthetic {
            append_host_log(&self.cfg.data_dir, msg);
        }
    }

    /// Called by `tray.rs` WTS/WinEventHook on lock screen or UAC desktop switch (`#94 §3`).
    pub fn set_desktop_locked(&self, locked: bool) {
        let prev = self.desktop_locked.swap(locked, Ordering::AcqRel);
        if prev == locked {
            return;
        }
        self.log(&format!("desktop_locked: {prev} -> {locked}"));
        if locked {
            self.broadcast_notice(
                "warn",
                "Windows is on a lock screen or UAC prompt — unlock locally to resume",
            );
        } else {
            self.broadcast_notice("info", "Windows desktop unlocked — resuming stream");
        }
    }

    pub fn is_desktop_locked(&self) -> bool {
        self.desktop_locked.load(Ordering::Acquire)
    }

    pub fn set_sharing_paused(&self, paused: bool) {
        self.sharing_paused.store(paused, Ordering::Release);
        self.notify_ctl();
    }

    pub fn is_sharing_paused(&self) -> bool {
        self.sharing_paused.load(Ordering::Acquire)
    }

    /// Cleanly disconnects all viewers with `4004`, restores native display mode, and triggers shutdown.
    pub fn request_shutdown(&self, reason: &str) {
        let targets: Vec<mpsc::UnboundedSender<SessionCommand>> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .map(|r| r.cmd_tx.clone())
            .collect();
        for tx in targets {
            let _ = tx.send(SessionCommand::Kick {
                code: close_code::RESTARTING,
                reason: reason.to_string(),
            });
        }
        self.display.lock().unwrap().restore_native();
        let _ = self.shutdown_tx.send(());
    }

    fn next_stream_id(&self) -> u16 {
        let id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        if id == 0 {
            self.next_stream_id.fetch_add(1, Ordering::Relaxed)
        } else {
            id
        }
    }

    fn schedule_restore_if_unwatched(self: &Arc<Self>, delay: Duration) {
        let any_watching = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .any(|s| s.summary.watching);
        if any_watching {
            return;
        }
        let gen = self.restore_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if hub.restore_gen.load(Ordering::Acquire) != gen {
                return;
            }
            let still_unwatched = !hub
                .sessions
                .lock()
                .unwrap()
                .values()
                .any(|s| s.summary.watching);
            if still_unwatched {
                hub.display.lock().unwrap().restore_native();
            }
        });
    }

    /// Handles one `/audio` WebSocket connection (`PROTOCOL.md` §12).
    pub async fn handle_audio_ws<S>(
        self: Arc<Self>,
        mut ws: WebSocketStream<S>,
        peer_ip: Option<IpAddr>,
        headers: HashMap<String, String>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (source, _) = self.resolve_source_and_user(peer_ip, &headers);
        let unauthed_guard = match self.try_acquire_unauthed(&source) {
            Ok(g) => g,
            Err(reason) => {
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::Library(close_code::BUSY),
                        reason: reason.into(),
                    }))
                    .await;
                return;
            }
        };

        // Expect {"t":"auth","token":"..."} within 5 s (handling Ping frames cleanly).
        let auth_deadline = tokio::time::Instant::now() + AUDIO_AUTH_TIMEOUT;
        let token = loop {
            let now = tokio::time::Instant::now();
            if now >= auth_deadline {
                break None;
            }
            match tokio::time::timeout(auth_deadline - now, ws.next()).await {
                Ok(Some(Ok(Message::Ping(p)))) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Ok(Some(Ok(Message::Text(txt)))) if txt.len() <= MAX_AUDIO_AUTH_TEXT => {
                    break serde_json::from_str::<Value>(&txt)
                        .ok()
                        .filter(|v| v.get("t").and_then(Value::as_str) == Some("auth"))
                        .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_string));
                }
                _ => break None,
            }
        };
        let Some(tok) = token else {
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Library(close_code::AUTH_FAILED),
                    reason: "bad audio token".into(),
                }))
                .await;
            return;
        };
        let Some((sub_id, _sid, mut rx)) = self.audio.subscribe_with_token(&tok) else {
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Library(close_code::AUTH_FAILED),
                    reason: "invalid audio token".into(),
                }))
                .await;
            return;
        };
        drop(unauthed_guard);

        if ws.send(Message::Text(r#"{"t":"ok"}"#.into())).await.is_err() {
            self.audio.unsubscribe(sub_id);
            return;
        }

        loop {
            tokio::select! {
                pkt = rx.recv() => {
                    let Some(bytes) = pkt else {
                        let _ = ws.close(Some(CloseFrame {
                            code: CloseCode::Library(close_code::KICKED),
                            reason: "session ended".into(),
                        })).await;
                        break;
                    };
                    if ws.send(Message::Binary(bytes.into())).await.is_err() {
                        break;
                    }
                }
                incoming = ws.next() => {
                    match incoming {
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
        self.audio.unsubscribe(sub_id);
    }

    /// Handles one `/ws` WebSocket session (`PROTOCOL.md` §§1–12).
    pub async fn handle_ws<S>(
        self: Arc<Self>,
        mut ws: WebSocketStream<S>,
        peer_ip: Option<IpAddr>,
        headers: HashMap<String, String>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (source, ts_user) = self.resolve_source_and_user(peer_ip, &headers);

        // Bound unauthenticated connections atomically (global + per source).
        let unauthed_guard = match self.try_acquire_unauthed(&source) {
            Ok(g) => g,
            Err(reason) => {
                if reason == "busy" {
                    let _ = ws
                        .send(Message::Text(
                            json!({"t":"denied","reason":"busy","retry":5})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::Library(close_code::BUSY),
                        reason: reason.into(),
                    }))
                    .await;
                return;
            }
        };

        // 1) Send `hello` with KDF salt/iter + 32-byte random nonce.
        let kdf = self.auth.lock().unwrap().kdf_params();
        let Some((salt_b64, iter)) = kdf else {
            let _ = ws
                .send(Message::Text(
                    json!({"t":"denied","reason":"no_password","retry":5})
                        .to_string()
                        .into(),
                ))
                .await;
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Library(close_code::AUTH_FAILED),
                    reason: "no password".into(),
                }))
                .await;
            return;
        };

        let nonce = random_bytes::<32>();
        let hello = json!({
            "t": "hello",
            "proto": 1,
            "app": "darpan",
            "ver": HOST_VERSION,
            "host": hostname(),
            "kdf": { "alg": "pbkdf2-sha256", "salt": salt_b64, "iter": iter },
            "nonce": B64.encode(nonce),
        });
        if ws.send(Message::Text(hello.to_string().into())).await.is_err() {
            return;
        }

        // 2) Wait up to 10 s for a valid `auth` message (ignore non-auth text messages per §2).
        let auth_deadline = tokio::time::Instant::now() + AUTH_TIMEOUT;
        let (client_desc, client_caps): (String, Vec<String>) = loop {
            let now = tokio::time::Instant::now();
            if now >= auth_deadline {
                self.limiter.lock().unwrap().failure(&source);
                let _ = ws
                    .close(Some(CloseFrame {
                        code: CloseCode::Library(close_code::AUTH_TIMEOUT),
                        reason: "auth timeout".into(),
                    }))
                    .await;
                return;
            }
            match tokio::time::timeout(auth_deadline - now, ws.next()).await {
                Err(_) => {
                    self.limiter.lock().unwrap().failure(&source);
                    let _ = ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Library(close_code::AUTH_TIMEOUT),
                            reason: "auth timeout".into(),
                        }))
                        .await;
                    return;
                }
                Ok(None) | Ok(Some(Err(_))) => return,
                Ok(Some(Ok(Message::Ping(p)))) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Ok(Some(Ok(Message::Close(_)))) => return,
                Ok(Some(Ok(Message::Binary(_)))) => {
                    let _ = ws
                        .close(Some(CloseFrame {
                            code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                            reason: "binary before auth".into(),
                        }))
                        .await;
                    return;
                }
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if txt.len() > MAX_UNAUTHED_TEXT {
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                                reason: "oversized".into(),
                            }))
                            .await;
                        return;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                                reason: "bad json".into(),
                            }))
                            .await;
                        return;
                    };
                    if v.get("t").and_then(Value::as_str) != Some("auth") {
                        continue;
                    }
                    let retry = self.limiter.lock().unwrap().retry_after(&source);
                    if retry > 0 {
                        let _ = ws
                            .send(Message::Text(
                                json!({"t":"denied","reason":"locked","retry":retry})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Library(close_code::AUTH_FAILED),
                                reason: "locked".into(),
                            }))
                            .await;
                        return;
                    }
                    let proof_b64 = v.get("proof").and_then(Value::as_str).unwrap_or("");
                    let ok = self.auth.lock().unwrap().verify(&nonce, proof_b64);
                    if !ok {
                        let retry = {
                            let mut rl = self.limiter.lock().unwrap();
                            rl.failure(&source);
                            rl.retry_after(&source)
                        };
                        let reason = if retry > 0 { "locked" } else { "password" };
                        let _ = ws
                            .send(Message::Text(
                                json!({"t":"denied","reason":reason,"retry":retry})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        let _ = ws
                            .close(Some(CloseFrame {
                                code: CloseCode::Library(close_code::AUTH_FAILED),
                                reason: reason.into(),
                            }))
                            .await;
                        return;
                    }
                    self.limiter.lock().unwrap().success(&source);
                    let desc = sanitize_header_text(
                        v.get("client").and_then(Value::as_str).unwrap_or("client"),
                        120,
                    );
                    let desc = if desc.is_empty() {
                        "client".to_string()
                    } else {
                        desc
                    };
                    let caps = v
                        .get("caps")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    break (desc, caps);
                }
                _ => {}
            }
        };

        drop(unauthed_guard);

        if self.is_sharing_paused() || self.sessions.lock().unwrap().len() >= MAX_SESSIONS {
            let _ = ws
                .send(Message::Text(
                    json!({"t":"denied","reason":"busy","retry":5}).to_string().into(),
                ))
                .await;
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Library(close_code::BUSY),
                    reason: "too many sessions".into(),
                }))
                .await;
            return;
        }

        let sid = crate::hex_encode(&random_bytes::<8>());
        let has_monitors_cap = client_caps.iter().any(|c| c == "monitors");

        // Multi-monitor default per PROTOCOL.md §2: updated clients start on primary when >1 monitor.
        let (mut selected_monitor, mut view_rect, modes_msg) = {
            let mut disp = self.display.lock().unwrap();
            disp.refresh();
            let mon_count = disp.monitors().len();
            let sel = if mon_count > 1 && !has_monitors_cap {
                "all".to_string()
            } else {
                disp.primary_name()
            };
            let (canon, rect) = disp.resolve_selection(&sel);
            let m = disp.modes_message(&canon);
            (canon, rect, m)
        };

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
        {
            self.sessions.lock().unwrap().insert(
                sid.clone(),
                RegisteredSession {
                    summary: SessionSummary {
                        sid: sid.clone(),
                        client: client_desc.clone(),
                        source: source.clone(),
                        user: ts_user.clone(),
                        since: unix_secs(),
                        watching: false,
                        fps: 0,
                        kbps: 0,
                    },
                    cmd_tx,
                },
            );
        }
        self.clipboard.retain();
        self.notify_ctl();

        // 3) Send `ok`, `modes`, and initial `clip` snapshot.
        let ok_msg = json!({
            "t": "ok",
            "sid": sid,
            "screen": { "w": view_rect.w.max(1), "h": view_rect.h.max(1) },
            "codecs": ["h264"],
            "caps": ["clip", "files", "text", "cursor", "res", "fs", "audio"],
            "url": self.serve_url(),
            "enc": "mf",
            "gpu": self.gpu_name,
        });
        if ws.send(Message::Text(ok_msg.to_string().into())).await.is_err()
            || ws
                .send(Message::Text(modes_msg.to_string().into()))
                .await
                .is_err()
        {
            self.cleanup_session(&sid);
            return;
        }
        let init_clip = self.clipboard.current_snapshot();
        let _ = ws
            .send(Message::Text(
                json!({ "t": "clip", "text": init_clip }).to_string().into(),
            ))
            .await;

        self.log(&format!("session {sid}: connected"));

        // Split WebSocket into an independent prioritized writer task + reader loop so TCP/Tailscale
        // video write backpressure can NEVER starve inbound `ping`, `ack`, `kf`, or mouse/keyboard input.
        let (mut ws_sink, mut ws_stream) = ws.split();
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Message>(64);
        let (video_tx, mut video_rx) = mpsc::channel::<Message>(4);
        let mut writer_task = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    m = ctrl_rx.recv() => match m {
                        Some(m) => m,
                        None => break,
                    },
                    v = video_rx.recv() => match v {
                        Some(m) => m,
                        None => break,
                    },
                };
                let is_close = matches!(msg, Message::Close(_));
                if ws_sink.send(msg).await.is_err() || is_close {
                    break;
                }
            }
        });

        // Session-local runtime state
        let mut clip_rx = self.clipboard.subscribe();
        let mut input_state = SessionInputState::new();
        let cursor_cache = Arc::new(Mutex::new(CursorCache::new()));
        let mut streamer: Option<StreamPipeline> = None;
        let mut frame_rx: Option<mpsc::Receiver<StreamOutput>> = None;
        let mut watching = false;
        let mut worker_restarts: u32 = 0;
        let mut warm_stop_deadline: Option<tokio::time::Instant> = None;
        let mut restart_stream_deadline: Option<tokio::time::Instant> = None;
        let mut requested_fps: u32 = 60;
        let mut requested_bitrate: u32 = 0;
        let mut last_kf_sent: Option<Instant> = None;
        let mut pending_kf = false;
        let mut legacy_uploads: HashMap<u32, LegacyUpload> = HashMap::new();
        let mut sent_cursor_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        enum StreamPoll<'a> {
            Output(StreamOutput, mpsc::Permit<'a, Message>),
            WorkerExited,
            WriterClosed,
        }

        // Main session event loop (fair select; outbound TCP writes run in `writer_task`).
        loop {
            let warm_sleep = async {
                if let Some(dl) = warm_stop_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            let restart_sleep = async {
                if let Some(dl) = restart_stream_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            // Only pull from `frame_rx` once `video_tx` has a free slot so send backpressure
            // stays in the stream pipeline instead of blocking inbound reads/pings/input.
            let next_stream_out = async {
                if let Some(ref mut rx) = frame_rx {
                    let Ok(permit) = video_tx.reserve().await else {
                        return StreamPoll::WriterClosed;
                    };
                    match rx.recv().await {
                        Some(out) => StreamPoll::Output(out, permit),
                        None => StreamPoll::WorkerExited,
                    }
                } else {
                    std::future::pending::<StreamPoll<'_>>().await
                }
            };

            tokio::select! {
                _ = ctrl_tx.closed() => break,

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(SessionCommand::SendText(t)) => {
                            if !send_ctrl(&ctrl_tx, Message::Text(t.into())).await {
                                break;
                            }
                        }
                        Some(SessionCommand::Kick { code, reason }) => {
                            let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"bye","reason":reason}).to_string().into())).await;
                            let _ = send_ctrl(&ctrl_tx, Message::Close(Some(CloseFrame {
                                code: CloseCode::Library(code),
                                reason: reason.into(),
                            }))).await;
                            break;
                        }
                        None => break,
                    }
                }

                _ = warm_sleep => {
                    warm_stop_deadline = None;
                    stop_stream(&mut streamer, &mut frame_rx).await;
                }

                _ = restart_sleep => {
                    restart_stream_deadline = None;
                    if watching && streamer.is_none() {
                        let (_, rect) = self.display.lock().unwrap().resolve_selection(&selected_monitor);
                        view_rect = rect;
                        let new_id = self.next_stream_id();
                        self.log(&format!("session {sid}: respawning stream worker (stream_id={new_id})"));
                        let (pipe, rx) = StreamPipeline::spawn(
                            Arc::clone(&self),
                            new_id,
                            selected_monitor.clone(),
                            view_rect,
                            requested_fps,
                            requested_bitrate,
                            Arc::clone(&cursor_cache),
                        );
                        streamer = Some(pipe);
                        frame_rx = Some(rx);
                    }
                }

                polled = next_stream_out => {
                    match polled {
                        StreamPoll::WriterClosed => break,
                        StreamPoll::Output(StreamOutput::StreamHeader(hdr_json), permit) => {
                            drop(permit);
                            if !send_ctrl(&ctrl_tx, Message::Text(hdr_json.into())).await {
                                break;
                            }
                        }
                        StreamPoll::Output(StreamOutput::VideoFrame(bytes), permit) => {
                            worker_restarts = 0;
                            permit.send(Message::Binary(bytes.into()));
                        }
                        StreamPoll::Output(StreamOutput::GeometryChanged { rect, modes_json }, permit) => {
                            drop(permit);
                            view_rect = rect;
                            let screen_m = json!({
                                "t": "screen",
                                "w": view_rect.w.max(1),
                                "h": view_rect.h.max(1),
                            });
                            if !send_ctrl(&ctrl_tx, Message::Text(screen_m.to_string().into())).await
                                || !send_ctrl(&ctrl_tx, Message::Text(modes_json.into())).await
                            {
                                break;
                            }
                        }
                        StreamPoll::Output(StreamOutput::Cursor(cur), permit) => {
                            drop(permit);
                            match cur {
                                CursorUpdate::Hidden => {
                                    if !try_send_ctrl_best_effort(
                                        &ctrl_tx,
                                        Message::Text(json!({"t":"cur","id":0}).to_string().into()),
                                    ) {
                                        break;
                                    }
                                }
                                CursorUpdate::Cached { id } => {
                                    if sent_cursor_ids.contains(&id)
                                        && !try_send_ctrl_best_effort(
                                            &ctrl_tx,
                                            Message::Text(
                                                json!({"t":"cur","id":id}).to_string().into(),
                                            ),
                                        )
                                    {
                                        break;
                                    }
                                }
                                CursorUpdate::Shape { id, w, h, hx, hy, png_b64 } => {
                                    if !sent_cursor_ids.contains(&id) {
                                        // Reliably enqueue full cursor PNG definitions before recording `id`
                                        // so a dropped message can never leave future cached refs undefined.
                                        let m = json!({"t":"cur","id":id,"w":w,"h":h,"hx":hx,"hy":hy,"png":png_b64});
                                        if !send_ctrl(&ctrl_tx, Message::Text(m.to_string().into())).await {
                                            break;
                                        }
                                        sent_cursor_ids.insert(id);
                                    } else if !try_send_ctrl_best_effort(
                                        &ctrl_tx,
                                        Message::Text(json!({"t":"cur","id":id}).to_string().into()),
                                    ) {
                                        break;
                                    }
                                }
                            }
                        }
                        StreamPoll::Output(StreamOutput::Notice { level, text }, permit) => {
                            drop(permit);
                            if !send_ctrl(&ctrl_tx, Message::Text(json!({"t":"notice","level":level,"text":text}).to_string().into())).await {
                                break;
                            }
                        }
                        StreamPoll::Output(StreamOutput::EncoderApi(api), permit) => {
                            drop(permit);
                            *self.enc_label.lock().unwrap() = api.to_string();
                        }
                        StreamPoll::WorkerExited => {
                            // Stream worker exited unexpectedly; release its handle and auto-restart while watching.
                            stop_stream(&mut streamer, &mut frame_rx).await;
                            if watching {
                                worker_restarts = worker_restarts.saturating_add(1);
                                if worker_restarts <= 5 {
                                    let delay_ms = 250u64 << (worker_restarts - 1).min(3);
                                    self.log(&format!(
                                        "session {sid}: stream worker exited unexpectedly; restarting in {delay_ms} ms (attempt {worker_restarts}/5)"
                                    ));
                                    restart_stream_deadline =
                                        Some(tokio::time::Instant::now() + Duration::from_millis(delay_ms));
                                } else {
                                    self.log(&format!(
                                        "session {sid}: stream worker exited repeatedly; notifying viewer"
                                    ));
                                    let _ = send_ctrl(
                                        &ctrl_tx,
                                        Message::Text(
                                            json!({
                                                "t": "notice",
                                                "level": "error",
                                                "text": "Video stream stopped unexpectedly — reconnect to retry"
                                            })
                                            .to_string()
                                            .into(),
                                        ),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }

                clip = clip_rx.recv() => {
                    if let Ok(ev) = clip {
                        if ev.origin_sid.as_deref() != Some(sid.as_str()) {
                            if !try_send_ctrl_best_effort(&ctrl_tx, Message::Text(json!({"t":"clip","text":ev.text}).to_string().into())) {
                                break;
                            }
                        }
                    }
                }

                _ = stats_tick.tick() => {
                    if let Some(ref s) = streamer {
                        if s.is_active() {
                            if pending_kf && last_kf_sent.is_none_or(|t| t.elapsed() >= KF_MIN_INTERVAL) {
                                pending_kf = false;
                                last_kf_sent = Some(Instant::now());
                                s.request_keyframe();
                            }
                            if let Some((stats_json, fps, kbps)) = s.tick_stats() {
                                if let Some(reg) = self.sessions.lock().unwrap().get_mut(&sid) {
                                    reg.summary.fps = fps;
                                    reg.summary.kbps = kbps;
                                }
                                if !try_send_ctrl_best_effort(&ctrl_tx, Message::Text(stats_json.into())) {
                                    break;
                                }
                            }
                        }
                    }
                }

                incoming = ws_stream.next() => {
                    match incoming {
                        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                        Some(Ok(Message::Ping(p))) => {
                            if !send_ctrl(&ctrl_tx, Message::Pong(p)).await {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Binary(bin))) => {
                            if bin.len() > MAX_BINARY_MESSAGE {
                                let _ = send_ctrl(&ctrl_tx, Message::Close(Some(CloseFrame {
                                    code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                                    reason: "oversized binary".into(),
                                }))).await;
                                break;
                            }
                            if let Some((fid, data)) = FileChunk::parse(&bin) {
                                if let Some(up) = legacy_uploads.get_mut(&fid) {
                                    match up.write_chunk(data) {
                                        Err(e) => {
                                            let _ = legacy_uploads.remove(&fid);
                                            if !send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":e.to_string()}).to_string().into())).await {
                                                break;
                                            }
                                        }
                                        Ok(()) => {
                                            let received = up.received;
                                            if !send_ctrl(&ctrl_tx, Message::Text(json!({"t":"fack","id":fid,"n":received}).to_string().into())).await {
                                                break;
                                            }
                                            if up.received == up.size {
                                                let up = legacy_uploads.remove(&fid).unwrap();
                                                match up.finish(self.fs.backend()) {
                                                    Ok(final_path) => {
                                                        if !send_ctrl(&ctrl_tx, Message::Text(json!({"t":"fdone","id":fid,"path":final_path}).to_string().into())).await {
                                                            break;
                                                        }
                                                    }
                                                    Err(e) => {
                                                        if !send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":e}).to_string().into())).await {
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Text(txt))) => {
                            if txt.len() > MAX_TEXT_MESSAGE {
                                let _ = send_ctrl(&ctrl_tx, Message::Close(Some(CloseFrame {
                                    code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                                    reason: "oversized text".into(),
                                }))).await;
                                break;
                            }
                            let Ok(v) = serde_json::from_str::<Value>(&txt) else {
                                continue;
                            };
                            let Some(t) = v.get("t").and_then(Value::as_str) else {
                                continue;
                            };
                            match t {
                                "ping" => {
                                    let c = v.get("c").cloned().unwrap_or(json!(0));
                                    let pong = json!({ "t": "pong", "c": c, "s": now_us() });
                                    if !send_ctrl(&ctrl_tx, Message::Text(pong.to_string().into())).await {
                                        break;
                                    }
                                }
                                "start" => {
                                    crate::service::pulse_display_wake();
                                    warm_stop_deadline = None;
                                    restart_stream_deadline = None;
                                    watching = true;
                                    worker_restarts = 0;
                                    self.restore_gen.fetch_add(1, Ordering::AcqRel);
                                    requested_fps = v.get("fps").and_then(Value::as_u64).unwrap_or(60).clamp(1, 120) as u32;
                                    requested_bitrate = v.get("bitrate").and_then(Value::as_u64).unwrap_or(0) as u32;
                                    if let Some(reg) = self.sessions.lock().unwrap().get_mut(&sid) {
                                        reg.summary.watching = true;
                                    }
                                    self.notify_ctl();
                                    if let Some(ref s) = streamer {
                                        let new_id = self.next_stream_id();
                                        s.resume(new_id, requested_fps, requested_bitrate);
                                    } else {
                                        let new_id = self.next_stream_id();
                                        let (pipe, rx) = StreamPipeline::spawn(
                                            Arc::clone(&self),
                                            new_id,
                                            selected_monitor.clone(),
                                            view_rect,
                                            requested_fps,
                                            requested_bitrate,
                                            Arc::clone(&cursor_cache),
                                        );
                                        streamer = Some(pipe);
                                        frame_rx = Some(rx);
                                    }
                                }
                                "stop" => {
                                    watching = false;
                                    restart_stream_deadline = None;
                                    if let Some(ref s) = streamer {
                                        s.pause();
                                    }
                                    if let Some(reg) = self.sessions.lock().unwrap().get_mut(&sid) {
                                        reg.summary.watching = false;
                                        reg.summary.fps = 0;
                                        reg.summary.kbps = 0;
                                    }
                                    self.notify_ctl();
                                    warm_stop_deadline = Some(tokio::time::Instant::now() + WARM_HOLD);
                                    self.schedule_restore_if_unwatched(RESTORE_AFTER_STOP);
                                }
                                "cfg" => {
                                    if let Some(f) = v.get("fps").and_then(Value::as_u64) {
                                        requested_fps = f.clamp(1, 120) as u32;
                                    }
                                    if let Some(b) = v.get("bitrate").and_then(Value::as_u64) {
                                        requested_bitrate = b as u32;
                                    }
                                    if let Some(ref s) = streamer {
                                        s.update_cfg(requested_fps, requested_bitrate);
                                    }
                                }
                                "kf" => {
                                    if let Some(ref s) = streamer {
                                        if last_kf_sent.is_none_or(|t| t.elapsed() >= KF_MIN_INTERVAL) {
                                            last_kf_sent = Some(Instant::now());
                                            pending_kf = false;
                                            s.request_keyframe();
                                        } else {
                                            pending_kf = true;
                                        }
                                    }
                                }
                                "ack" => {
                                    if let (Some(id), Some(n)) = (
                                        v.get("id").and_then(Value::as_u64),
                                        v.get("n").and_then(Value::as_u64),
                                    ) {
                                        if let Some(ref s) = streamer {
                                            s.on_ack(id as u16, n as u32);
                                        }
                                    }
                                }
                                "mm" => {
                                    if let (Some(x), Some(y)) = (
                                        v.get("x").and_then(Value::as_i64),
                                        v.get("y").and_then(Value::as_i64),
                                    ) {
                                        input_state.mouse_move(
                                            x as i32,
                                            y as i32,
                                            view_rect.w.max(1) as u32,
                                            view_rect.h.max(1) as u32,
                                            view_rect,
                                        );
                                        maybe_send_uipi_notice(&mut input_state, &ctrl_tx);
                                    }
                                }
                                "mb" => {
                                    if let (Some(b), Some(d)) = (
                                        v.get("b").and_then(Value::as_u64),
                                        v.get("d").and_then(Value::as_bool),
                                    ) {
                                        let pos = match (
                                            v.get("x").and_then(Value::as_i64),
                                            v.get("y").and_then(Value::as_i64),
                                        ) {
                                            (Some(x), Some(y)) => Some((x as i32, y as i32)),
                                            _ => None,
                                        };
                                        input_state.mouse_button(
                                            b as u8,
                                            d,
                                            pos,
                                            view_rect.w.max(1) as u32,
                                            view_rect.h.max(1) as u32,
                                            view_rect,
                                        );
                                        maybe_send_uipi_notice(&mut input_state, &ctrl_tx);
                                    }
                                }
                                "wh" => {
                                    let dx = v.get("dx").and_then(Value::as_i64).unwrap_or(0) as i32;
                                    let dy = v.get("dy").and_then(Value::as_i64).unwrap_or(0) as i32;
                                    input_state.wheel(dx, dy);
                                    maybe_send_uipi_notice(&mut input_state, &ctrl_tx);
                                }
                                "key" => {
                                    if let (Some(c), Some(d)) = (
                                        v.get("c").and_then(Value::as_str),
                                        v.get("d").and_then(Value::as_bool),
                                    ) {
                                        input_state.key(c, d);
                                        maybe_send_uipi_notice(&mut input_state, &ctrl_tx);
                                    }
                                }
                                "rel" => input_state.release_all(),
                                "txt" => {
                                    if let Some(s) = v.get("s").and_then(Value::as_str) {
                                        input_state.text(s);
                                        maybe_send_uipi_notice(&mut input_state, &ctrl_tx);
                                    }
                                }
                                "clip" => {
                                    if let Some(text) = v.get("text").and_then(Value::as_str) {
                                        self.clipboard.set_from_client(&sid, text);
                                    }
                                }
                                "fs" => {
                                    let reply = self.fs.hello(&sid);
                                    if !send_ctrl(&ctrl_tx, Message::Text(reply.to_string().into())).await {
                                        break;
                                    }
                                }
                                "audio" => {
                                    if v.get("on").and_then(Value::as_bool) == Some(true) {
                                        let reply = self.audio.issue_token(&sid);
                                        if !send_ctrl(&ctrl_tx, Message::Text(reply.to_string().into())).await {
                                            break;
                                        }
                                    } else {
                                        self.audio.forget_session(&sid);
                                    }
                                }
                                "modes" => {
                                    let msg = {
                                        let mut disp = self.display.lock().unwrap();
                                        disp.refresh();
                                        disp.modes_message(&selected_monitor)
                                    };
                                    if !send_ctrl(&ctrl_tx, Message::Text(msg.to_string().into())).await {
                                        break;
                                    }
                                }
                                "monitor" => {
                                    if let Some(name) = v.get("name").and_then(Value::as_str) {
                                        let (canon, rect, modes_m) = {
                                            let mut disp = self.display.lock().unwrap();
                                            disp.refresh();
                                            let (c, r) = disp.resolve_selection(name);
                                            let m = disp.modes_message(&c);
                                            (c, r, m)
                                        };
                                        selected_monitor = canon.clone();
                                        view_rect = rect;
                                        let screen_m = json!({
                                            "t": "screen",
                                            "w": view_rect.w.max(1),
                                            "h": view_rect.h.max(1),
                                        });
                                        if !send_ctrl(&ctrl_tx, Message::Text(screen_m.to_string().into())).await
                                            || !send_ctrl(&ctrl_tx, Message::Text(modes_m.to_string().into())).await
                                        {
                                            break;
                                        }
                                        let was_active = watching || streamer.as_ref().is_some_and(|s| s.is_active());
                                        restart_stream_deadline = None;
                                        stop_stream(&mut streamer, &mut frame_rx).await;
                                        if was_active {
                                            worker_restarts = 0;
                                            let new_id = self.next_stream_id();
                                            let (pipe, rx) = StreamPipeline::spawn(
                                                Arc::clone(&self),
                                                new_id,
                                                selected_monitor.clone(),
                                                view_rect,
                                                requested_fps,
                                                requested_bitrate,
                                                Arc::clone(&cursor_cache),
                                            );
                                            streamer = Some(pipe);
                                            frame_rx = Some(rx);
                                        }
                                    }
                                }
                                "res" => {
                                    let changed = if v.get("native").and_then(Value::as_bool) == Some(true) {
                                        self.display.lock().unwrap().restore_native()
                                    } else if let (Some(w), Some(h)) = (
                                        v.get("w").and_then(Value::as_u64),
                                        v.get("h").and_then(Value::as_u64),
                                    ) {
                                        let set_res = {
                                            let mut disp = self.display.lock().unwrap();
                                            disp.set_mode(&selected_monitor, w as u32, h as u32)
                                        };
                                        match set_res {
                                            Ok(ok) => ok,
                                            Err(e) => {
                                                let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"notice","level":"warn","text":e}).to_string().into())).await;
                                                false
                                            }
                                        }
                                    } else {
                                        false
                                    };
                                    if changed {
                                        let (rect, modes_m) = {
                                            let disp = self.display.lock().unwrap();
                                            let (_, r) = disp.resolve_selection(&selected_monitor);
                                            (r, disp.modes_message(&selected_monitor))
                                        };
                                        view_rect = rect;
                                        if !send_ctrl(&ctrl_tx, Message::Text(json!({"t":"screen","w":view_rect.w.max(1),"h":view_rect.h.max(1)}).to_string().into())).await
                                            || !send_ctrl(&ctrl_tx, Message::Text(modes_m.to_string().into())).await
                                        {
                                            break;
                                        }
                                        let was_active = watching || streamer.as_ref().is_some_and(|s| s.is_active());
                                        restart_stream_deadline = None;
                                        stop_stream(&mut streamer, &mut frame_rx).await;
                                        if was_active {
                                            worker_restarts = 0;
                                            let new_id = self.next_stream_id();
                                            let (pipe, rx) = StreamPipeline::spawn(
                                                Arc::clone(&self),
                                                new_id,
                                                selected_monitor.clone(),
                                                view_rect,
                                                requested_fps,
                                                requested_bitrate,
                                                Arc::clone(&cursor_cache),
                                            );
                                            streamer = Some(pipe);
                                            frame_rx = Some(rx);
                                        }
                                    }
                                }
                                "fput" => {
                                    if let (Some(id), Some(name), Some(size)) = (
                                        v.get("id").and_then(Value::as_u64),
                                        v.get("name").and_then(Value::as_str),
                                        v.get("size").and_then(Value::as_u64),
                                    ) {
                                        let fid = id as u32;
                                        if legacy_uploads.contains_key(&fid) {
                                            let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":"duplicate upload id"}).to_string().into())).await;
                                        } else if legacy_uploads.len() >= MAX_LEGACY_UPLOADS {
                                            let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":"too many concurrent uploads"}).to_string().into())).await;
                                        } else if size > MAX_LEGACY_UPLOAD_SIZE {
                                            let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":"file too large"}).to_string().into())).await;
                                        } else {
                                            match LegacyUpload::start(self.fs.backend(), name, size) {
                                                Ok(up) => {
                                                    let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"fok","id":fid}).to_string().into())).await;
                                                    if size == 0 {
                                                        match up.finish(self.fs.backend()) {
                                                            Ok(final_path) => {
                                                                let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"fdone","id":fid,"path":final_path}).to_string().into())).await;
                                                            }
                                                            Err(e) => {
                                                                let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":e}).to_string().into())).await;
                                                            }
                                                        }
                                                    } else {
                                                        legacy_uploads.insert(fid, up);
                                                    }
                                                }
                                                Err(e) => {
                                                    let _ = send_ctrl(&ctrl_tx, Message::Text(json!({"t":"ferr","id":fid,"e":e}).to_string().into())).await;
                                                }
                                            }
                                        }
                                    }
                                }
                                "fabort" => {
                                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                                        let _ = legacy_uploads.remove(&(id as u32));
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        // Session teardown: release held input immediately, flush close frame (aborting wedged
        // writer on timeout), stop capture/encode asynchronously, clean up temp uploads.
        input_state.release_all();
        drop(ctrl_tx);
        drop(video_tx);
        if tokio::time::timeout(Duration::from_secs(1), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
            let _ = writer_task.await;
        }
        stop_stream(&mut streamer, &mut frame_rx).await;
        legacy_uploads.clear();
        self.log(&format!("session {sid}: disconnected"));
        self.cleanup_session(&sid);
        self.schedule_restore_if_unwatched(RESTORE_AFTER_DISCONNECT);
    }

    fn cleanup_session(&self, sid: &str) {
        self.sessions.lock().unwrap().remove(sid);
        self.fs.forget(sid);
        self.audio.forget_session(sid);
        self.clipboard.release();
        self.notify_ctl();
    }
}

fn sanitize_header_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

async fn send_ctrl(tx: &mpsc::Sender<Message>, msg: Message) -> bool {
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(m)) => matches!(
            tokio::time::timeout(Duration::from_secs(2), tx.send(m)).await,
            Ok(Ok(()))
        ),
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

fn try_send_ctrl_best_effort(tx: &mpsc::Sender<Message>, msg: Message) -> bool {
    match tx.try_send(msg) {
        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

async fn stop_stream(
    streamer: &mut Option<StreamPipeline>,
    frame_rx: &mut Option<mpsc::Receiver<StreamOutput>>,
) {
    // Drop the receiver FIRST so any worker blocked on `tx.blocking_send` wakes up with `Err`.
    drop(frame_rx.take());
    if let Some(s) = streamer.take() {
        s.stop_async().await;
    }
}

struct UnauthedGuard {
    hub: Arc<HostHub>,
    source: String,
    active: bool,
}

impl Drop for UnauthedGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut counts = self.hub.unauthed.lock().unwrap();
        counts.total = counts.total.saturating_sub(1);
        if let Some(c) = counts.per_source.get_mut(&self.source) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                counts.per_source.remove(&self.source);
            }
        }
    }
}

struct LegacyUpload {
    name: String,
    size: u64,
    received: u64,
    tmp_path: PathBuf,
    file: Option<File>,
    finished: bool,
}

impl LegacyUpload {
    fn start(backend: &FsBackend, raw_name: &str, size: u64) -> Result<Self, String> {
        let (inbox_dir, _) = backend
            .inbox_os_path()
            .map_err(|e| format!("inbox unavailable: {}", e.code))?;
        let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
            .map_err(|()| "console user session unavailable".to_string())?;
        let name = sanitize_fput_name(raw_name);
        let tmp_path = inbox_dir.join(format!(
            ".darpan-upload-{}.part",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| format!("create temp file: {e}"))?;
        Ok(Self {
            name,
            size,
            received: 0,
            tmp_path,
            file: Some(file),
            finished: false,
        })
    }

    fn write_chunk(&mut self, data: &[u8]) -> std::io::Result<()> {
        let next = self
            .received
            .checked_add(data.len() as u64)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "upload size overflow"))?;
        if next > self.size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "upload size exceeded",
            ));
        }
        if let Some(ref mut f) = self.file {
            f.write_all(data)?;
            self.received = next;
        }
        Ok(())
    }

    fn finish(mut self, backend: &FsBackend) -> Result<String, String> {
        drop(self.file.take());
        let res = place_legacy_fput(backend, &self.tmp_path, &self.name);
        if res.is_ok() {
            self.finished = true;
        }
        res
    }
}

impl Drop for LegacyUpload {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.finished {
            if let Ok(_imp) = crate::service::ConsoleUserImpersonationGuard::enter_if_system() {
                let _ = fs::remove_file(&self.tmp_path);
            }
        }
    }
}

fn maybe_send_uipi_notice(input_state: &mut SessionInputState, ctrl_tx: &mpsc::Sender<Message>) {
    if input_state.take_uipi_warning() {
        let _ = try_send_ctrl_best_effort(
            ctrl_tx,
            Message::Text(
                json!({
                    "t": "notice",
                    "level": "warn",
                    "text": "Admin window active — open Darpan Host on Windows and click 'Enable Admin & UAC' to control Admin & UAC prompts."
                })
                .to_string()
                .into(),
            ),
        );
    }
}

// ========================================================================= Streaming Worker

enum StreamOutput {
    StreamHeader(String),
    VideoFrame(Vec<u8>),
    GeometryChanged { rect: Rect, modes_json: String },
    Cursor(CursorUpdate),
    Notice { level: &'static str, text: String },
    EncoderApi(&'static str),
}

struct StreamShared {
    active: bool,
    stopped: bool,
    stream_id: u16,
    seq: u32,
    fps: u32,
    /// Monotonic keyframe request generation; cleared only once an IDR AU is actually emitted.
    kf_req_gen: u64,
    kf_done_gen: u64,
    /// The stream ID whose `{"t":"stream", ...}` header has been announced (prevents an in-flight
    /// frame from a superseded stream ID from suppressing announcement of a newly resumed stream).
    announced_stream_id: Option<u16>,
    /// Unacked `(stream_id, seq) -> (sent_time_s, bytes)` for credit window & RTT measurement.
    in_flight: HashMap<(u16, u32), (f64, usize)>,
    rate: RateControl,
    bitrate_dirty: Option<u32>,
    frames_in_sec: u32,
    bytes_in_sec: u64,
    last_enc_ms: f64,
    last_cap_ms: f64,
}

struct StreamPipeline {
    shared: Arc<(Mutex<StreamShared>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl StreamPipeline {
    fn spawn(
        hub: Arc<HostHub>,
        stream_id: u16,
        monitor_name: String,
        rect: Rect,
        fps: u32,
        bitrate_kbps: u32,
        cursors: Arc<Mutex<CursorCache>>,
    ) -> (Self, mpsc::Receiver<StreamOutput>) {
        let (tx, rx) = mpsc::channel(16);
        let (start_br, cap_br) = if bitrate_kbps == 0 {
            (12_000, 50_000)
        } else {
            let c = bitrate_kbps.clamp(500, 200_000);
            (c, c)
        };
        let shared = Arc::new((
            Mutex::new(StreamShared {
                active: true,
                stopped: false,
                stream_id,
                seq: 0,
                fps: fps.clamp(1, 120),
                kf_req_gen: 1,
                kf_done_gen: 0,
                announced_stream_id: None,
                in_flight: HashMap::new(),
                rate: RateControl::new(start_br, cap_br, fps),
                bitrate_dirty: None,
                frames_in_sec: 0,
                bytes_in_sec: 0,
                last_enc_ms: 0.0,
                last_cap_ms: 0.0,
            }),
            Condvar::new(),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let shared_w = Arc::clone(&shared);
        let stop_w = Arc::clone(&stop_flag);
        let join = std::thread::Builder::new()
            .name("darpan-stream".into())
            .spawn(move || {
                run_stream_worker(hub, shared_w, stop_w, monitor_name, rect, cursors, tx);
            })
            .ok();

        (
            Self {
                shared,
                stop_flag,
                join,
            },
            rx,
        )
    }

    fn is_active(&self) -> bool {
        self.shared.0.lock().unwrap().active
    }

    fn pause(&self) {
        let mut st = self.shared.0.lock().unwrap();
        st.active = false;
        self.shared.1.notify_all();
    }

    fn resume(&self, new_stream_id: u16, fps: u32, bitrate_kbps: u32) {
        let mut st = self.shared.0.lock().unwrap();
        st.active = true;
        st.stream_id = new_stream_id;
        st.seq = 0;
        st.fps = fps.clamp(1, 120);
        st.kf_req_gen = st.kf_req_gen.saturating_add(1);
        st.announced_stream_id = None;
        st.in_flight.clear();
        let (start_br, cap_br) = if bitrate_kbps == 0 {
            (12_000, 50_000)
        } else {
            let c = bitrate_kbps.clamp(500, 200_000);
            (c, c)
        };
        st.rate = RateControl::new(start_br, cap_br, st.fps);
        st.bitrate_dirty = Some(st.rate.kbps);
        self.shared.1.notify_all();
    }

    fn update_cfg(&self, fps: u32, bitrate_kbps: u32) {
        let mut st = self.shared.0.lock().unwrap();
        st.fps = fps.clamp(1, 120);
        st.rate.fps = st.fps;
        if bitrate_kbps == 0 {
            st.rate.cap = 50_000;
            st.rate.floor = 1500.min(st.rate.cap);
            st.rate.kbps = st.rate.kbps.clamp(st.rate.floor, st.rate.cap);
            st.bitrate_dirty = Some(st.rate.kbps);
        } else {
            let c = bitrate_kbps.clamp(500, 200_000);
            st.rate.cap = c;
            st.rate.floor = 1500.min(c);
            st.rate.kbps = c;
            st.bitrate_dirty = Some(c);
        }
        self.shared.1.notify_all();
    }

    fn request_keyframe(&self) {
        let mut st = self.shared.0.lock().unwrap();
        st.kf_req_gen = st.kf_req_gen.saturating_add(1);
        self.shared.1.notify_all();
    }

    fn on_ack(&self, id: u16, seq: u32) {
        let now = now_s();
        let mut st = self.shared.0.lock().unwrap();
        if let Some((sent_t, sz)) = st.in_flight.remove(&(id, seq)) {
            let rtt = (now - sent_t).max(0.0005);
            st.rate.on_ack(now, rtt, sz);
        }
        // Prune stale stream IDs AND any older sequence numbers (<= seq mod 2^32) for `id`
        // so a skipped/coalesced ack never leaks credit slots.
        let cur = st.stream_id;
        st.in_flight.retain(|&(sid, s), _| {
            if sid != cur {
                return false;
            }
            if sid == id {
                seq.wrapping_sub(s) >= 0x8000_0000
            } else {
                true
            }
        });
        self.shared.1.notify_all();
    }

    fn tick_stats(&self) -> Option<(String, u32, u32)> {
        let now = now_s();
        let mut st = self.shared.0.lock().unwrap();
        if let Some(new_br) = st.rate.tick(now) {
            st.bitrate_dirty = Some(new_br);
        }
        let fps = st.frames_in_sec;
        let kbps = ((st.bytes_in_sec * 8) / 1000) as u32;
        st.frames_in_sec = 0;
        st.bytes_in_sec = 0;
        let win = st.rate.window();
        let rtt_ms = st.rate.min_rtt.unwrap_or(0.0) * 1000.0;
        let q_ms = st.rate.q * 1000.0;
        let msg = json!({
            "t": "stats",
            "fps": fps,
            "kbps": kbps,
            "enc_ms": (st.last_enc_ms * 10.0).round() / 10.0,
            "cap_ms": (st.last_cap_ms * 10.0).round() / 10.0,
            "br": st.rate.kbps,
            "win": win,
            "rtt": (rtt_ms * 10.0).round() / 10.0,
            "q": (q_ms * 10.0).round() / 10.0,
        })
        .to_string();
        Some((msg, fps, kbps))
    }

    async fn stop_async(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            let mut st = self.shared.0.lock().unwrap();
            st.stopped = true;
            st.active = false;
            self.shared.1.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = j.join();
            })
            .await;
        }
    }
}

impl Drop for StreamPipeline {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let mut st = self.shared.0.lock().unwrap();
        st.stopped = true;
        st.active = false;
        self.shared.1.notify_all();
    }
}

fn wait_interruptible(shared: &(Mutex<StreamShared>, Condvar), dur: Duration) -> bool {
    let (lock, cv) = shared;
    let st = lock.lock().unwrap();
    if st.stopped {
        return false;
    }
    let (guard, _) = cv.wait_timeout(st, dur).unwrap();
    !guard.stopped
}

struct CachedFrame {
    width: u32,
    height: u32,
    stride: usize,
    bgra: Vec<u8>,
}

fn open_and_log_encoder(
    hub: &HostHub,
    stop_flag: &Arc<AtomicBool>,
    w: u32,
    h: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<Box<dyn VideoEncoder>, crate::encode::EncodeError> {
    let (mut enc, hw_err) = open_video_encoder_with_diag(w, h, fps, bitrate_kbps, hub.cfg.synthetic)?;
    enc.set_stop_flag(Arc::clone(stop_flag));
    if let Some(reason) = hw_err {
        hub.log(&format!(
            "HW encoder init failed ({reason}); fell back to {}",
            enc.detail()
        ));
    } else {
        hub.log(&format!(
            "encoder opened: {} {w}x{h}@{fps}fps",
            enc.detail()
        ));
    }
    Ok(enc)
}

fn open_and_log_capture(
    hub: &HostHub,
    monitor_name: &str,
    rect: Rect,
    cursors: &Arc<Mutex<CursorCache>>,
) -> Result<Box<dyn CaptureSource>, CaptureError> {
    let (cap, dxgi_err) = open_capture_source_with_diag(
        monitor_name,
        rect,
        hub.cfg.synthetic,
        Arc::clone(cursors),
    )?;
    let (w, h) = cap.dimensions();
    if let Some(reason) = dxgi_err {
        hub.log(&format!(
            "capture opened: backend={} {w}x{h} (DXGI fallback: {reason})",
            cap.backend_name()
        ));
    } else {
        hub.log(&format!(
            "capture opened: backend={} {w}x{h}",
            cap.backend_name()
        ));
    }
    Ok(cap)
}

fn open_secure_desktop_capture(
    hub: &HostHub,
    monitor_name: &str,
    rect: Rect,
    cursors: &Arc<Mutex<CursorCache>>,
) -> Option<Box<dyn CaptureSource>> {
    #[cfg(windows)]
    {
        if !hub.cfg.synthetic && crate::service::is_running_as_system() {
            hub.log("capture opened: backend=winlogon (dedicated windowless secure-desktop thread)");
            return Some(Box::new(crate::capture::SecureDesktopCapture::start(
                monitor_name.to_string(),
                rect,
                Arc::clone(cursors),
            )));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (hub, monitor_name, rect, cursors);
    }
    None
}

fn run_stream_worker(
    hub: Arc<HostHub>,
    shared: Arc<(Mutex<StreamShared>, Condvar)>,
    stop_flag: Arc<AtomicBool>,
    monitor_name: String,
    initial_rect: Rect,
    cursors: Arc<Mutex<CursorCache>>,
    tx: mpsc::Sender<StreamOutput>,
) {
    let elevated_service = !hub.cfg.synthetic && crate::service::is_running_as_system();
    let mut on_secure_gdi = false;
    let mut cur_rect = initial_rect;
    let mut lock_notified = false;
    let mut capture: Option<Box<dyn CaptureSource>> = if elevated_service
        && crate::service::query_input_desktop() == crate::service::InputDesktop::Secure
    {
        on_secure_gdi = true;
        open_secure_desktop_capture(&hub, &monitor_name, cur_rect, &cursors)
    } else {
        match open_and_log_capture(&hub, &monitor_name, cur_rect, &cursors) {
            Ok(c) => Some(c),
            Err(CaptureError::AccessDenied | CaptureError::AccessLost) if elevated_service => {
                if crate::service::query_input_desktop() == crate::service::InputDesktop::Secure {
                    if let Some(sec) =
                        open_secure_desktop_capture(&hub, &monitor_name, cur_rect, &cursors)
                    {
                        on_secure_gdi = true;
                        Some(sec)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Err(CaptureError::SessionDisconnected) if elevated_service => None,
            Err(CaptureError::AccessDenied | CaptureError::SessionDisconnected) => {
                hub.log("capture initial open hit AccessDenied/SessionDisconnected; waiting for desktop");
                lock_notified = true;
                if tx
                    .blocking_send(StreamOutput::Notice {
                        level: "warn",
                        text: "Windows is on a lock screen or UAC prompt — unlock locally to resume"
                            .to_string(),
                    })
                    .is_err()
                {
                    return;
                }
                None
            }
            Err(CaptureError::AccessLost) => {
                hub.log("capture initial open hit AccessLost; retrying");
                None
            }
            Err(e) => {
                hub.log(&format!("capture initial open failed: {e}"));
                let _ = tx.blocking_send(StreamOutput::Notice {
                    level: "warn",
                    text: format!("Screen capture unavailable: {e}"),
                });
                return;
            }
        }
    };

    let (mut enc_w, mut enc_h) = capture
        .as_ref()
        .map(|c| c.dimensions())
        .unwrap_or((cur_rect.w.max(64) as u32, cur_rect.h.max(64) as u32));
    let (init_fps, init_br) = {
        let st = shared.0.lock().unwrap();
        (st.fps, st.rate.kbps)
    };
    let mut encoder = match open_and_log_encoder(&hub, &stop_flag, enc_w, enc_h, init_fps, init_br) {
        Ok(e) => e,
        Err(e) => {
            hub.log(&format!("encoder initial open failed: {e}"));
            let _ = tx.blocking_send(StreamOutput::Notice {
                level: "error",
                text: format!("Video encoder unavailable: {e}"),
            });
            return;
        }
    };
    if tx
        .blocking_send(StreamOutput::EncoderApi(encoder.api_name()))
        .is_err()
    {
        return;
    }

    let mut last_frame: Option<CachedFrame> = None;
    let mut last_encode_at: Option<Instant> = None;
    let mut empty_polls_without_frame: u32 = 0;
    let mut priming_retries: u32 = 0;
    let mut consecutive_empty_encodes: u32 = 0;
    let mut consecutive_enc_errors: u32 = 0;
    let mut lock_probe_ticks: u32 = 0;
    let mut last_desk_gen: u64 = 0;
    let mut last_desk_probe = Instant::now() - Duration::from_secs(1);
    let mut timer_guard: Option<crate::service::TimerResolutionGuard> = None;
    let mut wake_guard: Option<crate::service::DisplayWakeGuard> = None;

    loop {
        // Wait while paused, desktop-locked, FPS-paced, or credit window full (0% idle CPU!).
        let (mut stream_id, fps, cur_br, mut kf_gen, mut force_key, dirty_br) = {
            let (lock, cv) = &*shared;
            let mut st = lock.lock().unwrap();
            loop {
                if st.stopped {
                    return;
                }
                if !st.active {
                    timer_guard = None;
                    wake_guard = None;
                    if on_secure_gdi {
                        // Stop Winlogon capture thread while paused so idle warm-hold uses 0% CPU.
                        drop(st);
                        capture = None;
                        on_secure_gdi = false;
                        last_frame = None;
                        empty_polls_without_frame = 0;
                        st = lock.lock().unwrap();
                        continue;
                    }
                    st = cv.wait(st).unwrap();
                    continue;
                }
                if !elevated_service && hub.is_desktop_locked() {
                    timer_guard = None;
                    wake_guard = None;
                    let (guard, _) = cv.wait_timeout(st, Duration::from_millis(250)).unwrap();
                    st = guard;
                    lock_probe_ticks = lock_probe_ticks.wrapping_add(1);
                    if !hub.cfg.synthetic
                        && lock_probe_ticks % 2 == 0
                        && probe_input_desktop_accessible()
                    {
                        hub.log("desktop_locked cleared by periodic OpenInputDesktop probe");
                        hub.set_desktop_locked(false);
                    }
                    continue;
                }
                if timer_guard.is_none() {
                    timer_guard = Some(crate::service::TimerResolutionGuard::acquire());
                }
                if wake_guard.is_none() {
                    wake_guard = Some(crate::service::DisplayWakeGuard::acquire());
                }
                lock_probe_ticks = 0;
                let win = st.rate.window();
                if st.in_flight.len() >= win {
                    let now = now_s();
                    let oldest = st
                        .in_flight
                        .values()
                        .map(|&(t, _)| t)
                        .fold(f64::INFINITY, f64::min);
                    if now - oldest >= ACK_STALL_TIMEOUT_S {
                        // Watchdog recovery: prune stalled entries and force an IDR so a
                        // dropped/skipped ack can never permanently freeze video.
                        hub.log(&format!(
                            "ack stall watchdog triggered ({} frames in flight); pruning and forcing IDR",
                            st.in_flight.len()
                        ));
                        st.in_flight.retain(|_, &mut (t, _)| now - t < ACK_STALL_TIMEOUT_S);
                        st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                    } else {
                        let (guard, _) = cv.wait_timeout(st, Duration::from_millis(50)).unwrap();
                        st = guard;
                        continue;
                    }
                }
                let fk = st.kf_req_gen > st.kf_done_gen;
                if !fk && priming_retries == 0 {
                    if let Some(prev) = last_encode_at {
                        let min_interval = Duration::from_secs_f64(1.0 / st.fps.max(1) as f64);
                        let elapsed = prev.elapsed();
                        if elapsed < min_interval {
                            let (guard, _) = cv.wait_timeout(st, min_interval - elapsed).unwrap();
                            st = guard;
                            continue;
                        }
                    }
                }
                let br = st.bitrate_dirty.take();
                break (
                    st.stream_id,
                    st.fps,
                    st.rate.kbps,
                    st.kf_req_gen,
                    fk,
                    br,
                );
            }
        };

        if let Some(br) = dirty_br {
            encoder.set_bitrate(br);
        }

        if elevated_service {
            let cur_gen = crate::service::desktop_switch_gen();
            if on_secure_gdi
                || capture.is_none()
                || cur_gen != last_desk_gen
                || last_desk_probe.elapsed() >= Duration::from_millis(200)
            {
                last_desk_gen = cur_gen;
                last_desk_probe = Instant::now();
                let desk = crate::service::query_input_desktop();
                if desk == crate::service::InputDesktop::Secure && !on_secure_gdi {
                    // Switched to UAC / Lock / Sign-in Screen (`Winlogon`): drop DXGI and spawn
                    // our isolated windowless Winlogon capture thread (never calls
                    // SetThreadDesktop on this DXGI / Media Foundation encoder thread!).
                    crate::service::notify_desktop_switched();
                    hub.log("capture: switched to secure desktop (UAC/Lock Screen); starting windowless Winlogon capture");
                    capture = None;
                    if let Some(sec) =
                        open_secure_desktop_capture(&hub, &monitor_name, cur_rect, &cursors)
                    {
                        capture = Some(sec);
                        on_secure_gdi = true;
                        last_frame = None;
                        empty_polls_without_frame = 0;
                        lock_notified = false;
                        let mut st = shared.0.lock().unwrap();
                        st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                    }
                } else if on_secure_gdi && desk == crate::service::InputDesktop::Default {
                    // Returned from UAC/Lock Screen (`Winlogon`) to `Default` desktop: stop
                    // Winlogon capture thread and immediately upgrade back to zero-overhead DXGI.
                    crate::service::notify_desktop_switched();
                    hub.log("capture: returned from secure desktop; upgrading back to DXGI");
                    capture = None;
                    on_secure_gdi = false;
                    last_frame = None;
                    empty_polls_without_frame = 0;
                }
            }
        }

        // Reopen capture cleanly if it was dropped on AccessLost / AccessDenied / initial lock.
        if capture.is_none() {
            if elevated_service
                && crate::service::query_input_desktop() == crate::service::InputDesktop::Secure
            {
                if let Some(sec) =
                    open_secure_desktop_capture(&hub, &monitor_name, cur_rect, &cursors)
                {
                    capture = Some(sec);
                    on_secure_gdi = true;
                    last_frame = None;
                    empty_polls_without_frame = 0;
                    lock_notified = false;
                    let mut st = shared.0.lock().unwrap();
                    st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                    continue;
                }
            }
            let (new_rect, modes_msg) = {
                let mut disp = hub.display.lock().unwrap();
                disp.refresh();
                let (_, r) = disp.resolve_selection(&monitor_name);
                (r, disp.modes_message(&monitor_name))
            };
            match open_and_log_capture(&hub, &monitor_name, new_rect, &cursors) {
                Ok(reopened) => {
                    on_secure_gdi = false;
                    let (nw, nh) = reopened.dimensions();
                    capture = Some(reopened);
                    last_frame = None;
                    empty_polls_without_frame = 0;
                    priming_retries = 0;
                    lock_notified = false;
                    if (nw, nh) != (enc_w, enc_h) || new_rect != cur_rect {
                        cur_rect = new_rect;
                        if (nw, nh) != (enc_w, enc_h) {
                            if let Ok(new_enc) =
                                open_and_log_encoder(&hub, &stop_flag, nw, nh, fps, cur_br)
                            {
                                encoder = new_enc;
                                enc_w = nw;
                                enc_h = nh;
                                let new_id = hub.next_stream_id();
                                {
                                    let mut st = shared.0.lock().unwrap();
                                    st.stream_id = new_id;
                                    st.seq = 0;
                                    st.announced_stream_id = None;
                                    st.in_flight.clear();
                                    st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                                }
                                if tx
                                    .blocking_send(StreamOutput::EncoderApi(encoder.api_name()))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                        if tx
                            .blocking_send(StreamOutput::GeometryChanged {
                                rect: cur_rect,
                                modes_json: modes_msg.to_string(),
                            })
                            .is_err()
                        {
                            return;
                        }
                    } else {
                        let mut st = shared.0.lock().unwrap();
                        st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                    }
                    continue;
                }
                Err(CaptureError::AccessDenied | CaptureError::AccessLost) if elevated_service => {
                    if crate::service::query_input_desktop() == crate::service::InputDesktop::Secure
                    {
                        if let Some(sec) =
                            open_secure_desktop_capture(&hub, &monitor_name, new_rect, &cursors)
                        {
                            capture = Some(sec);
                            on_secure_gdi = true;
                            last_frame = None;
                            empty_polls_without_frame = 0;
                            lock_notified = false;
                            let mut st = shared.0.lock().unwrap();
                            st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                            continue;
                        }
                    }
                    if !wait_interruptible(&shared, Duration::from_millis(250)) {
                        return;
                    }
                    continue;
                }
                Err(CaptureError::AccessDenied | CaptureError::SessionDisconnected) => {
                    if !wait_interruptible(&shared, Duration::from_millis(750)) {
                        return;
                    }
                    continue;
                }
                Err(_) => {
                    if elevated_service
                        && crate::service::query_input_desktop()
                            == crate::service::InputDesktop::Secure
                    {
                        if let Some(sec) =
                            open_secure_desktop_capture(&hub, &monitor_name, new_rect, &cursors)
                        {
                            capture = Some(sec);
                            on_secure_gdi = true;
                            last_frame = None;
                            empty_polls_without_frame = 0;
                            lock_notified = false;
                            continue;
                        }
                    }
                    if !wait_interruptible(&shared, Duration::from_millis(250)) {
                        return;
                    }
                    continue;
                }
            }
        }

        // Stamp pacing origin BEFORE capture+encode so target 60 fps measures frame-to-frame
        // cadence instead of sleeping 16.67 ms *on top of* ~16 ms of capture+encode work.
        let cap_t0 = Instant::now();
        let frame_res = capture.as_mut().unwrap().next_frame(100);
        let cap_ms = cap_t0.elapsed().as_secs_f64() * 1000.0;

        let mut use_cached_for_kf = false;
        let mut use_cached_for_priming = false;
        let frame = match frame_res {
            Ok(Some(f)) => {
                lock_notified = false;
                Some(f)
            }
            Ok(None) => {
                if force_key && last_frame.is_some() {
                    use_cached_for_kf = true;
                } else if priming_retries > 0 && last_frame.is_some() {
                    priming_retries -= 1;
                    use_cached_for_priming = true;
                }
                None
            }
            Err(CaptureError::AccessDenied | CaptureError::SessionDisconnected) => {
                // Drop old capture handle FIRST so DXGI releases IDXGIOutputDuplication before reopen.
                capture = None;
                on_secure_gdi = false;
                last_frame = None;
                empty_polls_without_frame = 0;
                if elevated_service {
                    hub.log("capture hit AccessDenied (desktop switch); reopening for active input desktop");
                    if !wait_interruptible(&shared, Duration::from_millis(50)) {
                        return;
                    }
                    continue;
                }
                if !lock_notified {
                    hub.log("capture hit AccessDenied/SessionDisconnected; dropping duplication");
                    lock_notified = true;
                    if tx
                        .blocking_send(StreamOutput::Notice {
                            level: "warn",
                            text: "Windows is on a lock screen or UAC prompt — unlock locally to resume"
                                .to_string(),
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                if !wait_interruptible(&shared, Duration::from_millis(750)) {
                    return;
                }
                continue;
            }
            Err(CaptureError::AccessLost) => {
                // Drop old capture handle FIRST so DuplicateOutput never fails with E_INVALIDARG.
                hub.log("capture hit AccessLost; dropping duplication and reopening");
                capture = None;
                on_secure_gdi = false;
                last_frame = None;
                empty_polls_without_frame = 0;
                if !wait_interruptible(&shared, Duration::from_millis(50)) {
                    return;
                }
                continue;
            }
            Err(e) => {
                hub.log(&format!("capture error: {e}"));
                if !wait_interruptible(&shared, Duration::from_millis(250)) {
                    return;
                }
                continue;
            }
        };

        let mut live_frame = None;
        if let Some(mut f) = frame {
            if let Some(cur) = f.cursor.take() {
                if tx.blocking_send(StreamOutput::Cursor(cur)).is_err() {
                    return;
                }
            }
            if f.changed {
                live_frame = Some(f);
            } else if force_key && last_frame.is_some() {
                use_cached_for_kf = true;
            } else if priming_retries > 0 && last_frame.is_some() {
                priming_retries -= 1;
                use_cached_for_priming = true;
            }
        }

        // Static-desktop connect/reopen fix: fresh DXGI returns LastPresentTime == 0 with a black
        // surface on poll 0 and WAIT_TIMEOUT thereafter. If DXGI has not produced a live frame
        // within ~150-200 ms, grab a one-shot GDI BitBlt initial snapshot so the viewer gets a
        // real keyframe immediately instead of sitting blank.
        if !on_secure_gdi && live_frame.is_none() && last_frame.is_none() {
            empty_polls_without_frame = empty_polls_without_frame.saturating_add(1);
            if empty_polls_without_frame >= 2 {
                empty_polls_without_frame = 0;
                match grab_screen_snapshot(cur_rect, hub.cfg.synthetic) {
                    Ok(snap) => {
                        hub.log("capture: static desktop at start — using one-shot GDI snapshot");
                        live_frame = Some(snap);
                    }
                    Err(CaptureError::Unsupported(_)) => {}
                    Err(e) => {
                        hub.log(&format!("capture: initial GDI snapshot failed: {e}"));
                    }
                }
            }
        }

        if let Some(f) = live_frame.take() {
            empty_polls_without_frame = 0;
            if (f.width, f.height) != (enc_w, enc_h) {
                // Live dimension change (e.g. display rotation/mode change detected mid-capture).
                last_frame = None;
                let (new_rect, modes_msg) = {
                    let mut disp = hub.display.lock().unwrap();
                    disp.refresh();
                    let (_, r) = disp.resolve_selection(&monitor_name);
                    (r, disp.modes_message(&monitor_name))
                };
                match open_and_log_encoder(&hub, &stop_flag, f.width, f.height, fps, cur_br) {
                    Ok(new_enc) => {
                        encoder = new_enc;
                        enc_w = f.width;
                        enc_h = f.height;
                        cur_rect = new_rect;
                        let new_id = hub.next_stream_id();
                        {
                            let mut st = shared.0.lock().unwrap();
                            st.stream_id = new_id;
                            st.seq = 0;
                            st.announced_stream_id = None;
                            st.in_flight.clear();
                            st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                            kf_gen = st.kf_req_gen;
                        }
                        stream_id = new_id;
                        force_key = true;
                        if tx
                            .blocking_send(StreamOutput::EncoderApi(encoder.api_name()))
                            .is_err()
                            || tx
                                .blocking_send(StreamOutput::GeometryChanged {
                                    rect: cur_rect,
                                    modes_json: modes_msg.to_string(),
                                })
                                .is_err()
                        {
                            return;
                        }
                        live_frame = Some(f);
                    }
                    Err(e) => {
                        hub.log(&format!("encoder resize open failed: {e}"));
                        continue;
                    }
                }
            } else {
                live_frame = Some(f);
            }
        }

        let encode_res = if let Some(f) = live_frame {
            let res = encoder.encode_bgra(&f.bgra, f.stride, f.capture_us, force_key);
            last_frame = Some(CachedFrame {
                width: f.width,
                height: f.height,
                stride: f.stride,
                bgra: f.bgra,
            });
            res
        } else if use_cached_for_kf || use_cached_for_priming {
            if let Some(ref cf) = last_frame {
                if (cf.width, cf.height) == (enc_w, enc_h) {
                    encoder.encode_bgra(&cf.bgra, cf.stride, now_us(), use_cached_for_kf)
                } else {
                    continue;
                }
            } else {
                continue;
            }
        } else {
            continue;
        };

        let encode_res = match encode_res {
            Ok(v) if v.is_empty() => {
                consecutive_empty_encodes = consecutive_empty_encodes.saturating_add(1);
                if consecutive_empty_encodes <= 3 {
                    // A pipelined async HW MFT requested another input before emitting output;
                    // flush up to 3 priming frames promptly on a static desktop.
                    priming_retries = 1;
                    continue;
                } else if consecutive_empty_encodes >= 6 {
                    priming_retries = 0;
                    Err(crate::encode::EncodeError::Other(format!(
                        "encoder emitted {consecutive_empty_encodes} consecutive empty outputs"
                    )))
                } else {
                    // Respect normal FPS pacing instead of unpaced spinning.
                    priming_retries = 0;
                    continue;
                }
            }
            other => other,
        };

        let aus = match encode_res {
            Ok(v) => {
                consecutive_enc_errors = 0;
                consecutive_empty_encodes = 0;
                priming_retries = 0;
                v
            }
            Err(enc_err) => {
                if stop_flag.load(Ordering::Acquire) {
                    return;
                }
                consecutive_enc_errors = consecutive_enc_errors.saturating_add(1);
                if consecutive_enc_errors == 1 || consecutive_enc_errors % 10 == 0 {
                    hub.log(&format!(
                        "encode error ({}, count={consecutive_enc_errors}): {enc_err}",
                        encoder.detail()
                    ));
                }
                // Mid-stream HW encoder failure: fall back to software Media Foundation encoder.
                if encoder.api_name() == "mf" {
                    if let Ok(mut sw_enc) = open_software_video_encoder(enc_w, enc_h, fps, cur_br) {
                        sw_enc.set_stop_flag(Arc::clone(&stop_flag));
                        hub.log(&format!(
                            "HW encoder failed mid-stream ({enc_err}); switched to {}",
                            sw_enc.detail()
                        ));
                        encoder = sw_enc;
                        consecutive_enc_errors = 0;
                        consecutive_empty_encodes = 0;
                        priming_retries = 0;
                        let new_id = hub.next_stream_id();
                        {
                            let mut st = shared.0.lock().unwrap();
                            st.stream_id = new_id;
                            st.seq = 0;
                            st.announced_stream_id = None;
                            st.in_flight.clear();
                            st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                        }
                        if tx
                            .blocking_send(StreamOutput::EncoderApi(encoder.api_name()))
                            .is_err()
                            || tx
                                .blocking_send(StreamOutput::Notice {
                                    level: "warn",
                                    text: format!(
                                        "Hardware encoder interrupted ({enc_err}) — switched to software encoder"
                                    ),
                                })
                                .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                } else if consecutive_enc_errors >= 3 || consecutive_empty_encodes >= 6 {
                    // Software encoder wedged: recreate it fresh with a new stream ID instead of
                    // looping silently on a broken MFT forever.
                    if let Ok(mut sw_enc) = open_software_video_encoder(enc_w, enc_h, fps, cur_br) {
                        sw_enc.set_stop_flag(Arc::clone(&stop_flag));
                        hub.log(&format!(
                            "recreated {} after encoder stall/errors (errors={consecutive_enc_errors}, empty={consecutive_empty_encodes})",
                            sw_enc.detail()
                        ));
                        encoder = sw_enc;
                        consecutive_enc_errors = 0;
                        consecutive_empty_encodes = 0;
                        priming_retries = 0;
                        let new_id = hub.next_stream_id();
                        {
                            let mut st = shared.0.lock().unwrap();
                            st.stream_id = new_id;
                            st.seq = 0;
                            st.announced_stream_id = None;
                            st.in_flight.clear();
                            st.kf_req_gen = st.kf_req_gen.saturating_add(1);
                        }
                        continue;
                    }
                }
                if !wait_interruptible(&shared, Duration::from_millis(50)) {
                    return;
                }
                continue;
            }
        };

        last_encode_at = Some(cap_t0);

        for au in aus {
            // Check that this stream ID is still active & current BEFORE announcing or sending;
            // otherwise a frame encoded before a concurrent `stop` + `start` (`resume`) would emit
            // a stale stream header or clobber the newly resumed stream's announcement state.
            let need_announce = {
                let st = shared.0.lock().unwrap();
                if st.stopped || !st.active || st.stream_id != stream_id {
                    break;
                }
                st.announced_stream_id != Some(stream_id)
            };
            if need_announce {
                let stream_hdr = json!({
                    "t": "stream",
                    "id": stream_id,
                    "codec": "h264",
                    "w": enc_w & !1,
                    "h": enc_h & !1,
                    "fps": fps,
                    "enc": encoder.enc_name(),
                    "api": encoder.api_name(),
                    "chroma": 420,
                })
                .to_string();
                if tx
                    .blocking_send(StreamOutput::StreamHeader(stream_hdr))
                    .is_err()
                {
                    return;
                }
                let mut st = shared.0.lock().unwrap();
                if st.stopped || !st.active || st.stream_id != stream_id {
                    break;
                }
                st.announced_stream_id = Some(stream_id);
            }

            let seq = {
                let mut st = shared.0.lock().unwrap();
                if st.stopped || !st.active || st.stream_id != stream_id {
                    break;
                }
                if au.is_key {
                    st.kf_done_gen = st.kf_done_gen.max(kf_gen);
                }
                let s = st.seq;
                st.seq = st.seq.wrapping_add(1);
                let bytes_len = VideoHeader::SIZE + au.data.len();
                st.in_flight.insert((stream_id, s), (now_s(), bytes_len));
                st.rate.sent_bytes += bytes_len as u64;
                st.frames_in_sec += 1;
                st.bytes_in_sec += bytes_len as u64;
                st.last_enc_ms = au.enc_ms;
                st.last_cap_ms = cap_ms;
                s
            };

            let mut flags = 0u8;
            if au.is_key {
                flags |= VideoHeader::FLAG_KEY;
            }
            if au.is_refresh {
                flags |= VideoHeader::FLAG_REFRESH;
            }
            let wire = VideoHeader::new(flags, stream_id, seq, au.capture_us).frame(&au.data);
            if tx.blocking_send(StreamOutput::VideoFrame(wire)).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_control_cuts_on_queueing_and_recovers_when_calm() {
        let mut rc = RateControl::new(12_000, 30_000, 60);
        rc.last = 0.0;
        rc.calm_since = 0.0;
        rc.on_ack(0.5, 0.010, 4000);
        // Simulate 80 ms RTT spike (70 ms queueing delay)
        for i in 0..8 {
            rc.on_ack(0.6 + i as f64 * 0.02, 0.090, 4000);
        }
        let cut = rc.tick(1.0);
        assert!(cut.is_some());
        assert!(rc.kbps < 12_000);
        let after_cut = rc.kbps;

        // Calm period (no acks -> q resets to 0) climbs back toward before_cut
        rc.tick(1.6);
        let climbed = rc.tick(5.0);
        assert!(climbed.is_some());
        assert!(rc.kbps > after_cut);
    }

    #[tokio::test]
    async fn stream_pipeline_stop_async_never_deadlocks_when_channel_is_full() {
        let auth = AuthStore::memory_only("testpass1234").unwrap();
        let dir = std::env::temp_dir().join(format!(
            "darpan-session-stop-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (320, 180),
            data_dir: dir.clone(),
            listening_port: 0,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);
        let cursors = Arc::new(Mutex::new(CursorCache::new()));
        let (pipe, rx) = StreamPipeline::spawn(
            Arc::clone(&hub),
            1,
            "SYNTH-1".into(),
            Rect {
                x: 0,
                y: 0,
                w: 320,
                h: 180,
            },
            60,
            0,
            cursors,
        );
        // Let the worker produce frames and fill its bounded channel without draining rx.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let mut streamer = Some(pipe);
        let mut frame_rx = Some(rx);
        tokio::time::timeout(
            Duration::from_secs(2),
            stop_stream(&mut streamer, &mut frame_rx),
        )
        .await
        .expect("stop_stream must not deadlock when bounded channel is full");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skipped_ack_prunes_older_in_flight_entries_and_proxy_trust_gates_headers() {
        let auth = AuthStore::memory_only("testpass1234").unwrap();
        let dir = std::env::temp_dir().join(format!(
            "darpan-session-meta-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (320, 180),
            data_dir: dir.clone(),
            listening_port: 0,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);

        // Proxy headers ignored unless proxy_trusted is explicitly enabled by active darpan-net serve.
        let mut hdrs = HashMap::new();
        hdrs.insert("x-forwarded-for".into(), "203.0.113.5".into());
        hdrs.insert("tailscale-user-name".into(), "Alice\r\nEvil".into());
        let lo: Option<IpAddr> = Some("127.0.0.1".parse().unwrap());
        let (src0, usr0) = hub.resolve_source_and_user(lo, &hdrs);
        assert_eq!(src0, "127.0.0.1");
        assert_eq!(usr0, "");

        hub.set_proxy_trusted(true);
        let (src1, usr1) = hub.resolve_source_and_user(lo, &hdrs);
        assert_eq!(src1, "203.0.113.5");
        assert_eq!(usr1, "AliceEvil");

        // Skipped ack pruning: acking seq 5 removes seq 1..=5, keeping seq 6.
        let shared = Arc::new((
            Mutex::new(StreamShared {
                active: true,
                stopped: false,
                stream_id: 7,
                seq: 7,
                fps: 60,
                kf_req_gen: 1,
                kf_done_gen: 1,
                announced_stream_id: Some(1),
                in_flight: HashMap::from([
                    ((7, 1), (1.0, 1000)),
                    ((7, 3), (1.1, 1000)),
                    ((7, 5), (1.2, 1000)),
                    ((7, 6), (1.3, 1000)),
                ]),
                rate: RateControl::new(12_000, 50_000, 60),
                bitrate_dirty: None,
                frames_in_sec: 0,
                bytes_in_sec: 0,
                last_enc_ms: 0.0,
                last_cap_ms: 0.0,
            }),
            Condvar::new(),
        ));
        let pipe = StreamPipeline {
            shared,
            stop_flag: Arc::new(AtomicBool::new(false)),
            join: None,
        };
        pipe.on_ack(7, 5);
        {
            let st = pipe.shared.0.lock().unwrap();
            assert_eq!(st.in_flight.len(), 1);
            assert!(st.in_flight.contains_key(&(7, 6)));
        }

        // LegacyUpload Drop removes .part file automatically on abort/drop, and rejects overflow.
        let home = dir.join("Work").join("tester");
        fs::create_dir_all(&home).unwrap();
        let mut drives = HashMap::new();
        drives.insert('C', dir.clone());
        let backend = FsBackend::VirtualDrives {
            drives,
            home: "/C/Work/tester".into(),
            inbox: "/C/Work/tester".into(),
        };
        let mut up = LegacyUpload::start(&backend, "test.bin", 4).unwrap();
        let tmp_p = up.tmp_path.clone();
        assert!(tmp_p.exists());
        assert!(up.write_chunk(b"12345").is_err());
        drop(up);
        assert!(!tmp_p.exists(), "LegacyUpload::drop must unlink unfinished .part");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stream_pipeline_sets_stop_flag_on_stop_async() {
        let auth = AuthStore::memory_only("testpass1234").unwrap();
        let dir = std::env::temp_dir().join(format!(
            "darpan-session-stopflag-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (320, 180),
            data_dir: dir.clone(),
            listening_port: 0,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);
        let cursors = Arc::new(Mutex::new(CursorCache::new()));
        let (pipe, rx) = StreamPipeline::spawn(
            Arc::clone(&hub),
            1,
            "SYNTH-1".into(),
            Rect {
                x: 0,
                y: 0,
                w: 320,
                h: 180,
            },
            30,
            0,
            cursors,
        );
        let flag = Arc::clone(&pipe.stop_flag);
        assert!(!flag.load(Ordering::Acquire));
        let mut streamer = Some(pipe);
        let mut frame_rx = Some(rx);
        stop_stream(&mut streamer, &mut frame_rx).await;
        assert!(flag.load(Ordering::Acquire));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_ctrl_and_best_effort_respect_closed_channel() {
        let (tx, mut rx) = mpsc::channel::<Message>(2);
        assert!(send_ctrl(&tx, Message::Text("a".into())).await);
        assert!(try_send_ctrl_best_effort(&tx, Message::Text("b".into())));
        // Channel full: best-effort drops without blocking or erroring.
        assert!(try_send_ctrl_best_effort(&tx, Message::Text("c".into())));
        assert_eq!(rx.recv().await, Some(Message::Text("a".into())));
        assert_eq!(rx.recv().await, Some(Message::Text("b".into())));
        drop(rx);
        assert!(!try_send_ctrl_best_effort(&tx, Message::Text("d".into())));
        assert!(!send_ctrl(&tx, Message::Text("e".into())).await);
    }

    #[tokio::test]
    async fn rapid_pause_resume_always_announces_new_stream_id() {
        let auth = AuthStore::memory_only("testpass1234").unwrap();
        let dir = std::env::temp_dir().join(format!(
            "darpan-session-resume-race-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (320, 180),
            data_dir: dir.clone(),
            listening_port: 0,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);
        let cursors = Arc::new(Mutex::new(CursorCache::new()));
        let (pipe, mut rx) = StreamPipeline::spawn(
            Arc::clone(&hub),
            1,
            "SYNTH-1".into(),
            Rect {
                x: 0,
                y: 0,
                w: 320,
                h: 180,
            },
            60,
            0,
            cursors,
        );

        // Wait for initial stream 1 frame so worker is actively encoding at 60 fps.
        let mut saw_frame_1 = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !saw_frame_1 && tokio::time::Instant::now() < deadline {
            if let Ok(Some(StreamOutput::VideoFrame(raw))) =
                tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
            {
                if let Some((hdr, _)) = VideoHeader::parse(&raw) {
                    pipe.on_ack(hdr.stream, hdr.seq);
                    if hdr.stream == 1 {
                        saw_frame_1 = true;
                    }
                }
            }
        }
        assert!(saw_frame_1, "expected initial frame on stream 1");

        // Rapidly pause + resume across 10 stream IDs back-to-back; every new stream ID must
        // emit its own `{"t":"stream","id":...}` header followed by a keyframe for that ID.
        for next_id in 2u16..=11u16 {
            pipe.pause();
            pipe.resume(next_id, 60, 0);
            let mut saw_hdr = false;
            let mut saw_key = false;
            let step_dl = tokio::time::Instant::now() + Duration::from_secs(3);
            while !(saw_hdr && saw_key) && tokio::time::Instant::now() < step_dl {
                match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                    Ok(Some(StreamOutput::StreamHeader(s))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&s) {
                            if v.get("id").and_then(Value::as_u64) == Some(next_id as u64) {
                                saw_hdr = true;
                            }
                        }
                    }
                    Ok(Some(StreamOutput::VideoFrame(raw))) => {
                        if let Some((hdr, _)) = VideoHeader::parse(&raw) {
                            pipe.on_ack(hdr.stream, hdr.seq);
                            if hdr.stream == next_id && hdr.is_key() {
                                saw_key = true;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
            assert!(saw_hdr, "missing stream header for stream_id={next_id}");
            assert!(saw_key, "missing keyframe for stream_id={next_id}");
        }

        let mut streamer = Some(pipe);
        let mut frame_rx = Some(rx);
        stop_stream(&mut streamer, &mut frame_rx).await;
        let _ = fs::remove_dir_all(&dir);
    }
}
