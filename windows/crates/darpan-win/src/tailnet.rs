//! Manages the pure-Go `darpan-net.exe` Tailscale (tsnet) sidecar inside a Win32 Job Object
//! and streams state/peer updates over its loopback SSE control API (zero steady-state polling).

use std::io::{BufRead, BufReader};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::net::{HttpClient, Socks5Config};
use crate::settings::{app_data_dir, local_computer_name};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Deserialize)]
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
    child: Child,
    _stdin: Option<ChildStdin>,
    _job: Option<JobGuard>,
    info: StartupInfo,
}

pub struct TailnetController {
    running: Mutex<Option<RunningSidecar>>,
    tx: watch::Sender<TailnetSnapshot>,
    rx: watch::Receiver<TailnetSnapshot>,
    on_update: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl TailnetController {
    pub fn new() -> Arc<Self> {
        let (tx, rx) = watch::channel(TailnetSnapshot::default());
        Arc::new(Self {
            running: Mutex::new(None),
            tx,
            rx,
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

    /// Starts `darpan-net.exe` if not already running and subscribes to its `/events` SSE feed.
    pub fn ensure_started(self: &Arc<Self>, rt: &tokio::runtime::Handle) -> Result<(), String> {
        {
            let guard = self.running.lock().map_err(|_| "lock poisoned".to_string())?;
            if guard.is_some() {
                return Ok(());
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

        let state_dir = app_data_dir().join("tailnet");
        std::fs::create_dir_all(&state_dir)
            .map_err(|e| format!("create tailnet state dir: {e}"))?;
        let hostname = sanitize_hostname(&local_computer_name());

        let mut child = Command::new(&exe)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--hostname")
            .arg(&hostname)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("spawn darpan-net.exe: {e}"))?;

        let job = attach_kill_on_close_job(&child);
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "darpan-net.exe stdout unavailable".to_string())?;

        // Read single startup JSON line from darpan-net.exe.
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("read darpan-net startup info: {e}"))?;
        let info: StartupInfo = serde_json::from_str(line.trim()).map_err(|e| {
            let _ = child.kill();
            format!("parse darpan-net startup JSON: {e}")
        })?;

        let ctl_url = info.ctl.clone();
        let token = info.token.clone();

        {
            let mut guard = self.running.lock().map_err(|_| "lock poisoned".to_string())?;
            *guard = Some(RunningSidecar {
                child,
                _stdin: stdin,
                _job: job,
                info,
            });
        }

        // Spawn zero-poll SSE listener task.
        let this = Arc::clone(self);
        rt.spawn(async move {
            this.sse_loop(ctl_url, token).await;
        });

        Ok(())
    }

    pub fn logout(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        let Some((ctl, token)) = self.control_endpoint() else {
            return;
        };
        let url = format!("{}/logout", ctl.trim_end_matches('/'));
        rt.spawn(async move {
            let client = HttpClient::new();
            let _ = client
                .post_empty(&url, Some(&token), None, Duration::from_secs(5))
                .await;
        });
    }

    pub fn shutdown(&self, rt: &tokio::runtime::Handle) {
        let running = self.running.lock().ok().and_then(|mut g| g.take());
        let Some(mut sidecar) = running else {
            return;
        };
        let url = format!("{}/shutdown", sidecar.info.ctl.trim_end_matches('/'));
        let token = sidecar.info.token.clone();
        let _ = rt.block_on(async move {
            let client = HttpClient::new();
            let _ = client
                .post_empty(&url, Some(&token), None, Duration::from_secs(2))
                .await;
        });
        drop(sidecar._stdin);
        let _ = sidecar.child.kill();
        let _ = sidecar.child.wait();
    }

    fn publish(&self, snap: TailnetSnapshot) {
        let _ = self.tx.send(snap);
        if let Ok(guard) = self.on_update.lock() {
            if let Some(cb) = guard.as_ref() {
                cb();
            }
        }
    }

    async fn sse_loop(self: Arc<Self>, ctl_url: String, token: String) {
        let Ok(parsed) = url::Url::parse(&ctl_url) else {
            return;
        };
        let host = parsed.host_str().unwrap_or("127.0.0.1").to_string();
        let port = parsed.port_or_known_default().unwrap_or(80);
        loop {
            if self.running.lock().map(|g| g.is_none()).unwrap_or(true) {
                break;
            }
            if let Ok(mut stream) = TcpStream::connect((host.as_str(), port)).await {
                let _ = stream.set_nodelay(true);
                let req = format!(
                    "GET /events HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {token}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n"
                );
                if stream.write_all(req.as_bytes()).await.is_ok() {
                    let mut reader = TokioBufReader::new(stream);
                    let mut line = String::new();
                    // Skip HTTP status + headers until blank line.
                    let mut headers_ok = false;
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if line == "\r\n" || line == "\n" {
                                    headers_ok = true;
                                    break;
                                }
                            }
                        }
                    }
                    if headers_ok {
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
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
            if self.running.lock().map(|g| g.is_none()).unwrap_or(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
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

fn sanitize_hostname(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('-');
    if trimmed.is_empty() {
        "darpan-windows".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}
