//! `PROTOCOL.md` §7.1 `/fs/` HTTP file browsing & transfer service with Virtual POSIX Drive
//! Projection (`#81 §2`): `/` lists mounted drives, `/C/Users/<name>` ↔ `C:\Users\<name>`,
//! strict traversal / NTFS ADS `:` / reserved device-name guards, atomic uploads, resumable
//! `Range`/`If-Range`/`ETag` downloads, and single-use browser download tickets.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{now_s, random_bytes};

pub const MAX_ENTRIES: usize = 20_000;
pub const MAX_DEEP: usize = 50_000;
pub const MAX_ACTIVE_PER_SESSION: usize = 4;
pub const MAX_TICKETS_PER_SESSION: usize = 64;
pub const TICKET_TTL_S: f64 = 60.0;
pub const IO_CHUNK: usize = 256 * 1024;
pub const IO_STALL: Duration = Duration::from_secs(60);

const RESERVED_WIN_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "CLOCK$", "COM1", "COM2", "COM3", "COM4",
    "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6",
    "LPT7", "LPT8", "LPT9",
];

const MAX_RENAME_ATTEMPTS: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsHttpError {
    pub status: u16,
    pub code: &'static str,
}

impl FsHttpError {
    pub const fn new(status: u16, code: &'static str) -> Self {
        Self { status, code }
    }
}

/// Validates a single path segment against Windows/POSIX traversal, ADS (`:`), illegal Win32
/// chars, control chars, trailing dot/space, and reserved DOS device names (`CON`, `CON .txt`,
/// `CONIN$`, `NUL`, `COM1`, ...).
pub fn validate_segment(seg: &str) -> Result<(), FsHttpError> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(FsHttpError::new(400, "invalid"));
    }
    if seg.chars().any(|c| {
        matches!(c, '\\' | '/' | ':' | '\0' | '<' | '>' | '"' | '|' | '?' | '*')
            || (c as u32) < 0x20
            || c == '\x7F'
    }) {
        return Err(FsHttpError::new(400, "invalid"));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(FsHttpError::new(400, "invalid"));
    }
    // Windows strips trailing spaces from the stem before `.` when matching DOS device names.
    let stem = seg
        .split('.')
        .next()
        .unwrap_or(seg)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if RESERVED_WIN_NAMES.contains(&stem.as_str()) {
        return Err(FsHttpError::new(400, "invalid"));
    }
    Ok(())
}

/// Normalizes and validates a POSIX virtual path (`/` or `/C/...`), returning `(drive, segments)`.
/// Returns `Ok(None)` for the virtual drive root `"/"`.
pub fn parse_posix_win_path(posix: &str) -> Result<Option<(char, Vec<String>)>, FsHttpError> {
    if !posix.starts_with('/') || posix.contains('\0') || posix.contains('\\') {
        return Err(FsHttpError::new(400, "invalid"));
    }
    let trimmed = posix.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut parts = trimmed[1..].split('/');
    let drive_part = parts.next().ok_or(FsHttpError::new(400, "invalid"))?;
    let mut drive_chars = drive_part.chars();
    let drive = match (drive_chars.next(), drive_chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => c.to_ascii_uppercase(),
        _ => return Err(FsHttpError::new(400, "invalid")),
    };
    let mut segs = Vec::new();
    for seg in parts {
        validate_segment(seg)?;
        segs.push(seg.to_string());
    }
    Ok(Some((drive, segs)))
}

/// Translates a POSIX virtual path (`/C/Work/a.txt`) into a Windows native string
/// (`C:\Work\a.txt`). Rejects `/` (virtual root), traversal, ADS `:`, and reserved names.
pub fn posix_to_windows_string(posix: &str) -> Result<String, FsHttpError> {
    let Some((drive, segs)) = parse_posix_win_path(posix)? else {
        return Err(FsHttpError::new(403, "denied"));
    };
    if segs.is_empty() {
        return Ok(format!("{drive}:\\"));
    }
    Ok(format!("{drive}:\\{}", segs.join("\\")))
}

/// Translates a Windows path (`C:\Work\Desktop` or `C:/Work`) into canonical
/// POSIX projection (`/C/Work/Desktop`).
pub fn windows_to_posix_path(win: &str) -> Option<String> {
    let stripped = win.strip_prefix(r"\\?\").unwrap_or(win);
    let mut chars = stripped.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() || chars.next()? != ':' {
        return None;
    }
    let rest = chars.as_str().trim_start_matches(['\\', '/']);
    let drive_up = drive.to_ascii_uppercase();
    if rest.is_empty() {
        return Some(format!("/{drive_up}"));
    }
    let segs: Vec<&str> = rest
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        Some(format!("/{drive_up}"))
    } else {
        Some(format!("/{drive_up}/{}", segs.join("/")))
    }
}

/// Canonicalizes a validated virtual POSIX path (`//` collapsed, trailing `/` trimmed except `/`).
pub fn canonical_posix(posix: &str) -> Result<String, FsHttpError> {
    match parse_posix_win_path(posix)? {
        None => Ok("/".to_string()),
        Some((drive, segs)) => {
            if segs.is_empty() {
                Ok(format!("/{drive}"))
            } else {
                Ok(format!("/{drive}/{}", segs.join("/")))
            }
        }
    }
}

/// Virtual filesystem backend: real Windows drives on Windows, or a sandboxed drive map for tests.
#[derive(Debug, Clone)]
pub enum FsBackend {
    /// Real Windows drives (`C:\`, `D:\`, ...) via `GetLogicalDrives()`.
    WindowsDrives { home: String, inbox: String },
    /// Virtual drives backed by local directories (`'C' -> /tmp/...`), ideal for cross-platform tests.
    VirtualDrives {
        drives: HashMap<char, PathBuf>,
        home: String,
        inbox: String,
    },
}

impl FsBackend {
    /// Default host backend for the current OS.
    pub fn host_default() -> Self {
        #[cfg(windows)]
        {
            let home_win = windows_known_home();
            let inbox_win = windows_known_desktop().unwrap_or_else(|| format!("{home_win}\\Desktop"));
            let home = windows_to_posix_path(&home_win).unwrap_or_else(|| "/C".to_string());
            let inbox = windows_to_posix_path(&inbox_win).unwrap_or_else(|| format!("{home}/Desktop"));
            Self::WindowsDrives { home, inbox }
        }
        #[cfg(not(windows))]
        {
            let root = std::env::temp_dir().join("darpan-host-virtual-c");
            let home_dir = root.join("Work").join("acct");
            let inbox_dir = home_dir.join("Desktop");
            let _ = fs::create_dir_all(&inbox_dir);
            let mut drives = HashMap::new();
            drives.insert('C', root);
            Self::VirtualDrives {
                drives,
                home: "/C/Work/acct".to_string(),
                inbox: "/C/Work/acct/Desktop".to_string(),
            }
        }
    }

