"""Darpan v1 viewer networking (stdlib asyncio only):

* Tailscale userspace tunneling over the bundled tailscaled Unix socket via
  `POST /localapi/v0/dial` (`Connection: upgrade`, `Upgrade: ts-dial`) + TLS upgrade,
  falling back to direct TCP on `Dial-Self: true`, loopback, or "This PC's network" mode.
* Tailscale peer discovery (`GET /localapi/v0/status` + concurrent `GET /api/info` probes).
* RFC 6455 masked WebSocket client for `/ws` (video/control) and `/audio` (Opus audio).
* HTTP `/fs/` client (list, mkdir, head, ticket, resumable Range/If-Range download, streaming PUT).
"""
import asyncio
import base64
import hashlib
import hmac
import ipaddress
import json
import logging
import os
import secrets
import socket
import ssl
import struct
import threading
import time
from urllib.parse import urlencode

from . import auth, config, tailscale
from .viewer_keys import parse_origin

log = logging.getLogger("darpan.viewer_net")

WS_GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_HEADER = 16 * 1024
MAX_TEXT = 2 << 20
MAX_BINARY = 8 << 20
FS_CHUNK = 256 * 1024

VIDEO_HDR = struct.Struct(">BBHIQ")  # kind=0x01, flags, stream_id, seq, capture_us
AUDIO_HDR = struct.Struct(">BBIQ")   # kind=0x03, flags, slot, capture_us

FLAG_KEY = 0x01
FLAG_REFRESH = 0x02
FLAG_AUDIO_FIRST = 0x01

QUALITY_PRESETS = (
    ("Faster", 6000),
    ("Balanced", 15000),
    ("Higher quality", 30000),
    ("Maximum", 50000),
)


class TransportError(Exception):
    pass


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


def _host_header(host, port, use_tls):
    h = "[%s]" % host if ":" in host else host
    default_port = 443 if use_tls else 80
    return h if port == default_port else "%s:%d" % (h, port)


def _set_nodelay(writer):
    sock = writer.get_extra_info("socket")
    if sock is not None:
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass


async def _read_http_head(reader, timeout=10.0):
    raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout)
    if len(raw) > MAX_HEADER:
        raise TransportError("HTTP response header too large")
    lines = raw.decode("latin-1").split("\r\n")
    parts = lines[0].split(" ", 2)
    if len(parts) < 2 or not parts[0].startswith("HTTP/1."):
        raise TransportError("malformed HTTP response: %r" % lines[0])
    status = int(parts[1])
    reason = parts[2] if len(parts) > 2 else ""
    headers = {}
    for ln in lines[1:]:
        if ":" in ln:
            k, v = ln.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    return status, reason, headers


async def _upgrade_tls(reader, writer, host, timeout=10.0):
    ssl_ctx = ssl.create_default_context()
    if hasattr(writer, "start_tls"):
        await asyncio.wait_for(writer.start_tls(ssl_ctx, server_hostname=host), timeout)
        return reader, writer
    # Fallback for Python 3.10
    loop = asyncio.get_running_loop()
    new_tr = await asyncio.wait_for(
        loop.start_tls(writer.transport, writer._protocol, ssl_ctx, server_hostname=host),
        timeout,
    )
    writer._transport = new_tr
    reader._transport = new_tr
    return reader, writer


async def _open_tcp(host, port, use_tls, timeout=10.0):
    ssl_ctx = ssl.create_default_context() if use_tls else None
    reader, writer = await asyncio.wait_for(
        asyncio.open_connection(host, port, ssl=ssl_ctx, server_hostname=host if use_tls else None),
        timeout,
    )
    _set_nodelay(writer)
    return reader, writer


async def _open_ts_dial(sock_path, host, port, use_tls, timeout=10.0):
    """Dial a Tailscale peer over bundled tailscaled LocalAPI (`POST /localapi/v0/dial`)."""
    reader, writer = await asyncio.wait_for(asyncio.open_unix_connection(sock_path), timeout)
    try:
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
        writer.write(req.encode("latin-1"))
        await asyncio.wait_for(writer.drain(), timeout)
        status, reason, headers = await _read_http_head(reader, timeout)
        if status == 200 and headers.get("dial-self", "").lower() == "true":
            writer.close()
            return await _open_tcp(host, port, use_tls, timeout)
        if status != 101:
            detail = reason
            cl = headers.get("content-length")
            if cl and cl.isdigit() and 0 < int(cl) <= 2048:
                try:
                    extra = await asyncio.wait_for(reader.readexactly(int(cl)), 1.0)
                    detail = extra.decode("utf-8", "replace").strip() or detail
                except Exception:
                    pass
            raise TransportError("Tailscale dial failed (%d): %s" % (status, detail))
        if use_tls:
            reader, writer = await _upgrade_tls(reader, writer, host, timeout)
        return reader, writer
    except BaseException:
        try:
            writer.close()
        except Exception:
            pass
        raise


