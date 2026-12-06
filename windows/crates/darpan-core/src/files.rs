//! Remote file browsing & resumable transfer engine (`PROTOCOL.md` §7.1).
//!
//! Includes path-traversal guards (`FileNames`), `/fs/` URL builder, JSON listing/error parsers,
//! `If-Range`/`ETag` resume header planning, and the sequential [`Transfers`] queue with
//! conflict resolution (`Skip` / `KeepBoth` / `Replace`, optionally `for_all`) and retry policy.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Query value percent-encoding set matching `FSClient.url` in `mac/Sources/DarpanCore/Files.swift`:
/// leaves unreserved chars and `/` unescaped while escaping spaces, `+`, `&`, `%`, `#`, `?`, `=`.
const QUERY_VAL_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileKind {
    Directory,
    File,
    Other,
}

impl FileKind {
    pub fn from_wire(s: &str) -> Self {
        match s {
            "d" => Self::Directory,
            "f" => Self::File,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub kind: FileKind,
    pub size: u64,
    pub mtime: i64,
    pub link: bool,
}

impl FileEntry {
    pub fn new(name: impl Into<String>, kind: FileKind, size: u64, mtime: i64, link: bool) -> Self {
        Self {
            name: name.into(),
            kind,
            size,
            mtime,
            link,
        }
    }

    pub fn is_directory(&self) -> bool {
        self.kind == FileKind::Directory
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesAccess {
    pub token: String,
    pub home: String,
    pub inbox: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub path: String,
    pub entries: Vec<FileEntry>,
    pub more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FSError {
    Host { code: String, status: u16 },
    Network,
    Cancelled,
    TooMany,
    Local(String),
}

impl FSError {
    pub fn message(&self) -> String {
        match self {
            Self::Host { code, status } => match code.as_str() {
                "exists" => "it already exists".into(),
                "notfound" => "it no longer exists".into(),
                "denied" => "permission denied".into(),
                "nospace" => "the remote disk is full".into(),
                "notfile" => "it isn't a regular file".into(),
                "isdir" => "it's a folder".into(),
                "notdir" => "that isn't a folder".into(),
                "busy" => "the remote computer is busy".into(),
                "token" => "the session ended".into(),
                other => format!("the remote computer answered {status} {other}"),
            },
            Self::Network => "the connection was lost".into(),
            Self::Cancelled => "cancelled".into(),
            Self::TooMany => "the folder has too many items".into(),
            Self::Local(s) => s.clone(),
        }
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Network)
            || matches!(self, Self::Host { code, status: 429 } if code == "busy")
    }
}

impl fmt::Display for FSError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for FSError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Skip,
    KeepBoth,
    Replace,
}

/// Safe path & naming helpers for remote `/fs/` and local downloads.
pub struct FileNames;

impl FileNames {
    /// Picks a free name: `"name (1).ext"`, `"name (2).ext"`, ... matching the host's `exists=rename`.
    pub fn unique(name: &str, taken: &HashSet<String>) -> String {
        Self::unique_with_case(name, taken, false)
    }

    /// Picks a free name, comparing against `taken` case-insensitively when `case_insensitive`
    /// is true (for local Windows destinations). `taken` may contain original-case or lowercased names.
    pub fn unique_with_case(
        name: &str,
        taken: &HashSet<String>,
        case_insensitive: bool,
    ) -> String {
        let is_taken = |cand: &str| -> bool {
            if case_insensitive {
                let lower = cand.to_lowercase();
                taken.contains(&lower) || taken.iter().any(|t| t.to_lowercase() == lower)
            } else {
                taken.contains(cand)
            }
        };
        if !is_taken(name) {
            return name.to_string();
        }
        let (stem, suffix) = match name.rfind('.') {
            Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
            _ => (name, ""),
        };
        for n in 1u64.. {
            let candidate = format!("{stem} ({n}){suffix}");
            if !is_taken(&candidate) {
                return candidate;
            }
        }
        name.to_string()
    }

    /// Strict traversal & Windows filesystem safety guard for names received from a remote host:
    /// * Rejects empty, leading `/`, NUL/control chars (`< 0x20`), backslashes, Win32-illegal
    ///   chars (`:`, `<`, `>`, `"`, `|`, `?`, `*` — covering drive prefixes and NTFS Alternate
    ///   Data Streams), trailing `.` or `' '`, empty segments (`a//b`, trailing `/`), `.`, `..`,
    ///   and Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`,
    ///   `LPT1`–`LPT9`, bare or before `.`, case-insensitive).
    /// * Rejects `/` unless `nested == true`.
    pub fn is_safe_relative(name: &str, nested: bool) -> bool {
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\0')
            || name.contains('\\')
        {
            return false;
        }
        let parts: Vec<&str> = name.split('/').collect();
        if !nested && parts.len() != 1 {
            return false;
        }
        parts.iter().all(|&seg| Self::is_safe_segment(seg))
    }

    fn is_safe_segment(seg: &str) -> bool {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
        if seg.ends_with('.') || seg.ends_with(' ') {
            return false;
        }
        if seg
            .bytes()
            .any(|b| b < 0x20 || matches!(b, b':' | b'<' | b'>' | b'"' | b'|' | b'?' | b'*'))
        {
            return false;
        }
        let stem = seg.split('.').next().unwrap_or("");
        if Self::is_windows_reserved_device(stem) {
            return false;
        }
        true
    }

    fn is_windows_reserved_device(stem: &str) -> bool {
        let upper = stem.to_ascii_uppercase();
        matches!(
            upper.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        )
    }

    /// Joins a remote POSIX folder and relative name with `/`.
    pub fn join(folder: &str, name: &str) -> String {
        if folder.ends_with('/') {
            format!("{folder}{name}")
        } else {
            format!("{folder}/{name}")
        }
    }

    /// Parent directory of a POSIX remote path.
    pub fn parent(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".to_string();
        }
        match trimmed.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(idx) => trimmed[..idx].to_string(),
        }
    }

    /// Hidden partial file next to `dest` used for atomic/resumable downloads.
    pub fn partial_file(dest: &Path) -> PathBuf {
        let name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        dest.with_file_name(format!(".{name}.darpan-part"))
    }
}

/// Builds a `/fs/<op>?...` request URL with deterministic sorted parameters and strict encoding.
pub fn fs_url(origin: &str, op: &str, query: &[(&str, &str)]) -> String {
    let base = origin.trim_end_matches('/');
    let mut sorted: Vec<(&str, &str)> = query.to_vec();
    sorted.sort_by_key(|(k, _)| *k);
    let qs: Vec<String> = sorted
        .into_iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                utf8_percent_encode(k, QUERY_VAL_SET),
                utf8_percent_encode(v, QUERY_VAL_SET)
            )
        })
        .collect();
    if qs.is_empty() {
        format!("{base}/fs/{op}")
    } else {
        format!("{base}/fs/{op}?{}", qs.join("&"))
    }
}

