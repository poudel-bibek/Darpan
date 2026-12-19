//! Isolated loopback Control API (`127.0.0.1:0`, 24-byte Bearer token in
//! `%LOCALAPPDATA%\Darpan\host-ctl.json` with current-user DACL) implementing `#81 §3`,
//! HKCU autostart registry management, and `darpan-net.exe` attachment/spawn (`#81 §1`).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::auth::write_private_file;
use crate::default_tailnet_hostname;
use crate::session::{HostHub, TailnetSnapshot};
use crate::{random_bytes, unix_secs};

/// Appends a single timestamped diagnostic line to `<data_dir>/host.log` (capped at 256 KiB).
pub fn append_host_log(data_dir: &Path, msg: &str) {
    use std::io::Write;
    let _ = fs::create_dir_all(data_dir);
    let path = data_dir.join("host.log");
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > 256 * 1024 {
            let _ = fs::remove_file(&path);
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let clean = msg.replace(['\r', '\n'], " ");
        let _ = writeln!(f, "[{}] {clean}", unix_secs());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostControlInfo {
    pub pid: u32,
    pub ctl: String,
    pub token: String,
}

/// Active control server metadata & cleanup guard (`host-ctl.json` deleted on drop only if it
/// still belongs to this process's PID).
pub struct ControlServerHandle {
    pub addr: SocketAddr,
    pub token: String,
    pid: u32,
    ctl_file: Option<PathBuf>,
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        if let Some(ref p) = self.ctl_file {
            let owned = fs::read(p)
                .ok()
                .and_then(|b| serde_json::from_slice::<HostControlInfo>(&b).ok())
                .is_some_and(|info| info.pid == self.pid && info.token == self.token);
            if owned {
                let _ = fs::remove_file(p);
            }
        }
    }
}

/// Starts the isolated loopback `/ctl/*` HTTP + SSE server on `127.0.0.1:0`.
pub async fn start_control_server(
    hub: Arc<HostHub>,
    ctl_file: Option<PathBuf>,
) -> io::Result<ControlServerHandle> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let token = B64URL.encode(random_bytes::<24>());
    let ctl_url = format!("http://{addr}");
    let pid = std::process::id();

    if let Some(ref p) = ctl_file {
        let info = HostControlInfo {
            pid,
            ctl: ctl_url,
            token: token.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&info) {
            if let Err(e) = write_private_file(p, &bytes) {
                append_host_log(
                    &hub.cfg.data_dir,
                    &format!("failed to write {}: {e}", p.display()),
                );
            }
        }
    }

    let tok_arc = Arc::new(token.clone());
    tokio::spawn(async move {
        let mut shutdown_rx = hub.subscribe_shutdown();
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { continue };
                    let _ = stream.set_nodelay(true);
                    let hub_c = Arc::clone(&hub);
                    let tok_c = Arc::clone(&tok_arc);
                    tokio::spawn(async move {
                        handle_ctl_conn(stream, hub_c, tok_c).await;
                    });
                }
            }
        }
    });

    Ok(ControlServerHandle {
        addr,
        token,
        pid,
        ctl_file,
    })
}

fn check_bearer(auth_hdr: Option<&str>, expected: &str) -> bool {
    let Some(raw) = auth_hdr else { return false };
    let Some((scheme, tok)) = raw.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return false;
    }
    let given = tok.trim().as_bytes();
    let exp = expected.as_bytes();
    given.len() == exp.len() && bool::from(given.ct_eq(exp))
}

async fn write_ctl_json(stream: &mut TcpStream, status: u16, reason: &str, val: &Value) {
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.flush().await;
}

