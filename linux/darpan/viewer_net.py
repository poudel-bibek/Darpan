"""Darpan v1 viewer networking (stdlib asyncio only):

* Tailscale userspace tunneling over the bundled tailscaled Unix socket via
  `POST /localapi/v0/dial` (`Connection: upgrade`, `Upgrade: ts-dial`) on a raw non-blocking
  socket (zero pre-TLS over-read), followed by TLS wrap via `asyncio.open_connection(sock=...)`,
  falling back to direct TCP on `Dial-Self: true`, loopback, or "This PC's network" mode.
* Tailscale peer discovery (`GET /localapi/v0/status` + bounded concurrent `GET /api/info` probes).
* RFC 6455 masked WebSocket client for `/ws` (video/control) and `/audio` (Opus audio).
* HTTP `/fs/` client (list, mkdir, head, ticket, resumable Range/If-Range download with path
  traversal protection, streaming PUT).
"""
import asyncio
import base64
import hashlib
import hmac
import http.client
import ipaddress
import json
import logging
import os
import posixpath
import re
import socket
import ssl
import struct
import threading
import time
from urllib.parse import quote, urlencode

from . import auth, config, tailscale
from .viewer_keys import parse_origin

log = logging.getLogger("darpan.viewer_net")

WS_GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_HEADER = 16 * 1024
MAX_TEXT = 2 << 20
MAX_BINARY = 8 << 20
MAX_INFO_BODY = 64 * 1024
MAX_LIST_BODY = 32 * 1024 * 1024
FS_CHUNK = 256 * 1024
MIN_KDF_ITER = 100_000
MAX_KDF_ITER = 10_000_000
DISCOVERY_CONCURRENCY = 8
WATCHDOG_SILENT_S = 15.0

VIDEO_HDR = struct.Struct(">BBHIQ")  # kind=0x01, flags, stream_id, seq, capture_us
AUDIO_HDR = struct.Struct(">BBIQ")   # kind=0x03, flags, slot, capture_us

FLAG_KEY = 0x01
FLAG_REFRESH = 0x02
FLAG_AUDIO_FIRST = 0x01

_TS_V4 = ipaddress.ip_network("100.64.0.0/10")
_TS_V6 = ipaddress.ip_network("fd7a:115c:a1e0::/48")
_HEX_RE = re.compile(r"^[0-9a-fA-F]+$")

QUALITY_PRESETS = (
    ("Faster", 6000),
    ("Balanced", 15000),
    ("Higher quality", 30000),
    ("Maximum", 50000),
)


class TransportError(Exception):
    pass


class _UnixConnectError(TransportError):
    """Raised only when connecting to the local tailscaled Unix socket itself fails."""


class FsError(Exception):
    def __init__(self, status, code, message=None):
        super().__init__(message or "%d %s" % (status, code))
        self.status = status
        self.code = code


def _is_loopback(host):
    h = (host or "").strip().lower().strip("[]")
    if h == "localhost" or h.endswith(".localhost"):
        return True
    try:
        return ipaddress.ip_address(h).is_loopback
    except ValueError:
        return False


def _is_tailscale_target(host):
    h = (host or "").strip().lower().strip("[]")
    if h.endswith(".ts.net"):
        return True
    try:
        ip = ipaddress.ip_address(h)
        return ip in _TS_V4 or ip in _TS_V6
    except ValueError:
        return False


def _check_header_val(val, label="header"):
    if not isinstance(val, str) or any(c in val for c in ("\r", "\n", "\0")):
        raise ValueError("invalid characters in %s" % label)
    return val


def _host_header(host, port, use_tls):
    _check_header_val(host, "host")
    h = "[%s]" % host if ":" in host else host
    default_port = 443 if use_tls else 80
    return h if port == default_port else "%s:%d" % (h, port)


def _qs(params):
    return urlencode(params, quote_via=quote)


def _set_nodelay(writer):
    sock = writer.get_extra_info("socket")
    if sock is not None:
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass


def _parse_http_head_bytes(raw):
    if len(raw) > MAX_HEADER:
        raise TransportError("HTTP response header too large")
    lines = raw.decode("latin-1").split("\r\n")
    parts = lines[0].split(" ", 2)
    if len(parts) < 2 or not parts[0].startswith("HTTP/1.") or not parts[1].isdigit():
        raise TransportError("malformed HTTP response: %r" % lines[0])
    status = int(parts[1])
    reason = parts[2] if len(parts) > 2 else ""
    headers = {}
    for ln in lines[1:]:
        if ":" in ln:
            k, v = ln.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    return status, reason, headers


async def _read_http_head(reader, timeout=10.0):
    raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout)
    return _parse_http_head_bytes(raw)


async def _recv_exact_http_head(sock, timeout=10.0):
    """Read HTTP response headers up to '\\r\\n\\r\\n' on a non-blocking socket with ZERO over-read."""
    loop = asyncio.get_running_loop()
    deadline = time.monotonic() + timeout
    buf = bytearray()

    async def wait_readable():
        rem = deadline - time.monotonic()
        if rem <= 0:
            raise asyncio.TimeoutError("timed out waiting for Tailscale dial response")
        fut = loop.create_future()

        def on_read():
            loop.remove_reader(sock.fileno())
            if not fut.done():
                fut.set_result(None)

        loop.add_reader(sock.fileno(), on_read)
        try:
            await asyncio.wait_for(fut, rem)
        except BaseException:
            loop.remove_reader(sock.fileno())
            raise

    while True:
        avail = MAX_HEADER - len(buf)
        if avail <= 0:
            raise TransportError("Tailscale dial response header too large")
        try:
            peeked = sock.recv(avail, socket.MSG_PEEK)
        except BlockingIOError:
            await wait_readable()
            continue
        if not peeked:
            raise TransportError("Tailscale dial closed before HTTP response")
        tail_len = min(3, len(buf))
        joined = bytes(buf[-tail_len:]) + peeked
        idx = joined.find(b"\r\n\r\n")
        if idx >= 0:
            need = idx + 4 - tail_len
            while need > 0:
                chunk = sock.recv(need)
                if not chunk:
                    raise TransportError("Tailscale dial closed mid-header")
                buf.extend(chunk)
                need -= len(chunk)
            break
        consume = len(peeked)
        while consume > 0:
            chunk = sock.recv(consume)
            if not chunk:
                raise TransportError("Tailscale dial closed mid-header")
            buf.extend(chunk)
            consume -= len(chunk)
    return bytes(buf)


async def _open_tcp(host, port, use_tls, timeout=10.0):
    ssl_ctx = ssl.create_default_context() if use_tls else None
    reader, writer = await asyncio.wait_for(
        asyncio.open_connection(host, port, ssl=ssl_ctx, server_hostname=host if use_tls else None),
        timeout,
    )
    _set_nodelay(writer)
    return reader, writer