/// Parses a `GET /fs/list` JSON response body.
pub fn parse_listing(data: &[u8]) -> Option<Listing> {
    let v: Value = serde_json::from_slice(data).ok()?;
    let o = v.as_object()?;
    let path = o.get("path")?.as_str()?.to_string();
    let raw_entries = o.get("entries")?.as_array()?;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for e in raw_entries {
        let Some(obj) = e.as_object() else { continue };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let kind = FileKind::from_wire(obj.get("type").and_then(Value::as_str).unwrap_or(""));
        let size = obj.get("size").and_then(Value::as_u64).unwrap_or(0);
        let mtime = obj
            .get("mtime")
            .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
            .unwrap_or(0);
        let link = obj.get("link").and_then(Value::as_bool).unwrap_or(false);
        entries.push(FileEntry::new(name, kind, size, mtime, link));
    }
    let more = o.get("more").and_then(Value::as_bool).unwrap_or(false);
    Some(Listing {
        path,
        entries,
        more,
    })
}

/// Parses `{"e":"<code>"}` from a non-2xx `/fs/` error response.
pub fn parse_error_code(data: &[u8]) -> String {
    serde_json::from_slice::<Value>(data)
        .ok()
        .and_then(|v| v.get("e")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "failed".to_string())
}

/// `Range` and `If-Range` HTTP headers for a resumable `GET /fs/file` download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeHeaders {
    pub offset: u64,
    pub range: Option<String>,
    pub if_range: Option<String>,
}

impl ResumeHeaders {
    /// Plans resume headers given an optional previous `ETag` and partial-file byte length.
    pub fn plan(resume_etag: Option<&str>, partial_size: u64) -> Self {
        match resume_etag {
            Some(etag) if !etag.is_empty() && partial_size > 0 => Self {
                offset: partial_size,
                range: Some(format!("bytes={partial_size}-")),
                if_range: Some(etag.to_string()),
            },
            _ => Self {
                offset: 0,
                range: None,
                if_range: None,
            },
        }
    }

    /// Resolves the write offset once the HTTP response status arrives:
    /// `206` continues at `offset`; `200` means the file changed (or fresh download) → offset `0`.
    pub fn effective_offset(&self, status: u16) -> Option<u64> {
        match status {
            200 => Some(0),
            206 => Some(self.offset),
            _ => None,
        }
    }
}

/// Result of one `RemoteFs::download` attempt, including the server's `ETag` for `If-Range` resume.
#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub result: Result<PathBuf, FSError>,
    pub etag: Option<String>,
}

/// Transport abstraction for `/fs/` operations (implemented over HTTPS in `darpan-win`,
/// or a local-folder stand-in in tests).
pub trait RemoteFs {
    fn list(&mut self, path: &str, deep: bool) -> Result<Listing, FSError>;
    fn mkdir(&mut self, path: &str) -> Result<String, FSError>;
    fn upload(
        &mut self,
        local_file: &Path,
        remote_path: &str,
        exists: &str,
        on_progress: &mut dyn FnMut(u64),
    ) -> Result<String, FSError>;
    fn download(
        &mut self,
        remote_path: &str,
        local_dest: &Path,
        resume_etag: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> DownloadOutcome;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Send,
    Receive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Waiting,
    Running,
    Done,
    Skipped,
    Cancelled,
    Failed(String),
}

impl TransferState {
    pub fn is_finished(&self) -> bool {
        !matches!(self, Self::Waiting | Self::Running)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferItem {
    pub id: u64,
    pub name: String,
    pub direction: Direction,
    pub state: TransferState,
    pub total: u64,
    pub sent: u64,
    pub is_folder: bool,
    pub destination: Option<String>,
}

struct BatchState {
    taken: Option<HashSet<String>>,
    for_all: Option<Conflict>,
    case_insensitive: bool,
}

enum Job {
    Send {
        local: PathBuf,
        remote_folder: String,
        batch_id: u64,
    },
    Receive {
        entry: FileEntry,
        remote_folder: String,
        local_folder: PathBuf,
        batch_id: u64,
    },
}

/// Sequential file & folder transfer queue with conflict resolution, 2-retry network recovery,
/// `If-Range`/`ETag` download resume, and strict traversal validation.
pub struct Transfers {
    items: Vec<TransferItem>,
    jobs: BTreeMap<u64, Job>,
    batches: BTreeMap<u64, BatchState>,
    queue: VecDeque<u64>,
    next_id: u64,
    next_batch_id: u64,
    max_retries: u32,
    local_case_insensitive: bool,
}

impl Default for Transfers {
    fn default() -> Self {
        Self::new()
    }
}

impl Transfers {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            jobs: BTreeMap::new(),
            batches: BTreeMap::new(),
            queue: VecDeque::new(),
            next_id: 1,
            next_batch_id: 1,
            max_retries: 2,
            local_case_insensitive: cfg!(windows),
        }
    }

