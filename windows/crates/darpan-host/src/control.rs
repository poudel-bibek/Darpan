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
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::auth::write_private_file;
use crate::default_tailnet_hostname;
use crate::session::{HostHub, TailnetSnapshot};
use crate::random_bytes;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostControlInfo {
    pub pid: u32,
    pub ctl: String,
    pub token: String,
}

/// Active control server metadata & cleanup guard (`host-ctl.json` deleted on drop).
pub struct ControlServerHandle {
    pub addr: SocketAddr,
    pub token: String,
    ctl_file: Option<PathBuf>,
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        if let Some(ref p) = self.ctl_file {
            let _ = fs::remove_file(p);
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

    if let Some(ref p) = ctl_file {
        let info = HostControlInfo {
            pid: std::process::id(),
            ctl: ctl_url,
            token: token.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&info) {
            let _ = write_private_file(p, &bytes);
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
            let status = hub.ctl_status(get_autostart());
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
            let init = hub.ctl_status(get_autostart());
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
                                let snap = hub.ctl_status(get_autostart());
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
        let cmd = format!("\"{}\" --tray", exe.display());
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

/// Manages attachment to a shared `darpan-net.exe` via `runtime.json` or spawning a dedicated
/// `--no-socks --serve-upstream` sidecar, subscribing to its `GET /events` SSE stream (`#81 §1`).
pub fn spawn_tailnet_supervisor(hub: Arc<HostHub>, upstream_port: u16) {
    tokio::spawn(async move {
        let state_dir = hub.cfg.data_dir.join("tailnet");
        let runtime_path = state_dir.join("runtime.json");
        let upstream = format!("http://127.0.0.1:{upstream_port}");
        let mut shutdown_rx = hub.subscribe_shutdown();

        // 1) Try attaching to an already-running shared darpan-net.exe (500 ms probe).
        let attached = try_attach_runtime(&runtime_path, &upstream).await;
        let (ctl_url, token, mut child_opt) = if let Some((ctl, tok)) = attached {
            (ctl, tok, None)
        } else {
            // 2) Spawn darpan-net.exe beside our executable.
            let Some(bin) = find_tailnet_binary() else {
                hub.update_tailnet(TailnetSnapshot {
                    serve_state: "error".into(),
                    serve_error: "darpan-net.exe not found next to darpan-host.exe".into(),
                    ..Default::default()
                });
                return;
            };
            match spawn_sidecar(&bin, &state_dir, &upstream).await {
                Ok((ctl, tok, child)) => (ctl, tok, Some(child)),
                Err(e) => {
                    // Retry attach once in case Full App raced us to spawn it.
                    if let Some((ctl, tok)) = try_attach_runtime(&runtime_path, &upstream).await {
                        (ctl, tok, None)
                    } else {
                        hub.update_tailnet(TailnetSnapshot {
                            serve_state: "error".into(),
                            serve_error: e,
                            ..Default::default()
                        });
                        return;
                    }
                }
            }
        };

        // 3) Follow GET /events SSE (0 Hz idle) until shutdown.
        tokio::select! {
            _ = shutdown_rx.recv() => {
                let _ = post_sidecar_json(&ctl_url, &token, "/serve/stop", &json!({})).await;
                if let Some(mut c) = child_opt.take() {
                    let _ = post_sidecar_json(&ctl_url, &token, "/shutdown", &json!({})).await;
                    let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
                    let _ = c.kill().await;
                }
            }
            _ = follow_sidecar_sse(Arc::clone(&hub), &ctl_url, &token) => {}
        }
    });
}

async fn try_attach_runtime(runtime_path: &Path, upstream: &str) -> Option<(String, String)> {
    let bytes = fs::read(runtime_path).ok()?;
    let rt: SidecarRuntime = serde_json::from_slice(&bytes).ok()?;
    let ok = tokio::time::timeout(
        Duration::from_millis(500),
        get_sidecar_status(&rt.ctl, &rt.token),
    )
    .await
    .ok()??;
    if !ok {
        return None;
    }
    let _ = post_sidecar_json(
        &rt.ctl,
        &rt.token,
        "/serve/start",
        &json!({ "upstream": upstream }),
    )
    .await;
    Some((rt.ctl, rt.token))
}

async fn spawn_sidecar(
    bin: &Path,
    state_dir: &Path,
    upstream: &str,
) -> Result<(String, String, tokio::process::Child), String> {
    let _ = fs::create_dir_all(state_dir);
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args([
        "--state-dir",
        &state_dir.to_string_lossy(),
        "--hostname",
        &default_tailnet_hostname(),
        "--no-socks",
        "--serve-upstream",
        upstream,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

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
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .map_err(|_| "darpan-net startup timed out".to_string())?
        .map_err(|e| format!("read darpan-net startup: {e}"))?;
    let info: SidecarRuntime = serde_json::from_str(line.trim())
        .map_err(|e| format!("parse darpan-net startup JSON: {e}"))?;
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
    Ok((info.ctl, info.token, child))
}

fn parse_loopback_host_port(ctl_url: &str) -> Option<String> {
    let u = url::Url::parse(ctl_url).ok()?;
    let host = u.host_str()?;
    let port = u.port_or_known_default()?;
    Some(format!("{host}:{port}"))
}

async fn get_sidecar_status(ctl_url: &str, token: &str) -> Option<bool> {
    let addr = parse_loopback_host_port(ctl_url)?;
    let mut s = TcpStream::connect(&addr).await.ok()?;
    let req = format!(
        "GET /status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.ok()?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.ok()?;
    Some(out.starts_with(b"HTTP/1.1 200"))
}

async fn post_sidecar_json(ctl_url: &str, token: &str, path: &str, body: &Value) -> Option<()> {
    let addr = parse_loopback_host_port(ctl_url)?;
    let mut s = TcpStream::connect(&addr).await.ok()?;
    let bytes = serde_json::to_vec(body).ok()?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    s.write_all(req.as_bytes()).await.ok()?;
    s.write_all(&bytes).await.ok()?;
    let _ = s.flush().await;
    Some(())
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
    let mut line = String::new();
    // Skip HTTP response headers
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {}
        }
    }
    // Parse SSE data lines
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                if let Some(json_str) = line.strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(json_str.trim()) {
                        let snap = TailnetSnapshot {
                            serve_state: v
                                .get("serve_state")
                                .and_then(Value::as_str)
                                .unwrap_or("off")
                                .to_string(),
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
                        hub.update_tailnet(snap);
                    }
                }
            }
        }
    }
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
}