async fn handle_ctl_conn(mut stream: TcpStream, hub: Arc<HostHub>, expected_token: Arc<String>) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > 16 * 1024 {
            return;
        }
        match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let body_prefix = buf[head_end + 4..].to_vec();

    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else { return };
    let mut parts = req_line.split(' ');
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };
    let path = target.split('?').next().unwrap_or(target);

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    if !check_bearer(headers.get("authorization").map(String::as_str), &expected_token) {
        write_ctl_json(&mut stream, 401, "Unauthorized", &json!({"e":"unauthorized"})).await;
        return;
    }

    let content_len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0)
        .min(64 * 1024);
    let mut body = body_prefix;
    if body.len() < content_len {
        let need = content_len - body.len();
        let mut rest = vec![0u8; need];
        if tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut rest))
            .await
            .is_err()
        {
            return;
        }
        body.extend_from_slice(&rest);
    }
    body.truncate(content_len);

    match (method, path) {
        ("GET", "/ctl/status") => {
            let status = hub.ctl_status(get_autostart() || crate::service::is_running_as_system());
            write_ctl_json(&mut stream, 200, "OK", &status).await;
        }
        ("GET", "/ctl/events") => {
            // Zero-Hz idle SSE stream: sends initial snapshot and wakes strictly on state change.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let mut rx = hub.subscribe_ctl();
            let mut shut = hub.subscribe_shutdown();
            let init = hub.ctl_status(get_autostart() || crate::service::is_running_as_system());
            let first = format!("data: {init}\n\n");
            if stream.write_all(first.as_bytes()).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    _ = shut.recv() => break,
                    ev = rx.recv() => {
                        match ev {
                            Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let snap = hub.ctl_status(get_autostart() || crate::service::is_running_as_system());
                                let chunk = format!("data: {snap}\n\n");
                                if stream.write_all(chunk.as_bytes()).await.is_err()
                                    || stream.flush().await.is_err()
                                {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        }
        ("GET", "/ctl/password") => {
            let pw = hub
                .auth
                .lock()
                .unwrap()
                .visible_password()
                .map(str::to_string);
            write_ctl_json(&mut stream, 200, "OK", &json!({ "password": pw })).await;
        }
        ("POST", "/ctl/password") => {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let res = if parsed.get("generate").and_then(Value::as_bool) == Some(true) {
                hub.auth.lock().unwrap().generate()
            } else if let Some(pw) = parsed.get("password").and_then(Value::as_str) {
                hub.auth.lock().unwrap().set_password(pw, true).map(|()| pw.to_string())
            } else {
                Err("expected {\"password\":\"...\"} or {\"generate\":true}".into())
            };
            match res {
                Ok(pw) => {
                    hub.kick(None, "password changed");
                    hub.notify_ctl();
                    write_ctl_json(&mut stream, 200, "OK", &json!({ "password": pw })).await;
                }
                Err(e) => {
                    write_ctl_json(&mut stream, 400, "Bad Request", &json!({ "e": e })).await;
                }
            }
        }
        ("POST", "/ctl/kick") => {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let sid = parsed.get("sid").and_then(Value::as_str);
            hub.kick(sid, "disconnected by host");
            write_ctl_json(&mut stream, 200, "OK", &json!({ "ok": true })).await;
        }
        ("POST", "/ctl/autostart") => {
            if crate::service::is_running_as_system() {
                write_ctl_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"e":"managed by Windows Service"}),
                )
                .await;
                return;
            }
            let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let Some(enabled) = parsed.get("enabled").and_then(Value::as_bool) else {
                write_ctl_json(&mut stream, 400, "Bad Request", &json!({"e":"missing enabled"})).await;
                return;
            };
            match set_autostart(enabled) {
                Ok(()) => {
                    hub.notify_ctl();
                    write_ctl_json(&mut stream, 200, "OK", &json!({ "autostart": enabled })).await;
                }
                Err(e) => {
                    write_ctl_json(&mut stream, 500, "Internal Server Error", &json!({ "e": e })).await;
                }
            }
        }
        ("POST", "/ctl/shutdown") => {
            write_ctl_json(&mut stream, 200, "OK", &json!({ "ok": true })).await;
            hub.request_shutdown("host shutting down");
        }
        _ => {
            write_ctl_json(&mut stream, 404, "Not Found", &json!({ "e": "notfound" })).await;
        }
    }
}

// ========================================================================= Autostart (HKCU Run)

