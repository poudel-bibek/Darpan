//! Async networking stack: authenticated SOCKS5 (remote DNS ATYP=0x03), Schannel TLS
//! (via `tokio-native-tls`), WebSockets without `Origin`, and bounded HTTP/1.1 + `/fs/*` transport.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use darpan_core::files::{
    fs_url, parse_error_code, parse_listing, DownloadOutcome, FSError, FileNames, Listing,
    RemoteFs, ResumeHeaders,
};
use darpan_core::protocol::HostAddress;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_native_tls::{TlsConnector, TlsStream};
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http::Request;
use tokio_tungstenite::WebSocketStream;
use url::Url;

#[derive(Debug, Clone)]
pub struct Socks5Config {
    pub addr: String,
    pub user: String,
    pub pass: String,
}

/// Strictly validates that a local control URL is `http://127.0.0.1:<port>`,
/// `http://[::1]:<port>`, or `http://localhost:<port>` with an explicit non-zero port.
pub fn is_loopback_http_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    HostAddress::is_loopback(bare) && parsed.port().is_some_and(|p| p > 0)
}

/// Strictly validates that an external browser URL is `https://<host>...` with no control chars.
pub fn is_safe_https_url(raw: &str) -> bool {
    if raw.is_empty() || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| !h.is_empty())
}

pub enum TransportStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Connects to `host:port` either directly or through the authenticated `darpan-net` SOCKS5 proxy
/// using remote domain resolution (`ATYP = 0x03`). Always enables `TCP_NODELAY`.
pub async fn connect_tcp(
    host: &str,
    port: u16,
    socks: Option<&Socks5Config>,
) -> Result<TcpStream, String> {
    let use_socks = socks.filter(|_| !HostAddress::is_loopback(host));
    let stream = if let Some(proxy) = use_socks {
        let mut s = TcpStream::connect(&proxy.addr)
            .await
            .map_err(|e| format!("SOCKS5 connect {}: {e}", proxy.addr))?;
        let _ = s.set_nodelay(true);
        socks5_handshake(&mut s, proxy, host, port).await?;
        s
    } else {
        let s = TcpStream::connect((host, port))
            .await
            .map_err(|e| format!("TCP connect {host}:{port}: {e}"))?;
        let _ = s.set_nodelay(true);
        s
    };
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

async fn socks5_handshake(
    s: &mut TcpStream,
    proxy: &Socks5Config,
    host: &str,
    port: u16,
) -> Result<(), String> {
    // Method negotiation: VER=5, NMETHODS=1, METHOD=0x02 (username/password).
    s.write_all(&[0x05, 0x01, 0x02])
        .await
        .map_err(|e| format!("SOCKS5 greeting: {e}"))?;
    let mut resp = [0u8; 2];
    s.read_exact(&mut resp)
        .await
        .map_err(|e| format!("SOCKS5 greeting reply: {e}"))?;
    if resp[0] != 0x05 || resp[1] != 0x02 {
        return Err(format!("SOCKS5 rejected auth method (0x{:02x})", resp[1]));
    }

    // RFC 1929 username/password subnegotiation.
    let ub = proxy.user.as_bytes();
    let pb = proxy.pass.as_bytes();
    if ub.len() > 255 || pb.len() > 255 {
        return Err("SOCKS5 credentials exceed 255 bytes".to_string());
    }
    let mut auth = Vec::with_capacity(3 + ub.len() + pb.len());
    auth.push(0x01);
    auth.push(ub.len() as u8);
    auth.extend_from_slice(ub);
    auth.push(pb.len() as u8);
    auth.extend_from_slice(pb);
    s.write_all(&auth)
        .await
        .map_err(|e| format!("SOCKS5 auth write: {e}"))?;
    s.read_exact(&mut resp)
        .await
        .map_err(|e| format!("SOCKS5 auth reply: {e}"))?;
    if resp[1] != 0x00 {
        return Err("SOCKS5 authentication failed".to_string());
    }

    // CONNECT with ATYP=0x03 (domain name resolved remotely inside darpan-net / MagicDNS).
    let hb = host.as_bytes();
    if hb.is_empty() || hb.len() > 255 {
        return Err("invalid target host for SOCKS5".to_string());
    }
    let mut req = Vec::with_capacity(7 + hb.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, hb.len() as u8]);
    req.extend_from_slice(hb);
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req)
        .await
        .map_err(|e| format!("SOCKS5 connect write: {e}"))?;

    let mut hdr = [0u8; 4];
    s.read_exact(&mut hdr)
        .await
        .map_err(|e| format!("SOCKS5 connect reply: {e}"))?;
    if hdr[0] != 0x05 || hdr[1] != 0x00 {
        return Err(format!("SOCKS5 connect failed (code 0x{:02x})", hdr[1]));
    }
    // Drain variable-length BND.ADDR + BND.PORT.
    let skip_len = match hdr[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l)
                .await
                .map_err(|e| format!("SOCKS5 bind len: {e}"))?;
            (l[0] as usize) + 2
        }
        other => return Err(format!("SOCKS5 unknown atyp 0x{other:02x}")),
    };
    let mut discard = vec![0u8; skip_len];
    s.read_exact(&mut discard)
        .await
        .map_err(|e| format!("SOCKS5 bind drain: {e}"))?;
    Ok(())
}