async def open_stream(host, port, use_tls, network_mode="tailscale", timeout=10.0, ts_socket=None):
    """Open a TCP/TLS stream directly or via bundled tailscaled ts-dial."""
    sock_path = ts_socket or tailscale.SOCKET
    if network_mode == "system" or _is_loopback(host) or not os.path.exists(sock_path):
        return await _open_tcp(host, port, use_tls, timeout)
    try:
        return await _open_ts_dial(sock_path, host, port, use_tls, timeout)
    except OSError as e:
        if host.lower().endswith(".ts.net"):
            raise TransportError("Darpan private network is not running (%s)" % e) from e
        return await _open_tcp(host, port, use_tls, timeout)


async def _read_http_body(reader, headers, timeout=15.0):
    if headers.get("transfer-encoding", "").lower() == "chunked":
        chunks = []
        while True:
            line = await asyncio.wait_for(reader.readline(), timeout)
            if not line:
                break
            size = int(line.split(b";", 1)[0].strip(), 16)
            if size == 0:
                await asyncio.wait_for(reader.readuntil(b"\r\n"), timeout)
                break
            chunks.append(await asyncio.wait_for(reader.readexactly(size), timeout))
            await asyncio.wait_for(reader.readexactly(2), timeout)
        return b"".join(chunks)
    cl = headers.get("content-length")
    if cl is not None and cl.isdigit():
        n = int(cl)
        return await asyncio.wait_for(reader.readexactly(n), timeout) if n else b""
    return await asyncio.wait_for(reader.read(), timeout)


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
        body = await _read_http_body(reader, headers, timeout)
        if status != 200:
            raise TransportError("HTTP %d %s" % (status, reason))
        return json.loads(body.decode("utf-8"))
    finally:
        try:
            writer.close()
        except Exception:
            pass


async def discover_peers_async(network_mode="tailscale", timeout=2.5, ts_socket=None):
    """Inspect bundled tailscaled peers and concurrently probe online peers for Darpan /api/info."""
    ts = tailscale.summary()
    peers = []
    if ts.get("state") == "Running":
        raw_peers = [p for p in (ts.get("peers") or []) if p.get("name")]

        async def probe(p):
            dns = p["name"]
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
                try:
                    info = await fetch_info(origin, network_mode=network_mode, timeout=timeout, ts_socket=ts_socket)
                    if isinstance(info, dict) and info.get("app") == "darpan":
                        rec["darpan"] = True
                        rec["host"] = info.get("host") or rec["host"]
                        rec["ver"] = info.get("ver")
                        rec["proto"] = info.get("proto")
                        if info.get("url"):
                            rec["origin"] = info["url"].rstrip("/")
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
                    if n > 125 or not fin:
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

