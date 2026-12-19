//! Local control bridge between the Full App (`Darpan.exe`) and the unidirectional Windows host
//! daemon (`darpan-host.exe`) via `%LOCALAPPDATA%\Darpan\host-ctl.json`, Bearer-authenticated
//! loopback `/ctl/*` HTTP endpoints, and zero-polling SSE (`GET /ctl/events`).

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};

use crate::net::{is_loopback_http_url, HttpClient};
use crate::settings::app_data_dir;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("DarpanHost");

#[derive(Debug, Clone, Deserialize)]
struct HostCtlFile {
    #[allow(dead_code)]
    pid: u32,
    ctl: String,
    token: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostSessionInfo {
    pub sid: String,
    pub client: String,
    pub source: String,
    pub user: String,
    pub since: f64,
    pub watching: bool,
    pub fps: f64,
    pub kbps: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostCtlSnapshot {
    pub running: bool,
    pub listening_port: u16,
    pub serve_state: String,
    pub serve_url: String,
    pub serve_error: String,
    pub serve_help_url: String,
    pub auth_url: String,
    pub has_password: bool,
    pub autostart: bool,
    pub gpu: String,
    pub enc: String,
    pub sessions: Vec<HostSessionInfo>,
}

impl HostCtlSnapshot {
    fn offline(autostart: bool, has_password: bool, error: String) -> Self {
        let serve_state = if error.is_empty() { "off" } else { "error" };
        Self {
            running: false,
            serve_state: serve_state.to_string(),
            serve_error: error,
            has_password,
            autostart,
            ..Default::default()
        }
    }

    /// Formats the host snapshot for the Connect UI `state.host` payload (`connect.js`).
    /// Omits `"password"` unless `revealed_password` is `Some(...)` so routine SSE pushes never
    /// expose or disturb a user-revealed password.
    pub fn to_ui_json(&self, installed: bool, revealed_password: Option<&str>) -> Value {
        let serve_state = if self.serve_state.is_empty() {
            if self.running {
                "running"
            } else {
                "off"
            }
        } else {
            self.serve_state.as_str()
        };
        let mut obj = serde_json::Map::new();
        obj.insert("installed".into(), Value::Bool(installed));
        obj.insert("running".into(), Value::Bool(self.running));
        obj.insert("serveState".into(), Value::String(serve_state.to_string()));
        obj.insert("url".into(), Value::String(self.serve_url.clone()));
        obj.insert("serveError".into(), Value::String(self.serve_error.clone()));
        obj.insert("helpUrl".into(), Value::String(self.serve_help_url.clone()));
        obj.insert("authUrl".into(), Value::String(self.auth_url.clone()));
        obj.insert("hasPassword".into(), Value::Bool(self.has_password));
        obj.insert("autostart".into(), Value::Bool(self.autostart));
        obj.insert(
            "sessions".into(),
            serde_json::to_value(&self.sessions).unwrap_or_else(|_| Value::Array(Vec::new())),
        );
        if let Some(pw) = revealed_password {
            obj.insert("password".into(), Value::String(pw.to_string()));
        }
        Value::Object(obj)
    }
}

/// Locates `darpan-host.exe` next to `Darpan.exe` (`capabilities.canHost`).
pub fn find_host_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join("darpan-host.exe");
    candidate.is_file().then_some(candidate)
}

pub fn host_ctl_path() -> PathBuf {
    app_data_dir().join("host-ctl.json")
}

fn host_auth_exists() -> bool {
    app_data_dir().join("host-auth.json").is_file()
}

struct StartingGuard(Arc<AtomicBool>);
impl Drop for StartingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct HostController {
    installed: bool,
    http: HttpClient,
    endpoint: Mutex<Option<HostCtlFile>>,
    snapshot: Mutex<HostCtlSnapshot>,
    starting: Arc<AtomicBool>,
    cancel_start: AtomicBool,
    sse_gen: AtomicU64,
    stop_sse: Arc<Notify>,
    on_update: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl HostController {
    pub fn new() -> Arc<Self> {
        let installed = find_host_exe().is_some();
        let initial = HostCtlSnapshot::offline(
            read_autostart_enabled(),
            host_auth_exists(),
            String::new(),
        );
        Arc::new(Self {
            installed,
            http: HttpClient::new(),
            endpoint: Mutex::new(None),
            snapshot: Mutex::new(initial),
            starting: Arc::new(AtomicBool::new(false)),
            cancel_start: AtomicBool::new(false),
            sse_gen: AtomicU64::new(0),
            stop_sse: Arc::new(Notify::new()),
            on_update: Mutex::new(None),
        })
    }

    pub fn is_installed(&self) -> bool {
        self.installed
    }

    pub fn set_update_callback(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut g) = self.on_update.lock() {
            *g = cb;
        }
    }