async def _open_ts_dial(sock_path, host, port, use_tls, timeout=10.0):
    """Dial a Tailscale peer over bundled tailscaled LocalAPI (`POST /localapi/v0/dial`)
    without over-reading past `\\r\\n\\r\\n` before TLS handshake."""
    _check_header_val(host, "host")
    loop = asyncio.get_running_loop()
    cli = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    cli.setblocking(False)
    try:
        try:
            await asyncio.wait_for(loop.sock_connect(cli, sock_path), timeout)
        except OSError as e:
            raise _UnixConnectError("Darpan private network is not running (%s)" % e) from e

        # tailscaled localapi.go requires exact lowercase "Connection: upgrade".
        req = (
            "POST /localapi/v0/dial HTTP/1.1\r\n"
            "Host: local-tailscaled.sock\r\n"
            "Sec-Tailscale: localapi\r\n"
            "Connection: upgrade\r\n"
            "Upgrade: ts-dial\r\n"
            "Dial-Host: %s\r\n"
            "Dial-Port: %d\r\n"
            "Dial-Network: tcp\r\n"
            "\r\n" % (host, port)
        )
        await asyncio.wait_for(loop.sock_sendall(cli, req.encode("latin-1")), timeout)
        raw_head = await _recv_exact_http_head(cli, timeout=timeout)
        status, reason, headers = _parse_http_head_bytes(raw_head)
        if status == 200 and headers.get("dial-self", "").lower() == "true":
            cli.close()
            cli = None
            return await _open_tcp(host, port, use_tls, timeout)
        if status != 101:
            detail = reason
            cl = headers.get("content-length")
            if cl and cl.isdigit() and 0 < int(cl) <= 2048:
                try:
                    extra = await asyncio.wait_for(loop.sock_recv(cli, int(cl)), 1.0)
                    detail = extra.decode("utf-8", "replace").strip() or detail
                except Exception:
                    pass
            raise TransportError("Tailscale dial failed (%d): %s" % (status, detail))

        ssl_ctx = ssl.create_default_context() if use_tls else None
        sock_obj = cli
        cli = None  # ownership transfers to asyncio transport on open_connection
        try:
            return await asyncio.wait_for(
                asyncio.open_connection(sock=sock_obj, ssl=ssl_ctx, server_hostname=host if use_tls else None),
                timeout,
            )
        except BaseException:
            try:
                sock_obj.close()
            except Exception:
                pass
            raise
    finally:
        if cli is not None:
            try:
                cli.close()
            except Exception:
                pass


async def open_stream(host, port, use_tls, network_mode="tailscale", timeout=10.0, ts_socket=None):
    """Open a TCP/TLS stream directly or via bundled tailscaled ts-dial.

    Enforces TLS for all non-loopback destinations and fails closed for Tailscale targets when
    network_mode == 'tailscale' and bundled tailscaled is unavailable.
    """
    _check_header_val(host, "host")
    if not use_tls and not _is_loopback(host):
        raise TransportError("HTTPS/WSS is required for non-loopback hosts")
    if network_mode == "system" or _is_loopback(host):
        return await _open_tcp(host, port, use_tls, timeout)

    sock_path = ts_socket or tailscale.SOCKET
    if not os.path.exists(sock_path):
        if _is_tailscale_target(host):
            raise TransportError("Darpan private network is not running")
        return await _open_tcp(host, port, use_tls, timeout)

    try:
        return await _open_ts_dial(sock_path, host, port, use_tls, timeout)
    except _UnixConnectError:
        if _is_tailscale_target(host):
            raise
        return await _open_tcp(host, port, use_tls, timeout)


async def _read_http_body(reader, headers, timeout=15.0, max_bytes=MAX_INFO_BODY):
    deadline = time.monotonic() + timeout

    def rem():
        left = deadline - time.monotonic()
        if left <= 0:
            raise asyncio.TimeoutError("HTTP body read timed out")
        return left

    if headers.get("transfer-encoding", "").lower() == "chunked":
        chunks = []
        total = 0
        while True:
            line = await asyncio.wait_for(reader.readline(), rem())
            if not line or len(line) > 256:
                raise TransportError("malformed chunked response")
            size_txt = line.split(b";", 1)[0].strip().decode("latin-1")
            if not _HEX_RE.fullmatch(size_txt):
                raise TransportError("invalid chunk size: %r" % size_txt)
            size = int(size_txt, 16)
            if size == 0:
                await asyncio.wait_for(reader.readuntil(b"\r\n"), rem())
                break
            if size > max_bytes - total:
                raise TransportError("HTTP response body exceeds limit (%d bytes)" % max_bytes)
            chunks.append(await asyncio.wait_for(reader.readexactly(size), rem()))
            crlf = await asyncio.wait_for(reader.readexactly(2), rem())
            if crlf != b"\r\n":
                raise TransportError("invalid chunk terminator")
            total += size
        return b"".join(chunks)

    cl = headers.get("content-length")
    if cl is not None:
        if not cl.isdigit():
            raise TransportError("invalid Content-Length: %r" % cl)
        n = int(cl)
        if n > max_bytes:
            raise TransportError("HTTP response body exceeds limit (%d bytes)" % max_bytes)
        return await asyncio.wait_for(reader.readexactly(n), rem()) if n else b""

    chunks = []
    total = 0
    while True:
        chunk = await asyncio.wait_for(reader.read(min(65536, max_bytes - total + 1)), rem())
        if not chunk:
            break
        total += len(chunk)
        if total > max_bytes:
            raise TransportError("HTTP response body exceeds limit (%d bytes)" % max_bytes)
        chunks.append(chunk)
    return b"".join(chunks)


async def fetch_info(origin, network_mode="tailscale", timeout=3.0, ts_socket=None):
    """GET /api/info on a Darpan host. Returns parsed JSON dict or raises."""
    _, host, port, use_tls = parse_origin(origin)
    reader, writer = await open_stream(host, port, use_tls, network_mode=network_mode, timeout=timeout, ts_socket=ts_socket)
    try:
        req = (
            "GET /api/info HTTP/1.1\r\n"
            "Host: %s\r\n"
            "Connection: close\r\n"
            "\r\n" % _host_header(host, port, use_tls)
        )
        writer.write(req.encode("latin-1"))
        await asyncio.wait_for(writer.drain(), timeout)
        status, reason, headers = await _read_http_head(reader, timeout)
        body = await _read_http_body(reader, headers, timeout, max_bytes=MAX_INFO_BODY)
        if status != 200:
            raise TransportError("HTTP %d %s" % (status, reason))
        obj = json.loads(body.decode("utf-8"))
        if not isinstance(obj, dict):
            raise TransportError("invalid /api/info response")
        return obj
    finally:
        try:
            writer.close()
        except Exception:
            pass