    pub fn home(&self) -> String {
        match self {
            Self::WindowsDrives { home, .. } => {
                #[cfg(windows)]
                if crate::service::is_running_as_system() {
                    if let Some(p) = crate::service::active_console_user_home() {
                        if let Some(posix) = windows_to_posix_path(&p.to_string_lossy()) {
                            return posix;
                        }
                    }
                }
                home.clone()
            }
            Self::VirtualDrives { home, .. } => home.clone(),
        }
    }

    pub fn inbox(&self) -> String {
        match self {
            Self::WindowsDrives { inbox, .. } => {
                #[cfg(windows)]
                if crate::service::is_running_as_system() {
                    if let Some(p) = crate::service::active_console_user_desktop() {
                        if let Some(posix) = windows_to_posix_path(&p.to_string_lossy()) {
                            return posix;
                        }
                    }
                    if let Some(p) = crate::service::active_console_user_home() {
                        if let Some(posix) = windows_to_posix_path(&p.to_string_lossy()) {
                            return format!("{posix}/Desktop");
                        }
                    }
                }
                inbox.clone()
            }
            Self::VirtualDrives { inbox, .. } => inbox.clone(),
        }
    }

    pub fn mounted_drives(&self) -> Vec<char> {
        match self {
            Self::WindowsDrives { .. } => list_windows_drives(),
            Self::VirtualDrives { drives, .. } => {
                let mut v: Vec<char> = drives.keys().copied().collect();
                v.sort_unstable();
                v
            }
        }
    }

    /// Resolves a non-root virtual POSIX path to an OS `PathBuf` + canonical POSIX path.
    pub fn resolve(&self, posix: &str) -> Result<(PathBuf, String), FsHttpError> {
        let Some((drive, segs)) = parse_posix_win_path(posix)? else {
            return Err(FsHttpError::new(403, "denied"));
        };
        let canon = if segs.is_empty() {
            format!("/{drive}")
        } else {
            format!("/{drive}/{}", segs.join("/"))
        };
        match self {
            Self::WindowsDrives { .. } => {
                let mut p = PathBuf::from(format!("{drive}:\\"));
                for s in &segs {
                    p.push(s);
                }
                Ok((p, canon))
            }
            Self::VirtualDrives { drives, .. } => {
                let root = drives
                    .get(&drive)
                    .ok_or(FsHttpError::new(404, "notfound"))?;
                let mut p = root.clone();
                for s in &segs {
                    p.push(s);
                }
                Ok((p, canon))
            }
        }
    }

    /// Resolves the inbox directory to a local `PathBuf` (creating it if needed) for legacy `fput`.
    pub fn inbox_os_path(&self) -> Result<(PathBuf, String), FsHttpError> {
        // Resolve inbox path BEFORE impersonating because `WTSQueryUserToken` requires `SYSTEM`.
        let inbox = self.inbox();
        let (p, canon) = self.resolve(&inbox)?;
        let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
            .map_err(|()| FsHttpError::new(403, "denied"))?;
        let _ = fs::create_dir_all(&p);
        Ok((p, canon))
    }
}

#[cfg(windows)]
fn list_windows_drives() -> Vec<char> {
    use windows::Win32::Storage::FileSystem::GetLogicalDrives;
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if (mask & (1u32 << i)) != 0 {
            out.push((b'A' + i as u8) as char);
        }
    }
    out
}

#[cfg(not(windows))]
fn list_windows_drives() -> Vec<char> {
    vec!['C']
}

#[cfg(windows)]
fn windows_known_folder(folder_id: &windows_core::GUID) -> Option<String> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        let pwstr = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const core::ffi::c_void));
        s
    }
}