pub async fn connect_stream(
    host: &str,
    port: u16,
    secure: bool,
    socks: Option<&Socks5Config>,
) -> Result<TransportStream, String> {
    if !secure && !HostAddress::is_loopback(host) {
        return Err("refusing unencrypted non-loopback connection".to_string());
    }
    let tcp = connect_tcp(host, port, socks).await?;
    if !secure {
        return Ok(TransportStream::Plain(tcp));
    }
    let native = native_tls::TlsConnector::new().map_err(|e| format!("TLS init: {e}"))?;
    let connector = TlsConnector::from(native);
    let tls = connector
        .connect(host, tcp)
        .await
        .map_err(|e| format!("TLS handshake with {host}: {e}"))?;
    Ok(TransportStream::Tls(Box::new(tls)))
}

/// Opens a Darpan WebSocket (`/ws` or `/audio`) with no `Origin` header (`PROTOCOL.md` §1).
pub async fn connect_websocket(
    ws_url: &str,
    socks: Option<&Socks5Config>,
) -> Result<WebSocketStream<TransportStream>, String> {
    let parsed = Url::parse(ws_url).map_err(|e| format!("invalid websocket URL: {e}"))?;
    let secure = match parsed.scheme() {
        "wss" => true,
        "ws" => false,
        other => return Err(format!("unsupported scheme {other}")),
    };
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| "missing host in websocket URL".to_string())?;
    let host = raw_host.trim_start_matches('[').trim_end_matches(']');
    let port = parsed.port_or_known_default().unwrap_or(if secure { 443 } else { 80 });
    let stream = connect_stream(host, port, secure, socks).await?;

    let host_header = if parsed.port().is_some() {
        format!("{raw_host}:{port}")
    } else {
        raw_host.to_string()
    };
    let req = Request::builder()
        .uri(ws_url)
        .header("Host", host_header)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .map_err(|e| format!("build websocket request: {e}"))?;

    let (ws, _resp) = tokio_tungstenite::client_async(req, stream)
        .await
        .map_err(|e| format!("websocket handshake: {e}"))?;
    Ok(ws)
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Minimal HTTP/1.1 client with bounded concurrency (max 3 concurrent requests) sharing
/// the exact SOCKS5 + Schannel TLS transport used for WebSockets.
#[derive(Clone)]
pub struct HttpClient {
    slots: Arc<Semaphore>,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient {
    pub fn new() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(3)),
        }
    }

    pub async fn get_bytes(
        &self,
        url_str: &str,
        bearer: Option<&str>,
        socks: Option<&Socks5Config>,
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        self.request_bytes("GET", url_str, bearer, &[], socks, timeout)
            .await
    }

    pub async fn post_empty(
        &self,
        url_str: &str,
        bearer: Option<&str>,
        socks: Option<&Socks5Config>,
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        self.request_bytes("POST", url_str, bearer, &[], socks, timeout)
            .await
    }

    pub async fn post_json(
        &self,
        url_str: &str,
        bearer: Option<&str>,
        json_body: &[u8],
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        let _permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| "http semaphore closed".to_string())?;
        let url_owned = url_str.to_string();
        let bearer_owned = bearer.map(str::to_string);
        let body_owned = json_body.to_vec();
        tokio::time::timeout(timeout, async move {
            let (mut reader, status, headers) = send_request_head(
                "POST",
                &url_owned,
                bearer_owned.as_deref(),
                &[("Content-Type", "application/json")],
                Some(&body_owned),
                None,
            )
            .await?;
            let body = read_http_body(&mut reader, &headers).await?;
            Ok(HttpResponse { status, body })
        })
        .await
        .map_err(|_| "HTTP request timed out".to_string())?
    }

    pub async fn request_bytes(
        &self,
        method: &str,
        url_str: &str,
        bearer: Option<&str>,
        extra_headers: &[(&str, &str)],
        socks: Option<&Socks5Config>,
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        let _permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| "http semaphore closed".to_string())?;
        tokio::time::timeout(timeout, async move {
            let mut current = url_str.to_string();
            let mut active_bearer = bearer;
            for _ in 0..5 {
                let (mut reader, status, headers) =
                    send_request_head(method, &current, active_bearer, extra_headers, None, socks)
                        .await?;
                if matches!(status, 301 | 302 | 303 | 307 | 308) {
                    if let Some(loc) = headers.get("location") {
                        let base = Url::parse(&current).map_err(|e| e.to_string())?;
                        let next = base.join(loc).map_err(|e| e.to_string())?;
                        if next.scheme() != "https"
                            && !HostAddress::is_loopback(next.host_str().unwrap_or(""))
                        {
                            return Err("refusing redirect to non-HTTPS URL".to_string());
                        }
                        if !same_origin(&base, &next) {
                            active_bearer = None;
                        }
                        current = next.to_string();
                        continue;
                    }
                }
                let body = if method == "HEAD" {
                    Vec::new()
                } else {
                    read_http_body(&mut reader, &headers).await?
                };
                return Ok(HttpResponse { status, body });
            }
            Err("too many redirects".to_string())
        })
        .await
        .map_err(|_| "HTTP request timed out".to_string())?
    }

    /// Downloads a URL to `dest_file` with optional `Range`/`If-Range` resume, redirects, and cancellation.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_to_file(
        &self,
        url_str: &str,
        bearer: Option<&str>,
        socks: Option<&Socks5Config>,
        resume_etag: Option<&str>,
        dest_path: &Path,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(u64, u64),
    ) -> (Result<PathBuf, FSError>, Option<String>) {
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        if cancelled() {
            return (Err(FSError::Cancelled), None);
        }
        let Ok(_permit) = self.slots.acquire().await else {
            return (Err(FSError::Cancelled), None);
        };
        if cancelled() {
            return (Err(FSError::Cancelled), None);
        }
        let part_path = FileNames::partial_file(dest_path);
        let partial_size = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        let plan = ResumeHeaders::plan(resume_etag, partial_size);

        let mut extra = Vec::new();
        if let Some(r) = &plan.range {
            extra.push(("Range", r.as_str()));
        }
        if let Some(ir) = &plan.if_range {
            extra.push(("If-Range", ir.as_str()));
        }

        let mut current = url_str.to_string();
        let mut active_bearer = bearer;
        let (mut reader, status, headers) = {
            let mut res = None;
            for _ in 0..5 {
                let opened =
                    send_request_head("GET", &current, active_bearer, &extra, None, socks).await;
                match opened {
                    Ok((_r, st, hdrs)) if matches!(st, 301 | 302 | 303 | 307 | 308) => {
                        if let Some(loc) = hdrs.get("location") {
                            if let Ok(base) = Url::parse(&current) {
                                if let Ok(next) = base.join(loc) {
                                    if next.scheme() == "https"
                                        || HostAddress::is_loopback(next.host_str().unwrap_or(""))
                                    {
                                        if !same_origin(&base, &next) {
                                            active_bearer = None;
                                        }
                                        current = next.to_string();
                                        continue;
                                    }
                                }
                            }
                        }
                        res = Some(Err(FSError::Network));
                        break;
                    }
                    Ok(v) => {
                        res = Some(Ok(v));
                        break;
                    }
                    Err(_) => {
                        res = Some(Err(FSError::Network));
                        break;
                    }
                }
            }
            match res.unwrap_or(Err(FSError::Network)) {
                Ok(v) => v,
                Err(e) => return (Err(e), None),
            }
        };

        let etag = headers.get("etag").cloned();
        let Some(offset) = plan.effective_offset(status) else {
            let body = read_http_body(&mut reader, &headers).await.unwrap_or_default();
            let code = parse_error_code(&body);
            return (Err(FSError::Host { code, status }), etag);
        };

        let content_len = headers
            .get("content-length")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let total = offset.saturating_add(content_len);

        let mut file = match OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(offset == 0)
            .open(&part_path)
        {
            Ok(f) => f,
            Err(e) => return (Err(FSError::Local(e.to_string())), etag),
        };
        if offset > 0 && file.seek(SeekFrom::Start(offset)).is_err() {
            return (Err(FSError::Local("seek partial file failed".into())), etag);
        }

        let mut written = offset;
        let is_chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

        let write_res: Result<(), FSError> = if is_chunked {
            loop {
                if cancelled() {
                    break Err(FSError::Cancelled);
                }
                let mut sz_line = String::new();
                match reader.read_line(&mut sz_line).await {
                    Ok(0) => break Ok(()),
                    Ok(_) => {
                        let hex = sz_line.trim().split(';').next().unwrap_or("");
                        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
                            break Err(FSError::Network);
                        };
                        if chunk_len == 0 {
                            break Ok(());
                        }
                        let mut chunk = vec![0u8; chunk_len];
                        if reader.read_exact(&mut chunk).await.is_err() {
                            break Err(FSError::Network);
                        }
                        if cancelled() {
                            break Err(FSError::Cancelled);
                        }
                        if let Err(e) = file.write_all(&chunk) {
                            break Err(FSError::Local(e.to_string()));
                        }
                        written += chunk_len as u64;
                        on_progress(written, total.max(written));
                        let mut crlf = [0u8; 2];
                        let _ = reader.read_exact(&mut crlf).await;
                    }
                    Err(_) => break Err(FSError::Network),
                }
            }
        } else {
            let mut rem = content_len;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if cancelled() {
                    break Err(FSError::Cancelled);
                }
                if content_len > 0 && rem == 0 {
                    break Ok(());
                }
                let to_read = if content_len > 0 {
                    buf.len().min(rem as usize)
                } else {
                    buf.len()
                };
                match reader.read(&mut buf[..to_read]).await {
                    Ok(0) => {
                        if content_len > 0 && rem > 0 {
                            break Err(FSError::Network);
                        }
                        break Ok(());
                    }
                    Ok(n) => {
                        if cancelled() {
                            break Err(FSError::Cancelled);
                        }
                        if let Err(e) = file.write_all(&buf[..n]) {
                            break Err(FSError::Local(e.to_string()));
                        }
                        written += n as u64;
                        if content_len > 0 {
                            rem -= n as u64;
                        }
                        on_progress(written, total.max(written));
                    }
                    Err(_) => break Err(FSError::Network),
                }
            }
        };

        drop(file);
        if let Err(e) = write_res {
            if matches!(e, FSError::Cancelled) {
                let _ = fs::remove_file(&part_path);
            }
            return (Err(e), etag);
        }
        if cancelled() {
            let _ = fs::remove_file(&part_path);
            return (Err(FSError::Cancelled), etag);
        }

        let _ = fs::remove_file(dest_path);
        if let Err(e) = fs::rename(&part_path, dest_path) {
            return (Err(FSError::Local(e.to_string())), etag);
        }
        (Ok(dest_path.to_path_buf()), etag)
    }

    pub async fn put_file(
        &self,
        url_str: &str,
        bearer: Option<&str>,
        socks: Option<&Socks5Config>,
        local_file: &Path,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(u64),
    ) -> Result<HttpResponse, FSError> {
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        if cancelled() {
            return Err(FSError::Cancelled);
        }
        let _permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| FSError::Cancelled)?;
        if cancelled() {
            return Err(FSError::Cancelled);
        }
        let mut f = File::open(local_file).map_err(|e| FSError::Local(e.to_string()))?;
        let total = f.metadata().map(|m| m.len()).unwrap_or(0);

        let parsed = Url::parse(url_str).map_err(|_| FSError::Network)?;
        let (host, port, secure, path_and_q, host_header) = parse_http_url(&parsed)
            .map_err(|_| FSError::Network)?;
        let mut stream = connect_stream(&host, port, secure, socks)
            .await
            .map_err(|_| FSError::Network)?;
        if cancelled() {
            return Err(FSError::Cancelled);
        }

        let mut head = format!(
            "PUT {path_and_q} HTTP/1.1\r\nHost: {host_header}\r\nContent-Length: {total}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n"
        );
        if let Some(tok) = bearer {
            head.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .await
            .map_err(|_| FSError::Network)?;

        let mut buf = vec![0u8; 64 * 1024];
        let mut sent = 0u64;
        let mut write_failed = false;
        loop {
            if cancelled() {
                return Err(FSError::Cancelled);
            }
            let n = f.read(&mut buf).map_err(|e| FSError::Local(e.to_string()))?;
            if n == 0 {
                break;
            }
            if stream.write_all(&buf[..n]).await.is_err() {
                // Host may close early after sending e.g. `409 exists`; try reading response first.
                write_failed = true;
                break;
            }
            sent += n as u64;
            on_progress(sent);
        }
        if !write_failed {
            let _ = stream.flush().await;
        }
        if cancelled() {
            return Err(FSError::Cancelled);
        }

        let mut reader = BufReader::new(stream);
        let (status, headers) = read_response_head(&mut reader)
            .await
            .map_err(|_| FSError::Network)?;
        let body = read_http_body(&mut reader, &headers)
            .await
            .map_err(|_| FSError::Network)?;
        if write_failed && (200..300).contains(&status) {
            return Err(FSError::Network);
        }
        Ok(HttpResponse { status, body })
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

fn parse_http_url(parsed: &Url) -> Result<(String, u16, bool, String, String), String> {
    let secure = match parsed.scheme() {
        "https" => true,
        "http" => false,
        other => return Err(format!("unsupported scheme {other}")),
    };
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| "missing host".to_string())?;
    let host = raw_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if secure { 443 } else { 80 });
    let mut path_and_q = parsed.path().to_string();
    if path_and_q.is_empty() {
        path_and_q.push('/');
    }
    if let Some(q) = parsed.query() {
        path_and_q.push('?');
        path_and_q.push_str(q);
    }
    let host_header = if parsed.port().is_some() {
        format!("{raw_host}:{port}")
    } else {
        raw_host.to_string()
    };
    Ok((host, port, secure, path_and_q, host_header))
}

