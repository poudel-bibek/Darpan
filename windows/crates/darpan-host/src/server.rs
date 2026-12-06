//! Loopback HTTP/1.1 + WebSocket server (`PROTOCOL.md` §1; `linux/darpan/web.py`):
//! - Serves `GET /api/info`, embedded `linux/web/` static files (gzip, `ETag`, `304`, CSP),
//!   `/fs/*` file service, and `/ws` + `/audio` WebSockets with `TCP_NODELAY`.
//! - Enforces DNS-rebinding `_host_allowed` and browser `_origin_allowed` guards.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;

use crate::hostname;
use crate::session::HostHub;
use crate::web_assets::{self, SECURITY_HEADERS};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;

/// Wrapper preserving any unread bytes already buffered after `\r\n\r\n` when handing off
/// a connection to `/fs/` or `WebSocketStream::from_raw_socket`.
pub struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub fn new(inner: S, prefix: Vec<u8>) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let avail = &self.prefix[self.pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.pos += n;
            if self.pos == self.prefix.len() {
                self.prefix.clear();
                self.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Defeats DNS rebinding (`linux/darpan/web.py:184-201`): allows localhost, this host's name,
/// `*.ts.net`, `*.localhost`, loopback IPs, and Tailscale CGNAT/ULA ranges.
pub fn host_allowed(host: Option<&str>) -> bool {
    let Some(raw) = host else { return false };
    let h = raw.trim().to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    let bare = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if h.matches(':').count() == 1 {
        h.split_once(':').map(|(a, _)| a).unwrap_or(&h)
    } else {
        &h
    };
    let me = hostname().to_ascii_lowercase();
    if bare == "localhost"
        || bare == me
        || bare == format!("{me}.local")
        || bare.ends_with(".ts.net")
        || bare.ends_with(".localhost")
    {
        return true;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return is_allowed_ip(ip);
    }
    false
}

fn is_allowed_ip(ip: IpAddr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            // 100.64.0.0/10 Tailscale CGNAT
            let u = u32::from(v4);
            let net = u32::from(Ipv4Addr::new(100, 64, 0, 0));
            let mask = !0u32 << 22;
            (u & mask) == net
        }
        IpAddr::V6(v6) => {
            // fd7a:115c:a1e0::/48 Tailscale ULA
            let segs = v6.segments();
            let ts = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0).segments();
            segs[0] == ts[0] && segs[1] == ts[1] && segs[2] == ts[2]
        }
    }
}

/// Validates browser `Origin` header against `Host` (`darpan-net` preserves `Host`).
/// Native clients send no `Origin`.
pub fn origin_allowed(headers: &HashMap<String, String>) -> bool {
    let Some(origin) = headers.get("origin") else {
        return true;
    };
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let netloc = match parsed.port() {
        Some(p) => format!("{}:{p}", host.to_ascii_lowercase()),
        None => host.to_ascii_lowercase(),
    };
    headers
        .get("host")
        .is_some_and(|h| h.trim().to_ascii_lowercase() == netloc)
}

/// Binds the protocol HTTP/WebSocket server on `bind_addr` (e.g. `127.0.0.1:47470` or `:0`).
pub async fn bind_protocol_listener(bind_addr: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(bind_addr).await
}

/// Accepts connections until `shutdown` fires.
pub async fn serve_protocol(listener: TcpListener, hub: Arc<HostHub>) {
    let mut shutdown_rx = hub.subscribe_shutdown();
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => break,
            accept = listener.accept() => {
                let Ok((stream, peer)) = accept else { continue };
                let _ = stream.set_nodelay(true);
                let hub_c = Arc::clone(&hub);
                tokio::spawn(async move {
                    handle_connection(stream, Some(peer.ip()), hub_c).await;
                });
            }
        }
    }
}

struct ParsedRequest {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
}