#[cfg(windows)]
fn windows_known_home() -> String {
    use windows::Win32::UI::Shell::FOLDERID_Profile;
    if crate::service::is_running_as_system() {
        if let Some(p) = crate::service::active_console_user_home() {
            let s = p.to_string_lossy().into_owned();
            if !s.is_empty() {
                return s;
            }
        }
    }
    if let Some(p) = windows_known_folder(&FOLDERID_Profile) {
        if !p.is_empty() {
            return p;
        }
    }
    std::env::var("USERPROFILE").unwrap_or_else(|_| r"C:\".to_string())
}

#[cfg(windows)]
fn windows_known_desktop() -> Option<String> {
    use windows::Win32::UI::Shell::FOLDERID_Desktop;
    if crate::service::is_running_as_system() {
        if let Some(desktop) = crate::service::active_console_user_desktop() {
            let s = desktop.to_string_lossy().into_owned();
            if !s.is_empty() {
                return Some(s);
            }
        }
        if let Some(home) = crate::service::active_console_user_home() {
            let desktop = home.join("Desktop");
            if desktop.is_dir() {
                return Some(desktop.to_string_lossy().into_owned());
            }
        }
    }
    windows_known_folder(&FOLDERID_Desktop)
}

#[derive(Debug, Clone, Serialize)]
pub struct FsEntry {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub size: u64,
    pub mtime: i64,
    pub link: bool,
}

#[derive(Debug)]
struct Ticket {
    sid: String,
    posix_path: String,
    expiry: f64,
}

#[derive(Debug, Default)]
struct FsState {
    /// Bearer token -> session id.
    tokens: HashMap<String, String>,
    /// session id -> Bearer token.
    session_tokens: HashMap<String, String>,
    /// session id -> cancellation watch sender signaled on `forget(sid)` to abort active transfers.
    session_cancels: HashMap<String, tokio::sync::watch::Sender<bool>>,
    /// Single-use ticket -> metadata.
    tickets: HashMap<String, Ticket>,
    /// Concurrent active `/fs/` request count per session.
    active: HashMap<String, usize>,
}

/// Shared `/fs/` service held by `HostHub`.
#[derive(Debug)]
pub struct FsService {
    backend: FsBackend,
    state: Mutex<FsState>,
}

impl FsService {
    pub fn new(backend: FsBackend) -> Self {
        Self {
            backend,
            state: Mutex::new(FsState::default()),
        }
    }

    pub fn backend(&self) -> &FsBackend {
        &self.backend
    }

    /// Returns (or creates) the session's `/fs/` Bearer token along with virtual `home` and `inbox`.
    pub fn hello(&self, sid: &str) -> serde_json::Value {
        let mut st = self.state.lock().unwrap();
        let token = if let Some(tok) = st.session_tokens.get(sid) {
            tok.clone()
        } else {
            let tok = B64URL.encode(random_bytes::<32>());
            let (cancel_tx, _) = tokio::sync::watch::channel(false);
            st.tokens.insert(tok.clone(), sid.to_string());
            st.session_tokens.insert(sid.to_string(), tok.clone());
            st.session_cancels.insert(sid.to_string(), cancel_tx);
            tok
        };
        drop(st);
        let _ = self.backend.inbox_os_path();
        serde_json::json!({
            "t": "fs",
            "token": token,
            "home": self.backend.home(),
            "inbox": self.backend.inbox(),
        })
    }

    /// Invalidates all tokens and download tickets belonging to `sid` and aborts active transfers.
    pub fn forget(&self, sid: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(tok) = st.session_tokens.remove(sid) {
            st.tokens.remove(&tok);
        }
        if let Some(cancel_tx) = st.session_cancels.remove(sid) {
            let _ = cancel_tx.send(true);
        }
        st.tickets.retain(|_, v| v.sid != sid);
        st.active.remove(sid);
    }

    fn verify_bearer(
        &self,
        auth_header: Option<&str>,
    ) -> Result<(String, tokio::sync::watch::Receiver<bool>), FsHttpError> {
        let raw = auth_header.ok_or(FsHttpError::new(401, "token"))?;
        let (scheme, tok) = raw
            .split_once(' ')
            .ok_or(FsHttpError::new(401, "token"))?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(FsHttpError::new(401, "token"));
        }
        let st = self.state.lock().unwrap();
        let sid = st
            .tokens
            .get(tok.trim())
            .cloned()
            .ok_or(FsHttpError::new(401, "token"))?;
        let cancel_rx = st
            .session_cancels
            .get(&sid)
            .map(|tx| tx.subscribe())
            .ok_or(FsHttpError::new(401, "token"))?;
        Ok((sid, cancel_rx))
    }

    fn take_ticket(
        &self,
        ticket_id: &str,
    ) -> Result<(String, String, tokio::sync::watch::Receiver<bool>), FsHttpError> {
        let mut st = self.state.lock().unwrap();
        let now = now_s();
        let Some(t) = st.tickets.remove(ticket_id) else {
            return Err(FsHttpError::new(401, "token"));
        };
        if t.expiry < now || !st.session_tokens.contains_key(&t.sid) {
            return Err(FsHttpError::new(401, "token"));
        }
        let cancel_rx = st
            .session_cancels
            .get(&t.sid)
            .map(|tx| tx.subscribe())
            .ok_or(FsHttpError::new(401, "token"))?;
        Ok((t.sid, t.posix_path, cancel_rx))
    }

    fn issue_ticket(&self, sid: &str, posix_path: String) -> Result<String, FsHttpError> {
        let (os_path, canon) = self.backend.resolve(&posix_path)?;
        {
            let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                .map_err(|()| FsHttpError::new(403, "denied"))?;
            ensure_regular_file(&os_path)?;
        }

        let mut st = self.state.lock().unwrap();
        let now = now_s();
        st.tickets.retain(|_, v| v.expiry >= now);
        let mine: Vec<String> = st
            .tickets
            .iter()
            .filter(|(_, v)| v.sid == sid)
            .map(|(k, _)| k.clone())
            .collect();
        if mine.len() >= MAX_TICKETS_PER_SESSION {
            if let Some(oldest) = mine.first() {
                st.tickets.remove(oldest);
            }
        }
        let ticket = B64URL.encode(random_bytes::<32>());
        st.tickets.insert(
            ticket.clone(),
            Ticket {
                sid: sid.to_string(),
                posix_path: canon,
                expiry: now + TICKET_TTL_S,
            },
        );
        Ok(ticket)
    }

    fn try_enter_active(&self, sid: &str) -> Result<ActiveGuard<'_>, FsHttpError> {
        let mut st = self.state.lock().unwrap();
        let count = st.active.entry(sid.to_string()).or_insert(0);
        if *count >= MAX_ACTIVE_PER_SESSION {
            return Err(FsHttpError::new(429, "busy"));
        }
        *count += 1;
        Ok(ActiveGuard {
            svc: self,
            sid: sid.to_string(),
        })
    }

    /// Handles one HTTP request under `/fs/`. Returns `true` if connection may keep-alive.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_http<S>(
        self: &Arc<Self>,
        stream: &mut S,
        method: &str,
        path: &str,
        query: &str,
        headers: &HashMap<String, String>,
        origin_ok: bool,
    ) -> bool
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut keep = !headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let content_len_hdr = headers.get("content-length").map(String::as_str);
        let body_len: i64 = match content_len_hdr {
            None => 0,
            Some(s) => s.parse::<u64>().map(|v| v as i64).unwrap_or(-1),
        };
        let mut consumed = method != "PUT" && body_len == 0;

        let res: Result<(), FsHttpError> = async {
            let valid_route = matches!(
                (method, path),
                ("GET", "/fs/list")
                    | ("GET", "/fs/file")
                    | ("HEAD", "/fs/file")
                    | ("PUT", "/fs/file")
                    | ("POST", "/fs/mkdir")
                    | ("POST", "/fs/ticket")
            );
            if !valid_route {
                return Err(FsHttpError::new(404, "notfound"));
            }
            if !origin_ok {
                return Err(FsHttpError::new(403, "denied"));
            }
            if body_len < 0 || headers.contains_key("transfer-encoding") {
                return Err(FsHttpError::new(400, "invalid"));
            }
            if method == "PUT" && content_len_hdr.is_none() {
                return Err(FsHttpError::new(411, "length"));
            }
            let q = parse_query(query)?;
            let attach = method == "GET" && path == "/fs/file" && q.contains_key("ticket");
            let (sid, req_path, mut cancel_rx) = if attach {
                let ticket = q.get("ticket").map(String::as_str).unwrap_or("");
                self.take_ticket(ticket)?
            } else {
                let (sid, rx) =
                    self.verify_bearer(headers.get("authorization").map(String::as_str))?;
                let p = q
                    .get("path")
                    .cloned()
                    .ok_or(FsHttpError::new(400, "invalid"))?;
                let canon = canonical_posix(&p)?;
                (sid, canon, rx)
            };

            if method != "PUT" && body_len > 0 {
                if body_len > 65_536 {
                    return Err(FsHttpError::new(400, "invalid"));
                }
                let mut discard = vec![0u8; body_len as usize];
                tokio::time::timeout(IO_STALL, stream.read_exact(&mut discard))
                    .await
                    .map_err(|_| FsHttpError::new(408, "timeout"))?
                    .map_err(|_| FsHttpError::new(400, "invalid"))?;
                consumed = true;
            }

            let _guard = self.try_enter_active(&sid)?;

            match (method, path) {
                ("GET", "/fs/list") => {
                    let deep = q.get("deep").map(String::as_str) == Some("1");
                    let backend = self.backend.clone();
                    let p_clone = req_path.clone();
                    let (entries, more) = tokio::task::spawn_blocking(move || {
                        let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                            .map_err(|()| FsHttpError::new(403, "denied"))?;
                        if deep {
                            scan_deep(&backend, &p_clone)
                        } else {
                            scan_dir(&backend, &p_clone)
                        }
                    })
                    .await
                    .map_err(|_| FsHttpError::new(500, "failed"))??;
                    let payload = serde_json::json!({
                        "path": req_path,
                        "entries": entries,
                        "more": more,
                    });
                    write_json(stream, 200, &payload, keep, &[]).await;
                }
                ("PUT", "/fs/file") => {
                    let mode = q.get("exists").map(String::as_str).unwrap_or("fail");
                    if !matches!(mode, "fail" | "replace" | "rename") {
                        return Err(FsHttpError::new(400, "invalid"));
                    }
                    let final_posix = self
                        .handle_put(stream, &req_path, mode, body_len as u64, &mut cancel_rx)
                        .await?;
                    consumed = true;
                    write_json(stream, 201, &serde_json::json!({ "path": final_posix }), keep, &[])
                        .await;
                }
                ("GET" | "HEAD", "/fs/file") => {
                    let completed = self
                        .handle_get(
                            stream,
                            &req_path,
                            method == "HEAD",
                            headers,
                            attach,
                            keep,
                            &mut cancel_rx,
                        )
                        .await?;
                    if !completed {
                        // Headers already sent; close connection so HTTP/1.1 keep-alive never desyncs.
                        keep = false;
                    }
                }
                ("POST", "/fs/mkdir") => {
                    let (os_path, canon) = self.backend.resolve(&req_path)?;
                    tokio::task::spawn_blocking(move || {
                        let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                            .map_err(|()| FsHttpError::new(403, "denied"))?;
                        fs::create_dir(&os_path).map_err(map_io_err)
                    })
                    .await
                    .map_err(|_| FsHttpError::new(500, "failed"))??;
                    write_json(stream, 201, &serde_json::json!({ "path": canon }), keep, &[]).await;
                }
                ("POST", "/fs/ticket") => {
                    let ticket = self.issue_ticket(&sid, req_path)?;
                    write_json(
                        stream,
                        200,
                        &serde_json::json!({ "ticket": ticket }),
                        keep,
                        &[],
                    )
                    .await;
                }
                _ => return Err(FsHttpError::new(404, "notfound")),
            }
            Ok(())
        }
        .await;

        if let Err(err) = res {
            keep = keep && consumed;
            let extra: &[&str] = if err.status == 401 {
                &["WWW-Authenticate: Bearer"]
            } else {
                &[]
            };
            write_json(
                stream,
                err.status,
                &serde_json::json!({ "e": err.code }),
                keep,
                extra,
            )
            .await;
            if !consumed && body_len > 0 {
                linger_unread_body(stream, body_len as u64).await;
            }
        }
        let _ = stream.flush().await;
        keep
    }

    async fn handle_get<S>(
        &self,
        stream: &mut S,
        posix_path: &str,
        head_only: bool,
        headers: &HashMap<String, String>,
        attach: bool,
        keep: bool,
        cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<bool, FsHttpError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        if *cancel_rx.borrow() {
            return Err(FsHttpError::new(401, "token"));
        }
        let (os_path, canon) = self.backend.resolve(posix_path)?;
        let meta = tokio::task::spawn_blocking({
            let p = os_path.clone();
            move || {
                let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                    .map_err(|()| FsHttpError::new(403, "denied"))?;
                open_regular_meta(&p)
            }
        })
        .await
        .map_err(|_| FsHttpError::new(500, "failed"))??;

        let size = meta.size;
        let etag = meta.etag;
        let last_mod = format_http_date(meta.mtime_secs);
        let mut start = 0u64;
        let mut end = size.saturating_sub(1);
        let mut status = 200u16;

        if let Some(rng_hdr) = headers.get("range") {
            let if_range_ok = headers
                .get("if-range")
                .map(|v| v.trim() == etag)
                .unwrap_or(true);
            if if_range_ok {
                match parse_byte_range(rng_hdr, size) {
                    Ok(Some((s, e))) => {
                        start = s;
                        end = e;
                        status = 206;
                    }
                    Ok(None) => {}
                    Err(()) => {
                        let cr = format!("Content-Range: bytes */{size}");
                        write_json(
                            stream,
                            416,
                            &serde_json::json!({ "e": "range" }),
                            keep,
                            &[&cr],
                        )
                        .await;
                        return Ok(true);
                    }
                }
            }
        }

        let content_len = if size == 0 {
            0
        } else {
            end.saturating_sub(start) + 1
        };
        let mut fields = vec![
            "Content-Type: application/octet-stream".to_string(),
            format!("Content-Length: {content_len}"),
            format!("ETag: {etag}"),
            format!("Last-Modified: {last_mod}"),
            "Accept-Ranges: bytes".to_string(),
        ];
        if status == 206 {
            fields.push(format!("Content-Range: bytes {start}-{end}/{size}"));
        }
        if attach {
            let base = canon.rsplit('/').next().unwrap_or("file");
            fields.push(content_disposition(base));
        }
        let head = format_head(status, &fields, keep);
        if !matches!(
            tokio::time::timeout(IO_STALL, stream.write_all(&head)).await,
            Ok(Ok(()))
        ) {
            return Ok(false);
        }
        if head_only || content_len == 0 {
            return Ok(true);
        }

        let mut remaining = content_len;
        let mut offset = start;
        let file = Arc::new(Mutex::new(meta.file));
        while remaining > 0 {
            if *cancel_rx.borrow() {
                return Ok(false);
            }
            let to_read = remaining.min(IO_CHUNK as u64) as usize;
            let f_clone = Arc::clone(&file);
            let read_res = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                let mut f = f_clone.lock().unwrap();
                f.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0u8; to_read];
                let n = f.read(&mut buf)?;
                buf.truncate(n);
                Ok(buf)
            })
            .await;
            let Ok(Ok(chunk)) = read_res else {
                return Ok(false);
            };
            if chunk.is_empty() {
                // File shrank mid-transfer: abort and force connection close (no HTTP/1.1 desync).
                return Ok(false);
            }
            let write_ok = tokio::select! {
                biased;
                _ = cancel_rx.changed() => false,
                res = tokio::time::timeout(IO_STALL, stream.write_all(&chunk)) => matches!(res, Ok(Ok(()))),
            };
            if !write_ok {
                return Ok(false);
            }
            offset += chunk.len() as u64;
            remaining -= chunk.len() as u64;
        }
        Ok(true)
    }

    async fn handle_put<S>(
        &self,
        stream: &mut S,
        posix_path: &str,
        mode: &str,
        total_bytes: u64,
        cancel_rx: &mut tokio::sync::watch::Receiver<bool>,
    ) -> Result<String, FsHttpError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        if *cancel_rx.borrow() {
            return Err(FsHttpError::new(401, "token"));
        }
        let (os_path, canon) = self.backend.resolve(posix_path)?;
        // Must have a filename (cannot PUT directly onto `/C`).
        let Some((drive, segs)) = parse_posix_win_path(&canon)? else {
            return Err(FsHttpError::new(403, "denied"));
        };
        if segs.is_empty() {
            return Err(FsHttpError::new(400, "invalid"));
        }
        let parent_os = os_path
            .parent()
            .ok_or(FsHttpError::new(400, "invalid"))?
            .to_path_buf();

        let mode_owned = mode.to_string();
        let os_path_clone = os_path.clone();
        let (file, tmp_path) = tokio::task::spawn_blocking(move || {
            let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                .map_err(|()| FsHttpError::new(403, "denied"))?;
            prepare_put(&os_path_clone, &parent_os, &mode_owned)
        })
        .await
        .map_err(|_| FsHttpError::new(500, "failed"))??;

        let file = Arc::new(Mutex::new(Some(file)));
        let mut left = total_bytes;
        let write_result: Result<(), FsHttpError> = async {
            while left > 0 {
                if *cancel_rx.borrow() {
                    return Err(FsHttpError::new(401, "token"));
                }
                let want = left.min(IO_CHUNK as u64) as usize;
                let mut buf = vec![0u8; want];
                let mut filled = 0usize;
                while filled < want {
                    let read_out = tokio::select! {
                        biased;
                        _ = cancel_rx.changed() => return Err(FsHttpError::new(401, "token")),
                        r = tokio::time::timeout(IO_STALL, stream.read(&mut buf[filled..])) => r,
                    };
                    let n = read_out
                        .map_err(|_| FsHttpError::new(408, "timeout"))?
                        .map_err(|_| FsHttpError::new(400, "invalid"))?;
                    if n == 0 {
                        return Err(FsHttpError::new(400, "invalid"));
                    }
                    filled += n;
                }
                let f_clone = Arc::clone(&file);
                tokio::task::spawn_blocking(move || {
                    let mut guard = f_clone.lock().unwrap();
                    let f = guard
                        .as_mut()
                        .ok_or_else(|| FsHttpError::new(500, "failed"))?;
                    f.write_all(&buf).map_err(map_io_err)
                })
                .await
                .map_err(|_| FsHttpError::new(500, "failed"))??;
                left -= want as u64;
            }
            if *cancel_rx.borrow() {
                return Err(FsHttpError::new(401, "token"));
            }
            Ok(())
        }
        .await;

        // Close file handle before placing or unlinking.
        drop(file.lock().unwrap().take());

        if let Err(e) = write_result {
            let p = tmp_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(_imp) = crate::service::ConsoleUserImpersonationGuard::enter_if_system() {
                    let _ = fs::remove_file(&p);
                }
            })
            .await;
            return Err(e);
        }

        let mode_owned = mode.to_string();
        let tmp_clone = tmp_path.clone();
        let placed_name = tokio::task::spawn_blocking(move || {
            let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                .map_err(|()| FsHttpError::new(403, "denied"))?;
            place_upload(&tmp_clone, &os_path, &mode_owned)
        })
        .await
        .map_err(|_| {
            if let Ok(_imp) = crate::service::ConsoleUserImpersonationGuard::enter_if_system() {
                let _ = fs::remove_file(&tmp_path);
            }
            FsHttpError::new(500, "failed")
        })?;

        match placed_name {
            Ok(final_filename) => {
                let mut final_segs = segs;
                *final_segs.last_mut().unwrap() = final_filename;
                Ok(format!("/{drive}/{}", final_segs.join("/")))
            }
            Err(e) => {
                let p = tmp_path.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(_imp) =
                        crate::service::ConsoleUserImpersonationGuard::enter_if_system()
                    {
                        let _ = fs::remove_file(&p);
                    }
                })
                .await;
                Err(e)
            }
        }
    }
}