async fn send_request_head(
    method: &str,
    url_str: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
    socks: Option<&Socks5Config>,
) -> Result<(BufReader<TransportStream>, u16, HashMap<String, String>), String> {
    let parsed = Url::parse(url_str).map_err(|e| format!("bad URL: {e}"))?;
    let (host, port, secure, path_and_q, host_header) = parse_http_url(&parsed)?;
    let mut stream = connect_stream(&host, port, secure, socks).await?;
    let mut req = format!(
        "{method} {path_and_q} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: Darpan-Windows/{}\r\nConnection: close\r\n",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    } else if method == "POST" {
        req.push_str("Content-Length: 0\r\n");
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("HTTP write head: {e}"))?;
    if let Some(b) = body {
        if !b.is_empty() {
            stream
                .write_all(b)
                .await
                .map_err(|e| format!("HTTP write body: {e}"))?;
        }
    }
    stream
        .flush()
        .await
        .map_err(|e| format!("HTTP flush: {e}"))?;
    let mut reader = BufReader::new(stream);
    let (status, headers) = read_response_head(&mut reader).await?;
    Ok((reader, status, headers))
}

async fn read_response_head(
    reader: &mut BufReader<TransportStream>,
) -> Result<(u16, HashMap<String, String>), String> {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .await
        .map_err(|e| format!("HTTP read status: {e}"))?;
    if n == 0 {
        return Err("empty HTTP response".to_string());
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;

    let mut headers = HashMap::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("HTTP read header: {e}"))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, headers))
}