class FsClient:
    """Async HTTP client for PROTOCOL.md §7.1 `/fs/` browsing and streaming transfers."""

    def __init__(self, origin, token, network_mode="tailscale", ts_socket=None):
        self.origin, self.host, self.port, self.use_tls = parse_origin(origin)
        self.token = token
        self.network_mode = network_mode
        self.ts_socket = ts_socket

    def _auth_header(self):
        return "Authorization: Bearer %s\r\n" % self.token

    async def _json_req(self, method, target, timeout=30.0):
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
            body = b"" if method == "HEAD" else await _read_http_body(reader, headers, timeout)
            if status >= 400:
                code = reason.lower().replace(" ", "_")
                try:
                    code = json.loads(body.decode("utf-8")).get("e", code)
                except Exception:
                    pass
                raise FsError(status, code)
            if method == "HEAD":
                return headers
            return json.loads(body.decode("utf-8"))
        finally:
            try:
                writer.close()
            except Exception:
                pass

    async def list_dir(self, path, deep=False):
        params = {"path": path}
        if deep:
            params["deep"] = "1"
        return await self._json_req("GET", "/fs/list?" + urlencode(params))

    async def mkdir(self, path):
        return await self._json_req("POST", "/fs/mkdir?" + urlencode({"path": path}))

    async def head_file(self, path):
        return await self._json_req("HEAD", "/fs/file?" + urlencode({"path": path}))

    async def create_ticket(self, path):
        res = await self._json_req("POST", "/fs/ticket?" + urlencode({"path": path}))
        return res["ticket"]

    async def download_file(self, remote_path, local_path, progress_cb=None, cancel_ev=None, resume=True):
        """Stream remote file to local_path with Range/If-Range resume support."""
        target = "/fs/file?" + urlencode({"path": remote_path})
        part_path = local_path + ".darpan-part"
        meta_path = local_path + ".darpan-part.json"
        offset = 0
        etag = None
        if resume and os.path.isfile(part_path) and os.path.isfile(meta_path):
            try:
                meta = json.loads(open(meta_path, encoding="utf-8").read())
                if meta.get("remote") == remote_path and meta.get("etag"):
                    offset = os.path.getsize(part_path)
                    etag = meta["etag"]
            except Exception:
                offset, etag = 0, None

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
            if status >= 400:
                body = await _read_http_body(reader, headers, 10.0)
                code = reason.lower()
                try:
                    code = json.loads(body.decode("utf-8")).get("e", code)
                except Exception:
                    pass
                raise FsError(status, code)

            resumed = (status == 206 and offset > 0)
            if not resumed:
                offset = 0
            rem = int(headers.get("content-length") or 0)
            total = offset + rem
            cur_etag = headers.get("etag")
            if cur_etag:
                try:
                    with open(meta_path, "w", encoding="utf-8") as mf:
                        json.dump({"remote": remote_path, "etag": cur_etag}, mf)
                except OSError:
                    pass

            os.makedirs(os.path.dirname(os.path.abspath(local_path)), exist_ok=True)
            mode = "ab" if resumed else "wb"
            received = offset
            with open(part_path, mode) as f:
                left = rem
                while left > 0:
                    if cancel_ev is not None and cancel_ev.is_set():
                        raise asyncio.CancelledError("download cancelled")
                    chunk = await asyncio.wait_for(reader.read(min(FS_CHUNK, left)), 60.0)
                    if not chunk:
                        raise TransportError("download cut short (%d / %d bytes)" % (received, total))
                    f.write(chunk)
                    left -= len(chunk)
                    received += len(chunk)
                    if progress_cb:
                        progress_cb(received, total)
            os.replace(part_path, local_path)
            try:
                os.unlink(meta_path)
            except FileNotFoundError:
                pass
            return {"path": local_path, "bytes": received, "resumed": resumed, "etag": cur_etag}
        finally:
            try:
                writer.close()
            except Exception:
                pass

    async def upload_file(self, local_path, remote_path, exists="fail", progress_cb=None, cancel_ev=None):
        """Stream a local file to remote_path via PUT /fs/file with explicit Content-Length."""
        size = os.path.getsize(local_path)
        target = "/fs/file?" + urlencode({"path": remote_path, "exists": exists})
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
            with open(local_path, "rb") as f:
                while sent < size:
                    if cancel_ev is not None and cancel_ev.is_set():
                        raise asyncio.CancelledError("upload cancelled")
                    chunk = f.read(FS_CHUNK)
                    if not chunk:
                        break
                    try:
                        writer.write(chunk)
                        await asyncio.wait_for(writer.drain(), 60.0)
                    except ConnectionError:
                        # Host may refuse early (e.g. 409 exists) before reading the full body.
                        break
                    sent += len(chunk)
                    if progress_cb:
                        progress_cb(sent, size)
            status, reason, headers = await _read_http_head(reader, 30.0)
            body = await _read_http_body(reader, headers, 15.0)
            if status >= 400:
                code = reason.lower()
                try:
                    code = json.loads(body.decode("utf-8")).get("e", code)
                except Exception:
                    pass
                raise FsError(status, code)
            return json.loads(body.decode("utf-8"))
        finally:
            try:
                writer.close()
            except Exception:
                pass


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
        if self._audio_task and not self._audio_task.done():
            self._audio_task.cancel()
        self._audio_task = None
        if self.audio_ws:
            self.audio_ws.close(1000)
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

    async def _ping_loop(self):
        try:
            while not self._stop_ev.is_set() and self.ws and not self.ws.closed:
                await asyncio.sleep(2.0)
                if self.ws and not self.ws.closed and self._connected:
                    self.send_json({"t": "ping", "c": time.monotonic() * 1000.0})
        except asyncio.CancelledError:
            pass

    async def _run_audio(self, token, info):
        ws = None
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
            if ack.get("t") != "ok":
                return
            self._emit("on_audio_state", True, info)
            while not self._stop_ev.is_set() and not ws.closed:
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
            self._emit("on_audio_state", False, None)

    async def _handle_hello(self, msg):
        self._emit("on_hello", msg)
        self.host_name = msg.get("host") or self.host
        kdf = msg.get("kdf") or {}
        salt_b64 = kdf.get("salt") or ""
        iterations = int(kdf.get("iter") or auth.ITERATIONS)
        nonce_b64 = msg.get("nonce") or ""
        try:
            salt = base64.b64decode(salt_b64)
            nonce = base64.b64decode(nonce_b64)
        except (ValueError, TypeError):
            self.ws.close(4000)
            self._emit("on_state", "error", "invalid authentication challenge")
            return False

        key = None
        had_saved = bool(self.saved_hosts and self.saved_hosts.get(self.origin) and self.saved_hosts.get(self.origin).get("has_key"))
        if self.password is not None:
            self._emit("on_state", "authenticating", "Verifying password…")
            loop = asyncio.get_running_loop()
            key = await loop.run_in_executor(None, auth.derive, self.password, salt, iterations)
        elif self._derived_key is not None and self._kdf_salt == salt_b64 and self._kdf_iter == iterations:
            key = self._derived_key
        elif self.saved_hosts is not None:
            key = self.saved_hosts.get_key(self.origin, salt_b64, iterations)

        if key is None:
            if had_saved and self.saved_hosts is not None:
                self.saved_hosts.forget_key(self.origin)
            self._auto_reconnect = False
            self.ws.close(1000)
            self._emit("on_state", "auth_required", {
                "host": self.host_name,
                "reason": "changed" if had_saved else "needed",
            })
            return False

        self._derived_key = key
        self._kdf_salt = salt_b64
        self._kdf_iter = iterations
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
        t = msg.get("t")
        if t == "hello":
            await self._handle_hello(msg)
        elif t == "ok":
            self._connected = True
            self.sid = msg.get("sid")
            sc = msg.get("screen") or {}
            self.screen = (int(sc.get("w") or 0), int(sc.get("h") or 0))
            self.caps = set(msg.get("caps") or [])
            self.cursors.clear()
            self.clip_seen = False
            self.fs_info = None
            if self.saved_hosts is not None:
                if self.remember and self._derived_key is not None and self._kdf_salt:
                    self.saved_hosts.save_key(
                        self.origin, self._derived_key, self._kdf_salt, self._kdf_iter, host=self.host_name,
                    )
                else:
                    self.saved_hosts.touch(self.origin, host=self.host_name)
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
            reason = msg.get("reason", "password")
            retry = int(msg.get("retry") or 0)
            self._auto_reconnect = False
            self._derived_key = None
            if reason == "password" and self.saved_hosts is not None:
                self.saved_hosts.forget_key(self.origin)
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
                    try:
                        png_bytes = base64.b64decode(msg["png"])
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
            self._emit("on_notice", msg.get("level", "info"), msg.get("text", ""))
        elif t == "bye":
            self._emit("on_bye", msg.get("reason", ""), None)
        elif t == "audio":
            if msg.get("token") and self.want_audio:
                self._close_audio()
                self._audio_task = asyncio.create_task(self._run_audio(msg["token"], msg))
            elif msg.get("error"):
                self._emit("on_audio_state", False, msg)
        elif t == "fs":
            if msg.get("token"):
                self.fs_info = {
                    "token": msg["token"],
                    "home": msg.get("home") or "/",
                    "inbox": msg.get("inbox") or msg.get("home") or "/",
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
                # Discard non-key frame after stream reset and ack so the host doesn't stall.
                self.send_ack(stream_id, seq)
                return
            self.need_key = False
        self._emit("on_video", stream_id, seq, flags, capture_us, data[VIDEO_HDR.size:])

    async def run_once(self):
        """Connect and run a single session until closed. Returns close code or None."""
        self._connected = False
        self.ws = None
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
            self._close_audio()
            if self._ping_task and not self._ping_task.done():
                self._ping_task.cancel()
            if self._fs_waiter and not self._fs_waiter.done():
                self._fs_waiter.cancel()
            if self.ws:
                self.ws.close(1000)

    async def run(self):
        """Run session with automatic reconnect on host restart (close 4004) or transient drops."""
        backoff = 1.0
        ever_connected = False
        while not self._stop_ev.is_set():
            prev_sid = self.sid
            self.sid = None
            try:
                code = await self.run_once()
                if self.sid is not None:
                    ever_connected = True
                    backoff = 1.0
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