#[cfg(windows)]
pub fn get_autostart() -> bool {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ,
    };
    use windows_core::w;
    let mut size: u32 = 0;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            w!("DarpanHost"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    };
    err == ERROR_SUCCESS && size > 2
}

#[cfg(not(windows))]
pub fn get_autostart() -> bool {
    false
}

#[cfg(windows)]
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows_core::{w, PCWSTR};

    let mut hkey = HKEY::default();
    let err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run"),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW failed: {err:?}"));
    }
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
    let _g = KeyGuard(hkey);

    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let cmd = format!("\"{}\" --tray --background", exe.display());
        let mut wide: Vec<u16> = std::ffi::OsStr::new(&cmd).encode_wide().collect();
        wide.push(0);
        let bytes = unsafe { core::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        let err = unsafe { RegSetValueExW(hkey, w!("DarpanHost"), None, REG_SZ, Some(bytes)) };
        if err != ERROR_SUCCESS {
            return Err(format!("RegSetValueExW failed: {err:?}"));
        }
    } else {
        let err = unsafe { RegDeleteValueW(hkey, w!("DarpanHost")) };
        if err != ERROR_SUCCESS && err != ERROR_FILE_NOT_FOUND {
            return Err(format!("RegDeleteValueW failed: {err:?}"));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn set_autostart(_enabled: bool) -> Result<(), String> {
    Ok(())
}

// ========================================================================= darpan-net.exe sidecar

#[derive(Debug, Clone, Deserialize)]
struct SidecarRuntime {
    ctl: String,
    token: String,
}

/// Locates `darpan-net.exe` (or `darpan-net` on Unix) next to the running binary.
pub fn find_tailnet_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    for name in ["darpan-net.exe", "darpan-net"] {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Triggers an interactive Tailscale login URL refresh (`POST /login`) on the running sidecar,
/// or wakes the tailnet supervisor for an immediate retry if no sidecar is currently attached.
pub async fn request_tailnet_login(hub: &HostHub) -> bool {
    if let Some((ctl, tok)) = hub.sidecar_endpoint() {
        if post_sidecar_json(&ctl, &tok, "/login", &json!({}))
            .await
            .unwrap_or(false)
        {
            return true;
        }
    }
    hub.request_tailnet_retry();
    false
}

/// Manages attachment to a shared `darpan-net.exe` via `runtime.json` or spawning a dedicated
/// sidecar, subscribing to its `GET /events` SSE stream (`#81 §1`), with bounded retry backoff
/// on transient startup/SSE drops and clean `/serve/stop` + child shutdown on exit.
pub fn spawn_tailnet_supervisor(hub: Arc<HostHub>, upstream_port: u16) -> JoinHandle<()> {
    tokio::spawn(async move {
        let state_dir = hub.cfg.data_dir.join("tailnet");
        let runtime_path = state_dir.join("runtime.json");
        let upstream = format!("http://127.0.0.1:{upstream_port}");
        let mut shutdown_rx = hub.subscribe_shutdown();
        let mut retry_rx = hub.subscribe_tailnet_retry();
        let mut backoff_secs: u64 = 2;

        loop {
            hub.set_sidecar_endpoint(None);
            hub.set_proxy_trusted(false);

            // 1) Try attaching to an already-running shared darpan-net.exe or spawn one,
            //    cancelling immediately if shutdown is requested during startup.
            let missing_bin = find_tailnet_binary().is_none();
            let conn = tokio::select! {
                _ = shutdown_rx.recv() => return,
                res = async {
                    if !crate::service::is_running_as_system() {
                        if let Some((ctl, tok)) = try_attach_runtime(&runtime_path, &upstream).await {
                            return Ok((ctl, tok, None, true));
                        }
                    }
                    let Some(bin) = find_tailnet_binary() else {
                        return Err("darpan-net.exe not found next to darpan-host.exe".to_string());
                    };
                    match spawn_sidecar(&bin, &state_dir, &upstream).await {
                        Ok((ctl, tok, child, shared)) => Ok((ctl, tok, Some(child), shared)),
                        Err(e) => {
                            // Retry attach once in case Full App raced us to spawn it (never in SYSTEM mode).
                            if !crate::service::is_running_as_system() {
                                if let Some((ctl, tok)) =
                                    try_attach_runtime(&runtime_path, &upstream).await
                                {
                                    return Ok((ctl, tok, None, true));
                                }
                            }
                            Err(e)
                        }
                    }
                } => res,
            };

            match conn {
                Err(e) => {
                    append_host_log(&hub.cfg.data_dir, &format!("tailnet error: {e}"));
                    hub.set_proxy_trusted(false);
                    hub.set_sidecar_endpoint(None);
                    hub.update_tailnet(TailnetSnapshot {
                        serve_state: "error".into(),
                        serve_error: e,
                        ..Default::default()
                    });
                    // Zero-idle guarantee: if darpan-net.exe is missing on disk, park until
                    // shutdown or manual retry rather than waking every 30s forever.
                    if missing_bin {
                        tokio::select! {
                            _ = shutdown_rx.recv() => return,
                            _ = retry_rx.recv() => {
                                backoff_secs = 2;
                                continue;
                            }
                        }
                    }
                }
                Ok((ctl_url, token, mut child_opt, is_shared)) => {
                    let started_at = std::time::Instant::now();
                    hub.set_sidecar_endpoint(Some((ctl_url.clone(), token.clone())));
                    append_host_log(
                        &hub.cfg.data_dir,
                        &format!("tailnet sidecar attached (shared={is_shared})"),
                    );

                    // 3) Follow GET /events SSE (0 Hz idle) until shutdown, manual retry, or SSE drop.
                    let should_exit = tokio::select! {
                        _ = shutdown_rx.recv() => {
                            hub.set_proxy_trusted(false);
                            hub.set_sidecar_endpoint(None);
                            let _ = post_sidecar_json(&ctl_url, &token, "/serve/stop", &json!({})).await;
                            // Only terminate standalone (non-shared) sidecars we exclusively own;
                            // shared helpers may also be serving Darpan.exe and self-exit via idle timeout.
                            if !is_shared {
                                if let Some(mut c) = child_opt.take() {
                                    let _ = post_sidecar_json(&ctl_url, &token, "/shutdown", &json!({})).await;
                                    let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
                                    let _ = c.kill().await;
                                }
                            }
                            true
                        }
                        _ = retry_rx.recv() => {
                            append_host_log(&hub.cfg.data_dir, "tailnet manual retry requested");
                            hub.set_proxy_trusted(false);
                            hub.set_sidecar_endpoint(None);
                            if !is_shared {
                                if let Some(mut c) = child_opt.take() {
                                    let _ = post_sidecar_json(&ctl_url, &token, "/shutdown", &json!({})).await;
                                    let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
                                    let _ = c.kill().await;
                                }
                            }
                            backoff_secs = 2;
                            continue;
                        }
                        _ = follow_sidecar_sse(Arc::clone(&hub), &ctl_url, &token) => {
                            append_host_log(&hub.cfg.data_dir, "tailnet SSE stream ended; scheduling reconnect");
                            hub.set_proxy_trusted(false);
                            hub.set_sidecar_endpoint(None);
                            hub.update_tailnet(TailnetSnapshot {
                                serve_state: "off".into(),
                                ..Default::default()
                            });
                            if !is_shared {
                                if let Some(mut c) = child_opt.take() {
                                    let _ = c.kill().await;
                                }
                            }
                            if started_at.elapsed() >= Duration::from_secs(10) {
                                backoff_secs = 2;
                            }
                            false
                        }
                    };
                    if should_exit {
                        return;
                    }
                }
            }

            // Wait with bounded backoff before retrying; wake immediately on shutdown or manual retry.
            let wait = Duration::from_secs(backoff_secs);
            backoff_secs = (backoff_secs * 2).min(30);
            tokio::select! {
                _ = shutdown_rx.recv() => return,
                _ = retry_rx.recv() => {
                    backoff_secs = 2;
                }
                _ = tokio::time::sleep(wait) => {}
            }
        }
    })
}

async fn try_attach_runtime(runtime_path: &Path, upstream: &str) -> Option<(String, String)> {
    let bytes = fs::read(runtime_path).ok()?;
    let rt: SidecarRuntime = serde_json::from_slice(&bytes).ok()?;
    if !is_safe_bearer_token(&rt.token) {
        return None;
    }
    let _ = parse_loopback_host_port(&rt.ctl)?;
    let ok = tokio::time::timeout(
        Duration::from_millis(500),
        get_sidecar_status(&rt.ctl, &rt.token),
    )
    .await
    .ok()??;
    if !ok {
        return None;
    }
    let started = tokio::time::timeout(
        Duration::from_secs(2),
        post_sidecar_json(
            &rt.ctl,
            &rt.token,
            "/serve/start",
            &json!({ "upstream": upstream }),
        ),
    )
    .await
    .ok()??;
    if !started {
        return None;
    }
    Some((rt.ctl, rt.token))
}

async fn spawn_sidecar(
    bin: &Path,
    state_dir: &Path,
    upstream: &str,
) -> Result<(String, String, tokio::process::Child, bool), String> {
    let _ = fs::create_dir_all(state_dir);
    // When installed alongside the Full App (`Darpan.exe`), launch `darpan-net.exe` in
    // `--shared` mode WITHOUT `--no-socks` or `kill_on_drop` so the desktop viewer can share
    // the same node and stay connected if `darpan-host.exe` exits first.
    let full_app_present = !crate::service::is_running_as_system()
        && bin
            .parent()
            .is_some_and(|dir| dir.join("Darpan.exe").is_file());

    let mut cmd = tokio::process::Command::new(bin);
    cmd.args([
        "--state-dir",
        &state_dir.to_string_lossy(),
        "--hostname",
        &default_tailnet_hostname(),
    ]);
    if full_app_present {
        cmd.arg("--shared")
            .args(["--serve-upstream", upstream])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    } else {
        cmd.arg("--no-socks")
            .args(["--serve-upstream", upstream])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
    }

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| format!("spawn darpan-net: {e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "darpan-net stdout missing".to_string())?;
    let stderr_buf = Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(mut stderr) = child.stderr.take() {
        let buf_c = Arc::clone(&stderr_buf);
        tokio::spawn(async move {
            let mut chunk = [0u8; 512];
            while let Ok(n) = stderr.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                if let Ok(mut s) = buf_c.lock() {
                    if s.len() < 4096 {
                        let text = String::from_utf8_lossy(&chunk[..n]);
                        for ch in text.chars() {
                            if s.len() + ch.len_utf8() > 4096 {
                                break;
                            }
                            s.push(ch);
                        }
                    }
                }
            }
        });
    }
    let format_err = |base: String| -> String {
        let extra = stderr_buf
            .lock()
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if extra.is_empty() {
            base
        } else {
            format!("{base} ({extra})")
        }
    };

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    match tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line)).await {
        Ok(Ok(0)) => {
            let _ = tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = child.kill().await;
            return Err(format_err("darpan-net exited before startup JSON".into()));
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            let _ = child.kill().await;
            return Err(format_err(format!("read darpan-net startup: {e}")));
        }
        Err(_) => {
            let _ = child.kill().await;
            return Err(format_err("darpan-net startup timed out (30s)".into()));
        }
    }
    let info: SidecarRuntime = match serde_json::from_str(line.trim()) {
        Ok(v) => v,
        Err(e) => {
            let _ = child.kill().await;
            return Err(format_err(format!("parse darpan-net startup JSON: {e}")));
        }
    };
    if parse_loopback_host_port(&info.ctl).is_none() || !is_safe_bearer_token(&info.token) {
        let _ = child.kill().await;
        return Err("darpan-net reported invalid control URL or token".into());
    }
    // Drain any subsequent stdout lines in background so darpan-net never blocks on a full pipe.
    tokio::spawn(async move {
        let mut sink = String::new();
        while let Ok(n) = reader.read_line(&mut sink).await {
            if n == 0 {
                break;
            }
            sink.clear();
        }
    });
    Ok((info.ctl, info.token, child, full_app_present))
}

pub fn is_safe_bearer_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| (0x21..0x7f).contains(&b))
}