async fn read_http_body(
    reader: &mut BufReader<TransportStream>,
    headers: &HashMap<String, String>,
) -> Result<Vec<u8>, String> {
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if is_chunked {
        let mut out = Vec::new();
        loop {
            let mut sz_line = String::new();
            let n = reader
                .read_line(&mut sz_line)
                .await
                .map_err(|e| format!("chunk header: {e}"))?;
            if n == 0 {
                break;
            }
            let hex = sz_line.trim().split(';').next().unwrap_or("");
            let len =
                usize::from_str_radix(hex, 16).map_err(|_| format!("invalid chunk size {hex}"))?;
            if len == 0 {
                break;
            }
            let start = out.len();
            out.resize(start + len, 0);
            reader
                .read_exact(&mut out[start..])
                .await
                .map_err(|e| format!("chunk data: {e}"))?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
        }
        return Ok(out);
    }
    if let Some(cl) = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
    {
        let mut out = vec![0u8; cl];
        reader
            .read_exact(&mut out)
            .await
            .map_err(|e| format!("HTTP body: {e}"))?;
        return Ok(out);
    }
    let mut out = Vec::new();
    reader
        .read_to_end(&mut out)
        .await
        .map_err(|e| format!("HTTP body EOF: {e}"))?;
    Ok(out)
}