    pub fn snapshot(&self) -> HostCtlSnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Probes `%LOCALAPPDATA%\Darpan\host-ctl.json` once when the Connect window opens and attaches
    /// a zero-polling SSE stream ONLY if `darpan-host.exe` is currently alive.
    pub fn attach_ui(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        if !self.installed {
            return;
        }
        let gen = self.bump_sse_gen();
        let this = Arc::clone(self);
        rt.spawn(async move {
            match this.probe_ctl().await {
                Some((ep, snap)) => {
                    if this.sse_gen.load(Ordering::Acquire) != gen {
                        return;
                    }
                    this.set_endpoint(Some(ep.clone()));
                    this.publish(snap);
                    this.run_sse_loop(ep, gen).await;
                }
                None => {
                    if this.sse_gen.load(Ordering::Acquire) != gen {
                        return;
                    }
                    this.set_endpoint(None);
                    let cur_err = this
                        .snapshot
                        .lock()
                        .map(|g| g.serve_error.clone())
                        .unwrap_or_default();
                    this.publish(HostCtlSnapshot::offline(
                        read_autostart_enabled(),
                        host_auth_exists(),
                        cur_err,
                    ));
                }
            }
        });
    }

    /// Stops the Connect UI SSE stream cleanly when the Connect window closes (zero idle work).
    pub fn detach_ui(&self) {
        self.set_update_callback(None);
        let _ = self.bump_sse_gen();
    }

    /// Starts `darpan-host.exe --headless` (or attaches if already running) without blocking UI.
    pub fn start_host(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        if !self.installed {
            return;
        }
        if self
            .starting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let guard = StartingGuard(Arc::clone(&self.starting));
        self.cancel_start.store(false, Ordering::SeqCst);
        let gen = self.bump_sse_gen();
        let this = Arc::clone(self);
        rt.spawn(async move {
            let _guard = guard;
            // 1) Attach directly if darpan-host.exe is already running (e.g. from tray/autostart).
            if let Some((ep, snap)) = this.probe_ctl().await {
                if this.cancel_start.load(Ordering::Acquire) || this.sse_gen.load(Ordering::Acquire) != gen {
                    return;
                }
                this.set_endpoint(Some(ep.clone()));
                this.publish(snap);
                drop(_guard);
                this.run_sse_loop(ep, gen).await;
                return;
            }

            let Some(exe) = find_host_exe() else {
                this.publish(HostCtlSnapshot::offline(
                    read_autostart_enabled(),
                    host_auth_exists(),
                    "darpan-host.exe was not found alongside Darpan.exe.".to_string(),
                ));
                return;
            };

            let autostart = read_autostart_enabled();
            let has_pw = host_auth_exists();
            this.publish(HostCtlSnapshot {
                running: true,
                serve_state: "starting".to_string(),
                has_password: has_pw,
                autostart,
                ..Default::default()
            });

            let mut child = match Command::new(&exe)
                .arg("--headless")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    this.publish(HostCtlSnapshot::offline(
                        read_autostart_enabled(),
                        host_auth_exists(),
                        format!("Could not start Darpan Host: {e}"),
                    ));
                    return;
                }
            };

            // Wait up to ~8 s for darpan-host.exe to publish host-ctl.json and answer /ctl/status.
            for _ in 0..53 {
                if this.cancel_start.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                if let Ok(Some(status)) = child.try_wait() {
                    this.publish(HostCtlSnapshot::offline(
                        read_autostart_enabled(),
                        host_auth_exists(),
                        format!("Darpan Host exited early ({status})."),
                    ));
                    return;
                }
                if let Some((ep, snap)) = this.probe_ctl().await {
                    if this.cancel_start.load(Ordering::Acquire) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    this.set_endpoint(Some(ep.clone()));
                    this.publish(snap);
                    drop(_guard);
                    if this.sse_gen.load(Ordering::Acquire) == gen {
                        this.run_sse_loop(ep, gen).await;
                    }
                    return;
                }
                tokio::select! {
                    _ = this.stop_sse.notified() => {
                        if this.cancel_start.load(Ordering::Acquire) {
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(150)) => {}
                }
            }

            this.publish(HostCtlSnapshot::offline(
                read_autostart_enabled(),
                host_auth_exists(),
                "Timed out waiting for Darpan Host to start.".to_string(),
            ));
        });
    }