/// Validates that a sidecar control URL uses plain `http` on a strict loopback address
/// with an explicit non-zero port, defeating SSRF via tampered `runtime.json`.
pub(crate) fn parse_loopback_host_port(ctl_url: &str) -> Option<String> {
    let u = url::Url::parse(ctl_url).ok()?;
    if u.scheme() != "http" {
        return None;
    }
    let port = u.port().filter(|&p| p > 0)?;
    match u.host()? {
        url::Host::Ipv4(ip) if ip.is_loopback() => Some(format!("{ip}:{port}")),
        url::Host::Ipv6(ip) if ip.is_loopback() => Some(format!("[{ip}]:{port}")),
        url::Host::Domain(d) if d.eq_ignore_ascii_case("localhost") => {
            Some(format!("127.0.0.1:{port}"))
        }
        _ => None,
    }
}

fn is_http_200_status(status_line: &str) -> bool {
    let mut parts = status_line.split_whitespace();
    let Some(ver) = parts.next() else {
        return false;
    };
    let Some(code) = parts.next() else {
        return false;
    };
    ver.starts_with("HTTP/1.") && code == "200"
}

async fn get_sidecar_status(ctl_url: &str, token: &str) -> Option<bool> {
    let addr = parse_loopback_host_port(ctl_url)?;
    let mut s = TcpStream::connect(&addr).await.ok()?;
    let req = format!(
        "GET /status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.ok()?;
    let mut reader = BufReader::new(s);
    let mut status_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut status_line))
        .await
        .ok()?
        .ok()?;
    if n == 0 {
        return Some(false);
    }
    Some(is_http_200_status(&status_line))
}