async fn read_http_head<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
    timeout: Duration,
) -> io::Result<Option<ParsedRequest>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(pos) = find_header_end(buf) {
            let head_bytes = buf[..pos].to_vec();
            buf.drain(..pos + 4);
            let req = parse_head(&head_bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some(req));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header too large",
            ));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "header timeout"));
        }
        let mut tmp = [0u8; 4096];
        let n = tokio::time::timeout(deadline - now, stream.read(&mut tmp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "header timeout"))??;
        if n == 0 {
            if buf.iter().all(|b| b.is_ascii_whitespace()) {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated HTTP request",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_head(raw: &[u8]) -> Result<ParsedRequest, &'static str> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.split("\r\n");
    let first = lines.next().ok_or("empty request")?;
    let mut parts = first.split(' ');
    let method = parts.next().ok_or("missing method")?.to_string();
    let target = parts.next().ok_or("missing target")?;
    let version = parts.next().ok_or("missing version")?;
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err("bad request line");
    }
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if headers.len() >= MAX_HEADERS {
            return Err("too many headers");
        }
        let (k, v) = line.split_once(':').ok_or("bad header")?;
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    let (path, query) = target
        .split_once('?')
        .map(|(p, q)| (p.to_string(), q.to_string()))
        .unwrap_or_else(|| (target.to_string(), String::new()));
    Ok(ParsedRequest {
        method,
        path,
        query,
        headers,
    })
}

async fn write_simple<S: AsyncWrite + Unpin>(
    stream: &mut S,
    code: u16,
    reason: &str,
    extra: &str,
) {
    let body = reason.as_bytes();
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn handle_connection(mut stream: TcpStream, peer_ip: Option<IpAddr>, hub: Arc<HostHub>) {
    let mut read_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut first = true;
    loop {
        let timeout = if first {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(75)
        };
        first = false;
        let req = match read_http_head(&mut stream, &mut read_buf, timeout).await {
            Ok(Some(r)) => r,
            _ => break,
        };

        if !host_allowed(req.headers.get("host").map(String::as_str)) {
            write_simple(&mut stream, 421, "Misdirected Request", "").await;
            break;
        }

        if req.path == "/ws" || req.path == "/audio" {
            upgrade_websocket(stream, read_buf, peer_ip, req.headers, &req.path, hub).await;
            return;
        }

        if req.path.starts_with("/fs/") {
            let origin_ok = origin_allowed(&req.headers);
            let mut prefixed = PrefixedStream::new(stream, std::mem::take(&mut read_buf));
            let keep = hub
                .fs
                .handle_http(
                    &mut prefixed,
                    &req.method,
                    &req.path,
                    &req.query,
                    &req.headers,
                    origin_ok,
                )
                .await;
            if !keep {
                break;
            }
            stream = prefixed.inner;
            read_buf = prefixed.prefix;
            continue;
        }

        let keep = respond_static_or_info(&mut stream, &req, &hub).await;
        if stream.flush().await.is_err() || !keep {
            break;
        }
    }
}

async fn respond_static_or_info(
    stream: &mut TcpStream,
    req: &ParsedRequest,
    hub: &HostHub,
) -> bool {
    if req.method != "GET" && req.method != "HEAD" {
        write_simple(stream, 405, "Method Not Allowed", "Allow: GET, HEAD\r\n").await;
        return false;
    }
    let keep = !req
        .headers
        .get("connection")
        .is_some_and(|v| v.eq_ignore_ascii_case("close"));

    if req.path == "/api/info" {
        let body = serde_json::to_vec(&hub.api_info()).unwrap_or_else(|_| b"{}".to_vec());
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: {}\r\n{SECURITY_HEADERS}\r\n",
            body.len(),
            if keep { "keep-alive" } else { "close" }
        );
        let _ = stream.write_all(head.as_bytes()).await;
        if req.method == "GET" {
            let _ = stream.write_all(&body).await;
        }
        return keep;
    }

    let Some(asset) = web_assets::lookup(&req.path) else {
        write_simple(stream, 404, "Not Found", "").await;
        return false;
    };

    if req.headers.get("if-none-match").map(String::as_str) == Some(asset.etag.as_str()) {
        let head = format!(
            "HTTP/1.1 304 Not Modified\r\nETag: {}\r\nConnection: {}\r\n\r\n",
            asset.etag,
            if keep { "keep-alive" } else { "close" }
        );
        let _ = stream.write_all(head.as_bytes()).await;
        return keep;
    }

    let wants_gzip = req
        .headers
        .get("accept-encoding")
        .is_some_and(|v| v.contains("gzip"));
    let (body, enc_hdr): (&[u8], &str) = match (&asset.gzip, wants_gzip) {
        (Some(gz), true) => (gz.as_slice(), "Content-Encoding: gzip\r\nVary: Accept-Encoding\r\n"),
        _ => (asset.raw, ""),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nETag: {}\r\n{enc_hdr}Connection: {}\r\n{SECURITY_HEADERS}\r\n",
        asset.content_type,
        body.len(),
        asset.etag,
        if keep { "keep-alive" } else { "close" }
    );
    let _ = stream.write_all(head.as_bytes()).await;
    if req.method == "GET" {
        let _ = stream.write_all(body).await;
    }
    keep
}