def _tailscale_summary_on_socket(ts_socket=None):
    """Query Tailscale LocalAPI status on ts_socket (or default tailscale.SOCKET)."""
    if not ts_socket:
        return tailscale.summary()
    conn = http.client.HTTPConnection("local-tailscaled.sock", timeout=5)
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(ts_socket)
        conn.sock = s
        conn.request("GET", "/localapi/v0/status", headers={"Sec-Tailscale": "localapi"})
        resp = conn.getresponse()
        raw = resp.read()
        if resp.status >= 400:
            return {"state": "stopped"}
        st = json.loads(raw)
    except (OSError, ValueError, http.client.HTTPException):
        return {"state": "stopped"}
    finally:
        conn.close()
    me = st.get("Self") or {}
    dns = (me.get("DNSName") or "").rstrip(".")
    user = ((st.get("User") or {}).get(str(me.get("UserID", ""))) or {}).get("LoginName")
    peers = [{"name": (p.get("DNSName") or p.get("HostName") or "").rstrip("."), "os": p.get("OS"),
              "online": p.get("Online"), "direct": bool(p.get("CurAddr")), "relay": p.get("Relay")}
             for p in (st.get("Peer") or {}).values()]
    return {"state": st.get("BackendState", "?"), "dns": dns or None, "url": ("https://" + dns) if dns else None,
            "ips": me.get("TailscaleIPs") or [], "auth_url": st.get("AuthURL") or None,
            "tailnet": (st.get("CurrentTailnet") or {}).get("Name"), "user": user, "peers": peers,
            "https": True}


async def discover_peers_async(network_mode="tailscale", timeout=2.5, ts_socket=None):
    """Inspect bundled tailscaled peers and concurrently probe online peers for Darpan /api/info."""
    loop = asyncio.get_running_loop()
    ts = await loop.run_in_executor(None, _tailscale_summary_on_socket, ts_socket)
    peers = []
    if ts.get("state") == "Running":
        raw_peers = [p for p in (ts.get("peers") or []) if p.get("name")]
        sem = asyncio.Semaphore(DISCOVERY_CONCURRENCY)

        async def probe(p):
            dns = str(p["name"]).rstrip(".")
            origin = "https://" + dns
            rec = {
                "origin": origin,
                "dns": dns,
                "host": dns.split(".", 1)[0],
                "os": p.get("os") or "",
                "online": bool(p.get("online")),
                "direct": bool(p.get("direct")),
                "relay": p.get("relay") or "",
                "darpan": False,
                "ver": None,
                "proto": None,
            }
            if rec["online"]:
                async with sem:
                    try:
                        info = await fetch_info(origin, network_mode=network_mode, timeout=timeout, ts_socket=ts_socket)
                        if (isinstance(info, dict) and info.get("app") == "darpan"
                                and info.get("proto") == config.PROTO):
                            rec["darpan"] = True
                            if isinstance(info.get("host"), str) and info["host"].strip():
                                rec["host"] = info["host"].strip()
                            rec["ver"] = info.get("ver") if isinstance(info.get("ver"), str) else None
                            rec["proto"] = config.PROTO
                            # Keep canonical Tailscale-derived origin; never trust peer-supplied info["url"].
                    except Exception:
                        pass
            return rec

        if raw_peers:
            peers = list(await asyncio.gather(*(probe(p) for p in raw_peers)))
            peers.sort(key=lambda r: (not r["darpan"], not r["online"], r["host"].casefold()))
    return {"tailscale": ts, "peers": peers}


def discover_peers(network_mode="tailscale", timeout=2.5, ts_socket=None):
    """Synchronous convenience wrapper for peer discovery (run on a worker thread)."""
    return asyncio.run(discover_peers_async(network_mode=network_mode, timeout=timeout, ts_socket=ts_socket))


# ---------------------------------------------------------------- RFC 6455 client

def _mask_bytes(data, mask):
    n = len(data)
    if not n:
        return b""
    m = int.from_bytes((mask * ((n >> 2) + 1))[:n], "little")
    return (int.from_bytes(data, "little") ^ m).to_bytes(n, "little")


class ClientWebSocket:
    """Minimal RFC 6455 client WebSocket over asyncio StreamReader/StreamWriter."""

    def __init__(self, reader, writer):
        self.r = reader
        self.w = writer
        self.transport = writer.transport
        self.closed = False
        self.close_code = None
        self.close_reason = ""
        self.last_rx = time.monotonic()

    @classmethod
    async def connect(cls, host, port, use_tls, path, network_mode="tailscale", timeout=10.0, ts_socket=None):
        _check_header_val(path, "path")
        reader, writer = await open_stream(host, port, use_tls, network_mode=network_mode, timeout=timeout, ts_socket=ts_socket)
        try:
            key = base64.b64encode(os.urandom(16)).decode("ascii")
            req = (
                "GET %s HTTP/1.1\r\n"
                "Host: %s\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                "Sec-WebSocket-Key: %s\r\n"
                "Sec-WebSocket-Version: 13\r\n"
                "\r\n" % (path, _host_header(host, port, use_tls), key)
            )
            writer.write(req.encode("latin-1"))
            await asyncio.wait_for(writer.drain(), timeout)
            status, reason, headers = await _read_http_head(reader, timeout)
            if status != 101:
                raise TransportError("WebSocket upgrade refused (%d %s)" % (status, reason))
            expected = base64.b64encode(hashlib.sha1(key.encode("ascii") + WS_GUID).digest()).decode("ascii")
            if headers.get("sec-websocket-accept") != expected:
                raise TransportError("invalid Sec-WebSocket-Accept")
            return cls(reader, writer)
        except BaseException:
            try:
                writer.close()
            except Exception:
                pass
            raise

    def _send_frame(self, op, payload):
        if self.closed or self.transport.is_closing():
            return
        n = len(payload)
        if n < 126:
            hdr = bytes((0x80 | op, 0x80 | n))
        elif n < 65536:
            hdr = struct.pack(">BBH", 0x80 | op, 0x80 | 126, n)
        else:
            hdr = struct.pack(">BBQ", 0x80 | op, 0x80 | 127, n)
        mask = os.urandom(4)
        self.w.writelines((hdr, mask, _mask_bytes(payload, mask)))

    def send_text(self, s):
        self._send_frame(1, s.encode("utf-8"))

    def send_json(self, obj):
        self._send_frame(1, json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))

    def send_binary(self, payload):
        self._send_frame(2, payload)

    def ping(self):
        self._send_frame(9, b"")

    def close(self, code=1000, reason=""):
        if self.closed:
            return
        self._send_frame(8, struct.pack(">H", code) + reason.encode("utf-8")[:120])
        self.closed = True
        try:
            self.w.close()
        except Exception:
            pass

    def abort(self):
        self.closed = True
        try:
            self.transport.abort()
        except Exception:
            try:
                self.w.close()
            except Exception:
                pass

    async def recv(self):
        """Return (is_text, bytes), or None when closed."""
        parts, op0, total = [], None, 0
        try:
            while True:
                b0, b1 = await self.r.readexactly(2)
                self.last_rx = time.monotonic()
                fin, op, n = bool(b0 & 0x80), b0 & 0x0F, b1 & 0x7F
                if (b0 & 0x70) or (b1 & 0x80):  # RSV set or server frame illegally masked
                    self.close(1002)
                    return None
                if n == 126:
                    n = struct.unpack(">H", await self.r.readexactly(2))[0]
                elif n == 127:
                    n = struct.unpack(">Q", await self.r.readexactly(8))[0]
                if op >= 8:
                    if op not in (8, 9, 10) or n > 125 or not fin:
                        self.close(1002)
                        return None
                else:
                    kind = op0 if op == 0 else op
                    if kind not in (1, 2) or (op == 0) != (op0 is not None):
                        self.close(1002)
                        return None
                    total += n
                    if total > (MAX_TEXT if kind == 1 else MAX_BINARY):
                        self.close(1009)
                        return None
                data = await self.r.readexactly(n) if n else b""
                if op == 8:
                    if len(data) >= 2:
                        self.close_code = struct.unpack(">H", data[:2])[0]
                        self.close_reason = data[2:].decode("utf-8", "replace")
                    if not self.closed:
                        self._send_frame(8, data[:2])
                        self.closed = True
                        try:
                            self.w.close()
                        except Exception:
                            pass
                    return None
                if op == 9:
                    self._send_frame(10, data)
                    continue
                if op == 10:
                    continue
                if op0 is None:
                    op0 = op
                parts.append(data)
                if fin:
                    return op0 == 1, (parts[0] if len(parts) == 1 else b"".join(parts))
        except (asyncio.IncompleteReadError, ConnectionError, OSError):
            self.closed = True
            return None