struct ActiveGuard<'a> {
    svc: &'a FsService,
    sid: String,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.svc.state.lock().unwrap();
        if let Some(c) = st.active.get_mut(&self.sid) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                st.active.remove(&self.sid);
            }
        }
    }
}

struct OpenRegular {
    file: File,
    size: u64,
    mtime_secs: i64,
    etag: String,
}

fn open_regular_meta(path: &Path) -> Result<OpenRegular, FsHttpError> {
    let meta = fs::metadata(path).map_err(map_io_err)?;
    if meta.is_dir() {
        return Err(FsHttpError::new(409, "isdir"));
    }
    if !meta.is_file() {
        return Err(FsHttpError::new(409, "notfile"));
    }
    let file = File::open(path).map_err(map_io_err)?;
    let size = meta.len();
    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    let dur = mtime.duration_since(UNIX_EPOCH).unwrap_or_default();
    let mtime_secs = dur.as_secs() as i64;
    let mtime_ns = dur.as_nanos();
    let etag = format!("\"{size:x}-{mtime_ns:x}\"");
    Ok(OpenRegular {
        file,
        size,
        mtime_secs,
        etag,
    })
}

fn ensure_regular_file(path: &Path) -> Result<(), FsHttpError> {
    let meta = fs::metadata(path).map_err(map_io_err)?;
    if meta.is_dir() {
        return Err(FsHttpError::new(409, "isdir"));
    }
    if !meta.is_file() {
        return Err(FsHttpError::new(409, "notfile"));
    }
    Ok(())
}