    /// Gracefully stops `darpan-host.exe` via `POST /ctl/shutdown`.
    pub fn stop_host(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        self.cancel_start.store(true, Ordering::SeqCst);
        let _ = self.bump_sse_gen();
        let this = Arc::clone(self);
        rt.spawn(async move {
            let ep = this
                .take_endpoint()
                .or_else(read_host_ctl_file);
            if let Some(ep) = ep {
                if is_loopback_http_url(&ep.ctl) && !ep.token.is_empty() {
                    let url = format!("{}/ctl/shutdown", ep.ctl.trim_end_matches('/'));
                    let _ = this
                        .http
                        .post_empty(&url, Some(&ep.token), None, Duration::from_secs(3))
                        .await;
                }
            }
            this.publish(HostCtlSnapshot::offline(
                read_autostart_enabled(),
                host_auth_exists(),
                String::new(),
            ));
        });
    }

    /// Fetches the plaintext access password via `GET /ctl/password` on explicit Reveal / Copy.
    pub fn fetch_password<F>(self: &Arc<Self>, rt: &tokio::runtime::Handle, on_done: F)
    where
        F: FnOnce(Option<String>) + Send + 'static,
    {
        let this = Arc::clone(self);
        rt.spawn(async move {
            let Some(ep) = this.resolve_endpoint().await else {
                on_done(None);
                return;
            };
            let url = format!("{}/ctl/password", ep.ctl.trim_end_matches('/'));
            let pw = match this
                .http
                .get_bytes(&url, Some(&ep.token), None, Duration::from_secs(3))
                .await
            {
                Ok(resp) if resp.status == 200 => serde_json::from_slice::<Value>(&resp.body)
                    .ok()
                    .and_then(|v| v.get("password")?.as_str().map(str::to_string))
                    .filter(|s| !s.is_empty()),
                _ => None,
            };
            on_done(pw);
        });
    }

    /// Sets a custom host password via `POST /ctl/password {"password": "..."}`.
    pub fn set_password(self: &Arc<Self>, rt: &tokio::runtime::Handle, password: String) {
        if password.chars().count() < 8 {
            return;
        }
        let body = json!({ "password": password }).to_string();
        self.post_ctl_and_refresh(rt, "/ctl/password", body.into_bytes(), Duration::from_secs(5));
    }

    /// Generates a new random host password via `POST /ctl/password {"generate": true}`.
    pub fn generate_password(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        let body = br#"{"generate":true}"#.to_vec();
        self.post_ctl_and_refresh(rt, "/ctl/password", body, Duration::from_secs(5));
    }

    /// Disconnects one viewer session (`Some(sid)`) or all viewers (`None`) via `POST /ctl/kick`.
    pub fn kick_session(self: &Arc<Self>, rt: &tokio::runtime::Handle, sid: Option<String>) {
        let body = json!({ "sid": sid }).to_string();
        self.post_ctl_and_refresh(rt, "/ctl/kick", body.into_bytes(), Duration::from_secs(3));
    }

    /// Updates `Start Darpan Host at sign-in` via `POST /ctl/autostart` when running, or directly
    /// in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\DarpanHost` when currently stopped.
    pub fn set_autostart(self: &Arc<Self>, rt: &tokio::runtime::Handle, enabled: bool) {
        let this = Arc::clone(self);
        rt.spawn(async move {
            if let Some(ep) = this.resolve_endpoint().await {
                let url = format!("{}/ctl/autostart", ep.ctl.trim_end_matches('/'));
                let body = json!({ "enabled": enabled }).to_string();
                let res = this
                    .http
                    .post_json(&url, Some(&ep.token), body.as_bytes(), Duration::from_secs(3))
                    .await;
                if matches!(res, Ok(r) if (200..300).contains(&r.status)) {
                    this.refresh_status_from(&ep).await;
                    return;
                }
            }
            if let Some(exe) = find_host_exe() {
                if write_autostart_enabled(enabled, &exe).is_ok() {
                    let mut snap = this.snapshot();
                    snap.autostart = enabled;
                    this.publish(snap);
                }
            }
        });
    }

    fn post_ctl_and_refresh(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        path: &'static str,
        body: Vec<u8>,
        timeout: Duration,
    ) {
        let this = Arc::clone(self);
        rt.spawn(async move {
            let Some(ep) = this.resolve_endpoint().await else {
                return;
            };
            let url = format!("{}{path}", ep.ctl.trim_end_matches('/'));
            let _ = this
                .http
                .post_json(&url, Some(&ep.token), &body, timeout)
                .await;
            this.refresh_status_from(&ep).await;
        });
    }

    async fn resolve_endpoint(&self) -> Option<HostCtlFile> {
        if let Some(ep) = self.endpoint.lock().ok().and_then(|g| g.clone()) {
            if is_loopback_http_url(&ep.ctl) && !ep.token.is_empty() {
                return Some(ep);
            }
        }
        let (ep, snap) = self.probe_ctl().await?;
        self.set_endpoint(Some(ep.clone()));
        self.publish(snap);
        Some(ep)
    }