# ---------------------------------------------------------------- /fs/ HTTP client (PROTOCOL.md §7.1)

def validate_remote_name(name, deep=False):
    """Reject malicious/traversal entry names returned by an untrusted remote host."""
    if not isinstance(name, str) or not name or "\0" in name or "\\" in name:
        return False
    if name in (".", "..") or name.startswith("/"):
        return False
    if not deep and "/" in name:
        return False
    for seg in name.split("/"):
        if not seg or seg in (".", ".."):
            return False
    return True


def safe_local_join(dest_dir, rel_name, deep=False):
    """Join a validated remote entry name under dest_dir, enforcing realpath containment."""
    if not validate_remote_name(rel_name, deep=deep):
        raise FsError(400, "invalid_path", "refused unsafe remote filename: %r" % (rel_name,))
    base_real = os.path.realpath(os.path.abspath(dest_dir))
    cand = os.path.normpath(os.path.join(base_real, rel_name))
    parent_real = os.path.realpath(os.path.dirname(cand))
    if not (parent_real == base_real or parent_real.startswith(base_real + os.sep)):
        raise FsError(400, "invalid_path", "destination escapes target directory")
    final_real = os.path.realpath(cand)
    if final_real == base_real or not final_real.startswith(base_real + os.sep):
        raise FsError(400, "invalid_path", "destination escapes target directory")
    return cand


def _place_download(part_path, target_path, exists):
    """Atomically place part_path at target_path according to exists ('replace'|'fail'|'rename')."""
    if exists == "replace":
        os.replace(part_path, target_path)
        return target_path
    d, name = os.path.split(target_path)
    base, ext = os.path.splitext(name)
    cand, n = target_path, 0
    while True:
        try:
            os.link(part_path, cand)  # never overwrites an existing file
            os.unlink(part_path)
            return cand
        except FileExistsError:
            pass
        except OSError:
            if not os.path.lexists(cand):
                os.rename(part_path, cand)
                return cand
        if exists == "fail":
            raise FsError(409, "exists", "local file already exists: %s" % name)
        n += 1
        cand = os.path.join(d, "%s (%d)%s" % (base, n, ext))