fn prepare_put(target: &Path, parent: &Path, mode: &str) -> Result<(File, PathBuf), FsHttpError> {
    let pmeta = fs::metadata(parent).map_err(map_io_err)?;
    if !pmeta.is_dir() {
        return Err(FsHttpError::new(409, "notdir"));
    }
    if let Ok(meta) = fs::metadata(target) {
        if mode != "rename" {
            if meta.is_dir() {
                return Err(FsHttpError::new(409, "isdir"));
            }
            if mode == "fail" {
                return Err(FsHttpError::new(409, "exists"));
            }
        }
    }
    let tmp = parent.join(format!(
        ".darpan-upload-{}.part",
        crate::hex_encode(&random_bytes::<6>())
    ));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(map_io_err)?;
    Ok((f, tmp))
}

/// Splits `file.tar.gz` into `("file.tar", ".gz")` matching `os.path.splitext` semantics.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    }
}

fn place_upload(tmp: &Path, target: &Path, mode: &str) -> Result<String, FsHttpError> {
    let parent = target.parent().ok_or(FsHttpError::new(400, "invalid"))?;
    let orig_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(FsHttpError::new(400, "invalid"))?;

    if mode == "replace" {
        if let Err(e) = fs::rename(tmp, target) {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(target);
                fs::rename(tmp, target).map_err(map_io_err)?;
                let _ = e;
            }
            #[cfg(not(windows))]
            return Err(map_io_err(e));
        }
        return Ok(orig_name.to_string());
    }

    let (base, ext) = split_ext(orig_name);
    let mut cand_name = orig_name.to_string();
    for n in 0..=MAX_RENAME_ATTEMPTS {
        let cand_path = parent.join(&cand_name);
        if fs::symlink_metadata(&cand_path).is_err() {
            match fs::hard_link(tmp, &cand_path) {
                Ok(()) => {
                    let _ = fs::remove_file(tmp);
                    return Ok(cand_name);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    // Fallback to rename ONLY when hard links are unsupported (e.g. FAT/ExFAT).
                    let unsupported = matches!(
                        e.kind(),
                        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                    );
                    if !unsupported {
                        return Err(map_io_err(e));
                    }
                    if fs::symlink_metadata(&cand_path).is_err() {
                        match fs::rename(tmp, &cand_path) {
                            Ok(()) => return Ok(cand_name),
                            Err(e2) if e2.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(e2) => return Err(map_io_err(e2)),
                        }
                    }
                }
            }
        }
        if mode == "fail" {
            return Err(FsHttpError::new(409, "exists"));
        }
        cand_name = format!("{base} ({}){ext}", n + 1);
    }
    Err(FsHttpError::new(409, "exists"))
}