    async fn refresh_status_from(&self, ep: &HostCtlFile) {
        if !is_loopback_http_url(&ep.ctl) || ep.token.is_empty() {
            return;
        }
        let url = format!("{}/ctl/status", ep.ctl.trim_end_matches('/'));
        if let Ok(resp) = self
            .http
            .get_bytes(&url, Some(&ep.token), None, Duration::from_secs(2))
            .await
        {
            if resp.status == 200 {
                if let Ok(snap) = serde_json::from_slice::<HostCtlSnapshot>(&resp.body) {
                    self.publish(snap);
                }
            }
        }
    }

    async fn probe_ctl(&self) -> Option<(HostCtlFile, HostCtlSnapshot)> {
        let ep = read_host_ctl_file()?;
        if !is_loopback_http_url(&ep.ctl) || ep.token.is_empty() {
            return None;
        }
        let url = format!("{}/ctl/status", ep.ctl.trim_end_matches('/'));
        let resp = self
            .http
            .get_bytes(&url, Some(&ep.token), None, Duration::from_millis(500))
            .await
            .ok()?;
        if resp.status != 200 {
            return None;
        }
        let snap: HostCtlSnapshot = serde_json::from_slice(&resp.body).ok()?;
        Some((ep, snap))
    }

    async fn run_sse_loop(self: Arc<Self>, mut ep: HostCtlFile, gen: u64) {
        loop {
            if self.sse_gen.load(Ordering::Acquire) != gen {
                return;
            }
            let Ok(parsed) = url::Url::parse(&ep.ctl) else {
                break;
            };
            if !is_loopback_http_url(&ep.ctl) {
                break;
            }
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
                    "GET /ctl/events HTTP/1.1\r\nHost: {host_hdr}\r\nAuthorization: Bearer {}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
                    ep.token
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
                                            serde_json::from_str::<HostCtlSnapshot>(json_str.trim())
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

            if self.sse_gen.load(Ordering::Acquire) != gen {
                return;
            }
            // Brief grace pause then re-probe once; if darpan-host.exe stopped, exit cleanly (0 Hz idle).
            tokio::select! {
                _ = self.stop_sse.notified() => {
                    if self.sse_gen.load(Ordering::Acquire) != gen {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
            if let Some((next_ep, snap)) = self.probe_ctl().await {
                ep = next_ep;
                self.set_endpoint(Some(ep.clone()));
                self.publish(snap);
            } else {
                self.set_endpoint(None);
                self.publish(HostCtlSnapshot::offline(
                    read_autostart_enabled(),
                    host_auth_exists(),
                    String::new(),
                ));
                return;
            }
        }
    }

    fn bump_sse_gen(&self) -> u64 {
        let gen = self.sse_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.stop_sse.notify_waiters();
        gen
    }

    fn set_endpoint(&self, ep: Option<HostCtlFile>) {
        if let Ok(mut g) = self.endpoint.lock() {
            *g = ep;
        }
    }

    fn take_endpoint(&self) -> Option<HostCtlFile> {
        self.endpoint.lock().ok().and_then(|mut g| g.take())
    }

    fn publish(&self, snap: HostCtlSnapshot) {
        if let Ok(mut g) = self.snapshot.lock() {
            *g = snap;
        }
        if let Ok(g) = self.on_update.lock() {
            if let Some(cb) = g.as_ref() {
                cb();
            }
        }
    }
}

fn read_host_ctl_file() -> Option<HostCtlFile> {
    let bytes = std::fs::read(host_ctl_path()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_autostart_enabled() -> bool {
    let mut cb = 0u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            RUN_VALUE,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut cb),
        )
    };
    rc.is_ok() && cb > 2
}

fn write_autostart_enabled(enabled: bool, host_exe: &Path) -> Result<(), String> {
    let mut hkey = HKEY::default();
    let open = if enabled {
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                Some(0),
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        }
    } else {
        unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                RUN_SUBKEY,
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
        }
    };
    if open.is_err() {
        if !enabled {
            return Ok(());
        }
        return Err(format!("RegCreateKeyExW(Run): {open:?}"));
    }
    let res = if enabled {
        let raw_path = host_exe.to_string_lossy();
        let clean_path = raw_path.strip_prefix(r"\\?\").unwrap_or(&raw_path);
        let cmd = format!("\"{clean_path}\" --tray --background");
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = unsafe {
            std::slice::from_raw_parts(
                wide.as_ptr().cast::<u8>(),
                wide.len() * std::mem::size_of::<u16>(),
            )
        };
        let rc = unsafe { RegSetValueExW(hkey, RUN_VALUE, Some(0), REG_SZ, Some(bytes)) };
        if rc.is_ok() {
            Ok(())
        } else {
            Err(format!("RegSetValueExW(DarpanHost): {rc:?}"))
        }
    } else {
        let _ = unsafe { RegDeleteValueW(hkey, RUN_VALUE) };
        Ok(())
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res
}
