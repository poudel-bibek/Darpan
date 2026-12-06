//! Manages the pure-Go `darpan-net.exe` Tailscale (tsnet) sidecar in either shared single-node
//! mode (`--shared` + `%LOCALAPPDATA%\Darpan\tailnet\runtime.json`, sharing one Tailscale node
//! with `darpan-host.exe`) or isolated Win32 Job-Object mode (Viewer-only installs), streaming
//! state/peer updates over its loopback SSE control API (zero steady-state polling).

use std::io::{BufRead, BufReader};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpStream;
use tokio::sync::{watch, Notify};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::net::{is_loopback_http_url, HttpClient, Socks5Config};
use crate::settings::{app_data_dir, local_computer_name};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StartupInfo {
    pub socks: String,
    pub user: String,
    pub pass: String,
    pub ctl: String,
    pub token: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerInfo {
    pub dns_name: String,
    pub host_name: String,
    pub os: String,
    pub online: bool,
    pub cur_addr: String,
    pub relay: String,
    pub ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TailnetSnapshot {
    pub backend_state: String,
    pub auth_url: String,
    pub account: String,
    pub dns_name: String,
    pub tailnet: String,
    pub self_ips: Vec<String>,
    pub peers: Vec<PeerInfo>,
    pub error: String,
    pub serve_state: String,
    pub serve_url: String,
    pub serve_error: String,
    pub serve_help_url: String,
}

impl Default for TailnetSnapshot {
    fn default() -> Self {
        Self {
            backend_state: "Starting".to_string(),
            auth_url: String::new(),
            account: String::new(),
            dns_name: String::new(),
            tailnet: String::new(),
            self_ips: Vec::new(),
            peers: Vec::new(),
            error: String::new(),
            serve_state: String::new(),
            serve_url: String::new(),
            serve_error: String::new(),
            serve_help_url: String::new(),
        }
    }
}

struct JobGuard(HANDLE);
unsafe impl Send for JobGuard {}
unsafe impl Sync for JobGuard {}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct RunningSidecar {
    child: Option<Child>,
    _stdin: Option<ChildStdin>,
    _job: Option<JobGuard>,
    info: StartupInfo,
    shared: bool,
}

pub struct TailnetController {
    running: Mutex<Option<RunningSidecar>>,
    tx: watch::Sender<TailnetSnapshot>,
    rx: watch::Receiver<TailnetSnapshot>,
    sse_gen: AtomicU64,
    login_in_flight: AtomicBool,
    stop_sse: Arc<Notify>,
    on_update: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl TailnetController {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = watch::channel(TailnetSnapshot::default());
        Arc::new(Self {
            running: Mutex::new(None),
            tx,
            rx,
            sse_gen: AtomicU64::new(0),
            login_in_flight: AtomicBool::new(false),
            stop_sse: Arc::new(Notify::new()),
            on_update: Mutex::new(None),
        })
    }

    pub fn set_update_callback(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut guard) = self.on_update.lock() {
            *guard = cb;
        }
    }

    pub fn snapshot(&self) -> TailnetSnapshot {
        self.rx.borrow().clone()
    }

    pub fn socks_config(&self) -> Option<Socks5Config> {
        let guard = self.running.lock().ok()?;
        let r = guard.as_ref()?;
        if r.info.socks.is_empty() {
            return None;
        }
        Some(Socks5Config {
            addr: r.info.socks.clone(),
            user: r.info.user.clone(),
            pass: r.info.pass.clone(),
        })
    }

    pub fn control_endpoint(&self) -> Option<(String, String)> {
        let guard = self.running.lock().ok()?;
        let r = guard.as_ref()?;
        Some((r.info.ctl.clone(), r.info.token.clone()))
    }

    /// Starts or attaches to `darpan-net.exe` and subscribes to its `/events` SSE feed.
    /// When `prefer_shared` is true (Full App with `darpan-host.exe` installed) or a shared
    /// `runtime.json` already exists, probes `runtime.json` first and spawns with `--shared`
    /// (retrying attach on lock contention) so `Darpan.exe` and `darpan-host.exe` share one node.
    pub fn ensure_started(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        prefer_shared: bool,
    ) -> Result<(), String> {
        {
            let guard = self.running.lock().map_err(|_| "lock poisoned".to_string())?;
            if guard.is_some() {
                return Ok(());
            }
        }

        let state_dir = app_data_dir().join("tailnet");
        let runtime_path = state_dir.join("runtime.json");
        let use_shared = prefer_shared || runtime_path.is_file();

        // 1) In shared mode, try attaching to an already-running darpan-net.exe via runtime.json.
        if use_shared {
            if let Some((info, initial_snap)) = try_attach_runtime(&runtime_path, rt) {
                return self.finish_attach(rt, None, None, None, info, Some(initial_snap), true);
            }
        }

        let Some(exe) = find_sidecar_exe() else {
            let msg = "Built-in Tailscale helper (darpan-net.exe) was not found alongside Darpan.exe."
                .to_string();
            self.publish(TailnetSnapshot {
                backend_state: "Error".to_string(),
                error: msg.clone(),
                ..Default::default()
            });
            return Err(msg);
        };

        std::fs::create_dir_all(&state_dir)
            .map_err(|e| format!("create tailnet state dir: {e}"))?;
        let hostname = sanitize_hostname(&local_computer_name());

        let mut cmd = Command::new(&exe);
        cmd.arg("--state-dir")
            .arg(&state_dir)
            .arg("--hostname")
            .arg(&hostname)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        if use_shared {
            cmd.arg("--shared").stdin(Stdio::null());
        } else {
            cmd.stdin(Stdio::piped());
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn darpan-net.exe: {e}"))?;

        let job = if use_shared {
            None
        } else {
            attach_kill_on_close_job(&child)
        };
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "darpan-net.exe stdout unavailable".to_string())?;

        // Read single startup JSON line from darpan-net.exe.
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read_res = reader.read_line(&mut line);
        let parsed_info: Result<StartupInfo, String> = match read_res {
            Ok(n) if n > 0 => serde_json::from_str::<StartupInfo>(line.trim())
                .map_err(|e| format!("parse darpan-net startup JSON: {e}")),
            Ok(_) => Err("darpan-net.exe exited before emitting startup info".to_string()),
            Err(e) => Err(format!("read darpan-net startup info: {e}")),
        };

        match parsed_info {
            Ok(info) if is_loopback_http_url(&info.ctl) && !info.token.is_empty() => {
                self.finish_attach(rt, Some(child), stdin, job, info, None, use_shared)
            }
            Ok(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err("darpan-net.exe returned an invalid control endpoint".to_string())
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                // On lock contention in shared mode (darpan-host.exe started darpan-net.exe
                // concurrently), retry attaching to runtime.json before surfacing an error.
                if use_shared {
                    for _ in 0..3 {
                        std::thread::sleep(Duration::from_millis(250));
                        if let Some((info, initial_snap)) = try_attach_runtime(&runtime_path, rt) {
                            return self.finish_attach(
                                rt,
                                None,
                                None,
                                None,
                                info,
                                Some(initial_snap),
                                true,
                            );
                        }
                    }
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_attach(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        child: Option<Child>,
        stdin: Option<ChildStdin>,
        job: Option<JobGuard>,
        info: StartupInfo,
        initial_snap: Option<TailnetSnapshot>,
        shared: bool,
    ) -> Result<(), String> {
        let ctl_url = info.ctl.clone();
        let token = info.token.clone();

        {
            let mut guard = self.running.lock().map_err(|_| "lock poisoned".to_string())?;
            *guard = Some(RunningSidecar {
                child,
                _stdin: stdin,
                _job: job,
                info,
                shared,
            });
        }

        if let Some(snap) = initial_snap {
            self.publish(snap);
        }

        let gen = self.sse_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.stop_sse.notify_waiters();

        // Spawn zero-poll SSE listener task.
        let this = Arc::clone(self);
        let runtime_path = app_data_dir().join("tailnet").join("runtime.json");
        rt.spawn(async move {
            this.sse_loop(ctl_url, token, shared, runtime_path, gen).await;
        });

        Ok(())
    }

    pub fn request_login(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        on_url: impl FnOnce(String) + Send + 'static,
    ) {
        let Some((ctl, token)) = self.control_endpoint() else {
            return;
        };
        if !is_loopback_http_url(&ctl) || token.bytes().any(|b| b < 0x21 || b >= 0x7f) {
            return;
        }
        if self.login_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let this = Arc::clone(self);
        let url = format!("{}/login", ctl.trim_end_matches('/'));
        let mut rx = self.rx.clone();
        rt.spawn(async move {
            struct Guard(Arc<TailnetController>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.login_in_flight.store(false, Ordering::Release);
                }
            }
            let _guard = Guard(this);

            let client = HttpClient::new();
            let _ = client
                .post_empty(&url, Some(&token), None, Duration::from_secs(5))
                .await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let snap = rx.borrow().clone();
                if snap.backend_state == "Running" {
                    return;
                }
                if url::Url::parse(&snap.auth_url)
                    .ok()
                    .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some())
                {
                    let auth = snap.auth_url;
                    // Run ShellExecuteW off the Tokio worker pool on a dedicated STA thread.
                    let _ = std::thread::spawn(move || on_url(auth));
                    return;
                }
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    return;
                }
                match tokio::time::timeout(rem, rx.changed()).await {
                    Ok(Ok(())) => {}
                    _ => return,
                }
            }
        });
    }

    pub fn logout(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        let Some((ctl, token)) = self.control_endpoint() else {
            return;
        };
        if !is_loopback_http_url(&ctl) {
            return;
        }
        let url = format!("{}/logout", ctl.trim_end_matches('/'));
        rt.spawn(async move {
            let client = HttpClient::new();
            let _ = client
                .post_empty(&url, Some(&token), None, Duration::from_secs(5))
                .await;
        });
    }

    pub fn shutdown(&self, rt: &tokio::runtime::Handle) {
        self.sse_gen.fetch_add(1, Ordering::AcqRel);
        self.stop_sse.notify_waiters();

        let running = self.running.lock().ok().and_then(|mut g| g.take());
        let Some(mut sidecar) = running else {
            return;
        };
        // In --shared mode, never kill the shared darpan-net.exe because darpan-host.exe may be
        // actively serving :443; closing our SSE connection lets darpan-net auto-exit in 3 s if idle.
        if sidecar.shared {
            return;
        }
        if is_loopback_http_url(&sidecar.info.ctl) {
            let url = format!("{}/shutdown", sidecar.info.ctl.trim_end_matches('/'));
            let token = sidecar.info.token.clone();
            let _ = rt.block_on(async move {
                let client = HttpClient::new();
                let _ = client
                    .post_empty(&url, Some(&token), None, Duration::from_secs(2))
                    .await;
            });
        }
        drop(sidecar._stdin);
        if let Some(ref mut child) = sidecar.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn publish(&self, snap: TailnetSnapshot) {
        let _ = self.tx.send(snap);
        if let Ok(guard) = self.on_update.lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }

    async fn sse_loop(
        self: Arc<Self>,
        mut ctl_url: String,
        mut token: String,
        shared: bool,
        runtime_path: PathBuf,
        gen: u64,
    ) {
        loop {
            if self.sse_gen.load(Ordering::Acquire) != gen
                || self.running.lock().map(|g| g.is_none()).unwrap_or(true)
            {
                break;
            }
            if !is_loopback_http_url(&ctl_url) {
                break;
            }
            let Ok(parsed) = url::Url::parse(&ctl_url) else {
                break;
            };
            let host = parsed
                .host_str()
                .unwrap_or("127.0.0.1")
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            let port = parsed.port_or_known_default().unwrap_or(80);
            let host_hdr = if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };

            if let Ok(mut stream) = TcpStream::connect((host.as_str(), port)).await {
                let _ = stream.set_nodelay(true);
                let req = format!(
                    "GET /events HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {token}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n"
                );
                if stream.write_all(req.as_bytes()).await.is_ok() {
                    let mut reader = TokioBufReader::new(stream);
                    let mut line = String::new();
                    let mut status_ok = false;
                    let mut headers_ok = false;
                    let mut first_line = true;
                    loop {
                        line.clear();
                        let read_res = tokio::select! {
                            _ = self.stop_sse.notified() => {
                                if self.sse_gen.load(Ordering::Acquire) != gen {
                                    return;
                                }
                                continue;
                            }
                            r = reader.read_line(&mut line) => r,
                        };
                        match read_res {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if first_line {
                                    first_line = false;
                                    status_ok = line
                                        .split_whitespace()
                                        .nth(1)
                                        .is_some_and(|code| code == "200");
                                    if !status_ok {
                                        break;
                                    }
                                } else if line == "\r\n" || line == "\n" {
                                    headers_ok = status_ok;
                                    break;
                                }
                            }
                        }
                    }
                    if headers_ok {
                        loop {
                            line.clear();
                            let read_res = tokio::select! {
                                _ = self.stop_sse.notified() => {
                                    if self.sse_gen.load(Ordering::Acquire) != gen {
                                        return;
                                    }
                                    continue;
                                }
                                r = reader.read_line(&mut line) => r,
                            };
                            match read_res {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let trimmed = line.trim_end_matches(['\r', '\n']);
                                    if let Some(json_str) = trimmed.strip_prefix("data:") {
                                        if let Ok(snap) =
                                            serde_json::from_str::<TailnetSnapshot>(json_str.trim())
                                        {
                                            self.publish(snap);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if self.sse_gen.load(Ordering::Acquire) != gen
                || self.running.lock().map(|g| g.is_none()).unwrap_or(true)
            {
                break;
            }
            tokio::select! {
                _ = self.stop_sse.notified() => {
                    if self.sse_gen.load(Ordering::Acquire) != gen {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            // In shared mode, re-read runtime.json in case darpan-net.exe restarted on a new port.
            if shared {
                if let Some((next_info, snap)) = probe_runtime_async(&runtime_path).await {
                    ctl_url = next_info.ctl.clone();
                    token = next_info.token.clone();
                    if let Ok(mut guard) = self.running.lock() {
                        if let Some(ref mut sidecar) = *guard {
                            sidecar.info = next_info;
                        }
                    }
                    self.publish(snap);
                }
            }
        }
    }
}

fn try_attach_runtime(
    runtime_path: &Path,
    rt: &tokio::runtime::Handle,
) -> Option<(StartupInfo, TailnetSnapshot)> {
    rt.block_on(probe_runtime_async(runtime_path))
}

async fn probe_runtime_async(runtime_path: &Path) -> Option<(StartupInfo, TailnetSnapshot)> {
    let bytes = std::fs::read(runtime_path).ok()?;
    let info: StartupInfo = serde_json::from_slice(&bytes).ok()?;
    if !is_loopback_http_url(&info.ctl) || info.token.is_empty() {
        return None;
    }
    let url = format!("{}/status", info.ctl.trim_end_matches('/'));
    let client = HttpClient::new();
    let resp = client
        .get_bytes(&url, Some(&info.token), None, Duration::from_millis(500))
        .await
        .ok()?;
    if resp.status != 200 {
        return None;
    }
    let snap: TailnetSnapshot = serde_json::from_slice(&resp.body).ok()?;
    Some((info, snap))
}

pub fn find_sidecar_exe() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("darpan-net.exe");
            if sibling.is_file() {
                return Some(sibling);
            }
            // Development layout fallback: windows/target/<triple>/<profile>/darpan-win.exe
            for anc in dir.ancestors().take(5) {
                let candidate = anc.join("tailnet").join("darpan-net.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn attach_kill_on_close_job(child: &Child) -> Option<JobGuard> {
    unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok.is_err() {
            let _ = CloseHandle(job);
            return None;
        }
        let proc_handle = HANDLE(child.as_raw_handle());
        if AssignProcessToJobObject(job, proc_handle).is_err() {
            let _ = CloseHandle(job);
            return None;
        }
        Some(JobGuard(job))
    }
}

/// Derives a DNS-safe `darpan-<slug>` hostname (max 50-char slug), matching
/// `windows/tailnet/main.go` and `mac/Sources/Darpan/Tailnet.swift` so Darpan never clashes
/// with official Tailscale Desktop.
fn sanitize_hostname(raw: &str) -> String {
    let cleaned = raw.to_lowercase().replace(['\'', '\u{2019}'], "");
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in cleaned.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let mut slug = out.trim_matches('-').to_string();
    if slug.len() > 50 {
        slug.truncate(50);
        slug = slug.trim_end_matches('-').to_string();
    }
    if slug.is_empty() {
        slug = "windows".to_string();
    }
    format!("darpan-{slug}")
}