class FsClient:
    """Async HTTP client for PROTOCOL.md §7.1 `/fs/` browsing and streaming transfers."""

    def __init__(self, origin, token, network_mode="tailscale", ts_socket=None):
        self.origin, self.host, self.port, self.use_tls = parse_origin(origin)
        self.token = _check_header_val(token, "token")
        self.network_mode = network_mode
        self.ts_socket = ts_socket

    def _auth_header(self):
        return "Authorization: Bearer %s\r\n" % self.token

    async def _json_req(self, method, target, timeout=30.0, max_bytes=MAX_INFO_BODY):
        reader, writer = await open_stream(
            self.host, self.port, self.use_tls,
            network_mode=self.network_mode, timeout=timeout, ts_socket=self.ts_socket,
        )
        try:
            req = (
                "%s %s HTTP/1.1\r\n"
                "Host: %s\r\n"
                "%s"
                "Connection: close\r\n"
                "\r\n" % (method, target, _host_header(self.host, self.port, self.use_tls), self._auth_header())
            )
            writer.write(req.encode("latin-1"))
            await asyncio.wait_for(writer.drain(), timeout)
            status, reason, headers = await _read_http_head(reader, timeout)
            body = b"" if method == "HEAD" else await _read_http_body(reader, headers, timeout, max_bytes=max_bytes)
            if status >= 400:
                code = reason.lower().replace(" ", "_")
                try:
                    obj = json.loads(body.decode("utf-8"))
                    if isinstance(obj, dict) and isinstance(obj.get("e"), str):
                        code = obj["e"]
                except Exception:
                    pass
                raise FsError(status, code)
            if status not in (200, 201):
                raise FsError(status, "unexpected_status", "unexpected HTTP %d %s" % (status, reason))
            if method == "HEAD":
                return headers
            obj = json.loads(body.decode("utf-8"))
            if not isinstance(obj, dict):
                raise FsError(500, "invalid", "malformed JSON response")
            return obj
        finally:
            try:
                writer.close()
            except Exception:
                pass

    async def list_dir(self, path, deep=False):
        params = {"path": path}
        if deep:
            params["deep"] = "1"
        res = await self._json_req("GET", "/fs/list?" + _qs(params), max_bytes=MAX_LIST_BODY)
        raw_entries = res.get("entries")
        if not isinstance(raw_entries, list):
            raise FsError(500, "invalid", "malformed directory listing")
        clean = []
        for ent in raw_entries:
            if isinstance(ent, dict) and validate_remote_name(ent.get("name"), deep=deep):
                clean.append(ent)
        res["entries"] = clean
        return res

    async def mkdir(self, path):
        return await self._json_req("POST", "/fs/mkdir?" + _qs({"path": path}))

    async def head_file(self, path):
        return await self._json_req("HEAD", "/fs/file?" + _qs({"path": path}))

    async def create_ticket(self, path):
        res = await self._json_req("POST", "/fs/ticket?" + _qs({"path": path}))
        tok = res.get("ticket")
        if not isinstance(tok, str) or not tok:
            raise FsError(500, "invalid", "missing ticket")
        return tok

    async def download_file(
        self,
        remote_path,
        local_path,
        progress_cb=None,
        cancel_ev=None,
        resume=True,
        dest_dir=None,
        exists="replace",
    ):
        """Stream remote file to local_path with Range/If-Range resume and path containment checks."""
        if exists not in ("replace", "fail", "rename"):
            raise FsError(400, "invalid", "invalid exists mode: %r" % (exists,))
        abs_local = os.path.abspath(local_path)
        if dest_dir is not None:
            base_real = os.path.realpath(os.path.abspath(dest_dir))
            parent_real = os.path.realpath(os.path.dirname(abs_local))
            target_real = os.path.realpath(abs_local)
            if (not (parent_real == base_real or parent_real.startswith(base_real + os.sep))
                    or target_real == base_real
                    or not target_real.startswith(base_real + os.sep)):
                raise FsError(400, "invalid_path", "download path escapes destination directory")
        if exists == "fail" and os.path.lexists(abs_local):
            raise FsError(409, "exists", "local file already exists")

        part_path = abs_local + ".darpan-part"
        meta_path = abs_local + ".darpan-part.json"

        for attempt in range(2):
            use_resume = resume and attempt == 0
            offset = 0
            etag = None
            if use_resume and os.path.isfile(part_path) and os.path.isfile(meta_path):
                try:
                    with open(meta_path, encoding="utf-8") as mf:
                        meta = json.load(mf)
                    raw_etag = meta.get("etag") if isinstance(meta, dict) else None
                    if (isinstance(meta, dict) and meta.get("remote") == remote_path
                            and isinstance(raw_etag, str) and raw_etag
                            and "\r" not in raw_etag and "\n" not in raw_etag):
                        offset = os.path.getsize(part_path)
                        etag = raw_etag
                except Exception:
                    offset, etag = 0, None

            target = "/fs/file?" + _qs({"path": remote_path})
            reader, writer = await open_stream(
                self.host, self.port, self.use_tls,
                network_mode=self.network_mode, timeout=30.0, ts_socket=self.ts_socket,
            )
            try:
                extra = ""
                if offset > 0 and etag:
                    extra = "Range: bytes=%d-\r\nIf-Range: %s\r\n" % (offset, etag)
                req = (
                    "GET %s HTTP/1.1\r\n"
                    "Host: %s\r\n"
                    "%s"
                    "%s"
                    "Connection: close\r\n"
                    "\r\n" % (target, _host_header(self.host, self.port, self.use_tls), self._auth_header(), extra)
                )
                writer.write(req.encode("latin-1"))
                await asyncio.wait_for(writer.drain(), 30.0)
                status, reason, headers = await _read_http_head(reader, 30.0)
                if status == 416 and use_resume and offset > 0:
                    # Stale partial file exceeds current remote size: discard and retry cleanly once.
                    for p in (part_path, meta_path):
                        try:
                            os.unlink(p)
                        except FileNotFoundError:
                            pass
                    continue
                if status >= 400:
                    body = await _read_http_body(reader, headers, 10.0, max_bytes=MAX_INFO_BODY)
                    code = reason.lower()
                    try:
                        obj = json.loads(body.decode("utf-8"))
                        if isinstance(obj, dict) and isinstance(obj.get("e"), str):
                            code = obj["e"]
                    except Exception:
                        pass
                    raise FsError(status, code)
                if status not in (200, 206):
                    raise FsError(status, "unexpected_status", "unexpected HTTP %d %s" % (status, reason))

                cl = headers.get("content-length")
                if cl is None or not cl.isdigit():
                    raise FsError(500, "invalid", "missing or invalid Content-Length on download")
                rem = int(cl)

                resumed = (status == 206 and offset > 0)
                if status == 206:
                    cr = headers.get("content-range", "")
                    if not resumed or not cr.startswith("bytes %d-" % offset):
                        raise FsError(500, "invalid", "unexpected Content-Range: %r" % cr)
                else:
                    offset = 0

                total = offset + rem
                cur_etag = headers.get("etag")
                if isinstance(cur_etag, str) and ("\r" in cur_etag or "\n" in cur_etag):
                    cur_etag = None

                parent_dir = os.path.dirname(abs_local)
                await asyncio.to_thread(os.makedirs, parent_dir, exist_ok=True)
                if cur_etag:
                    def _write_meta():
                        with open(meta_path, "w", encoding="utf-8") as mf:
                            json.dump({"remote": remote_path, "etag": cur_etag}, mf)
                    try:
                        await asyncio.to_thread(_write_meta)
                    except OSError:
                        pass

                mode = "ab" if resumed else "wb"
                received = offset
                f = await asyncio.to_thread(open, part_path, mode)
                try:
                    left = rem
                    while left > 0:
                        if cancel_ev is not None and cancel_ev.is_set():
                            raise asyncio.CancelledError("download cancelled")
                        chunk = await asyncio.wait_for(reader.read(min(FS_CHUNK, left)), 60.0)
                        if not chunk:
                            raise TransportError("download cut short (%d / %d bytes)" % (received, total))
                        await asyncio.to_thread(f.write, chunk)
                        left -= len(chunk)
                        received += len(chunk)
                        if progress_cb:
                            progress_cb(received, total)
                finally:
                    await asyncio.to_thread(f.close)

                final_path = await asyncio.to_thread(_place_download, part_path, abs_local, exists)
                try:
                    os.unlink(meta_path)
                except FileNotFoundError:
                    pass
                return {"path": final_path, "bytes": received, "resumed": resumed, "etag": cur_etag}
            finally:
                try:
                    writer.close()
                except Exception:
                    pass
        raise FsError(416, "range")

    async def upload_file(self, local_path, remote_path, exists="fail", progress_cb=None, cancel_ev=None):
        """Stream a local file to remote_path via PUT /fs/file with explicit Content-Length."""
        target = "/fs/file?" + _qs({"path": remote_path, "exists": exists})
        f = await asyncio.to_thread(open, local_path, "rb")
        try:
            size = (await asyncio.to_thread(os.fstat, f.fileno())).st_size
            reader, writer = await open_stream(
                self.host, self.port, self.use_tls,
                network_mode=self.network_mode, timeout=30.0, ts_socket=self.ts_socket,
            )
            try:
                req = (
                    "PUT %s HTTP/1.1\r\n"
                    "Host: %s\r\n"
                    "%s"
                    "Content-Length: %d\r\n"
                    "Connection: close\r\n"
                    "\r\n" % (target, _host_header(self.host, self.port, self.use_tls), self._auth_header(), size)
                )
                writer.write(req.encode("latin-1"))
                await asyncio.wait_for(writer.drain(), 30.0)
                sent = 0
                while sent < size:
                    if cancel_ev is not None and cancel_ev.is_set():
                        raise asyncio.CancelledError("upload cancelled")
                    chunk = await asyncio.to_thread(f.read, min(FS_CHUNK, size - sent))
                    if not chunk:
                        raise TransportError("local file shrank during upload")
                    try:
                        writer.write(chunk)
                        await asyncio.wait_for(writer.drain(), 60.0)
                    except (ConnectionError, ssl.SSLError, OSError):
                        # Host may refuse early (e.g. 409 exists) before reading the full body.
                        break
                    sent += len(chunk)
                    if progress_cb:
                        progress_cb(sent, size)
                status, reason, headers = await _read_http_head(reader, 30.0)
                body = await _read_http_body(reader, headers, 15.0, max_bytes=MAX_INFO_BODY)
                if status >= 400:
                    code = reason.lower()
                    try:
                        obj = json.loads(body.decode("utf-8"))
                        if isinstance(obj, dict) and isinstance(obj.get("e"), str):
                            code = obj["e"]
                    except Exception:
                        pass
                    raise FsError(status, code)
                if status not in (200, 201):
                    raise FsError(status, "unexpected_status", "unexpected HTTP %d %s" % (status, reason))
                obj = json.loads(body.decode("utf-8"))
                if not isinstance(obj, dict):
                    raise FsError(500, "invalid", "malformed upload response")
                return obj
            finally:
                try:
                    writer.close()
                except Exception:
                    pass
        finally:
            await asyncio.to_thread(f.close)


# ---------------------------------------------------------------- Darpan v1 session client