fn entry_from_path(name: String, path: &Path) -> FsEntry {
    let sym = fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    match fs::metadata(path) {
        Ok(m) => {
            let kind = if m.is_dir() {
                "d"
            } else if m.is_file() {
                "f"
            } else {
                "o"
            };
            let size = if kind == "f" { m.len() } else { 0 };
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            FsEntry {
                name,
                kind,
                size,
                mtime,
                link: sym,
            }
        }
        Err(_) => FsEntry {
            name,
            kind: "o",
            size: 0,
            mtime: 0,
            link: sym,
        },
    }
}

fn scan_dir(backend: &FsBackend, posix: &str) -> Result<(Vec<FsEntry>, bool), FsHttpError> {
    if posix == "/" {
        let entries = backend
            .mounted_drives()
            .into_iter()
            .map(|d| FsEntry {
                name: d.to_string(),
                kind: "d",
                size: 0,
                mtime: 0,
                link: false,
            })
            .collect();
        return Ok((entries, false));
    }
    let (os_path, _) = backend.resolve(posix)?;
    let rd = fs::read_dir(&os_path).map_err(map_io_err)?;
    let mut out = Vec::new();
    let mut more = false;
    for item in rd {
        let Ok(de) = item else { continue };
        let Some(name) = de.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if out.len() >= MAX_ENTRIES {
            more = true;
            break;
        }
        out.push(entry_from_path(name, &de.path()));
    }
    out.sort_by(|a, b| {
        (a.kind != "d")
            .cmp(&(b.kind != "d"))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok((out, more))
}

fn scan_deep(backend: &FsBackend, posix: &str) -> Result<(Vec<FsEntry>, bool), FsHttpError> {
    if posix == "/" {
        return Err(FsHttpError::new(403, "denied"));
    }
    let (root_os, _) = backend.resolve(posix)?;
    let mut out = Vec::new();
    let mut stack = vec![(root_os.clone(), String::new())];
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    while let Some((dir, rel)) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                if dir == root_os {
                    return Err(map_io_err(e));
                }
                continue;
            }
        };
        let mut items: Vec<(String, PathBuf)> = rd
            .filter_map(|r| r.ok())
            .filter_map(|de| Some((de.file_name().to_str()?.to_string(), de.path())))
            .collect();
        items.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        let mut subdirs = Vec::new();
        for (name, p) in items {
            if out.len() >= MAX_DEEP {
                return Ok((out, true));
            }
            let rel_name = format!("{rel}{name}");
            let entry = entry_from_path(rel_name.clone(), &p);
            let recurse = entry.kind == "d" && !entry.link;
            out.push(entry);
            if recurse && seen_dirs.insert(p.clone()) {
                subdirs.push((p, format!("{rel_name}/")));
            }
        }
        subdirs.reverse();
        stack.extend(subdirs);
    }
    Ok((out, false))
}

fn map_io_err(e: std::io::Error) -> FsHttpError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FsHttpError::new(404, "notfound"),
        std::io::ErrorKind::PermissionDenied => FsHttpError::new(403, "denied"),
        std::io::ErrorKind::AlreadyExists => FsHttpError::new(409, "exists"),
        std::io::ErrorKind::IsADirectory => FsHttpError::new(409, "isdir"),
        std::io::ErrorKind::NotADirectory => FsHttpError::new(409, "notdir"),
        _ => {
            if let Some(code) = e.raw_os_error() {
                // ENOSPC (28 Unix) / ERROR_DISK_FULL (112 Windows)
                if code == 28 || code == 112 || code == 39 {
                    return FsHttpError::new(507, "nospace");
                }
            }
            FsHttpError::new(500, "failed")
        }
    }
}

pub fn parse_query(query: &str) -> Result<HashMap<String, String>, FsHttpError> {
    let mut out = HashMap::new();
    if query.is_empty() {
        return Ok(out);
    }
    let mut count = 0usize;
    for pair in query.split('&') {
        count += 1;
        if count > 8 {
            return Err(FsHttpError::new(400, "invalid"));
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k_dec = percent_decode_str(&k.replace('+', " "))
            .decode_utf8()
            .map_err(|_| FsHttpError::new(400, "invalid"))?
            .into_owned();
        let v_dec = percent_decode_str(&v.replace('+', " "))
            .decode_utf8()
            .map_err(|_| FsHttpError::new(400, "invalid"))?
            .into_owned();
        out.entry(k_dec).or_insert(v_dec);
    }
    Ok(out)
}

fn parse_byte_range(hdr: &str, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = hdr.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    if spec.contains(',') {
        return Ok(None);
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return Ok(None);
    };
    if a.is_empty() || !a.bytes().all(|c| c.is_ascii_digit()) {
        return Ok(None);
    }
    if !b.is_empty() && !b.bytes().all(|c| c.is_ascii_digit()) {
        return Ok(None);
    }
    let start: u64 = a.parse().map_err(|_| ())?;
    let end: u64 = if b.is_empty() {
        if size == 0 {
            return Err(());
        }
        size - 1
    } else {
        b.parse().map_err(|_| ())?
    };
    if start >= size || end < start {
        return Err(());
    }
    Ok(Some((start, end.min(size - 1))))
}

fn content_disposition(name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| {
            if (32..127).contains(&(c as u32)) && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let plain = if plain.is_empty() {
        "file".to_string()
    } else {
        plain
    };
    let encoded = utf8_percent_encode(name, NON_ALPHANUMERIC).to_string();
    format!("Content-Disposition: attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    }
}

fn format_head(status: u16, fields: &[String], keep: bool) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} {}\r\n", status_reason(status));
    for f in fields {
        out.push_str(f);
        out.push_str("\r\n");
    }
    out.push_str("Cache-Control: no-store\r\n");
    out.push_str("X-Content-Type-Options: nosniff\r\n");
    out.push_str(if keep {
        "Connection: keep-alive\r\n\r\n"
    } else {
        "Connection: close\r\n\r\n"
    });
    out.into_bytes()
}

async fn write_json<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    val: &serde_json::Value,
    keep: bool,
    extra: &[&str],
) {
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let mut fields = vec![
        "Content-Type: application/json".to_string(),
        format!("Content-Length: {}", body.len()),
    ];
    for e in extra {
        fields.push((*e).to_string());
    }
    let head = format_head(status, &fields, keep);
    let _ = stream.write_all(&head).await;
    let _ = stream.write_all(&body).await;
}