    /// Overrides case-insensitive local conflict detection (defaults to `cfg!(windows)`).
    pub fn with_local_case_insensitive(mut self, yes: bool) -> Self {
        self.local_case_insensitive = yes;
        self
    }

    pub fn items(&self) -> &[TransferItem] {
        &self.items
    }

    pub fn is_idle(&self) -> bool {
        self.queue.is_empty()
    }

    pub fn enqueue_send(&mut self, local_paths: &[PathBuf], remote_folder: &str) {
        // Remote host is Linux (case-sensitive filesystem).
        let batch_id = self.new_batch(false);
        for p in local_paths {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let is_folder = fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false);
            self.push_item(
                name,
                Direction::Send,
                is_folder,
                Job::Send {
                    local: p.clone(),
                    remote_folder: remote_folder.to_string(),
                    batch_id,
                },
            );
        }
    }

    pub fn enqueue_receive(
        &mut self,
        entries: &[FileEntry],
        remote_folder: &str,
        local_folder: &Path,
    ) {
        let batch_id = self.new_batch(self.local_case_insensitive);
        for e in entries {
            if e.kind == FileKind::Other || !FileNames::is_safe_relative(&e.name, false) {
                continue;
            }
            self.push_item(
                e.name.clone(),
                Direction::Receive,
                e.is_directory(),
                Job::Receive {
                    entry: e.clone(),
                    remote_folder: remote_folder.to_string(),
                    local_folder: local_folder.to_path_buf(),
                    batch_id,
                },
            );
        }
    }

