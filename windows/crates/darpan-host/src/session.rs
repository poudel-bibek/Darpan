//! `PROTOCOL.md` v1 session engine, delay-based AIMD `RateControl`, zero-queue credit pacing,
//! zero-idle capture/encode lifecycle, multi-monitor switching, delayed resolution restore,
//! legacy `fput` uploads, and `HostHub` shared state (`#81`, `#87`, `#94`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicUsize, Ordering};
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
use crate::capture::{open_capture_source, primary_gpu_name, CaptureError, CursorUpdate};
use crate::clipboard::ClipboardHub;
use crate::display::DisplayManager;
use crate::encode::open_video_encoder;
use crate::fs_server::{place_legacy_fput, sanitize_fput_name, FsBackend, FsService};
use crate::input::{Rect, SessionInputState};
use crate::{hostname, now_s, now_us, random_bytes, unix_secs, HOST_VERSION};

pub const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
pub const AUDIO_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
pub const UNAUTHED_MAX: usize = 32;
pub const UNAUTHED_PER_SOURCE: usize = 4;
pub const MAX_SESSIONS: usize = 8;
pub const WARM_HOLD: Duration = Duration::from_secs(15);
pub const RESTORE_AFTER_DISCONNECT: Duration = Duration::from_secs(10);
pub const RESTORE_AFTER_STOP: Duration = Duration::from_secs(300);
pub const KF_MIN_INTERVAL: Duration = Duration::from_secs(1);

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
    sessions: Mutex<HashMap<String, RegisteredSession>>,
    unauthed_total: AtomicUsize,
    unauthed_per_source: Mutex<HashMap<String, usize>>,
    next_stream_id: AtomicU16,
    desktop_locked: AtomicBool,
    sharing_paused: AtomicBool,
    gpu_name: Option<String>,
    enc_label: Mutex<String>,
    restore_gen: AtomicU32,
    ctl_notify_tx: broadcast::Sender<()>,
    shutdown_tx: broadcast::Sender<()>,
    listening_port: AtomicU16,
}