async fn linger_unread_body<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, total: u64) {
    let _ = stream.flush().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut left = total.min(16 << 20);
    let mut buf = vec![0u8; 65_536];
    while left > 0 {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let want = (left as usize).min(buf.len());
        match tokio::time::timeout(deadline - now, stream.read(&mut buf[..want])).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(n)) => left -= n as u64,
        }
    }
}

/// Formats Unix seconds as RFC 7231 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`).
fn format_http_date(secs: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let s = secs.max(0);
    let days_since_epoch = s / 86_400;
    let sod = s % 86_400;
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let dow = DAYS[(days_since_epoch.rem_euclid(7)) as usize];
    // Howard Hinnant civil_from_days algorithm
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    let mon = MONTHS[(m - 1) as usize];
    format!("{dow}, {d:02} {mon} {year:04} {hour:02}:{min:02}:{sec:02} GMT")
}

/// Helper to create a clean temporary sanitized filename for legacy `/ws` `fput` uploads.
pub fn sanitize_fput_name(raw: &str) -> String {
    let base = raw
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("file")
        .chars()
        .filter(|c| {
            (*c as u32) >= 0x20
                && *c != '\x7F'
                && !matches!(*c, ':' | '/' | '\\' | '<' | '>' | '"' | '|' | '?' | '*')
        })
        .collect::<String>();
    let mut name = base.trim().trim_end_matches(['.', ' ']).to_string();
    while name.len() > 200 {
        name.pop();
    }
    if name.is_empty() || name == "." || name == ".." || validate_segment(&name).is_err() {
        "file".to_string()
    } else {
        name
    }
}