class ViewerClient:
    """Async Darpan PROTOCOL.md v1 client (control + video + audio + /fs/ token)."""

    def __init__(
        self,
        origin,
        *,
        password=None,
        saved_hosts=None,
        remember=True,
        network_mode="tailscale",
        fps=60,
        bitrate=15000,
        gpu="lean",
        audio=True,
        allow_444=True,
        ts_socket=None,
        callbacks=None,
    ):
        self.origin, self.host, self.port, self.use_tls = parse_origin(origin)
        self.password = password
        self.saved_hosts = saved_hosts
        self.remember = remember
        self.network_mode = network_mode
        self.fps = int(fps)
        self.bitrate = int(bitrate)
        self.gpu = gpu
        self.want_audio = bool(audio)
        self.allow_444 = bool(allow_444)
        self.ts_socket = ts_socket
        self.cb = callbacks or {}

        self.ws = None
        self.audio_ws = None
        self._audio_task = None
        self._ping_task = None
        self._run_task = None
        self._stop_ev = asyncio.Event()
        self._connected = False
        self._streaming = False

        self.sid = None
        self.host_name = self.host
        self.caps = set()
        self.screen = (0, 0)
        self.stream_id = None
        self.need_key = True
        self.cursors = {}
        self.clip_seen = False
        self.remote_clip = ""
        self.rtt_ms = None
        self.clock_offset_us = None
        self.fs_info = None
        self._fs_waiter = None
        self._derived_key = None
        self._kdf_salt = None
        self._kdf_iter = 0
        self._auto_reconnect = True

    def _emit(self, name, *args):
        fn = self.cb.get(name)
        if fn is not None:
            try:
                fn(*args)
            except Exception:
                log.exception("viewer callback %s failed", name)

    def send_json(self, obj):
        if self.ws and not self.ws.closed:
            self.ws.send_json(obj)

    def send_start(self, fps=None, bitrate=None, gpu=None):
        if fps is not None:
            self.fps = int(fps)
        if bitrate is not None:
            self.bitrate = int(bitrate)
        if gpu is not None:
            self.gpu = gpu
        self._streaming = True
        self.send_json({"t": "start", "codec": "h264", "fps": self.fps, "bitrate": self.bitrate, "gpu": self.gpu})

    def send_stop(self):
        self._streaming = False
        self.send_json({"t": "stop"})

    def send_cfg(self, **kwargs):
        if "fps" in kwargs:
            self.fps = int(kwargs["fps"])
        if "bitrate" in kwargs:
            self.bitrate = int(kwargs["bitrate"])
        if "gpu" in kwargs:
            self.gpu = kwargs["gpu"]
        msg = {"t": "cfg"}
        msg.update(kwargs)
        self.send_json(msg)

    def send_kf(self):
        self.send_json({"t": "kf"})

    def send_ack(self, stream_id, seq):
        self.send_json({"t": "ack", "id": int(stream_id), "n": int(seq)})

    def send_mouse_move(self, x, y):
        self.send_json({"t": "mm", "x": int(x), "y": int(y)})

    def send_mouse_button(self, b, down, x=None, y=None):
        msg = {"t": "mb", "b": int(b), "d": bool(down)}
        if x is not None and y is not None:
            msg["x"], msg["y"] = int(x), int(y)
        self.send_json(msg)

    def send_wheel(self, dx, dy):
        self.send_json({"t": "wh", "dx": int(dx), "dy": int(dy)})

    def send_key(self, code, down):
        self.send_json({"t": "key", "c": code, "d": bool(down)})

    def send_rel(self):
        self.send_json({"t": "rel"})

    def send_text(self, text):
        self.send_json({"t": "txt", "s": text})

    def send_clip(self, text):
        if isinstance(text, str) and len(text.encode("utf-8")) <= (1 << 20):
            self.send_json({"t": "clip", "text": text})

    def send_monitor(self, name):
        self.send_json({"t": "monitor", "name": name})

    def send_res_mode(self, w, h):
        self.send_json({"t": "res", "w": int(w), "h": int(h)})

    def send_res_fit(self, w, h, scale):
        self.send_json({"t": "res", "fit": [int(w), int(h)], "scale": int(scale)})

    def send_res_native(self):
        self.send_json({"t": "res", "native": True})

    def send_modes(self):
        self.send_json({"t": "modes"})

    def set_audio(self, enabled):
        self.want_audio = bool(enabled)
        if not self._connected or "audio" not in self.caps:
            return
        if self.want_audio:
            self.send_json({"t": "audio", "on": True})
        else:
            self.send_json({"t": "audio", "on": False})
            self._close_audio()

    async def request_fs(self, timeout=5.0):
        """Obtain or return the cached §7.1 /fs/ FsClient for this session."""
        if self.fs_info is not None:
            return FsClient(self.origin, self.fs_info["token"], network_mode=self.network_mode, ts_socket=self.ts_socket), self.fs_info
        if "fs" not in self.caps:
            raise FsError(501, "unsupported", "host does not advertise fs capability")
        loop = asyncio.get_running_loop()
        if self._fs_waiter is None or self._fs_waiter.done():
            self._fs_waiter = loop.create_future()
            self.send_json({"t": "fs"})
        info = await asyncio.wait_for(self._fs_waiter, timeout)
        return FsClient(self.origin, info["token"], network_mode=self.network_mode, ts_socket=self.ts_socket), info

    def _close_audio(self):
        task = self._audio_task
        self._audio_task = None
        if task and not task.done():
            task.cancel()
        if self.audio_ws:
            self.audio_ws.abort()
            self.audio_ws = None
        self._emit("on_audio_state", False, None)

    def stop(self):
        self._auto_reconnect = False
        self._stop_ev.set()
        self._close_audio()
        if self._ping_task and not self._ping_task.done():
            self._ping_task.cancel()
        if self.ws:
            self.ws.close(1000)
            self.ws.abort()
        if self._run_task and not self._run_task.done():
            self._run_task.cancel()

    async def _ping_loop(self):
        try:
            while not self._stop_ev.is_set() and self.ws and not self.ws.closed:
                await asyncio.sleep(2.0)
                if not self.ws or self.ws.closed:
                    break
                if time.monotonic() - self.ws.last_rx > WATCHDOG_SILENT_S:
                    log.warning("host silent for >%.0fs; aborting connection", WATCHDOG_SILENT_S)
                    self.ws.abort()
                    break
                if self._connected:
                    self.send_json({"t": "ping", "c": time.monotonic() * 1000.0})
        except asyncio.CancelledError:
            pass

    async def _run_audio(self, token, info):
        ws = None
        me = asyncio.current_task()
        try:
            ws = await ClientWebSocket.connect(
                self.host, self.port, self.use_tls, "/audio",
                network_mode=self.network_mode, timeout=10.0, ts_socket=self.ts_socket,
            )
            self.audio_ws = ws
            ws.send_json({"t": "auth", "token": token})
            await ws.w.drain()
            first = await asyncio.wait_for(ws.recv(), 5.0)
            if not first or not first[0]:
                return
            ack = json.loads(first[1].decode("utf-8"))
            if not isinstance(ack, dict) or ack.get("t") != "ok":
                return
            if self._audio_task is me:
                self._emit("on_audio_state", True, info)
            while not self._stop_ev.is_set() and not ws.closed and self._audio_task is me:
                msg = await ws.recv()
                if msg is None:
                    break
                is_text, payload = msg
                if is_text or len(payload) < AUDIO_HDR.size:
                    continue
                kind, flags, slot, capture_us = AUDIO_HDR.unpack_from(payload, 0)
                if kind == 0x03:
                    self._emit("on_audio_packet", flags, slot, capture_us, payload[AUDIO_HDR.size:])
        except asyncio.CancelledError:
            pass
        except Exception as e:
            log.debug("audio socket ended: %s", e)
        finally:
            if ws is not None:
                ws.close(1000)
            if self.audio_ws is ws:
                self.audio_ws = None
            if self._audio_task is me:
                self._audio_task = None
                self._emit("on_audio_state", False, None)

    def _fail_hello(self, reason):
        self._auto_reconnect = False
        if self.ws:
            self.ws.close(4000)
        self._emit("on_state", "error", reason)
        return False

    async def _handle_hello(self, msg):
        if self._connected:
            return self._fail_hello("unexpected hello after authentication")
        self._emit("on_hello", msg)
        if msg.get("proto") != config.PROTO:
            return self._fail_hello("unsupported host protocol version: %r" % (msg.get("proto"),))
        host_val = msg.get("host")
        if isinstance(host_val, str) and host_val.strip():
            self.host_name = host_val.strip()

        kdf = msg.get("kdf")
        if not isinstance(kdf, dict) or kdf.get("alg") != "pbkdf2-sha256":
            return self._fail_hello("unsupported KDF algorithm")
        raw_iter = kdf.get("iter")
        if isinstance(raw_iter, bool) or not isinstance(raw_iter, int):
            return self._fail_hello("invalid KDF iteration count")
        if not (MIN_KDF_ITER <= raw_iter <= MAX_KDF_ITER):
            return self._fail_hello("KDF iterations out of allowed range (%d)" % raw_iter)
        salt_b64 = kdf.get("salt")
        nonce_b64 = msg.get("nonce")
        if not isinstance(salt_b64, str) or not isinstance(nonce_b64, str):
            return self._fail_hello("missing salt or nonce")
        try:
            salt = base64.b64decode(salt_b64, validate=True)
            nonce = base64.b64decode(nonce_b64, validate=True)
        except (ValueError, TypeError):
            return self._fail_hello("invalid base64 in authentication challenge")
        if not (8 <= len(salt) <= 1024) or not (16 <= len(nonce) <= 1024):
            return self._fail_hello("invalid salt or nonce length")

        loop = asyncio.get_running_loop()
        key = None
        key_status = "none"
        if self.password is not None:
            self._emit("on_state", "authenticating", "Verifying password…")
            key = await loop.run_in_executor(None, auth.derive, self.password, salt, raw_iter)
        elif self._derived_key is not None and self._kdf_salt == salt_b64 and self._kdf_iter == raw_iter:
            key = self._derived_key
            key_status = "ok"
        elif self.saved_hosts is not None:
            key, key_status = await loop.run_in_executor(
                None, self.saved_hosts.get_key_status, self.origin, salt_b64, raw_iter
            )

        if key is None:
            if key_status == "mismatch" and self.saved_hosts is not None:
                # Only clear saved key on genuine salt/iter change — never on transient keyring timeout.
                await loop.run_in_executor(None, self.saved_hosts.forget_key, self.origin)
            self._auto_reconnect = False
            self.ws.close(1000)
            self._emit("on_state", "auth_required", {
                "host": self.host_name,
                "reason": "changed" if key_status == "mismatch" else ("keyring" if key_status == "keyring_error" else "needed"),
            })
            return False

        self._derived_key = key
        self._kdf_salt = salt_b64
        self._kdf_iter = raw_iter
        proof = hmac.new(key, auth.LABEL + nonce, hashlib.sha256).digest()
        caps = ["monitors"]
        if self.allow_444:
            caps.insert(0, "h264-444")
        self.send_json({
            "t": "auth",
            "proof": base64.b64encode(proof).decode("ascii"),
            "client": "Darpan %s on Linux" % config.VERSION,
            "ver": config.VERSION,
            "caps": caps,
        })
        await self.ws.w.drain()
        return True

    async def _handle_text(self, raw):
        try:
            msg = json.loads(raw.decode("utf-8"))
        except Exception:
            return
        if not isinstance(msg, dict):
            return
        t = msg.get("t")
        if t == "hello":
            await self._handle_hello(msg)
        elif t == "ok":
            self._connected = True
            self.sid = msg.get("sid")
            sc = msg.get("screen") if isinstance(msg.get("screen"), dict) else {}
            self.screen = (int(sc.get("w") or 0), int(sc.get("h") or 0))
            caps_raw = msg.get("caps")
            self.caps = set(caps_raw) if isinstance(caps_raw, list) else set()
            self.cursors.clear()
            self.clip_seen = False
            self.fs_info = None
            if self.saved_hosts is not None:
                loop = asyncio.get_running_loop()
                if self.remember and self._derived_key is not None and self._kdf_salt:
                    await loop.run_in_executor(
                        None,
                        self.saved_hosts.save_key,
                        self.origin,
                        self._derived_key,
                        self._kdf_salt,
                        self._kdf_iter,
                        self.host_name,
                    )
                else:
                    await loop.run_in_executor(None, self.saved_hosts.touch, self.origin, self.host_name)
            # Clear plaintext password from memory once authenticated.
            self.password = None
            self._emit("on_state", "connected", msg)
            self._emit("on_ok", msg)
            self.send_start(self.fps, self.bitrate, self.gpu)
            if self._ping_task and not self._ping_task.done():
                self._ping_task.cancel()
            self._ping_task = asyncio.create_task(self._ping_loop())
            if self.want_audio and "audio" in self.caps:
                self.send_json({"t": "audio", "on": True})
        elif t == "denied":
            reason = str(msg.get("reason") or "password")
            retry = int(msg.get("retry") or 0) if not isinstance(msg.get("retry"), bool) else 0
            self._auto_reconnect = False
            self._derived_key = None
            if reason == "password" and self.saved_hosts is not None:
                loop = asyncio.get_running_loop()
                await loop.run_in_executor(None, self.saved_hosts.forget_key, self.origin)
            self._emit("on_denied", reason, retry)
            self._emit("on_state", "auth_required" if reason == "password" else "error", {
                "host": self.host_name,
                "reason": reason,
                "retry": retry,
            })
        elif t == "stream":
            self.stream_id = int(msg.get("id") or 0)
            self.need_key = True
            self._emit("on_stream", msg)
        elif t == "modes":
            self._emit("on_modes", msg)
        elif t == "screen":
            w, h = int(msg.get("w") or 0), int(msg.get("h") or 0)
            self.screen = (w, h)
            self._emit("on_screen", w, h)
        elif t == "cur":
            cid = int(msg.get("id") or 0)
            if cid == 0:
                self._emit("on_cursor", 0, None)
            else:
                if "png" in msg:
                    if not isinstance(msg["png"], str):
                        return
                    try:
                        png_bytes = base64.b64decode(msg["png"], validate=True)
                        self.cursors[cid] = {
                            "id": cid,
                            "w": int(msg.get("w") or 0),
                            "h": int(msg.get("h") or 0),
                            "hx": int(msg.get("hx") or 0),
                            "hy": int(msg.get("hy") or 0),
                            "png_bytes": png_bytes,
                        }
                    except (ValueError, TypeError):
                        return
                cur = self.cursors.get(cid)
                if cur is not None:
                    self._emit("on_cursor", cid, cur)
        elif t == "clip":
            text = msg.get("text")
            if isinstance(text, str):
                initial = not self.clip_seen
                self.clip_seen = True
                self.remote_clip = text
                self._emit("on_clip", text, initial)
        elif t == "stats":
            self._emit("on_stats", msg)
        elif t == "pong":
            c = msg.get("c")
            s = msg.get("s")
            if isinstance(c, (int, float)) and isinstance(s, (int, float)):
                now_ms = time.monotonic() * 1000.0
                rtt = max(0.0, now_ms - float(c))
                self.rtt_ms = rtt
                self.clock_offset_us = float(s) - (float(c) + rtt * 0.5) * 1000.0
                self._emit("on_latency", rtt, self.clock_offset_us)
        elif t == "notice":
            self._emit("on_notice", str(msg.get("level") or "info"), str(msg.get("text") or ""))
        elif t == "bye":
            self._emit("on_bye", str(msg.get("reason") or ""), None)
        elif t == "audio":
            if isinstance(msg.get("token"), str) and msg["token"] and self.want_audio:
                self._close_audio()
                self._audio_task = asyncio.create_task(self._run_audio(msg["token"], msg))
            elif msg.get("error"):
                self._emit("on_audio_state", False, msg)
        elif t == "fs":
            if isinstance(msg.get("token"), str) and msg["token"]:
                self.fs_info = {
                    "token": msg["token"],
                    "home": msg.get("home") if isinstance(msg.get("home"), str) else "/",
                    "inbox": msg.get("inbox") if isinstance(msg.get("inbox"), str) else (msg.get("home") if isinstance(msg.get("home"), str) else "/"),
                }
                if self._fs_waiter and not self._fs_waiter.done():
                    self._fs_waiter.set_result(self.fs_info)
                self._emit("on_fs_ready", self.fs_info)

    def _handle_binary(self, data):
        if len(data) < VIDEO_HDR.size:
            return
        kind, flags, stream_id, seq, capture_us = VIDEO_HDR.unpack_from(data, 0)
        if kind != 0x01:
            return
        if self.stream_id is None or stream_id != self.stream_id:
            return
        if self.need_key:
            if not (flags & FLAG_KEY):
                self.send_ack(stream_id, seq)
                return
            self.need_key = False
        self._emit("on_video", stream_id, seq, flags, capture_us, data[VIDEO_HDR.size:])

    async def run_once(self):
        """Connect and run a single session until closed. Returns close code or None."""
        self._connected = False
        self.ws = None
        self.fs_info = None
        self._emit("on_state", "connecting", self.origin)
        try:
            self.ws = await ClientWebSocket.connect(
                self.host, self.port, self.use_tls, "/ws",
                network_mode=self.network_mode, timeout=10.0, ts_socket=self.ts_socket,
            )
            while not self._stop_ev.is_set():
                msg = await self.ws.recv()
                if msg is None:
                    break
                is_text, payload = msg
                if is_text:
                    await self._handle_text(payload)
                else:
                    self._handle_binary(payload)
            return self.ws.close_code
        finally:
            self._connected = False
            self.fs_info = None
            tasks = []
            audio_t = self._audio_task
            self._close_audio()
            if audio_t is not None:
                tasks.append(audio_t)
            if self._ping_task is not None:
                if not self._ping_task.done():
                    self._ping_task.cancel()
                tasks.append(self._ping_task)
                self._ping_task = None
            if self._fs_waiter and not self._fs_waiter.done():
                self._fs_waiter.cancel()
            if self.ws:
                self.ws.close(1000)
            if tasks:
                await asyncio.gather(*tasks, return_exceptions=True)

    async def run(self):
        """Run session with automatic reconnect on host restart (close 4004) or transient drops."""
        self._run_task = asyncio.current_task()
        backoff = 1.0
        ever_connected = False
        try:
            while not self._stop_ev.is_set():
                prev_sid = self.sid
                self.sid = None
                try:
                    code = await self.run_once()
                    if self.sid is not None:
                        ever_connected = True
                        backoff = 1.0
                except asyncio.CancelledError:
                    break
                except Exception as e:
                    if self._stop_ev.is_set():
                        break
                    if not ever_connected or not self._auto_reconnect:
                        self._emit("on_state", "error", str(e))
                        break
                    code = 4004

                if self._stop_ev.is_set() or not self._auto_reconnect:
                    break
                if code in (4001, 4003, 4005):
                    self._emit("on_state", "disconnected", {"code": code, "reason": self.ws.close_reason if self.ws else ""})
                    break
                if code == 4004 or ever_connected or prev_sid is not None:
                    self._emit("on_state", "reconnecting", {"code": code, "delay": backoff})
                    try:
                        await asyncio.wait_for(self._stop_ev.wait(), backoff)
                    except asyncio.TimeoutError:
                        pass
                    backoff = min(5.0, backoff * 1.5)
                    continue
                self._emit("on_state", "disconnected", {"code": code, "reason": ""})
                break
        finally:
            self._run_task = None