async fn post_sidecar_json(ctl_url: &str, token: &str, path: &str, body: &Value) -> Option<bool> {
    let addr = parse_loopback_host_port(ctl_url)?;
    let mut s = TcpStream::connect(&addr).await.ok()?;
    let bytes = serde_json::to_vec(body).ok()?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    s.write_all(req.as_bytes()).await.ok()?;
    s.write_all(&bytes).await.ok()?;
    s.flush().await.ok()?;
    let mut reader = BufReader::new(s);
    let mut status_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut status_line))
        .await
        .ok()?
        .ok()?;
    if n == 0 {
        return Some(false);
    }
    Some(is_http_200_status(&status_line))
}

/// Reads an SSE response body (supporting both identity and HTTP/1.1 `Transfer-Encoding: chunked`
/// framing used by Go `net/http` for >4 KiB tailnet status events), invoking `on_line` for each
/// complete line without trailing `\r\n`.
pub(crate) async fn read_sse_stream<R, F>(reader: &mut R, is_chunked: bool, mut on_line: F)
where
    R: AsyncBufRead + Unpin,
    F: FnMut(&str),
{
    const MAX_SSE_CHUNK: usize = 4 * 1024 * 1024;
    if !is_chunked {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => on_line(line.trim_end_matches(&['\r', '\n'][..])),
            }
        }
    }

    let mut pending: Vec<u8> = Vec::with_capacity(4096);
    let mut size_line = String::new();
    let mut trailer = String::new();
    loop {
        size_line.clear();
        match reader.read_line(&mut size_line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if hex.is_empty() {
            continue;
        }
        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if chunk_len == 0 {
            // Drain optional trailing headers until blank line.
            loop {
                trailer.clear();
                match reader.read_line(&mut trailer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if trailer == "\r\n" || trailer == "\n" => break,
                    Ok(_) => {}
                }
            }
            break;
        }
        if chunk_len > MAX_SSE_CHUNK || pending.len().saturating_add(chunk_len) > MAX_SSE_CHUNK {
            break;
        }
        let old_len = pending.len();
        pending.resize(old_len + chunk_len, 0);
        if reader.read_exact(&mut pending[old_len..]).await.is_err() {
            break;
        }
        // Consume CRLF following chunk payload.
        trailer.clear();
        if reader.read_line(&mut trailer).await.is_err() {
            break;
        }
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line_bytes);
            on_line(text.trim_end_matches(&['\r', '\n'][..]));
        }
    }
    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending);
        on_line(text.trim_end_matches(&['\r', '\n'][..]));
    }
}

