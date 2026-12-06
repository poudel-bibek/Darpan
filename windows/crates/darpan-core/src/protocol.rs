//! Darpan v1 wire protocol messages, binary framing (`0x01`, `0x02`, `0x03`), `HostAddress`,
//! and `ComputerLabel` (`PROTOCOL.md`).

use std::fmt;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Map, Value};
use unicode_segmentation::UnicodeSegmentation;
use url::Url;

use crate::display::{DisplayMode, Fit, Modes, MonitorInfo, StreamInfo};
use crate::DARPAN_VERSION;

pub use crate::audio::AudioHeader;

/// Protocol limits (`PROTOCOL.md` §1, §6).
pub const MAX_CLIPBOARD_BYTES: usize = 1 << 20;
pub const MAX_TEXT_MESSAGE: usize = 2 << 20;
pub const MAX_BINARY_MESSAGE: usize = 8 << 20;
pub const MAX_TYPED_TEXT: usize = 4096;

/// WebSocket close codes (`PROTOCOL.md` §1).
pub mod close_code {
    pub const PROTOCOL_ERROR: u16 = 4000;
    pub const AUTH_FAILED: u16 = 4001;
    pub const AUTH_TIMEOUT: u16 = 4002;
    pub const KICKED: u16 = 4003;
    pub const RESTARTING: u16 = 4004;
    pub const BUSY: u16 = 4005;
}

/// 16-byte big-endian header of a binary VIDEO frame (`0x01`, `PROTOCOL.md` §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoHeader {
    pub flags: u8,
    pub stream: u16,
    pub seq: u32,
    pub capture_us: u64,
}

impl VideoHeader {
    pub const SIZE: usize = 16;
    pub const KIND: u8 = 0x01;
    pub const FLAG_KEY: u8 = 0x01;
    pub const FLAG_REFRESH: u8 = 0x02;

    pub const fn new(flags: u8, stream: u16, seq: u32, capture_us: u64) -> Self {
        Self {
            flags,
            stream,
            seq,
            capture_us,
        }
    }

    pub const fn is_key(&self) -> bool {
        (self.flags & Self::FLAG_KEY) != 0
    }

    pub const fn is_refresh(&self) -> bool {
        (self.flags & Self::FLAG_REFRESH) != 0
    }

    pub fn parse(buf: &[u8]) -> Option<(Self, &[u8])> {
        if buf.len() < Self::SIZE || buf[0] != Self::KIND {
            return None;
        }
        let flags = buf[1];
        let stream = u16::from_be_bytes([buf[2], buf[3]]);
        let seq = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let capture_us = u64::from_be_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        Some((
            Self {
                flags,
                stream,
                seq,
                capture_us,
            },
            &buf[Self::SIZE..],
        ))
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0] = Self::KIND;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.stream.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..16].copy_from_slice(&self.capture_us.to_be_bytes());
        out
    }

    pub fn frame(&self, annexb_au: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::SIZE + annexb_au.len());
        out.extend_from_slice(&self.to_bytes());
        out.extend_from_slice(annexb_au);
        out
    }
}

/// 5-byte big-endian binary FILE_CHUNK framing (`0x02`, `PROTOCOL.md` §7.2).
pub struct FileChunk;

impl FileChunk {
    pub const KIND: u8 = 0x02;
    pub const HEADER_SIZE: usize = 5;
    pub const MAX_DATA: usize = 256 * 1024;
    pub const WINDOW: usize = 512 * 1024;

    pub fn message(id: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::HEADER_SIZE + data.len());
        out.push(Self::KIND);
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    pub fn parse(buf: &[u8]) -> Option<(u32, &[u8])> {
        if buf.len() < Self::HEADER_SIZE || buf[0] != Self::KIND {
            return None;
        }
        let id = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        Some((id, &buf[Self::HEADER_SIZE..]))
    }
}

/// Client → host JSON text message builders (`PROTOCOL.md`).
pub struct Msg;