/// Saves a legacy `/ws` `fput` upload file onto the inbox directory with ` (1)` rename semantics.
pub fn place_legacy_fput(backend: &FsBackend, tmp: &Path, name: &str) -> Result<String, String> {
    let (inbox_dir, inbox_posix) = backend
        .inbox_os_path()
        .map_err(|e| format!("inbox unavailable: {}", e.code))?;
    let _imp = crate::service::ConsoleUserImpersonationGuard::enter_if_system()
        .map_err(|()| "console user session unavailable".to_string())?;
    let target = inbox_dir.join(name);
    let final_name =
        place_upload(tmp, &target, "rename").map_err(|e| format!("place failed: {}", e.code))?;
    Ok(format!("{inbox_posix}/{final_name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_windows_path_projection_and_security_guards() {
        assert_eq!(
            posix_to_windows_string("/C/Work/acct/Desktop/a.txt").unwrap(),
            r"C:\Work\acct\Desktop\a.txt"
        );
        assert_eq!(posix_to_windows_string("/d").unwrap(), r"D:\");
        assert_eq!(
            windows_to_posix_path(r"C:\Work\acct\Desktop"),
            Some("/C/Work/acct/Desktop".into())
        );
        assert_eq!(
            windows_to_posix_path(r"\\?\D:\Data\file.bin"),
            Some("/D/Data/file.bin".into())
        );

        // Reject virtual root write, traversal, ADS, reserved DOS device names, trailing dot/space
        assert_eq!(
            posix_to_windows_string("/"),
            Err(FsHttpError::new(403, "denied"))
        );
        for bad in [
            "relative/path",
            "/C/../Windows/win.ini",
            "/C/Work/./secret",
            "/C/Work/file.txt:Zone.Identifier",
            "/C/Work/CON",
            "/C/Work/nul.txt",
            "/C/Work/COM1.log",
            "/C/Work/LPT9",
            "/C/Work/trailing.",
            "/C/Work/trailing ",
            "/C/Work\\escape",
            "/1/bad-drive",
            "/CD/two-letter-drive",
        ] {
            assert!(
                posix_to_windows_string(bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn virtual_drive_list_deep_put_get_range_and_ticket() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let root = std::env::temp_dir().join(format!(
            "darpan-host-fs-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let c_dir = root.join("C");
        let d_dir = root.join("D");
        fs::create_dir_all(c_dir.join("Work/tester/Desktop")).unwrap();
        fs::create_dir_all(&d_dir).unwrap();
        fs::write(c_dir.join("Work/tester/hello.txt"), b"0123456789").unwrap();

        let mut drives = HashMap::new();
        drives.insert('C', c_dir.clone());
        drives.insert('D', d_dir.clone());
        let backend = FsBackend::VirtualDrives {
            drives,
            home: "/C/Work/tester".into(),
            inbox: "/C/Work/tester/Desktop".into(),
        };
        let svc = Arc::new(FsService::new(backend));
        let hello = svc.hello("sid-1");
        let token = hello["token"].as_str().unwrap().to_string();
        assert_eq!(hello["home"], "/C/Work/tester");

        // List "/" returns virtual drives C and D
        let (root_entries, more) = scan_dir(svc.backend(), "/").unwrap();
        assert!(!more);
        let names: Vec<&str> = root_entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["C", "D"]);

        // Deep scan
        let (deep_entries, _) = scan_deep(svc.backend(), "/C/Work").unwrap();
        assert!(deep_entries.iter().any(|e| e.name == "tester/hello.txt"));

        // Exercise HTTP PUT (rename), GET with Range + If-Range, and single-use ticket
        rt.block_on(async {
            let mut hdrs = HashMap::new();
            hdrs.insert("authorization".into(), format!("Bearer {token}"));
            hdrs.insert("content-length".into(), "5".into());

            // PUT create + PUT rename
            let (mut client, mut server) = tokio::io::duplex(4096);
            client.write_all(b"abcde").await.unwrap();
            let svc_c = Arc::clone(&svc);
            let h1 = hdrs.clone();
            let t = tokio::spawn(async move {
                svc_c
                    .handle_http(&mut server, "PUT", "/fs/file", "path=%2FC%2FWork%2Ftester%2Fup.txt&exists=fail", &h1, true)
                    .await
            });
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let _ = t.await;
            let resp_s = String::from_utf8_lossy(&resp);
            assert!(resp_s.starts_with("HTTP/1.1 201 Created"), "resp={resp_s}");

            // Second PUT with exists=rename -> up (1).txt
            let (mut client, mut server) = tokio::io::duplex(4096);
            client.write_all(b"12345").await.unwrap();
            let svc_c = Arc::clone(&svc);
            let h2 = hdrs.clone();
            let t = tokio::spawn(async move {
                svc_c
                    .handle_http(&mut server, "PUT", "/fs/file", "path=%2FC%2FWork%2Ftester%2Fup.txt&exists=rename", &h2, true)
                    .await
            });
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let _ = t.await;
            let resp_s = String::from_utf8_lossy(&resp);
            assert!(resp_s.contains("up (1).txt"), "resp={resp_s}");

            // Range GET bytes=2-5 -> "2345"
            let mut gh = HashMap::new();
            gh.insert("authorization".into(), format!("Bearer {token}"));
            gh.insert("range".into(), "bytes=2-5".into());
            gh.insert("connection".into(), "close".into());
            let (mut client, mut server) = tokio::io::duplex(4096);
            let svc_c = Arc::clone(&svc);
            let t = tokio::spawn(async move {
                svc_c
                    .handle_http(&mut server, "GET", "/fs/file", "path=%2FC%2FWork%2Ftester%2Fhello.txt", &gh, true)
                    .await
            });
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let _ = t.await;
            let resp_s = String::from_utf8_lossy(&resp);
            assert!(resp_s.starts_with("HTTP/1.1 206 Partial Content"), "resp={resp_s}");
            assert!(resp_s.ends_with("2345"), "resp={resp_s}");

            // Ticket single-use
            let ticket = svc.issue_ticket("sid-1", "/C/Work/tester/hello.txt".into()).unwrap();
            let (mut client, mut server) = tokio::io::duplex(4096);
            let svc_c = Arc::clone(&svc);
            let q = format!("ticket={ticket}");
            let mut th = HashMap::new();
            th.insert("connection".into(), "close".into());
            let th1 = th.clone();
            let t = tokio::spawn(async move {
                svc_c.handle_http(&mut server, "GET", "/fs/file", &q, &th1, true).await
            });
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let _ = t.await;
            let resp_s = String::from_utf8_lossy(&resp);
            assert!(resp_s.contains("Content-Disposition: attachment"));
            assert!(resp_s.ends_with("0123456789"));

            // Reusing ticket returns 401
            let (mut client, mut server) = tokio::io::duplex(4096);
            let svc_c = Arc::clone(&svc);
            let q = format!("ticket={ticket}");
            let t = tokio::spawn(async move {
                svc_c.handle_http(&mut server, "GET", "/fs/file", &q, &th, true).await
            });
            let mut resp = Vec::new();
            client.read_to_end(&mut resp).await.unwrap();
            let _ = t.await;
            assert!(String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 401"));
        });

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_dos_device_names_with_spaces_and_win32_illegal_chars() {
        for bad in [
            "CON .txt",
            "NUL .dat",
            "PRN   .log",
            "COM1 .txt",
            "LPT9 .bin",
            "CONIN$",
            "CONOUT$",
            "CLOCK$",
            "bad<name>.txt",
            "bad>name.txt",
            "bad|pipe.txt",
            "bad?q.txt",
            "bad*star.txt",
            "bad\"quote.txt",
        ] {
            assert!(validate_segment(bad).is_err(), "expected rejection for {bad:?}");
        }
        assert_eq!(sanitize_fput_name("CON .txt"), "file");
        assert_eq!(sanitize_fput_name("CONIN$"), "file");
        assert_eq!(sanitize_fput_name("a<b>c|d?.txt"), "abcd.txt");
    }

    #[tokio::test]
    async fn forget_cancels_active_upload_and_broken_pipe_forces_keep_false() {
        let root = std::env::temp_dir().join(format!(
            "darpan-fs-cancel-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let home = root.join("Work").join("tester");
        fs::create_dir_all(&home).unwrap();
        let big = home.join("big.bin");
        fs::write(&big, vec![0x42u8; 512 * 1024]).unwrap();

        let mut drives = HashMap::new();
        drives.insert('C', root.clone());
        let backend = FsBackend::VirtualDrives {
            drives,
            home: "/C/Work/tester".into(),
            inbox: "/C/Work/tester".into(),
        };
        let svc = Arc::new(FsService::new(backend));
        let hello = svc.hello("sid-cancel");
        let token = hello["token"].as_str().unwrap().to_string();

        // 1) Broken pipe during GET must return keep = false (no HTTP/1.1 framing desync).
        let (mut client, mut server) = tokio::io::duplex(2048);
        let mut gh = HashMap::new();
        gh.insert("authorization".into(), format!("Bearer {token}"));
        gh.insert("connection".into(), "keep-alive".into());
        let svc_c = Arc::clone(&svc);
        let t = tokio::spawn(async move {
            svc_c
                .handle_http(
                    &mut server,
                    "GET",
                    "/fs/file",
                    "path=%2FC%2FWork%2Ftester%2Fbig.bin",
                    &gh,
                    true,
                )
                .await
        });
        // Read only a small prefix and immediately drop the client to trigger BrokenPipe.
        let mut head = [0u8; 256];
        let _ = client.read(&mut head).await;
        drop(client);
        let keep = tokio::time::timeout(Duration::from_secs(3), t)
            .await
            .expect("handle_get should finish promptly on broken pipe")
            .unwrap();
        assert!(!keep, "broken pipe mid-GET must set keep=false");

        // 2) Active PUT upload is cancelled and its .part temp file removed on FsService::forget(sid).
        let (mut client, mut server) = tokio::io::duplex(4096);
        let mut ph = HashMap::new();
        ph.insert("authorization".into(), format!("Bearer {token}"));
        ph.insert("content-length".into(), "1048576".into());
        ph.insert("connection".into(), "close".into());
        let svc_c = Arc::clone(&svc);
        let t = tokio::spawn(async move {
            svc_c
                .handle_http(
                    &mut server,
                    "PUT",
                    "/fs/file",
                    "path=%2FC%2FWork%2Ftester%2Fcancelled.bin&exists=overwrite",
                    &ph,
                    true,
                )
                .await
        });
        // Write only a partial chunk, then revoke session via forget("sid-cancel").
        client.write_all(&vec![0x11u8; 4096]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        svc.forget("sid-cancel");
        let keep_put = tokio::time::timeout(Duration::from_secs(3), t)
            .await
            .expect("PUT should abort promptly on forget()")
            .unwrap();
        assert!(!keep_put);
        drop(client);
        assert!(!home.join("cancelled.bin").exists());
        let leftover_parts: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".part"))
            .collect();
        assert!(leftover_parts.is_empty(), "leftover .part files: {leftover_parts:?}");

        let _ = fs::remove_dir_all(&root);
    }
}