async fn upgrade_websocket(
    mut stream: TcpStream,
    prefix: Vec<u8>,
    peer_ip: Option<IpAddr>,
    headers: HashMap<String, String>,
    path: &str,
    hub: Arc<HostHub>,
) {
    let key = headers
        .get("sec-websocket-key")
        .map(String::as_str)
        .unwrap_or("");
    let is_ws = headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        && headers
            .get("connection")
            .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"))
        && headers.get("sec-websocket-version").map(String::as_str) == Some("13")
        && key.len() == 24;
    if !is_ws {
        write_simple(&mut stream, 400, "Bad Request", "").await;
        return;
    }
    if !origin_allowed(&headers) {
        write_simple(&mut stream, 403, "Forbidden", "").await;
        return;
    }

    let accept = derive_accept_key(key.as_bytes());
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(resp.as_bytes()).await.is_err() || stream.flush().await.is_err() {
        return;
    }

    let mut cfg = WebSocketConfig::default();
    if path == "/audio" {
        // Clients only send a tiny {"t":"auth","token":"..."} frame on /audio.
        cfg.max_message_size = Some(4096);
        cfg.max_frame_size = Some(4096);
    } else {
        // Inbound client->host messages are <= 2 MiB (1 MiB clip / 256 KiB FILE_CHUNK).
        cfg.max_message_size = Some(darpan_core::protocol::MAX_TEXT_MESSAGE);
        cfg.max_frame_size = Some(darpan_core::protocol::MAX_TEXT_MESSAGE);
    }

    let prefixed = PrefixedStream::new(stream, prefix);
    let ws = WebSocketStream::from_raw_socket(prefixed, Role::Server, Some(cfg)).await;
    if path == "/audio" {
        hub.handle_audio_ws(ws, peer_ip, headers).await;
    } else {
        hub.handle_ws(ws, peer_ip, headers).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthStore;
    use crate::fs_server::FsBackend;
    use crate::session::HostConfig;
    use darpan_core::auth::{derive_key, proof};
    use darpan_core::protocol::{Msg, VideoHeader};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn host_and_origin_validation_matches_linux_rules() {
        assert!(host_allowed(Some("127.0.0.1:47470")));
        assert!(host_allowed(Some("localhost:47470")));
        assert!(host_allowed(Some("darpan-pc.tailnet.ts.net")));
        let ts_host = format!("{}.{}.{}.{}:443", 100, 100, 1, 2);
        assert!(host_allowed(Some(&ts_host)));
        assert!(host_allowed(Some("[::1]:47470")));
        assert!(!host_allowed(Some("evil.example.com")));
        assert!(!host_allowed(None));

        let mut h = HashMap::new();
        h.insert("host".into(), "127.0.0.1:47470".into());
        assert!(origin_allowed(&h)); // native client (no Origin)
        h.insert("origin".into(), "http://127.0.0.1:47470".into());
        assert!(origin_allowed(&h));
        h.insert("origin".into(), "https://evil.example.com".into());
        assert!(!origin_allowed(&h));
        h.insert("origin".into(), "null".into());
        assert!(!origin_allowed(&h));
    }

    #[tokio::test]
    async fn full_http_web_assets_and_ws_handshake_streaming_e2e() {
        let auth = AuthStore::memory_only("testpass1234").unwrap();
        let cfg = HostConfig {
            synthetic: true,
            synthetic_size: (640, 360),
            data_dir: std::env::temp_dir().join("darpan-host-srv-test"),
            listening_port: 0,
            fs_backend: FsBackend::host_default(),
        };
        let hub = HostHub::new(cfg, auth);
        let listener = bind_protocol_listener("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        hub.set_listening_port(addr.port());
        let srv_task = tokio::spawn(serve_protocol(listener, Arc::clone(&hub)));

        // 1) GET /api/info
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET /api/info HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", addr.port());
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let resp = String::from_utf8_lossy(&raw);
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains(r#""os":"windows""#));
        assert!(resp.contains("Content-Security-Policy:"));

        // 2) GET / serves embedded linux/web/index.html with ETag & gzip
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n",
            addr.port()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let head_end = find_header_end(&raw).unwrap();
        let head_str = String::from_utf8_lossy(&raw[..head_end]);
        assert!(head_str.starts_with("HTTP/1.1 200 OK"));
        assert!(head_str.contains("Content-Encoding: gzip"));
        assert!(head_str.contains("ETag: \""));

        // 3) Full /ws auth handshake + credit-paced synthetic H.264 frame streaming
        let ws_url = format!("ws://127.0.0.1:{}/ws", addr.port());
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async(&ws_url, tcp).await.unwrap();

        // Receive hello
        let hello_txt = match ws.next().await.unwrap().unwrap() {
            Message::Text(t) => t,
            other => panic!("expected hello text, got {other:?}"),
        };
        let hello: serde_json::Value = serde_json::from_str(&hello_txt).unwrap();
        assert_eq!(hello["t"], "hello");
        let salt = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            hello["kdf"]["salt"].as_str().unwrap(),
        )
        .unwrap();
        let iter = hello["kdf"]["iter"].as_u64().unwrap() as u32;
        let nonce = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            hello["nonce"].as_str().unwrap(),
        )
        .unwrap();
        let key = derive_key("testpass1234", &salt, iter).unwrap();
        let p = proof(&key, &nonce);

        ws.send(Message::Text(
            Msg::auth(&p, "TestClient", &["monitors"]).into(),
        ))
        .await
        .unwrap();

        // Expect ok, modes, clip
        let mut got_ok = false;
        let mut got_modes = false;
        let mut got_clip = false;
        for _ in 0..3 {
            let txt = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => t,
                other => panic!("expected text, got {other:?}"),
            };
            let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
            match v["t"].as_str() {
                Some("ok") => got_ok = true,
                Some("modes") => got_modes = true,
                Some("clip") => got_clip = true,
                _ => {}
            }
        }
        assert!(got_ok && got_modes && got_clip);

        // Start streaming & verify stream header + KEY video frame + ack
        ws.send(Message::Text(Msg::start(30, 8000, false).into()))
            .await
            .unwrap();
        let mut got_stream = false;
        let mut got_key_video = false;
        for _ in 0..8 {
            let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            match msg {
                Message::Text(t) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap();
                    if v["t"] == "stream" {
                        got_stream = true;
                    }
                }
                Message::Binary(b) => {
                    let (vh, payload) = VideoHeader::parse(&b).unwrap();
                    assert!(vh.is_key());
                    assert!(!payload.is_empty());
                    ws.send(Message::Text(Msg::ack(vh.stream, vh.seq).into()))
                        .await
                        .unwrap();
                    got_key_video = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(got_stream && got_key_video);

        hub.request_shutdown("test complete");
        let _ = srv_task.await;
    }
}