/// Bridges `darpan_core::files::RemoteFs` to `/fs/*` over `HttpClient` (SOCKS5 or direct).
pub struct HttpRemoteFs {
    pub origin: String,
    pub token: String,
    pub socks: Option<Socks5Config>,
    pub client: HttpClient,
    pub rt: tokio::runtime::Handle,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl HttpRemoteFs {
    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_deref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    }
}

impl RemoteFs for HttpRemoteFs {
    fn list(&mut self, path: &str, deep: bool) -> Result<Listing, FSError> {
        if self.is_cancelled() {
            return Err(FSError::Cancelled);
        }
        let mut params = vec![("path", path)];
        if deep {
            params.push(("deep", "1"));
        }
        let url = fs_url(&self.origin, "list", &params);
        let resp = self
            .rt
            .block_on(self.client.get_bytes(
                &url,
                Some(&self.token),
                self.socks.as_ref(),
                Duration::from_secs(15),
            ))
            .map_err(|_| FSError::Network)?;
        if resp.status != 200 {
            return Err(FSError::Host {
                code: parse_error_code(&resp.body),
                status: resp.status,
            });
        }
        parse_listing(&resp.body).ok_or(FSError::Network)
    }

    fn mkdir(&mut self, path: &str) -> Result<String, FSError> {
        if self.is_cancelled() {
            return Err(FSError::Cancelled);
        }
        let url = fs_url(&self.origin, "mkdir", &[("path", path)]);
        let resp = self
            .rt
            .block_on(self.client.post_empty(
                &url,
                Some(&self.token),
                self.socks.as_ref(),
                Duration::from_secs(10),
            ))
            .map_err(|_| FSError::Network)?;
        if resp.status == 200 || resp.status == 201 {
            Ok(path.to_string())
        } else {
            Err(FSError::Host {
                code: parse_error_code(&resp.body),
                status: resp.status,
            })
        }
    }