    pub fn cancel(&mut self, id: u64) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            if !item.state.is_finished() {
                item.state = TransferState::Cancelled;
            }
        }
        self.queue.retain(|&q| q != id);
        self.jobs.remove(&id);
    }

    pub fn clear_finished(&mut self) {
        self.items.retain(|i| !i.state.is_finished());
    }

    /// Runs all queued transfers sequentially until idle.
    /// `ask(name, is_folder) -> (Conflict, for_all)` is invoked when a destination name is taken.
    pub fn run_all<R, F>(&mut self, remote: &mut R, mut ask: F)
    where
        R: RemoteFs,
        F: FnMut(&str, bool) -> (Conflict, bool),
    {
        while let Some(id) = self.queue.pop_front() {
            let Some(job) = self.jobs.remove(&id) else {
                continue;
            };
            self.set_state(id, TransferState::Running);
            match job {
                Job::Send {
                    local,
                    remote_folder,
                    batch_id,
                } => self.run_send(id, &local, &remote_folder, batch_id, remote, &mut ask),
                Job::Receive {
                    entry,
                    remote_folder,
                    local_folder,
                    batch_id,
                } => self.run_receive(
                    id,
                    &entry,
                    &remote_folder,
                    &local_folder,
                    batch_id,
                    remote,
                    &mut ask,
                ),
            }
        }
    }

    fn new_batch(&mut self, case_insensitive: bool) -> u64 {
        let id = self.next_batch_id;
        self.next_batch_id += 1;
        self.batches.insert(
            id,
            BatchState {
                taken: None,
                for_all: None,
                case_insensitive,
            },
        );
        id
    }

    fn push_item(&mut self, name: String, direction: Direction, is_folder: bool, job: Job) {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(TransferItem {
            id,
            name,
            direction,
            state: TransferState::Waiting,
            total: 0,
            sent: 0,
            is_folder,
            destination: None,
        });
        self.jobs.insert(id, job);
        self.queue.push_back(id);
    }

    fn set_state(&mut self, id: u64, state: TransferState) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            if state == TransferState::Done {
                item.sent = item.total;
            }
            item.state = state;
        }
    }

    fn set_destination(&mut self, id: u64, dest: String) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.destination = Some(dest);
        }
    }

    fn set_progress(&mut self, id: u64, sent: u64, total: Option<u64>) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.sent = sent;
            if let Some(t) = total {
                item.total = t;
            }
        }
    }

    fn resolve_conflict<F>(
        &mut self,
        batch_id: u64,
        name: &str,
        is_folder: bool,
        ask: &mut F,
    ) -> Option<(String, bool)>
    where
        F: FnMut(&str, bool) -> (Conflict, bool),
    {
        let batch = self.batches.get_mut(&batch_id)?;
        let ci = batch.case_insensitive;
        let key_of = |s: &str| if ci { s.to_lowercase() } else { s.to_string() };
        let taken = batch.taken.get_or_insert_with(HashSet::new);
        let key = key_of(name);
        if !taken.contains(&key) {
            taken.insert(key);
            return Some((name.to_string(), false));
        }
        let choice = match batch.for_all {
            Some(c) => c,
            None => {
                let (c, for_all) = ask(name, is_folder);
                if for_all {
                    batch.for_all = Some(c);
                }
                c
            }
        };
        match choice {
            Conflict::Skip => None,
            Conflict::Replace => Some((name.to_string(), true)),
            Conflict::KeepBoth => {
                let unique = FileNames::unique_with_case(name, taken, ci);
                taken.insert(key_of(&unique));
                Some((unique, false))
            }
        }
    }

    fn run_send<R, F>(
        &mut self,
        id: u64,
        local: &Path,
        remote_folder: &str,
        batch_id: u64,
        remote: &mut R,
        ask: &mut F,
    ) where
        R: RemoteFs,
        F: FnMut(&str, bool) -> (Conflict, bool),
    {
        if self.batches.get(&batch_id).and_then(|b| b.taken.as_ref()).is_none() {
            match remote.list(remote_folder, false) {
                Ok(listing) => {
                    if let Some(b) = self.batches.get_mut(&batch_id) {
                        b.taken = Some(listing.entries.into_iter().map(|e| e.name).collect());
                    }
                }
                Err(e) => {
                    self.set_state(id, TransferState::Failed(e.message()));
                    return;
                }
            }
        }

        let name = local
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();
        let is_dir = fs::metadata(local).map(|m| m.is_dir()).unwrap_or(false);
        let Some((resolved_name, replace)) =
            self.resolve_conflict(batch_id, &name, is_dir, ask)
        else {
            self.set_state(id, TransferState::Skipped);
            return;
        };

        let dest = FileNames::join(remote_folder, &resolved_name);
        if is_dir {
            self.send_folder(id, local, &dest, replace, remote);
        } else {
            let size = fs::metadata(local).map(|m| m.len()).unwrap_or(0);
            self.set_progress(id, 0, Some(size));
            let exists = if replace { "replace" } else { "fail" };
            match self.put_with_retries(id, local, &dest, exists, 0, remote) {
                Ok(final_path) => {
                    self.set_destination(id, final_path);
                    self.set_state(id, TransferState::Done);
                }
                Err(FSError::Cancelled) => self.set_state(id, TransferState::Cancelled),
                Err(e) => self.set_state(id, TransferState::Failed(e.message())),
            }
        }
    }

    fn send_folder<R: RemoteFs>(
        &mut self,
        id: u64,
        local_root: &Path,
        remote_dest: &str,
        merge: bool,
        remote: &mut R,
    ) {
        let (dirs, files) = match scan_local_folder(local_root) {
            Ok(x) => x,
            Err(e) => {
                self.set_state(id, TransferState::Failed(e.message()));
                return;
            }
        };
        let total: u64 = files.iter().map(|(_, _, sz)| *sz).sum();
        self.set_progress(id, 0, Some(total));

        let mut dir_paths = Vec::with_capacity(1 + dirs.len());
        dir_paths.push(remote_dest.to_string());
        for rel in &dirs {
            dir_paths.push(FileNames::join(remote_dest, rel));
        }
        for (idx, p) in dir_paths.iter().enumerate() {
            let ok_exists = merge || idx > 0;
            if let Err(e) = remote.mkdir(p) {
                let already =
                    matches!(&e, FSError::Host { code, status: 409 } if code == "exists");
                if !(already && ok_exists) {
                    self.set_state(id, TransferState::Failed(e.message()));
                    return;
                }
            }
        }

        let exists = if merge { "replace" } else { "fail" };
        let mut done = 0u64;
        for (file_path, rel, size) in files {
            let target = FileNames::join(remote_dest, &rel);
            match self.put_with_retries(id, &file_path, &target, exists, done, remote) {
                Ok(_) => done += size,
                Err(FSError::Cancelled) => {
                    self.set_state(id, TransferState::Cancelled);
                    return;
                }
                Err(e) => {
                    self.set_state(id, TransferState::Failed(format!("{rel}: {}", e.message())));
                    return;
                }
            }
        }
        self.set_destination(id, remote_dest.to_string());
        self.set_state(id, TransferState::Done);
    }

    fn put_with_retries<R: RemoteFs>(
        &mut self,
        id: u64,
        local_file: &Path,
        remote_path: &str,
        exists: &str,
        base: u64,
        remote: &mut R,
    ) -> Result<String, FSError> {
        let mut attempt = 0u32;
        loop {
            let mut last_sent = base;
            let res = remote.upload(local_file, remote_path, exists, &mut |n| {
                last_sent = base + n;
            });
            self.set_progress(id, last_sent, None);
            match res {
                Ok(p) => return Ok(p),
                Err(e) if e.is_retryable() && attempt < self.max_retries => {
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_receive<R, F>(
        &mut self,
        id: u64,
        entry: &FileEntry,
        remote_folder: &str,
        local_folder: &Path,
        batch_id: u64,
        remote: &mut R,
        ask: &mut F,
    ) where
        R: RemoteFs,
        F: FnMut(&str, bool) -> (Conflict, bool),
    {
        if self.batches.get(&batch_id).and_then(|b| b.taken.as_ref()).is_none() {
            let ci = self
                .batches
                .get(&batch_id)
                .map(|b| b.case_insensitive)
                .unwrap_or(false);
            let mut local_names = HashSet::new();
            if let Ok(rd) = fs::read_dir(local_folder) {
                for ent in rd.flatten() {
                    if let Some(s) = ent.file_name().to_str() {
                        local_names.insert(if ci { s.to_lowercase() } else { s.to_string() });
                    }
                }
            }
            if let Some(b) = self.batches.get_mut(&batch_id) {
                b.taken = Some(local_names);
            }
        }

        let Some((resolved_name, _replace)) =
            self.resolve_conflict(batch_id, &entry.name, entry.is_directory(), ask)
        else {
            self.set_state(id, TransferState::Skipped);
            return;
        };

        let src = FileNames::join(remote_folder, &entry.name);
        let dest = local_folder.join(&resolved_name);
        if entry.is_directory() {
            self.receive_folder(id, &src, &dest, remote);
        } else {
            self.set_progress(id, 0, Some(entry.size));
            match self.get_with_retries(id, &src, &dest, 0, remote) {
                Ok(saved) => {
                    self.set_destination(id, saved.to_string_lossy().into_owned());
                    self.set_state(id, TransferState::Done);
                }
                Err(FSError::Cancelled) => self.set_state(id, TransferState::Cancelled),
                Err(e) => self.set_state(id, TransferState::Failed(e.message())),
            }
        }
    }

    fn receive_folder<R: RemoteFs>(
        &mut self,
        id: u64,
        remote_src: &str,
        local_dest: &Path,
        remote: &mut R,
    ) {
        let listing = match remote.list(remote_src, true) {
            Ok(l) => l,
            Err(e) => {
                self.set_state(id, TransferState::Failed(e.message()));
                return;
            }
        };
        if listing.more {
            self.set_state(id, TransferState::Failed(FSError::TooMany.message()));
            return;
        }
        if !listing
            .entries
            .iter()
            .all(|e| FileNames::is_safe_relative(&e.name, true))
        {
            self.set_state(
                id,
                TransferState::Failed("the remote computer sent an invalid name".into()),
            );
            return;
        }
        if fs::create_dir_all(local_dest).is_err() {
            self.set_state(
                id,
                TransferState::Failed("couldn't create the folder here".into()),
            );
            return;
        }
        for d in listing.entries.iter().filter(|e| e.is_directory()) {
            if fs::create_dir_all(local_dest.join(&d.name)).is_err() {
                self.set_state(
                    id,
                    TransferState::Failed("couldn't create the folder here".into()),
                );
                return;
            }
        }
        let files: Vec<&FileEntry> = listing
            .entries
            .iter()
            .filter(|e| e.kind == FileKind::File)
            .collect();
        let total: u64 = files.iter().map(|f| f.size).sum();
        self.set_progress(id, 0, Some(total));
        let mut done = 0u64;
        for f in files {
            let src = FileNames::join(remote_src, &f.name);
            let dst = local_dest.join(&f.name);
            match self.get_with_retries(id, &src, &dst, done, remote) {
                Ok(_) => done += f.size,
                Err(FSError::Cancelled) => {
                    self.set_state(id, TransferState::Cancelled);
                    return;
                }
                Err(e) => {
                    self.set_state(
                        id,
                        TransferState::Failed(format!("{}: {}", f.name, e.message())),
                    );
                    return;
                }
            }
        }
        self.set_destination(id, local_dest.to_string_lossy().into_owned());
        self.set_state(id, TransferState::Done);
    }

    fn get_with_retries<R: RemoteFs>(
        &mut self,
        id: u64,
        remote_path: &str,
        local_dest: &Path,
        base: u64,
        remote: &mut R,
    ) -> Result<PathBuf, FSError> {
        let mut attempt = 0u32;
        let mut etag: Option<String> = None;
        loop {
            let mut last_recv = base;
            let outcome = remote.download(remote_path, local_dest, etag.as_deref(), &mut |n, _| {
                last_recv = base + n;
            });
            self.set_progress(id, last_recv, None);
            if let Some(t) = outcome.etag {
                etag = Some(t);
            }
            match outcome.result {
                Ok(p) => return Ok(p),
                Err(e) if e.is_retryable() && attempt < self.max_retries => {
                    attempt += 1;
                }
                Err(e) => {
                    let _ = fs::remove_file(FileNames::partial_file(local_dest));
                    return Err(e);
                }
            }
        }
    }
}

/// Recursively scans `root` without following symlinks, returning `(dirs_shallowest_first, files)`.
fn scan_local_folder(root: &Path) -> Result<(Vec<String>, Vec<(PathBuf, String, u64)>), FSError> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let rd = fs::read_dir(&dir).map_err(|_| {
            let label = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("folder");
            FSError::Local(format!("couldn't read \"{label}\""))
        })?;
        let mut entries: Vec<_> = rd.collect::<Result<Vec<_>, _>>().map_err(|_| {
            let label = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("folder");
            FSError::Local(format!("couldn't read \"{label}\""))
        })?;
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let path = ent.path();
            let meta = fs::symlink_metadata(&path).map_err(|_| {
                FSError::Local(format!(
                    "couldn't read \"{}\"",
                    ent.file_name().to_string_lossy()
                ))
            })?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                dirs.push(rel.clone());
                stack.push((path, rel));
            } else if meta.is_file() {
                files.push((path, rel, meta.len()));
            }
        }
    }
    dirs.sort_by(|a, b| {
        let da = a.matches('/').count();
        let db = b.matches('/').count();
        (da, a).cmp(&(db, b))
    });
    Ok((dirs, files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "darpan-core-files-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct FolderRemote {
        root: PathBuf,
        fail_next_puts: u32,
        cut_download_at: Option<usize>,
        puts: Vec<(String, String)>,
        mkdirs: Vec<String>,
        ranges: Vec<Option<String>>,
        hostile: Vec<FileEntry>,
    }

    impl FolderRemote {
        fn new(root: PathBuf) -> Self {
            Self {
                root,
                fail_next_puts: 0,
                cut_download_at: None,
                puts: Vec::new(),
                mkdirs: Vec::new(),
                ranges: Vec::new(),
                hostile: Vec::new(),
            }
        }

        fn local(&self, remote_path: &str) -> PathBuf {
            self.root.join(remote_path.trim_start_matches('/'))
        }
    }

    impl RemoteFs for FolderRemote {
        fn list(&mut self, path: &str, deep: bool) -> Result<Listing, FSError> {
            let base = self.local(path);
            let mut entries = Vec::new();
            if deep {
                let (dirs, files) =
                    scan_local_folder(&base).map_err(|_| FSError::Host {
                        code: "notfound".into(),
                        status: 404,
                    })?;
                for d in dirs {
                    entries.push(FileEntry::new(d, FileKind::Directory, 0, 0, false));
                }
                for (_, rel, sz) in files {
                    entries.push(FileEntry::new(rel, FileKind::File, sz, 0, false));
                }
                entries.extend(self.hostile.clone());
            } else {
                let rd = fs::read_dir(&base).map_err(|_| FSError::Host {
                    code: "notfound".into(),
                    status: 404,
                })?;
                for ent in rd.flatten() {
                    let meta = ent.metadata().unwrap();
                    let kind = if meta.is_dir() {
                        FileKind::Directory
                    } else {
                        FileKind::File
                    };
                    entries.push(FileEntry::new(
                        ent.file_name().to_string_lossy(),
                        kind,
                        meta.len(),
                        0,
                        false,
                    ));
                }
            }
            Ok(Listing {
                path: path.to_string(),
                entries,
                more: false,
            })
        }

        fn mkdir(&mut self, path: &str) -> Result<String, FSError> {
            self.mkdirs.push(path.to_string());
            let target = self.local(path);
            if target.exists() {
                return Err(FSError::Host {
                    code: "exists".into(),
                    status: 409,
                });
            }
            fs::create_dir(&target).map_err(|_| FSError::Host {
                code: "notfound".into(),
                status: 404,
            })?;
            Ok(path.to_string())
        }

        fn upload(
            &mut self,
            local_file: &Path,
            remote_path: &str,
            exists: &str,
            on_progress: &mut dyn FnMut(u64),
        ) -> Result<String, FSError> {
            self.puts.push((remote_path.to_string(), exists.to_string()));
            if self.fail_next_puts > 0 {
                self.fail_next_puts -= 1;
                return Err(FSError::Network);
            }
            let mut dest = self.local(remote_path);
            if dest.exists() {
                match exists {
                    "replace" => {
                        let _ = fs::remove_file(&dest);
                    }
                    "rename" => {
                        let parent = dest.parent().unwrap();
                        let taken: HashSet<String> = fs::read_dir(parent)
                            .unwrap()
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        let name = dest.file_name().unwrap().to_string_lossy().into_owned();
                        dest = parent.join(FileNames::unique(&name, &taken));
                    }
                    _ => {
                        return Err(FSError::Host {
                            code: "exists".into(),
                            status: 409,
                        });
                    }
                }
            }
            let data = fs::read(local_file).map_err(|_| FSError::Local("read failed".into()))?;
            fs::write(&dest, &data).map_err(|_| FSError::Host {
                code: "notfound".into(),
                status: 404,
            })?;
            on_progress(data.len() as u64);
            let rel = dest
                .strip_prefix(&self.root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            Ok(format!("/{rel}"))
        }

        fn download(
            &mut self,
            remote_path: &str,
            local_dest: &Path,
            resume_etag: Option<&str>,
            on_progress: &mut dyn FnMut(u64, u64),
        ) -> DownloadOutcome {
            self.ranges.push(resume_etag.map(str::to_string));
            let Ok(data) = fs::read(self.local(remote_path)) else {
                return DownloadOutcome {
                    result: Err(FSError::Host {
                        code: "notfound".into(),
                        status: 404,
                    }),
                    etag: None,
                };
            };
            let part = FileNames::partial_file(local_dest);
            let have = if resume_etag == Some("etag-1") {
                fs::read(&part).unwrap_or_default()
            } else {
                Vec::new()
            };
            if let Some(cut) = self.cut_download_at.take() {
                let _ = fs::write(&part, &data[..cut.min(data.len())]);
                return DownloadOutcome {
                    result: Err(FSError::Network),
                    etag: Some("etag-1".into()),
                };
            }
            let mut full = have;
            full.extend_from_slice(&data[full.len()..]);
            fs::write(&part, &full).unwrap();
            let _ = fs::remove_file(local_dest);
            fs::rename(&part, local_dest).unwrap();
            on_progress(full.len() as u64, full.len() as u64);
            DownloadOutcome {
                result: Ok(local_dest.to_path_buf()),
                etag: Some("etag-1".into()),
            }
        }
    }

    #[test]
    fn filenames_listing_urls_and_resume_headers() {
        let set = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        assert_eq!(FileNames::unique("a.txt", &set(&["a.txt"])), "a (1).txt");
        assert_eq!(
            FileNames::unique("a.txt", &set(&["a.txt", "a (1).txt"])),
            "a (2).txt"
        );
        assert_eq!(FileNames::unique("notes", &set(&["notes"])), "notes (1)");
        assert_eq!(
            FileNames::unique(".bashrc", &set(&[".bashrc"])),
            ".bashrc (1)"
        );
        assert_eq!(FileNames::unique("b.txt", &set(&["a.txt"])), "b.txt");
        assert_eq!(FileNames::join("/srv/u", "x"), "/srv/u/x");
        assert_eq!(FileNames::join("/", "x"), "/x");
        assert_eq!(FileNames::parent("/srv/u"), "/srv");
        assert_eq!(FileNames::parent("/srv"), "/");

        for bad in [
            "",
            "/etc/passwd",
            "..",
            ".",
            "../x",
            "a/../../x",
            "a//b",
            "a/./b",
            "a/",
            r"a\b",
            "C:evil.txt",
            "sub/D:evil.txt",
            "foo.txt:stream",
            "sub/bar:$DATA",
            "CON",
            "con",
            "NUL.txt",
            "sub/Com1.log",
            "LPT9",
            "prn.a.b",
            "aux",
            "trailing.",
            "trailing ",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "ctrl\x07bell",
            "a\0b",
        ] {
            assert!(
                !FileNames::is_safe_relative(bad, true),
                "unsafe name refused: {bad:?}"
            );
        }
        assert!(FileNames::is_safe_relative("a/b c/..d.txt", true));
        assert!(FileNames::is_safe_relative("console.txt", false));
        assert!(FileNames::is_safe_relative("com10.txt", false));
        assert!(!FileNames::is_safe_relative("a/b", false));
        assert!(FileNames::is_safe_relative("..hidden", false));

        let json = br#"{"path":"/h","entries":[{"name":"a.txt","type":"f","size":12,"mtime":1727350000,"link":false},{"name":"d","type":"d","size":0,"mtime":1,"link":true},{"name":"s","type":"o"}],"more":true}"#;
        let l = parse_listing(json).unwrap();
        assert_eq!(l.entries.len(), 3);
        assert_eq!(l.entries[0].size, 12);
        assert!(l.entries[1].is_directory() && l.entries[1].link);
        assert_eq!(l.entries[2].kind, FileKind::Other);
        assert!(l.more);

        assert_eq!(
            fs_url(
                "https://pc.example.ts.net",
                "list",
                &[("path", "/srv/u/a b+c&d.txt")]
            ),
            "https://pc.example.ts.net/fs/list?path=/srv/u/a%20b%2Bc%26d.txt"
        );
        assert_eq!(
            fs_url(
                "https://pc.example.ts.net",
                "file",
                &[("path", "/x"), ("exists", "rename")]
            ),
            "https://pc.example.ts.net/fs/file?exists=rename&path=/x"
        );

        let rh = ResumeHeaders::plan(Some("\"etag-1\""), 40_000);
        assert_eq!(rh.range.as_deref(), Some("bytes=40000-"));
        assert_eq!(rh.if_range.as_deref(), Some("\"etag-1\""));
        assert_eq!(rh.effective_offset(206), Some(40_000));
        assert_eq!(rh.effective_offset(200), Some(0));
        assert_eq!(rh.effective_offset(416), None);
    }

    #[test]
    fn transfers_send_receive_conflicts_retry_and_traversal_guard() {
        let tmp = temp_dir("xfer");
        let client_dir = tmp.join("client");
        let host_dir = tmp.join("host");
        fs::create_dir_all(client_dir.join("proj/src/deep")).unwrap();
        fs::create_dir_all(host_dir.join("srv")).unwrap();
        fs::write(client_dir.join("a.txt"), b"one").unwrap();
        fs::write(client_dir.join("proj/readme"), b"two").unwrap();
        fs::write(client_dir.join("proj/src/deep/x.c"), b"three").unwrap();

        let mut remote = FolderRemote::new(host_dir.clone());
        let mut xfer = Transfers::new();
        xfer.enqueue_send(&[client_dir.join("a.txt"), client_dir.join("proj")], "/srv");
        xfer.run_all(&mut remote, |_, _| (Conflict::KeepBoth, false));
        assert_eq!(
            xfer.items().iter().map(|i| i.state.clone()).collect::<Vec<_>>(),
            vec![TransferState::Done, TransferState::Done]
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("srv/proj/src/deep/x.c")).unwrap(),
            "three"
        );
        assert_eq!(
            remote.mkdirs,
            vec!["/srv/proj", "/srv/proj/src", "/srv/proj/src/deep"]
        );
        assert_eq!(xfer.items()[1].total, 8);

        // Keep both + forAll.
        let mut asked = Vec::new();
        xfer.enqueue_send(&[client_dir.join("a.txt"), client_dir.join("proj")], "/srv");
        xfer.run_all(&mut remote, |name, _| {
            asked.push(name.to_string());
            (Conflict::KeepBoth, true)
        });
        assert_eq!(asked, vec!["a.txt"]);
        assert!(host_dir.join("srv/a (1).txt").exists());
        assert!(host_dir.join("srv/proj (1)/src/deep/x.c").exists());

        // Replace / merge.
        fs::write(client_dir.join("a.txt"), b"ONE").unwrap();
        xfer.enqueue_send(&[client_dir.join("a.txt"), client_dir.join("proj")], "/srv");
        xfer.run_all(&mut remote, |_, _| (Conflict::Replace, false));
        assert_eq!(fs::read_to_string(host_dir.join("srv/a.txt")).unwrap(), "ONE");
        assert!(remote.puts[remote.puts.len() - 3..]
            .iter()
            .all(|(_, ex)| ex == "replace"));

        // Skip.
        xfer.enqueue_send(&[client_dir.join("a.txt")], "/srv");
        xfer.run_all(&mut remote, |_, _| (Conflict::Skip, true));
        assert_eq!(xfer.items().last().unwrap().state, TransferState::Skipped);

        // 2 retries succeed; 3 failures give up.
        remote.fail_next_puts = 2;
        fs::write(client_dir.join("b.txt"), b"new").unwrap();
        xfer.enqueue_send(&[client_dir.join("b.txt")], "/srv");
        xfer.run_all(&mut remote, |_, _| (Conflict::KeepBoth, false));
        assert_eq!(xfer.items().last().unwrap().state, TransferState::Done);

        remote.fail_next_puts = 3;
        fs::write(client_dir.join("c.txt"), b"new").unwrap();
        xfer.enqueue_send(&[client_dir.join("c.txt")], "/srv");
        xfer.run_all(&mut remote, |_, _| (Conflict::KeepBoth, false));
        assert_eq!(
            xfer.items().last().unwrap().state,
            TransferState::Failed(FSError::Network.message())
        );

        // Receive with mid-download cut + If-Range ETag resume.
        let down = tmp.join("down");
        fs::create_dir_all(&down).unwrap();
        let big: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        fs::write(host_dir.join("srv/big.bin"), &big).unwrap();
        remote.cut_download_at = Some(40_000);
        let mut rx = Transfers::new();
        rx.enqueue_receive(
            &[
                FileEntry::new("big.bin", FileKind::File, 100_000, 0, false),
                FileEntry::new("proj", FileKind::Directory, 0, 0, false),
                FileEntry::new("sock", FileKind::Other, 0, 0, false),
            ],
            "/srv",
            &down,
        );
        rx.run_all(&mut remote, |_, _| (Conflict::KeepBoth, false));
        assert_eq!(
            rx.items().iter().map(|i| i.state.clone()).collect::<Vec<_>>(),
            vec![TransferState::Done, TransferState::Done]
        );
        assert_eq!(fs::read(down.join("big.bin")).unwrap(), big);
        assert_eq!(remote.ranges[0], None);
        assert_eq!(remote.ranges[1].as_deref(), Some("etag-1"));
        assert!(!FileNames::partial_file(&down.join("big.bin")).exists());
        assert_eq!(
            fs::read_to_string(down.join("proj/src/deep/x.c")).unwrap(),
            "three"
        );

        // Hostile deep listing entries refused; nothing written outside or inside.
        remote.hostile = vec![FileEntry::new(
            "../../escaped.txt",
            FileKind::File,
            3,
            0,
            false,
        )];
        let evil = tmp.join("evil");
        fs::create_dir_all(&evil).unwrap();
        rx.enqueue_receive(
            &[
                FileEntry::new("proj", FileKind::Directory, 0, 0, false),
                FileEntry::new("../up", FileKind::File, 1, 0, false),
                FileEntry::new("/etc/x", FileKind::File, 1, 0, false),
            ],
            "/srv",
            &evil,
        );
        rx.run_all(&mut remote, |_, _| (Conflict::KeepBoth, false));
        assert_eq!(
            rx.items().last().unwrap().state,
            TransferState::Failed("the remote computer sent an invalid name".into())
        );
        assert!(!rx
            .items()
            .iter()
            .any(|i| i.name == "../up" || i.name == "/etc/x"));
        assert!(!tmp.join("escaped.txt").exists() && !evil.join("proj").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn receive_conflicts_case_insensitive_on_windows_send_stays_case_sensitive() {
        // Use an in-memory case-sensitive remote (simulating Linux) so the test works
        // identically on case-insensitive Windows NTFS runners as well as Linux.
        struct MemRemote {
            files: BTreeMap<String, Vec<u8>>,
        }
        impl RemoteFs for MemRemote {
            fn list(&mut self, path: &str, _deep: bool) -> Result<Listing, FSError> {
                let prefix = format!("{}/", path.trim_end_matches('/'));
                let entries = self
                    .files
                    .iter()
                    .filter_map(|(k, v)| {
                        let name = k.strip_prefix(&prefix)?;
                        if name.contains('/') {
                            return None;
                        }
                        Some(FileEntry::new(
                            name,
                            FileKind::File,
                            v.len() as u64,
                            0,
                            false,
                        ))
                    })
                    .collect();
                Ok(Listing {
                    path: path.to_string(),
                    entries,
                    more: false,
                })
            }
            fn mkdir(&mut self, path: &str) -> Result<String, FSError> {
                Ok(path.to_string())
            }
            fn upload(
                &mut self,
                local_file: &Path,
                remote_path: &str,
                exists: &str,
                on_progress: &mut dyn FnMut(u64),
            ) -> Result<String, FSError> {
                if self.files.contains_key(remote_path) && exists == "fail" {
                    return Err(FSError::Host {
                        code: "exists".into(),
                        status: 409,
                    });
                }
                let data = fs::read(local_file).unwrap();
                on_progress(data.len() as u64);
                self.files.insert(remote_path.to_string(), data);
                Ok(remote_path.to_string())
            }
            fn download(
                &mut self,
                remote_path: &str,
                local_dest: &Path,
                _resume_etag: Option<&str>,
                on_progress: &mut dyn FnMut(u64, u64),
            ) -> DownloadOutcome {
                let Some(data) = self.files.get(remote_path) else {
                    return DownloadOutcome {
                        result: Err(FSError::Host {
                            code: "notfound".into(),
                            status: 404,
                        }),
                        etag: None,
                    };
                };
                fs::write(local_dest, data).unwrap();
                on_progress(data.len() as u64, data.len() as u64);
                DownloadOutcome {
                    result: Ok(local_dest.to_path_buf()),
                    etag: Some("etag-mem".into()),
                }
            }
        }

        let tmp = temp_dir("ci");
        let local_dir = tmp.join("local");
        fs::create_dir_all(&local_dir).unwrap();

        // Local directory already has Report.txt and REPORT (1).txt.
        fs::write(local_dir.join("Report.txt"), b"existing").unwrap();
        fs::write(local_dir.join("REPORT (1).txt"), b"existing-1").unwrap();

        // Case-sensitive remote Linux folder has report.txt plus dup.txt and DUP.txt.
        let mut remote = MemRemote {
            files: BTreeMap::from([
                ("/srv/report.txt".to_string(), b"new-report".to_vec()),
                ("/srv/dup.txt".to_string(), b"lower".to_vec()),
                ("/srv/DUP.txt".to_string(), b"upper".to_vec()),
            ]),
        };

        let mut rx = Transfers::new().with_local_case_insensitive(true);
        let mut asked = Vec::new();
        rx.enqueue_receive(
            &[
                FileEntry::new("report.txt", FileKind::File, 10, 0, false),
                FileEntry::new("dup.txt", FileKind::File, 5, 0, false),
                FileEntry::new("DUP.txt", FileKind::File, 5, 0, false),
            ],
            "/srv",
            &local_dir,
        );
        rx.run_all(&mut remote, |name, _| {
            asked.push(name.to_string());
            (Conflict::KeepBoth, false)
        });
        assert_eq!(asked, vec!["report.txt", "DUP.txt"]);
        assert_eq!(
            fs::read_to_string(local_dir.join("Report.txt")).unwrap(),
            "existing"
        );
        assert_eq!(
            fs::read_to_string(local_dir.join("report (2).txt")).unwrap(),
            "new-report"
        );
        assert_eq!(
            fs::read_to_string(local_dir.join("dup.txt")).unwrap(),
            "lower"
        );
        assert_eq!(
            fs::read_to_string(local_dir.join("DUP (1).txt")).unwrap(),
            "upper"
        );

        // Sending to Linux stays case-sensitive: sending Report.txt when report.txt exists
        // on remote must NOT conflict.
        let mut send_asked = Vec::new();
        rx.enqueue_send(&[local_dir.join("Report.txt")], "/srv");
        rx.run_all(&mut remote, |name, _| {
            send_asked.push(name.to_string());
            (Conflict::Skip, false)
        });
        assert!(send_asked.is_empty());
        assert_eq!(
            remote.files.get("/srv/Report.txt").map(Vec::as_slice),
            Some(&b"existing"[..])
        );
        assert_eq!(
            remote.files.get("/srv/report.txt").map(Vec::as_slice),
            Some(&b"new-report"[..])
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