async fn follow_sidecar_sse(hub: Arc<HostHub>, ctl_url: &str, token: &str) {
    let Some(addr) = parse_loopback_host_port(ctl_url) else {
        return;
    };
    let Ok(mut s) = TcpStream::connect(&addr).await else {
        return;
    };
    let req = format!(
        "GET /events HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept: text/event-stream\r\n\r\n"
    );
    if s.write_all(req.as_bytes()).await.is_err() {
        return;
    }
    let mut reader = BufReader::new(s);
    let mut status_line = String::new();
    match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut status_line)).await {
        Ok(Ok(n)) if n > 0 && is_http_200_status(&status_line) => {}
        _ => return,
    }
    let mut is_chunked = false;
    let mut line = String::new();
    // Parse HTTP response headers
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("transfer-encoding")
                        && v.to_ascii_lowercase().contains("chunked")
                    {
                        is_chunked = true;
                    }
                }
            }
        }
    }

    read_sse_stream(&mut reader, is_chunked, |sse_line| {
        if let Some(json_str) = sse_line.strip_prefix("data:") {
            if let Ok(v) = serde_json::from_str::<Value>(json_str.trim()) {
                let serve_state = v
                    .get("serve_state")
                    .and_then(Value::as_str)
                    .unwrap_or("off")
                    .to_string();
                let proxy_active = serve_state == "running";
                let snap = TailnetSnapshot {
                    serve_state,
                    serve_url: v
                        .get("serve_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    serve_error: v
                        .get("serve_error")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    serve_help_url: v
                        .get("serve_help_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    auth_url: v
                        .get("auth_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                };
                hub.set_proxy_trusted(proxy_active);
                hub.update_tailnet(snap);
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthStore;
    use crate::fs_server::FsBackend;
    use crate::session::HostConfig;

    #[tokio::test]
    async fn ctl_api_requires_bearer_token_and_serves_status_password_and_sse() {
        let auth = AuthStore::memory_only("initial-pw-99").unwrap();
        let dir = std::env::temp_dir().join(format!(
            "darpan-host-ctl-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let ctl_file = dir.join("host-ctl.json");
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (640, 360),
            data_dir: dir.clone(),
            listening_port: 47470,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);
        let handle = start_control_server(Arc::clone(&hub), Some(ctl_file.clone()))
            .await
            .unwrap();
        assert!(ctl_file.exists());

        // 1) Unauthorized request -> 401
        let mut s = TcpStream::connect(handle.addr).await.unwrap();
        s.write_all(b"GET /ctl/status HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 401"));

        // 2) Authorized GET /ctl/status
        let mut s = TcpStream::connect(handle.addr).await.unwrap();
        let req = format!(
            "GET /ctl/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            handle.token
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let txt = String::from_utf8_lossy(&resp);
        assert!(txt.starts_with("HTTP/1.1 200 OK"));
        assert!(txt.contains(r#""listening_port":47470"#));
        assert!(!txt.contains("initial-pw-99")); // password NEVER leaked in status/SSE!

        // 3) Authorized GET /ctl/password returns visible password
        let mut s = TcpStream::connect(handle.addr).await.unwrap();
        let req = format!(
            "GET /ctl/password HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            handle.token
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).contains("initial-pw-99"));

        // 4) Authorized POST /ctl/password {"generate":true}
        let mut s = TcpStream::connect(handle.addr).await.unwrap();
        let body = r#"{"generate":true}"#;
        let req = format!(
            "POST /ctl/password HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\n\r\n{body}",
            handle.token,
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let txt = String::from_utf8_lossy(&resp);
        assert!(txt.starts_with("HTTP/1.1 200 OK"));
        assert!(!txt.contains("initial-pw-99"));

        // 5) SSE initial event delivered immediately
        let mut s = TcpStream::connect(handle.addr).await.unwrap();
        let req = format!(
            "GET /ctl/events HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\r\n",
            handle.token
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(s);
        let mut sse_data = String::new();
        for _ in 0..8 {
            let mut line = String::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line)).await;
            if line.starts_with("data:") {
                sse_data = line;
                break;
            }
        }
        assert!(sse_data.contains(r#""running":true"#));

        hub.request_shutdown("test done");
        drop(handle);
        assert!(!ctl_file.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_loopback_host_port_blocks_ssrf_and_non_http() {
        assert_eq!(
            parse_loopback_host_port("http://127.0.0.1:45678"),
            Some("127.0.0.1:45678".to_string())
        );
        assert_eq!(
            parse_loopback_host_port("http://[::1]:45678"),
            Some("[::1]:45678".to_string())
        );
        assert_eq!(
            parse_loopback_host_port("http://localhost:45678"),
            Some("127.0.0.1:45678".to_string())
        );
        // Reject non-loopback SSRF targets and non-http schemes
        let meta_ip = format!("http://{}.{}.{}.{}:80", 169, 254, 169, 254);
        assert!(parse_loopback_host_port(&meta_ip).is_none());
        assert!(parse_loopback_host_port("http://example.com:8080").is_none());
        assert!(parse_loopback_host_port("https://127.0.0.1:45678").is_none());
        assert!(parse_loopback_host_port("file:///etc/passwd").is_none());
    }

    #[tokio::test]
    async fn read_sse_stream_decodes_chunked_encoding_across_boundaries() {
        // Construct a >4 KiB SSE payload split across multiple HTTP/1.1 chunks mid-line.
        let big_pad = "x".repeat(4500);
        let full_event = format!(
            "data: {{\"serve_state\":\"running\",\"serve_url\":\"https://host.ts.net\",\"pad\":\"{big_pad}\"}}\n\n"
        );
        let b = full_event.as_bytes();
        let mut wire = Vec::new();
        for (idx, piece) in b.chunks(513).enumerate() {
            let ext = if idx == 0 { ";ext=1" } else { "" };
            wire.extend_from_slice(format!("{:x}{ext}\r\n", piece.len()).as_bytes());
            wire.extend_from_slice(piece);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n\r\n");

        let mut reader = BufReader::new(std::io::Cursor::new(wire));
        let mut got = Vec::new();
        read_sse_stream(&mut reader, true, |line| {
            if let Some(payload) = line.strip_prefix("data:") {
                got.push(payload.trim().to_string());
            }
        })
        .await;
        assert_eq!(got.len(), 1);
        let v: Value = serde_json::from_str(&got[0]).unwrap();
        assert_eq!(v["serve_state"], "running");
        assert_eq!(v["pad"].as_str().unwrap().len(), 4500);
    }

    #[tokio::test]
    async fn ctl_handle_drop_preserves_newer_pid_file() {
        let auth = AuthStore::memory_only("initial-pw-99").unwrap();
        let dir = std::env::temp_dir().join(format!(
            "darpan-host-pid-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let ctl_file = dir.join("host-ctl.json");
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (640, 360),
            data_dir: dir.clone(),
            listening_port: 47470,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);
        let handle = start_control_server(Arc::clone(&hub), Some(ctl_file.clone()))
            .await
            .unwrap();
        assert!(ctl_file.exists());

        // Simulate a newer darpan-host instance overwriting host-ctl.json with its own PID.
        let newer = HostControlInfo {
            pid: std::process::id().wrapping_add(1),
            ctl: "http://127.0.0.1:59999".into(),
            token: "newer-token".into(),
        };
        fs::write(&ctl_file, serde_json::to_vec(&newer).unwrap()).unwrap();

        // Dropping the older handle must NOT delete the newer instance's host-ctl.json.
        drop(handle);
        assert!(ctl_file.exists());
        let after: HostControlInfo =
            serde_json::from_slice(&fs::read(&ctl_file).unwrap()).unwrap();
        assert_eq!(after.pid, newer.pid);

        hub.request_shutdown("test done");
        let _ = fs::remove_dir_all(&dir);
    }
}