class ViewerSession:
    """Thread-safe wrapper running ViewerClient on a dedicated background asyncio thread."""

    def __init__(self, origin, **kwargs):
        self.client = ViewerClient(origin, **kwargs)
        self._loop = None
        self._thread = None
        self._ready = threading.Event()

    def start(self):
        if self._thread is not None:
            return

        def runner():
            loop = asyncio.new_event_loop()
            asyncio.set_event_loop(loop)
            self._loop = loop
            self._ready.set()
            try:
                loop.run_until_complete(self.client.run())
            except asyncio.CancelledError:
                pass
            finally:
                pending = asyncio.all_tasks(loop)
                for t in pending:
                    t.cancel()
                if pending:
                    loop.run_until_complete(asyncio.gather(*pending, return_exceptions=True))
                loop.close()

        self._thread = threading.Thread(target=runner, name="darpan-viewer-net", daemon=True)
        self._thread.start()
        self._ready.wait(2.0)

    def call(self, fn, *args, **kwargs):
        loop = self._loop
        if loop and not loop.is_closed():
            loop.call_soon_threadsafe(lambda: fn(*args, **kwargs))

    def call_coro(self, coro):
        loop = self._loop
        if not loop or loop.is_closed():
            raise RuntimeError("session event loop is not running")
        return asyncio.run_coroutine_threadsafe(coro, loop)

    def stop(self):
        loop = self._loop
        if loop and not loop.is_closed():
            loop.call_soon_threadsafe(self.client.stop)
        if self._thread and self._thread.is_alive() and threading.current_thread() is not self._thread:
            self._thread.join(timeout=3.0)