    fn upload(
        &mut self,
        local_file: &Path,
        remote_path: &str,
        exists: &str,
        on_progress: &mut dyn FnMut(u64),
    ) -> Result<String, FSError> {
        if self.is_cancelled() {
            return Err(FSError::Cancelled);
        }
        let url = fs_url(
            &self.origin,
            "file",
            &[("path", remote_path), ("exists", exists)],
        );
        let resp = self.rt.block_on(self.client.put_file(
            &url,
            Some(&self.token),
            self.socks.as_ref(),
            local_file,
            self.cancel.as_deref(),
            |n| on_progress(n),
        ))?;
        if resp.status == 200 || resp.status == 201 {
            let final_path = serde_json::from_slice::<serde_json::Value>(&resp.body)
                .ok()
                .and_then(|v| v.get("path")?.as_str().map(str::to_string))
                .unwrap_or_else(|| remote_path.to_string());
            Ok(final_path)
        } else {
            Err(FSError::Host {
                code: parse_error_code(&resp.body),
                status: resp.status,
            })
        }
    }

    fn download(
        &mut self,
        remote_path: &str,
        local_dest: &Path,
        resume_etag: Option<&str>,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> DownloadOutcome {
        if self.is_cancelled() {
            return DownloadOutcome {
                result: Err(FSError::Cancelled),
                etag: None,
            };
        }
        let url = fs_url(&self.origin, "file", &[("path", remote_path)]);
        let (result, etag) = self.rt.block_on(self.client.download_to_file(
            &url,
            Some(&self.token),
            self.socks.as_ref(),
            resume_etag,
            local_dest,
            self.cancel.as_deref(),
            |done, total| on_progress(done, total),
        ));
        DownloadOutcome { result, etag }
    }
}