impl Msg {
    pub fn mm(x: u32, y: u32) -> String {
        format!(r#"{{"t":"mm","x":{x},"y":{y}}}"#)
    }

    pub fn mb(button: u8, down: bool, pos: Option<(u32, u32)>) -> String {
        match pos {
            Some((x, y)) => format!(r#"{{"t":"mb","b":{button},"d":{down},"x":{x},"y":{y}}}"#),
            None => format!(r#"{{"t":"mb","b":{button},"d":{down}}}"#),
        }
    }

    pub fn wh(dx: i32, dy: i32) -> String {
        format!(r#"{{"t":"wh","dx":{dx},"dy":{dy}}}"#)
    }

    pub fn key(code: &str, down: bool, cmd: bool) -> String {
        if cmd {
            format!(r#"{{"t":"key","c":"{code}","d":{down},"cmd":true}}"#)
        } else {
            format!(r#"{{"t":"key","c":"{code}","d":{down}}}"#)
        }
    }

    pub fn ack(stream: u16, seq: u32) -> String {
        format!(r#"{{"t":"ack","id":{stream},"n":{seq}}}"#)
    }

    pub fn ping(client_ms: f64) -> String {
        format!(r#"{{"t":"ping","c":{client_ms:.3}}}"#)
    }

    pub fn start(fps: u16, bitrate: u32, full_gpu: bool) -> String {
        let gpu = if full_gpu { "full" } else { "lean" };
        format!(r#"{{"t":"start","codec":"h264","fps":{fps},"bitrate":{bitrate},"gpu":"{gpu}"}}"#)
    }

    pub fn cfg(fps: Option<u16>, bitrate: Option<u32>, full_gpu: Option<bool>) -> String {
        let mut parts = vec![r#""t":"cfg""#.to_string()];
        if let Some(f) = fps {
            parts.push(format!(r#""fps":{f}"#));
        }
        if let Some(b) = bitrate {
            parts.push(format!(r#""bitrate":{b}"#));
        }
        if let Some(g) = full_gpu {
            parts.push(format!(r#""gpu":"{}""#, if g { "full" } else { "lean" }));
        }
        format!("{{{}}}", parts.join(","))
    }

    pub fn res(w: u32, h: u32) -> String {
        format!(r#"{{"t":"res","w":{w},"h":{h}}}"#)
    }

    pub const RES_NATIVE: &'static str = r#"{"t":"res","native":true}"#;

    pub fn res_fit(f: Fit) -> String {
        format!(r#"{{"t":"res","fit":[{},{}],"scale":{}}}"#, f.w, f.h, f.scale)
    }

    /// Multi-monitor switch (`"DP-0"` or `"all"`).
    pub fn monitor(name: &str) -> String {
        json!({ "t": "monitor", "name": name }).to_string()
    }

    pub const MODES: &'static str = r#"{"t":"modes"}"#;
    pub const REL: &'static str = r#"{"t":"rel"}"#;
    pub const KF: &'static str = r#"{"t":"kf"}"#;
    pub const STOP: &'static str = r#"{"t":"stop"}"#;
    pub const FS: &'static str = r#"{"t":"fs"}"#;

    pub fn audio(on: bool) -> String {
        format!(r#"{{"t":"audio","on":{on}}}"#)
    }

    pub fn audio_auth(token: &str) -> String {
        json!({ "t": "auth", "token": token }).to_string()
    }

    /// `caps`: optional client capability strings (e.g. `["monitors"]`, `["h264-444", "monitors"]`).
    pub fn auth(proof: &[u8], client: &str, caps: &[&str]) -> String {
        let mut o = Map::new();
        o.insert("t".into(), Value::String("auth".into()));
        o.insert("proof".into(), Value::String(B64.encode(proof)));
        o.insert("client".into(), Value::String(client.into()));
        o.insert("ver".into(), Value::String(DARPAN_VERSION.into()));
        if !caps.is_empty() {
            o.insert(
                "caps".into(),
                Value::Array(caps.iter().map(|s| Value::String((*s).into())).collect()),
            );
        }
        Value::Object(o).to_string()
    }

    pub fn txt(s: &str) -> String {
        json!({ "t": "txt", "s": s }).to_string()
    }

    pub fn clip(text: &str) -> String {
        json!({ "t": "clip", "text": text }).to_string()
    }

    pub fn fput(id: u32, name: &str, size: u64) -> String {
        json!({ "t": "fput", "id": id, "name": name, "size": size }).to_string()
    }

    pub fn fabort(id: u32) -> String {
        format!(r#"{{"t":"fabort","id":{id}}}"#)
    }
}

/// Forgiving JSON wrapper for host → client text messages (`PROTOCOL.md` §1: unknown types and
/// unexpected field types are ignored safely, never panicking).
#[derive(Debug, Clone)]
pub struct Incoming {
    pub msg_type: String,
    fields: Map<String, Value>,
}

impl Incoming {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let Value::Object(map) = serde_json::from_slice::<Value>(data).ok()? else {
            return None;
        };
        let msg_type = map.get("t")?.as_str()?.to_string();
        Some(Self {
            msg_type,
            fields: map,
        })
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        self.fields.get(key)?.as_str()
    }

    pub fn bool(&self, key: &str) -> Option<bool> {
        self.fields.get(key)?.as_bool()
    }

    pub fn f64(&self, key: &str) -> Option<f64> {
        let v = self.fields.get(key)?;
        let n = v.as_f64()?;
        if n.is_finite() {
            Some(n)
        } else {
            None
        }
    }

    /// Reads an integer cleanly, rejecting booleans and out-of-range floats/numbers.
    pub fn i64(&self, key: &str) -> Option<i64> {
        let v = self.fields.get(key)?;
        if let Some(i) = v.as_i64() {
            return Some(i);
        }
        if let Some(u) = v.as_u64() {
            return i64::try_from(u).ok();
        }
        let f = v.as_f64()?;
        if f.is_finite() && f >= (i64::MIN as f64) && f < (i64::MAX as f64) {
            Some(f as i64)
        } else {
            None
        }
    }

    pub fn u32(&self, key: &str) -> Option<u32> {
        u32::try_from(self.i64(key)?).ok()
    }

    pub fn u16(&self, key: &str) -> Option<u16> {
        u16::try_from(self.i64(key)?).ok()
    }

    pub fn object(&self, key: &str) -> Option<Incoming> {
        let map = self.fields.get(key)?.as_object()?.clone();
        Some(Incoming {
            msg_type: String::new(),
            fields: map,
        })
    }

    pub fn base64(&self, key: &str) -> Option<Vec<u8>> {
        B64.decode(self.string(key)?).ok()
    }

    pub fn string_list(&self, key: &str) -> Vec<String> {
        self.fields
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn mode(&self, key: &str) -> Option<DisplayMode> {
        Self::parse_mode(self.fields.get(key)?)
    }

    pub fn modes_list(&self, key: &str) -> Vec<DisplayMode> {
        self.fields
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Self::parse_mode).collect())
            .unwrap_or_default()
    }

    pub fn parse_mode(v: &Value) -> Option<DisplayMode> {
        let arr = v.as_array()?;
        if arr.len() < 2 {
            return None;
        }
        let w = arr[0].as_i64()?;
        let h = arr[1].as_i64()?;
        if w > 0 && h > 0 && w < (1 << 16) && h < (1 << 16) {
            Some(DisplayMode::new(w as u32, h as u32))
        } else {
            None
        }
    }

    /// Parses a `modes` message (including `fit_scales`, `fitted`, `monitors`, and `monitor`).
    pub fn parse_modes_message(&self) -> Modes {
        let fit_scales = self
            .fields
            .get("fit_scales")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok()))
                    .filter(|&s| (50..=400).contains(&s))
                    .collect()
            })
            .unwrap_or_default();

        let fitted = self
            .fields
            .get("fitted")
            .and_then(Value::as_array)
            .and_then(|arr| {
                if arr.len() != 3 {
                    return None;
                }
                let dm = Self::parse_mode(&Value::Array(arr[..2].to_vec()))?;
                let scale = u16::try_from(arr[2].as_u64()?).ok()?;
                Some(Fit::new(dm.w, dm.h, scale))
            });

        let monitors = self
            .fields
            .get("monitors")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| {
                        let o = v.as_object()?;
                        let name = o.get("name")?.as_str()?.to_string();
                        if name.is_empty() {
                            return None;
                        }
                        let x = i32::try_from(o.get("x")?.as_i64()?).ok()?;
                        let y = i32::try_from(o.get("y")?.as_i64()?).ok()?;
                        let w = u32::try_from(o.get("w")?.as_i64()?).ok()?;
                        let h = u32::try_from(o.get("h")?.as_i64()?).ok()?;
                        if w == 0 || h == 0 {
                            return None;
                        }
                        let primary = o.get("primary").and_then(Value::as_bool).unwrap_or(false);
                        Some(MonitorInfo {
                            name,
                            x,
                            y,
                            w,
                            h,
                            primary,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Modes {
            output: self.string("output").map(str::to_string),
            current: self.mode("current"),
            native: self.mode("native"),
            modes: self.modes_list("modes"),
            changed: self.bool("changed").unwrap_or(false),
            fit_scales,
            fitted,
            monitors,
            monitor: self.string("monitor").map(str::to_string),
        }
    }

    pub fn parse_stream_message(&self, fallback_fps: u16) -> Option<StreamInfo> {
        let id = self.u16("id")?;
        let w = self.u32("w")?;
        let h = self.u32("h")?;
        if w == 0 || h == 0 {
            return None;
        }
        let fps = self.u16("fps").unwrap_or(fallback_fps);
        let encoder = self.string("enc").unwrap_or("").to_string();
        let chroma = self.u16("chroma").unwrap_or(420);
        let api = self.string("api").map(str::to_string);
        Some(StreamInfo::new(id, w, h, fps, encoder, chroma, api))
    }
}

/// Normalised Darpan host address (`PROTOCOL.md` §1).
/// Plain `http://`/`ws://` is accepted ONLY for loopback; all remote addresses require TLS.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostAddress {
    /// `https://host[:port]` (or `http://localhost...`).
    pub origin: String,
    pub websocket_url: String,
    pub audio_url: String,
    pub host: String,
    pub port: Option<u16>,
    pub secure: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressProblem {
    Empty,
    Invalid,
    Insecure,
    Credentials,
}

impl fmt::Display for AddressProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Enter the address of the remote computer."),
            Self::Invalid => write!(
                f,
                "That doesn't look like an address. Use https://<machine>.<tailnet>.ts.net"
            ),
            Self::Insecure => write!(
                f,
                "Use the https:// address. Unencrypted connections are only allowed to this PC (localhost)."
            ),
            Self::Credentials => {
                write!(f, "Remove the user name or password from the address.")
            }
        }
    }
}

impl std::error::Error for AddressProblem {}

impl HostAddress {
    pub fn parse(input: &str) -> Result<Self, AddressProblem> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(AddressProblem::Empty);
        }
        let candidate = if trimmed.contains("://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        let parsed = Url::parse(&candidate).map_err(|_| AddressProblem::Invalid)?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(AddressProblem::Credentials);
        }
        let secure = match parsed.scheme() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => return Err(AddressProblem::Invalid),
        };
        let raw_host = parsed.host_str().ok_or(AddressProblem::Invalid)?;
        let host = raw_host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b':' | b'%' | b'_'))
        {
            return Err(AddressProblem::Invalid);
        }
        if !secure && !Self::is_loopback(&host) {
            return Err(AddressProblem::Insecure);
        }
        let default_port = if secure { 443 } else { 80 };
        let port = parsed.port().filter(|&p| p != default_port);
        let host_part = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let authority = match port {
            Some(p) => format!("{host_part}:{p}"),
            None => host_part,
        };
        let origin = format!("{}://{authority}", if secure { "https" } else { "http" });
        let ws_scheme = if secure { "wss" } else { "ws" };
        let websocket_url = format!("{ws_scheme}://{authority}/ws");
        let audio_url = format!("{ws_scheme}://{authority}/audio");
        Ok(Self {
            origin,
            websocket_url,
            audio_url,
            host,
            port,
            secure,
        })
    }

    /// `workstation` for `workstation.example.ts.net`.
    pub fn short_name(&self) -> &str {
        if self.host.contains(':')
            || self
                .host
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.')
        {
            return &self.host;
        }
        self.host.split('.').next().unwrap_or(&self.host)
    }

    pub fn is_loopback(host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        if h == "localhost" || h.ends_with(".localhost") || h == "::1" {
            return true;
        }
        let parts: Vec<&str> = h.split('.').collect();
        parts.len() == 4
            && parts[0] == "127"
            && parts.iter().all(|p| p.parse::<u8>().is_ok())
    }
}

/// Local display label and optional emoji for a saved computer.
pub struct ComputerLabel;

impl ComputerLabel {
    pub const MAX_NAME: usize = 40;

    pub fn name(typed: &str) -> Option<String> {
        let joined: String = typed
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if joined.is_empty() {
            None
        } else {
            Some(joined.chars().take(Self::MAX_NAME).collect())
        }
    }

    /// Extracts the last emoji grapheme cluster from `typed`, ignoring plain ASCII letters,
    /// digits, `#`, and `*`.
    pub fn emoji(typed: &str) -> Option<String> {
        typed
            .graphemes(true)
            .rev()
            .find(|g| Self::is_emoji(g))
            .map(str::to_string)
    }

    fn is_emoji(g: &str) -> bool {
        let mut chars = g.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        let has_more = chars.next().is_some();
        let has_vs16_or_keycap_or_zwj = g
            .chars()
            .any(|c| matches!(c, '\u{FE0F}' | '\u{20E3}' | '\u{200D}'));
        if has_vs16_or_keycap_or_zwj && has_more {
            // Keycap (e.g. 1️⃣) or variation-selector emoji (e.g. 🖥️) or ZWJ sequence (👩🏽‍💻).
            return true;
        }
        Self::is_emoji_presentation_scalar(first)
    }

    fn is_emoji_presentation_scalar(c: char) -> bool {
        let cp = c as u32;
        matches!(
            cp,
            0x231A..=0x231B
                | 0x23E9..=0x23EC
                | 0x23F0
                | 0x23F3
                | 0x25FD..=0x25FE
                | 0x2614..=0x2615
                | 0x2648..=0x2653
                | 0x267F
                | 0x2693
                | 0x26A1
                | 0x26AA..=0x26AB
                | 0x26BD..=0x26BE
                | 0x26C4..=0x26C5
                | 0x26CE
                | 0x26D4
                | 0x26EA
                | 0x26F2..=0x26F3
                | 0x26F5
                | 0x26FA
                | 0x26FD
                | 0x2705
                | 0x270A..=0x270B
                | 0x2728
                | 0x274C
                | 0x274E
                | 0x2753..=0x2755
                | 0x2757
                | 0x2795..=0x2797
                | 0x27B0
                | 0x27BF
                | 0x2B1B..=0x2B1C
                | 0x2B50
                | 0x2B55
                | 0x1F004
                | 0x1F0CF
                | 0x1F18E
                | 0x1F191..=0x1F19A
                | 0x1F1E6..=0x1F1FF
                | 0x1F201
                | 0x1F21A
                | 0x1F22F
                | 0x1F232..=0x1F236
                | 0x1F238..=0x1F23A
                | 0x1F250..=0x1F251
                | 0x1F300..=0x1F320
                | 0x1F32D..=0x1F335
                | 0x1F337..=0x1F37C
                | 0x1F37E..=0x1F393
                | 0x1F3A0..=0x1F3CA
                | 0x1F3CF..=0x1F3D3
                | 0x1F3E0..=0x1F3F0
                | 0x1F3F4
                | 0x1F3F8..=0x1F43E
                | 0x1F440
                | 0x1F442..=0x1F4FC
                | 0x1F4FF..=0x1F53D
                | 0x1F54B..=0x1F54E
                | 0x1F550..=0x1F567
                | 0x1F57A
                | 0x1F595..=0x1F596
                | 0x1F5A4
                | 0x1F5FB..=0x1F64F
                | 0x1F680..=0x1F6C5
                | 0x1F6CC
                | 0x1F6D0..=0x1F6D2
                | 0x1F6D5..=0x1F6D7
                | 0x1F6DC..=0x1F6DF
                | 0x1F6EB..=0x1F6EC
                | 0x1F6F4..=0x1F6FC
                | 0x1F7E0..=0x1F7EB
                | 0x1F7F0
                | 0x1F90C..=0x1F93A
                | 0x1F93C..=0x1F945
                | 0x1F947..=0x1F9FF
                | 0x1FA70..=0x1FAFF
        )
    }

    pub fn title(name: Option<&str>, emoji: Option<&str>, original: &str) -> String {
        match emoji {
            Some(e) => format!("{e} {}", name.unwrap_or(original)),
            None => name.unwrap_or(original).to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn messages_and_binary_framing_match_mac_vectors() {
        let texts = vec![
            Msg::mm(1, 2),
            Msg::mb(0, true, None),
            Msg::mb(2, false, Some((3, 4))),
            Msg::wh(-1, 240),
            Msg::key("KeyA", true, false),
            Msg::key("KeyC", true, true),
            Msg::ack(65535, 4_294_967_295),
            Msg::ping(12345.678),
            Msg::start(60, 0, false),
            Msg::cfg(Some(30), None, None),
            Msg::cfg(None, Some(8000), None),
            Msg::cfg(Some(60), Some(0), None),
            Msg::res(1920, 1080),
            Msg::RES_NATIVE.to_string(),
            Msg::res_fit(Fit::new(3360, 2100, 200)),
            Msg::monitor("DP-0"),
            Msg::MODES.to_string(),
            Msg::REL.to_string(),
            Msg::KF.to_string(),
            Msg::STOP.to_string(),
            Msg::FS.to_string(),
            Msg::audio(true),
            Msg::auth(&[1, 2, 3], r#"Darpan "test""#, &[]),
            Msg::txt("héllo ✓\n\"x\""),
            Msg::clip(r"a/b\c"),
            Msg::fput(1, "ré port.pdf", 123),
            Msg::fabort(9),
        ];
        for (i, t) in texts.iter().enumerate() {
            let m = Incoming::parse(t.as_bytes()).unwrap_or_else(|| panic!("msg {i} failed: {t}"));
            assert!(!m.msg_type.is_empty());
        }

        let mb = Incoming::parse(Msg::mb(2, false, Some((3, 4))).as_bytes()).unwrap();
        assert_eq!(mb.i64("b"), Some(2));
        assert_eq!(mb.bool("d"), Some(false));
        assert_eq!(
            Incoming::parse(Msg::ping(12345.678).as_bytes())
                .unwrap()
                .f64("c"),
            Some(12345.678)
        );
        let huge = Incoming::parse(
            br#"{"t":"stream","id":9223372036854775808,"w":1e300,"h":-9223372036854775809}"#,
        )
        .unwrap();
        assert_eq!(huge.i64("id"), None);
        assert_eq!(huge.i64("w"), None);
        assert_eq!(huge.i64("h"), Some(i64::MIN));

        assert_eq!(
            Incoming::parse(Msg::txt("héllo ✓\n\"x\"").as_bytes())
                .unwrap()
                .string("s"),
            Some("héllo ✓\n\"x\"")
        );
        assert_eq!(
            Incoming::parse(Msg::cfg(Some(60), Some(0), None).as_bytes())
                .unwrap()
                .i64("bitrate"),
            Some(0)
        );

        let auth_caps =
            Incoming::parse(Msg::auth(&[1], "x", &["monitors", "h264-444"]).as_bytes()).unwrap();
        assert_eq!(auth_caps.string_list("caps"), vec!["monitors", "h264-444"]);
        let auth_plain = Incoming::parse(Msg::auth(&[1], "x", &[]).as_bytes()).unwrap();
        assert!(auth_plain.get("caps").is_none());

        assert_eq!(
            Incoming::parse(Msg::start(60, 15000, false).as_bytes())
                .unwrap()
                .string("gpu"),
            Some("lean")
        );
        assert_eq!(
            Incoming::parse(Msg::start(60, 15000, true).as_bytes())
                .unwrap()
                .string("gpu"),
            Some("full")
        );
        assert_eq!(
            Incoming::parse(Msg::cfg(None, None, Some(true)).as_bytes())
                .unwrap()
                .string("gpu"),
            Some("full")
        );
        assert_eq!(
            Incoming::parse(Msg::cfg(Some(30), None, None).as_bytes())
                .unwrap()
                .string("gpu"),
            None
        );

        let modes_msg = Incoming::parse(
            br#"{"t":"modes","output":"DP-0","current":[2560,1440],"native":[2560,1440],"modes":[[2560,1440],[1920,1080],["x",1]],"changed":false,"fit_scales":[100,125,150,175,200],"fitted":[2560,1440,150],"monitor":"DP-0","monitors":[{"name":"DP-0","x":0,"y":0,"w":2560,"h":1440,"primary":true},{"name":"HDMI-1","x":2560,"y":0,"w":1920,"h":1080,"primary":false}]}"#,
        )
        .unwrap();
        assert_eq!(modes_msg.i64("changed"), None);
        let parsed_modes = modes_msg.parse_modes_message();
        assert_eq!(parsed_modes.current, Some(DisplayMode::new(2560, 1440)));
        assert_eq!(
            parsed_modes.modes,
            vec![DisplayMode::new(2560, 1440), DisplayMode::new(1920, 1080)]
        );
        assert_eq!(parsed_modes.fit_scales, vec![100, 125, 150, 175, 200]);
        assert_eq!(parsed_modes.fitted, Some(Fit::new(2560, 1440, 150)));
        assert_eq!(parsed_modes.monitor.as_deref(), Some("DP-0"));
        assert_eq!(parsed_modes.monitors.len(), 2);
        assert!(parsed_modes.monitors[0].primary);
        assert_eq!(parsed_modes.monitors[1].name, "HDMI-1");

        assert!(Incoming::parse(b"[1,2]").is_none());
        assert!(Incoming::parse(br#"{"x":1}"#).is_none());

        // Binary VIDEO header
        let vh = VideoHeader::new(3, 0xBEEF, 0x0102_0304, 0x1122_3344_5566_7788);
        let vb = vh.to_bytes();
        assert_eq!(hex(&vb), "0103beef010203041122334455667788");
        let (vp, _) = VideoHeader::parse(&vb).unwrap();
        assert_eq!(vp, vh);
        assert!(vp.is_key() && vp.is_refresh());
        let mut bad_kind = [0u8; 16];
        bad_kind[0] = 2;
        assert!(VideoHeader::parse(&bad_kind).is_none());
        assert!(VideoHeader::parse(&[1, 0, 0]).is_none());

        // Binary FILE_CHUNK
        let fc = FileChunk::message(0x0A0B_0C0D, &[0xFF]);
        assert_eq!(hex(&fc), "020a0b0c0dff");
        assert_eq!(FileChunk::parse(&fc), Some((0x0A0B_0C0D, &[0xFF][..])));
    }

    #[test]
    fn host_addresses_match_mac_vectors() {
        let a = HostAddress::parse("  workstation.example.ts.net  ").unwrap();
        assert_eq!(a.origin, "https://workstation.example.ts.net");
        assert_eq!(a.websocket_url, "wss://workstation.example.ts.net/ws");
        assert_eq!(a.audio_url, "wss://workstation.example.ts.net/audio");
        assert_eq!(a.short_name(), "workstation");

        assert_eq!(
            HostAddress::parse("https://Host.TS.net/").unwrap().origin,
            "https://host.ts.net"
        );
        assert_eq!(
            HostAddress::parse("https://host.ts.net:443/ws")
                .unwrap()
                .websocket_url,
            "wss://host.ts.net/ws"
        );
        assert_eq!(
            HostAddress::parse("wss://host.ts.net:8443")
                .unwrap()
                .websocket_url,
            "wss://host.ts.net:8443/ws"
        );
        assert_eq!(
            HostAddress::parse("http://127.0.0.1:47470")
                .unwrap()
                .websocket_url,
            "ws://127.0.0.1:47470/ws"
        );
        assert_eq!(
            HostAddress::parse("ws://localhost:47470/ws")
                .unwrap()
                .origin,
            "http://localhost:47470"
        );
        assert_eq!(
            HostAddress::parse("http://[::1]:47470")
                .unwrap()
                .websocket_url,
            "ws://[::1]:47470/ws"
        );

        assert_eq!(
            HostAddress::parse("http://host.ts.net"),
            Err(AddressProblem::Insecure)
        );
        assert_eq!(
            HostAddress::parse("ws://192.0.2.10:47470"),
            Err(AddressProblem::Insecure)
        );
        assert_eq!(
            HostAddress::parse("http://127.0.0.1.evil.com"),
            Err(AddressProblem::Insecure)
        );
        assert_eq!(
            HostAddress::parse("https://user:pw@example.com"),
            Err(AddressProblem::Credentials)
        );
        assert_eq!(HostAddress::parse(""), Err(AddressProblem::Empty));
        assert_eq!(HostAddress::parse("ftp://host"), Err(AddressProblem::Invalid));
        assert_eq!(HostAddress::parse("https://"), Err(AddressProblem::Invalid));
    }

    #[test]
    fn computer_labels_and_emoji_match_mac_vectors() {
        assert_eq!(
            ComputerLabel::name("  Studio   desk\n").as_deref(),
            Some("Studio desk")
        );
        assert_eq!(ComputerLabel::name(" \t "), None);
        assert_eq!(
            ComputerLabel::name(&"a".repeat(60)).unwrap().len(),
            ComputerLabel::MAX_NAME
        );
        assert_eq!(ComputerLabel::emoji("🐧").as_deref(), Some("🐧"));
        assert_eq!(ComputerLabel::emoji("🐧🚀").as_deref(), Some("🚀"));
        assert_eq!(ComputerLabel::emoji("🖥️").as_deref(), Some("🖥️"));
        assert_eq!(ComputerLabel::emoji("👩🏽‍💻").as_deref(), Some("👩🏽‍💻"));
        assert_eq!(ComputerLabel::emoji("1️⃣").as_deref(), Some("1️⃣"));
        assert_eq!(ComputerLabel::emoji("a1#*"), None);
        assert_eq!(ComputerLabel::emoji(""), None);
        assert_eq!(
            ComputerLabel::title(Some("Studio"), Some("🐧"), "workstation"),
            "🐧 Studio"
        );
        assert_eq!(ComputerLabel::title(None, None, "workstation"), "workstation");
        assert_eq!(
            ComputerLabel::title(None, Some("🐧"), "workstation"),
            "🐧 workstation"
        );
    }
}
