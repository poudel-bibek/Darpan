//! Native Windows host for Darpan (`PROTOCOL.md` v1).
//!
//! Designed with a clean OS-agnostic core and Windows-native media/capture/input
//! backends so protocol, auth, POSIX `/fs/`, input mapping, Opus encoding, and
//! control API logic test identically on Linux and Windows, while cross-checking
//! cleanly for `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`.

pub mod audio;
pub mod auth;
pub mod capture;
pub mod clipboard;
pub mod control;
pub mod display;
pub mod doctor;
pub mod encode;
pub mod fs_server;
pub mod input;
pub mod self_test;
pub mod server;
pub mod service;
pub mod session;
pub mod tray;
pub mod web_assets;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");

static CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();

/// Host monotonic timestamp in microseconds (shared by video, audio, and `pong`).
pub fn now_us() -> u64 {
    CLOCK_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros() as u64
}

/// Host monotonic timestamp in seconds.
pub fn now_s() -> f64 {
    CLOCK_ORIGIN
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs_f64()
}

/// Current Unix epoch seconds.
pub fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Best-effort local computer name (never returns an empty string).
pub fn hostname() -> String {
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    #[cfg(unix)]
    if let Ok(v) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "windows-host".to_string()
}

/// Sanitised Tailscale hostname (`darpan-<computername>`, max 50 chars, matching Mac/Go sidecar).
pub fn default_tailnet_hostname() -> String {
    let raw = hostname().to_ascii_lowercase();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let base = if slug.is_empty() { "pc" } else { slug };
    let mut out = format!("darpan-{base}");
    if out.len() > 50 {
        out.truncate(50);
        out = out.trim_end_matches('-').to_string();
    }
    out
}

/// Default per-user Darpan state/config directory (`%LOCALAPPDATA%\Darpan` on Windows).
pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(v) = std::env::var("LOCALAPPDATA") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("Darpan");
            }
        }
    }
    if let Ok(v) = std::env::var("XDG_STATE_HOME") {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim()).join("darpan-host");
        }
    }
    if let Ok(v) = std::env::var("HOME") {
        if !v.trim().is_empty() {
            return PathBuf::from(v.trim()).join(".local/state/darpan-host");
        }
    }
    std::env::temp_dir().join("darpan-host")
}

/// Cryptographically random bytes using OS CSPRNG.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("OS CSPRNG unavailable");
    buf
}

/// Lowercase hex encoding helper.
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