impl HostHub {
    pub fn new(cfg: HostConfig, auth_store: AuthStore) -> Arc<Self> {
        let (ctl_notify_tx, _) = broadcast::channel(64);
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
            sessions: Mutex::new(HashMap::new()),
            unauthed_total: AtomicUsize::new(0),
            unauthed_per_source: Mutex::new(HashMap::new()),
            next_stream_id: AtomicU16::new(1),
            desktop_locked: AtomicBool::new(false),
            sharing_paused: AtomicBool::new(false),
            gpu_name,
            enc_label: Mutex::new("mf".to_string()),
            restore_gen: AtomicU32::new(0),
            ctl_notify_tx,
            shutdown_tx,
            listening_port: AtomicU16::new(port),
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

    /// Called by `tray.rs` WTS/WinEventHook on lock screen or UAC desktop switch (`#94 §3`).
    pub fn set_desktop_locked(&self, locked: bool) {
        let prev = self.desktop_locked.swap(locked, Ordering::AcqRel);
        if prev == locked {
            return;
        }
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
    pub async fn handle_audio_ws<S>(self: Arc<Self>, mut ws: WebSocketStream<S>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        // Expect {"t":"auth","token":"..."} within 5 s
        let first = tokio::time::timeout(AUDIO_AUTH_TIMEOUT, ws.next()).await;
        let token = match first {
            Ok(Some(Ok(Message::Text(txt)))) => serde_json::from_str::<Value>(&txt)
                .ok()
                .filter(|v| v.get("t").and_then(Value::as_str) == Some("auth"))
                .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_string)),
            _ => None,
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
        let is_loopback = peer_ip.map(|ip| ip.is_loopback()).unwrap_or(false);
        let source = if is_loopback {
            headers
                .get("x-forwarded-for")
                .and_then(|v| v.split(',').next())
                .map(|s| s.trim().chars().take(64).collect::<String>())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| peer_ip.map(|p| p.to_string()).unwrap_or_else(|| "local".into()))
        } else {
            peer_ip
                .map(|p| p.to_string())
                .unwrap_or_else(|| "unknown".into())
        };

        // Trust Tailscale-User-* identity headers STRICTLY on loopback from darpan-net.exe.
        let ts_user = if is_loopback {
            headers
                .get("tailscale-user-name")
                .or_else(|| headers.get("tailscale-user-login"))
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        };

        // Bound unauthenticated connections globally and per source.
        if self.unauthed_total.load(Ordering::Acquire) >= UNAUTHED_MAX {
            let _ = ws
                .send(Message::Text(
                    json!({"t":"denied","reason":"busy","retry":5}).to_string().into(),
                ))
                .await;
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Library(close_code::BUSY),
                    reason: "busy".into(),
                }))
                .await;
            return;
        }
        let source_busy = {
            let mut map = self.unauthed_per_source.lock().unwrap();
            let c = map.entry(source.clone()).or_insert(0);
            if *c >= UNAUTHED_PER_SOURCE {
                true
            } else {
                *c += 1;
                false
            }
        };
        if source_busy {
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Library(close_code::BUSY),
                    reason: "too many unauthed".into(),
                }))
                .await;
            return;
        }
        self.unauthed_total.fetch_add(1, Ordering::AcqRel);
        let unauthed_guard = UnauthedGuard {
            hub: Arc::clone(&self),
            source: source.clone(),
            active: true,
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

        // 2) Wait up to 10 s for a valid `auth` message (ignore non-auth messages per §2).
        let auth_deadline = tokio::time::Instant::now() + AUTH_TIMEOUT;
        let (client_desc, client_caps): (String, Vec<String>) = loop {
            let now = tokio::time::Instant::now();
            if now >= auth_deadline {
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
                Ok(Some(Ok(Message::Text(txt)))) => {
                    if txt.len() > MAX_TEXT_MESSAGE {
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
                    let desc = v
                        .get("client")
                        .and_then(Value::as_str)
                        .unwrap_or("client")
                        .chars()
                        .take(120)
                        .collect();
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

        // Session-local runtime state
        let mut clip_rx = self.clipboard.subscribe();
        let mut input_state = SessionInputState::new();
        let mut streamer: Option<StreamPipeline> = None;
        let mut warm_stop_deadline: Option<tokio::time::Instant> = None;
        let mut requested_fps: u32 = 60;
        let mut requested_bitrate: u32 = 0;
        let mut last_kf_sent = Instant::now() - KF_MIN_INTERVAL;
        let mut pending_kf = false;
        let mut legacy_uploads: HashMap<u32, LegacyUpload> = HashMap::new();
        let mut sent_cursor_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
        stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let (frame_tx, mut frame_rx) = mpsc::channel::<StreamOutput>(16);

        // Main session event loop
        loop {
            let warm_sleep = async {
                if let Some(dl) = warm_stop_deadline {
                    tokio::time::sleep_until(dl).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                biased;

                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(SessionCommand::SendText(t)) => {
                            if ws.send(Message::Text(t.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(SessionCommand::Kick { code, reason }) => {
                            let _ = ws.send(Message::Text(json!({"t":"bye","reason":reason}).to_string().into())).await;
                            let _ = ws.close(Some(CloseFrame {
                                code: CloseCode::Library(code),
                                reason: reason.into(),
                            })).await;
                            break;
                        }
                        None => break,
                    }
                }

                _ = warm_sleep => {
                    warm_stop_deadline = None;
                    if let Some(s) = streamer.take() {
                        s.stop();
                    }
                }

                out = frame_rx.recv() => {
                    if let Some(item) = out {
                        match item {
                            StreamOutput::StreamHeader(hdr_json) => {
                                if ws.send(Message::Text(hdr_json.into())).await.is_err() {
                                    break;
                                }
                            }
                            StreamOutput::VideoFrame(bytes) => {
                                if ws.send(Message::Binary(bytes.into())).await.is_err() {
                                    break;
                                }
                            }
                            StreamOutput::Cursor(cur) => {
                                let msg = match cur {
                                    CursorUpdate::Hidden => Some(json!({"t":"cur","id":0})),
                                    CursorUpdate::Cached { id } => {
                                        if sent_cursor_ids.contains(&id) {
                                            Some(json!({"t":"cur","id":id}))
                                        } else {
                                            None
                                        }
                                    }
                                    CursorUpdate::Shape { id, w, h, hx, hy, png_b64 } => {
                                        if sent_cursor_ids.insert(id) {
                                            Some(json!({"t":"cur","id":id,"w":w,"h":h,"hx":hx,"hy":hy,"png":png_b64}))
                                        } else {
                                            Some(json!({"t":"cur","id":id}))
                                        }
                                    }
                                };
                                if let Some(m) = msg {
                                    if ws.send(Message::Text(m.to_string().into())).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            StreamOutput::Notice { level, text } => {
                                let _ = ws.send(Message::Text(json!({"t":"notice","level":level,"text":text}).to_string().into())).await;
                            }
                            StreamOutput::EncoderApi(api) => {
                                *self.enc_label.lock().unwrap() = api.to_string();
                            }
                        }
                    }
                }

                clip = clip_rx.recv() => {
                    if let Ok(ev) = clip {
                        if ev.origin_sid.as_deref() != Some(sid.as_str()) {
                            let _ = ws.send(Message::Text(json!({"t":"clip","text":ev.text}).to_string().into())).await;
                        }
                    }
                }

                _ = stats_tick.tick() => {
                    if let Some(ref s) = streamer {
                        if s.is_active() {
                            if pending_kf && last_kf_sent.elapsed() >= KF_MIN_INTERVAL {
                                pending_kf = false;
                                last_kf_sent = Instant::now();
                                s.request_keyframe();
                            }
                            if let Some((stats_json, fps, kbps)) = s.tick_stats() {
                                if let Some(reg) = self.sessions.lock().unwrap().get_mut(&sid) {
                                    reg.summary.fps = fps;
                                    reg.summary.kbps = kbps;
                                }
                                if ws.send(Message::Text(stats_json.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }

                incoming = ws.next() => {
                    match incoming {
                        None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                        Some(Ok(Message::Ping(p))) => {
                            let _ = ws.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Binary(bin))) => {
                            if bin.len() > MAX_BINARY_MESSAGE {
                                let _ = ws.close(Some(CloseFrame {
                                    code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                                    reason: "oversized binary".into(),
                                })).await;
                                break;
                            }
                            if let Some((fid, data)) = FileChunk::parse(&bin) {
                                if let Some(up) = legacy_uploads.get_mut(&fid) {
                                    if up.write_chunk(data).is_err() {
                                        let _ = legacy_uploads.remove(&fid);
                                        let _ = ws.send(Message::Text(json!({"t":"ferr","id":fid,"e":"write failed"}).to_string().into())).await;
                                    } else {
                                        let received = up.received;
                                        let _ = ws.send(Message::Text(json!({"t":"fack","id":fid,"n":received}).to_string().into())).await;
                                        if up.received >= up.size {
                                            let up = legacy_uploads.remove(&fid).unwrap();
                                            match up.finish(self.fs.backend()) {
                                                Ok(final_path) => {
                                                    let _ = ws.send(Message::Text(json!({"t":"fdone","id":fid,"path":final_path}).to_string().into())).await;
                                                }
                                                Err(e) => {
                                                    let _ = ws.send(Message::Text(json!({"t":"ferr","id":fid,"e":e}).to_string().into())).await;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Text(txt))) => {
                            if txt.len() > MAX_TEXT_MESSAGE {
                                let _ = ws.close(Some(CloseFrame {
                                    code: CloseCode::Library(close_code::PROTOCOL_ERROR),
                                    reason: "oversized text".into(),
                                })).await;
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
                                    if ws.send(Message::Text(pong.to_string().into())).await.is_err() {
                                        break;
                                    }
                                }
                                "start" => {
                                    warm_stop_deadline = None;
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
                                        streamer = Some(StreamPipeline::spawn(
                                            Arc::clone(&self),
                                            new_id,
                                            selected_monitor.clone(),
                                            view_rect,
                                            requested_fps,
                                            requested_bitrate,
                                            frame_tx.clone(),
                                        ));
                                    }
                                }
                                "stop" => {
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
                                        if last_kf_sent.elapsed() >= KF_MIN_INTERVAL {
                                            last_kf_sent = Instant::now();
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
                                    }
                                }
                                "wh" => {
                                    let dx = v.get("dx").and_then(Value::as_i64).unwrap_or(0) as i32;
                                    let dy = v.get("dy").and_then(Value::as_i64).unwrap_or(0) as i32;
                                    input_state.wheel(dx, dy);
                                }
                                "key" => {
                                    if let (Some(c), Some(d)) = (
                                        v.get("c").and_then(Value::as_str),
                                        v.get("d").and_then(Value::as_bool),
                                    ) {
                                        input_state.key(c, d);
                                    }
                                }
                                "rel" => input_state.release_all(),
                                "txt" => {
                                    if let Some(s) = v.get("s").and_then(Value::as_str) {
                                        input_state.text(s);
                                    }
                                }
                                "clip" => {
                                    if let Some(text) = v.get("text").and_then(Value::as_str) {
                                        self.clipboard.set_from_client(&sid, text);
                                    }
                                }
                                "fs" => {
                                    let reply = self.fs.hello(&sid);
                                    let _ = ws.send(Message::Text(reply.to_string().into())).await;
                                }
                                "audio" => {
                                    if v.get("on").and_then(Value::as_bool) == Some(true) {
                                        let reply = self.audio.issue_token(&sid);
                                        let _ = ws.send(Message::Text(reply.to_string().into())).await;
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
                                    let _ = ws.send(Message::Text(msg.to_string().into())).await;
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
                                        let _ = ws.send(Message::Text(screen_m.to_string().into())).await;
                                        let _ = ws.send(Message::Text(modes_m.to_string().into())).await;
                                        if let Some(prev) = streamer.take() {
                                            let was_active = prev.is_active();
                                            prev.stop();
                                            if was_active {
                                                let new_id = self.next_stream_id();
                                                streamer = Some(StreamPipeline::spawn(
                                                    Arc::clone(&self),
                                                    new_id,
                                                    selected_monitor.clone(),
                                                    view_rect,
                                                    requested_fps,
                                                    requested_bitrate,
                                                    frame_tx.clone(),
                                                ));
                                            }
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
                                                let _ = ws.send(Message::Text(json!({"t":"notice","level":"warn","text":e}).to_string().into())).await;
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
                                        let _ = ws.send(Message::Text(json!({"t":"screen","w":view_rect.w.max(1),"h":view_rect.h.max(1)}).to_string().into())).await;
                                        let _ = ws.send(Message::Text(modes_m.to_string().into())).await;
                                        if let Some(prev) = streamer.take() {
                                            let was_active = prev.is_active();
                                            prev.stop();
                                            if was_active {
                                                let new_id = self.next_stream_id();
                                                streamer = Some(StreamPipeline::spawn(
                                                    Arc::clone(&self),
                                                    new_id,
                                                    selected_monitor.clone(),
                                                    view_rect,
                                                    requested_fps,
                                                    requested_bitrate,
                                                    frame_tx.clone(),
                                                ));
                                            }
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
                                        match LegacyUpload::start(self.fs.backend(), name, size) {
                                            Ok(up) => {
                                                legacy_uploads.insert(fid, up);
                                                let _ = ws.send(Message::Text(json!({"t":"fok","id":fid}).to_string().into())).await;
                                            }
                                            Err(e) => {
                                                let _ = ws.send(Message::Text(json!({"t":"ferr","id":fid,"e":e}).to_string().into())).await;
                                            }
                                        }
                                    }
                                }
                                "fabort" => {
                                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                                        if let Some(up) = legacy_uploads.remove(&(id as u32)) {
                                            up.abort();
                                        }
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

        // Session teardown: release all held input, stop capture/encode, clean up temp uploads.
        input_state.release_all();
        if let Some(s) = streamer.take() {
            s.stop();
        }
        for (_, up) in legacy_uploads.drain() {
            up.abort();
        }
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
        self.hub.unauthed_total.fetch_sub(1, Ordering::AcqRel);
        let mut map = self.hub.unauthed_per_source.lock().unwrap();
        if let Some(c) = map.get_mut(&self.source) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                map.remove(&self.source);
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
}

impl LegacyUpload {
    fn start(backend: &FsBackend, raw_name: &str, size: u64) -> Result<Self, String> {
        let (inbox_dir, _) = backend
            .inbox_os_path()
            .map_err(|e| format!("inbox unavailable: {}", e.code))?;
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
        })
    }

    fn write_chunk(&mut self, data: &[u8]) -> std::io::Result<()> {
        if let Some(ref mut f) = self.file {
            f.write_all(data)?;
            self.received += data.len() as u64;
        }
        Ok(())
    }

    fn finish(mut self, backend: &FsBackend) -> Result<String, String> {
        drop(self.file.take());
        let res = place_legacy_fput(backend, &self.tmp_path, &self.name);
        if res.is_err() {
            let _ = fs::remove_file(&self.tmp_path);
        }
        res
    }

    fn abort(mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.tmp_path);
    }
}

// ========================================================================= Streaming Worker

enum StreamOutput {
    StreamHeader(String),
    VideoFrame(Vec<u8>),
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
    force_key: bool,
    stream_announced: bool,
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
        tx: mpsc::Sender<StreamOutput>,
    ) -> Self {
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
                force_key: true,
                stream_announced: false,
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

        let shared_w = Arc::clone(&shared);
        let join = std::thread::Builder::new()
            .name("darpan-stream".into())
            .spawn(move || {
                run_stream_worker(hub, shared_w, monitor_name, rect, tx);
            })
            .ok();

        Self { shared, join }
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
        st.force_key = true;
        st.stream_announced = false;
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
        if bitrate_kbps > 0 {
            let c = bitrate_kbps.clamp(500, 200_000);
            st.rate.cap = c;
            st.rate.kbps = c;
            st.bitrate_dirty = Some(c);
        }
        self.shared.1.notify_all();
    }

    fn request_keyframe(&self) {
        let mut st = self.shared.0.lock().unwrap();
        st.force_key = true;
        self.shared.1.notify_all();
    }

    fn on_ack(&self, id: u16, seq: u32) {
        let now = now_s();
        let mut st = self.shared.0.lock().unwrap();
        if let Some((sent_t, sz)) = st.in_flight.remove(&(id, seq)) {
            let rtt = (now - sent_t).max(0.0005);
            st.rate.on_ack(now, rtt, sz);
        }
        // Prune stale stream ids if stream switched
        let cur = st.stream_id;
        st.in_flight.retain(|&(sid, _), _| sid == cur);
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

    fn stop(mut self) {
        {
            let mut st = self.shared.0.lock().unwrap();
            st.stopped = true;
            st.active = false;
            self.shared.1.notify_all();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for StreamPipeline {
    fn drop(&mut self) {
        let mut st = self.shared.0.lock().unwrap();
        st.stopped = true;
        st.active = false;
        self.shared.1.notify_all();
    }
}

fn run_stream_worker(
    hub: Arc<HostHub>,
    shared: Arc<(Mutex<StreamShared>, Condvar)>,
    monitor_name: String,
    rect: Rect,
    tx: mpsc::Sender<StreamOutput>,
) {
    let mut capture = match open_capture_source(&monitor_name, rect, hub.cfg.synthetic) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.blocking_send(StreamOutput::Notice {
                level: "warn",
                text: format!("Screen capture unavailable: {e}"),
            });
            return;
        }
    };

    let (w, h) = capture.dimensions();
    let (init_fps, init_br) = {
        let st = shared.0.lock().unwrap();
        (st.fps, st.rate.kbps)
    };
    let mut encoder = match open_video_encoder(w, h, init_fps, init_br, hub.cfg.synthetic) {
        Ok(e) => e,
        Err(e) => {
            let _ = tx.blocking_send(StreamOutput::Notice {
                level: "error",
                text: format!("Video encoder unavailable: {e}"),
            });
            return;
        }
    };
    let _ = tx.blocking_send(StreamOutput::EncoderApi(encoder.api_name()));

    let mut lock_notified = false;

    loop {
        // Wait while paused, desktop-locked, or in-flight credit window is full (0% idle CPU!).
        let (stream_id, fps, force_key, need_announce, dirty_br) = {
            let (lock, cv) = &*shared;
            let mut st = lock.lock().unwrap();
            loop {
                if st.stopped {
                    return;
                }
                if !st.active {
                    st = cv.wait(st).unwrap();
                    continue;
                }
                if hub.is_desktop_locked() {
                    let (guard, _) = cv.wait_timeout(st, Duration::from_millis(250)).unwrap();
                    st = guard;
                    continue;
                }
                let win = st.rate.window();
                if st.in_flight.len() >= win {
                    let (guard, _) = cv.wait_timeout(st, Duration::from_millis(50)).unwrap();
                    st = guard;
                    continue;
                }
                let fk = st.force_key;
                st.force_key = false;
                let announce = !st.stream_announced;
                let br = st.bitrate_dirty.take();
                break (st.stream_id, st.fps, fk, announce, br);
            }
        };

        if let Some(br) = dirty_br {
            encoder.set_bitrate(br);
        }

        let cap_t0 = Instant::now();
        let frame_res = capture.next_frame(100);
        let cap_ms = cap_t0.elapsed().as_secs_f64() * 1000.0;

        let frame = match frame_res {
            Ok(Some(f)) => {
                lock_notified = false;
                f
            }
            Ok(None) => continue,
            Err(CaptureError::AccessDenied | CaptureError::SessionDisconnected) => {
                if !lock_notified {
                    lock_notified = true;
                    let _ = tx.blocking_send(StreamOutput::Notice {
                        level: "warn",
                        text: "Windows is on a lock screen or UAC prompt — unlock locally to resume"
                            .to_string(),
                    });
                }
                std::thread::sleep(Duration::from_millis(750));
                if let Ok(reopened) = open_capture_source(&monitor_name, rect, hub.cfg.synthetic) {
                    capture = reopened;
                    shared.0.lock().unwrap().force_key = true;
                }
                continue;
            }
            Err(CaptureError::AccessLost) => {
                std::thread::sleep(Duration::from_millis(100));
                if let Ok(reopened) = open_capture_source(&monitor_name, rect, hub.cfg.synthetic) {
                    capture = reopened;
                    shared.0.lock().unwrap().force_key = true;
                }
                continue;
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
        };

        if let Some(cur) = frame.cursor {
            if tx.blocking_send(StreamOutput::Cursor(cur)).is_err() {
                return;
            }
        }
        if !frame.changed {
            continue;
        }

        let au = match encoder.encode_bgra(&frame.bgra, frame.stride, frame.capture_us, force_key) {
            Ok(Some(a)) => a,
            Ok(None) => continue,
            Err(_) => continue,
        };

        if need_announce {
            let (sw, sh) = capture.dimensions();
            let stream_hdr = json!({
                "t": "stream",
                "id": stream_id,
                "codec": "h264",
                "w": sw & !1,
                "h": sh & !1,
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
            shared.0.lock().unwrap().stream_announced = true;
        }

        let seq = {
            let mut st = shared.0.lock().unwrap();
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
}
