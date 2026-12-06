#!/usr/bin/env python3
"""Cross-platform stdlib-only Darpan PROTOCOL.md v1 fake host.

Zero external dependencies: runs on Linux, macOS, and Windows for end-to-end testing of
native and browser Darpan clients without a real display server, GPU, or tailnet.

Serves on 127.0.0.1:<port>:
  * GET /api/info                  host discovery metadata
  * GET /ws                        Darpan v1 control + H.264 fixture video (0x01) + legacy upload (0x02)
  * GET /audio                     Darpan v1 Opus audio stream (0x03, 10 ms 48 kHz stereo)
  * /fs/{list,file,mkdir,ticket}   PROTOCOL.md §7.1 file API (Range + If-Range + ETag + conflicts)

Stdin fault-injection commands (one per line):
  kick | restart | lock | drop | stall | clip <text> | cur [id] | modes [WxH] | notice <text> | error <text> | quit

Usage:
  python3 tools/fake_host.py [--port 47491] [--password darpan-test] [--fixture ...] [--self-check]
"""
import argparse
import asyncio
import base64
import email.utils
import hashlib
import hmac
import json
import os
import posixpath
import secrets
import shutil
import stat
import struct
import sys
import tempfile
import threading
import time
import unicodedata
import zlib
from pathlib import Path
from urllib.parse import parse_qs, quote, urlsplit

WS_GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
MAX_HEADER = 16 * 1024
MAX_TEXT = 2 << 20
MAX_BINARY = 8 << 20

VIDEO_HDR = struct.Struct(">BBHIQ")  # 0x01, flags, stream_id, seq, capture_us (16 B)
AUDIO_HDR = struct.Struct(">BBIQ")   # 0x03, flags, seq, capture_us (14 B)

FLAG_KEY = 0x01
FLAG_REFRESH = 0x02
FLAG_AUDIO_FIRST = 0x01

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_FIXTURE = REPO_ROOT / "linux" / "tools" / "fixtures" / "vulkan-640x360.h264"

# Ten real 10 ms, 48 kHz, stereo CELT Opus packets (400 Hz tone = exact 4 cycles per 10 ms frame).
OPUS_TONE_PACKETS = [
    base64.b64decode(p)
    for p in (
        "9KsD9nZ/rYYY71SGHjRuPAsLXt+LvFi0NZKjhKaM8y6fDesLAp0jqTNDppKESsRfIRjId/2mKpIWeZ+Z/4G5",
        "9La+Jdq6P+UNSloNhUnlczhmfLfy8R1SLvc+ftT2KB6ZYLhX0YL7N1iBr+Y68JIk4NmM8Yxx6sLYfcLTa0HdiQK/TNmbfTVNIkS8P17gZNx+6WHfhO0H+B4H5ipSSEURmf+5",
        "9LrWE9R+d3qsNMdS+tHfhcYwUs1kyoLUK19LiJzdgMs3o/El4hsKzwHS5PjZvlqt7lugIBCMUPyvqx1gDfLn5rgFfpmzxelU0iRLw/XvNcPrulh34f9B/nnnmdJNyCPcRAG5",
        "9LrWE9R29Rq9J9/O7BHGhdKSVS9YdpBbKDROstEzny6XHmu9k76GE7AdG73qFpaRuylYwEpS0IUVe7ML2oUuFVHBJxko47ZcEiWiRLw/XuBkp87pY1fkXQf/i+eeUk3IAf5EI7k=",
        "9LrWE9R+W5fGzRR8WGfipt3jSVjgg3omJqwmYU0NApfKJl74zU8iZQwCDthtUosQrz7PBdxW6PbSvou8gkCULSROWcKfyP1XCVQf554ek3IB/kQBuQ==",
        "9LrWE9R29Rq9J9+otF4j5g7hSwPd5f3g+RWAUS3t5rc6k0mZTvuidfwnXRungAxf7angwSQGahaju3+u2KhTlFQtKRBT5Qf55/mk3IB+RCO5",
        "9LrWE9R+d3qsNMeFJ/PzALIT4A3bIBaR1NswmG2pmidpCrUv1iSaRrWvY81nrawajGPq49fMIbQdhHGmDH5ZFFSelIiU+UH+efmK3IB+RCO5",
        "9LrWE9R235HLkxr8zEDqjzeicK2wbHgJM+2afblKNiiMonec7jR0hJ7wLuUiN9nOhrp6cIS5mY5SC6DNSMvuRRULSkQU+UH+eeZqlIB+RAG5",
        "9LrWE9R+d3qsNMdS+tHfhcYwUs1ky2pK8fqVhPtm5VPbBDQZoDRqWw6FLlPf1jfuhjjTv7F7ya8ANw2aAwZCKKk9KRBT5Qf55+ek3IB+RCO5",
        "9LrWE9R29Rq9J9/Poa/mEwrC2wJHdfbPkCNLM+n/WLF1tGH5rMvZdGcMo2TjsNmeRlu5boaEaRu/6wGPcnMCRRULSkQU+UH+ef5q3IB+RAG5",
    )
]

_HTTP_STATUS = {
    200: "OK",
    201: "Created",
    206: "Partial Content",
    400: "Bad Request",
    401: "Unauthorized",
    403: "Forbidden",
    404: "Not Found",
    405: "Method Not Allowed",
    409: "Conflict",
    411: "Length Required",
    416: "Range Not Satisfiable",
    429: "Too Many Requests",
    500: "Internal Server Error",
}


def now_ms() -> float:
    return time.monotonic() * 1000.0


def now_us() -> int:
    return int(time.monotonic() * 1_000_000)


def derive_key(password: str, salt: bytes, iterations: int = 200_000) -> bytes:
    pw = unicodedata.normalize("NFC", password).encode("utf-8")
    return hashlib.pbkdf2_hmac("sha256", pw, salt, iterations, dklen=32)


def auth_proof(key: bytes, nonce: bytes) -> bytes:
    return hmac.new(key, b"darpan-auth-v1" + nonce, hashlib.sha256).digest()


def _make_rgba_png(w: int, h: int, r: int, g: int, b: int, a: int = 255) -> bytes:
    """Builds a minimal valid RGBA PNG using only Python stdlib zlib."""
    row = b"\x00" + bytes([r, g, b, a]) * w
    raw = row * h

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw, 6))
        + chunk(b"IEND", b"")
    )


CURSOR_PNGS = {
    1: base64.b64encode(_make_rgba_png(16, 16, 255, 255, 255, 255)).decode("ascii"),
    2: base64.b64encode(_make_rgba_png(16, 16, 80, 140, 255, 255)).decode("ascii"),
}


def split_annexb_nals(data: bytes) -> list[bytes]:
    """Splits Annex-B bytes into individual NAL units (start codes removed)."""
    out: list[bytes] = []
    n = len(data)
    i = 0
    start = -1
    while i + 2 < n:
        c = data[i + 2]
        if c > 1:
            i += 3
            continue
        if c == 1 and data[i] == 0 and data[i + 1] == 0:
            if start >= 0:
                end = i
                while end > start and data[end - 1] == 0:
                    end -= 1
                if end > start:
                    out.append(data[start:end])
            i += 3
            start = i
        else:
            i += 1
    if 0 <= start < n:
        out.append(data[start:n])
    return out


def split_h264_pictures(data: bytes) -> list[tuple[bytes, bool]]:
    """Splits an Annex-B stream into `(access_unit_bytes, is_idr)` tuples."""
    pics: list[tuple[bytes, bool]] = []
    cur = bytearray()
    is_idr = False
    for nal in split_annexb_nals(data):
        cur.extend(b"\x00\x00\x00\x01")
        cur.extend(nal)
        t = nal[0] & 0x1F
        if t == 5:
            is_idr = True
        if t in (1, 5):
            pics.append((bytes(cur), is_idr))
            cur = bytearray()
            is_idr = False
    return pics


def _xor_mask(data: bytes, mask: bytes) -> bytes:
    if not data:
        return b""
    n = len(data)
    m = int.from_bytes((mask * ((n >> 2) + 1))[:n], "little")
    return (int.from_bytes(data, "little") ^ m).to_bytes(n, "little")


class WebSocketConn:
    """Minimal RFC 6455 server/client WebSocket framing over asyncio StreamReader/StreamWriter."""

    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter, is_client: bool = False):
        self.r = reader
        self.w = writer
        self.is_client = is_client
        self.closed = False
        self.close_code: int | None = None

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        if self.closed or self.w.is_closing():
            return
        n = len(payload)
        mask_bit = 0x80 if self.is_client else 0x00
        if n < 126:
            hdr = bytes((0x80 | opcode, mask_bit | n))
        elif n < 65536:
            hdr = struct.pack(">BBH", 0x80 | opcode, mask_bit | 126, n)
        else:
            hdr = struct.pack(">BBQ", 0x80 | opcode, mask_bit | 127, n)
        if self.is_client:
            mask = os.urandom(4)
            self.w.write(hdr + mask + _xor_mask(payload, mask))
        else:
            self.w.write(hdr + payload)

    def send_text(self, s: str) -> None:
        self._send_frame(1, s.encode("utf-8"))

    def send_json(self, obj: dict) -> None:
        self.send_text(json.dumps(obj, separators=(",", ":"), ensure_ascii=False))

    def send_binary(self, data: bytes) -> None:
        self._send_frame(2, data)

    def close(self, code: int = 1000) -> None:
        if self.closed:
            return
        self._send_frame(8, struct.pack(">H", code))
        self.closed = True
        try:
            self.w.close()
        except Exception:
            pass

    def drop(self) -> None:
        self.closed = True
        try:
            self.w.transport.abort()
        except Exception:
            try:
                self.w.close()
            except Exception:
                pass

    async def recv(self) -> tuple[bool, bytes] | None:
        parts: list[bytes] = []
        op0: int | None = None
        total = 0
        try:
            while True:
                b0, b1 = await self.r.readexactly(2)
                fin, op, n = bool(b0 & 0x80), b0 & 0x0F, b1 & 0x7F
                masked = bool(b1 & 0x80)
                if (b0 & 0x70) or (masked == self.is_client):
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
                mask = await self.r.readexactly(4) if masked else b""
                data = await self.r.readexactly(n) if n else b""
                if masked:
                    data = _xor_mask(data, mask)
                if op == 8:
                    if len(data) >= 2:
                        self.close_code = struct.unpack(">H", data[:2])[0]
                    if not self.closed:
                        self._send_frame(8, data[:2])
                        self.closed = True
                        self.w.close()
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


def _http_head(status: int, headers: list[str], keep_alive: bool = False) -> bytes:
    lines = [
        f"HTTP/1.1 {status} {_HTTP_STATUS.get(status, 'OK')}",
        *headers,
        "Cache-Control: no-store",
        "X-Content-Type-Options: nosniff",
        "Connection: " + ("keep-alive" if keep_alive else "close"),
    ]
    return ("\r\n".join(lines) + "\r\n\r\n").encode("latin-1")


def _http_json(writer: asyncio.StreamWriter, status: int, obj: dict, extra: list[str] | None = None) -> None:
    body = json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    hdrs = [
        "Content-Type: application/json",
        f"Content-Length: {len(body)}",
        *(extra or []),
    ]
    writer.write(_http_head(status, hdrs) + body)


class FakeHost:
    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 47491,
        password: str = "darpan-test",
        name: str = "fakehost",
        fixture_path: Path = DEFAULT_FIXTURE,
        fs_root: Path | None = None,
        max_sessions: int = 4,
        quiet: bool = False,
    ):
        self.bind_host = host
        self.port = port
        self.password = password
        self.name = name
        self.max_sessions = max_sessions
        self.quiet = quiet

        self.salt = hashlib.sha256(password.encode("utf-8")).digest()[:16]
        self.iterations = 200_000
        self.key = derive_key(password, self.salt, self.iterations)

        fixture_bytes = fixture_path.read_bytes()
        self.pictures = split_h264_pictures(fixture_bytes)
        if not self.pictures:
            raise ValueError(f"fixture has no H.264 pictures: {fixture_path}")
        # Keep announced screen/modes/stream dimensions strictly aligned with the encoded fixture.
        self.fixture_size = (640, 360)
        self.fixtures_by_size: dict[tuple[int, int], list[tuple[bytes, bool]]] = {
            self.fixture_size: self.pictures
        }
        self.native = self.fixture_size
        self.size = self.native
        self.available_modes = sorted(self.fixtures_by_size.keys(), reverse=True)
        self.fit_scales = [100, 125, 150, 175, 200]
        self.fitted: list[int] | None = None
        self.monitors = [
            {"name": "DP-0", "x": 0, "y": 0, "w": 640, "h": 360, "primary": True},
            {"name": "HDMI-1", "x": 640, "y": 0, "w": 640, "h": 360, "primary": False},
        ]
        self.active_monitor = "DP-0"

        self._owns_fs_root = fs_root is None
        self.fs_root = Path(fs_root) if fs_root is not None else Path(tempfile.mkdtemp(prefix="darpan-fakehost-"))
        (self.fs_root / "srv" / "fake" / "Desktop").mkdir(parents=True, exist_ok=True)
        self.fs_home = "/srv/fake"
        self.fs_inbox = "/srv/fake/Desktop"

        self.sessions: list[FakeSession] = []
        self.audio_sockets: list[WebSocketConn] = []
        self.audio_tokens: dict[str, float] = {}
        self.fs_tokens: set[str] = set()
        self.fs_tickets: dict[str, tuple[str, float]] = {}

        self.failures = 0
        self.locked_until = 0.0
        self.silent_until = 0.0
        self.host_clip = "FakeHost clipboard ✓"
        self.server: asyncio.AbstractServer | None = None

    def log(self, msg: str) -> None:
        if not self.quiet:
            print(f"{time.monotonic():.3f} {msg}", flush=True)

    def cleanup(self) -> None:
        if self._owns_fs_root and self.fs_root.exists():
            shutil.rmtree(self.fs_root, ignore_errors=True)

    def modes_message(self, monitor: str | None = None) -> dict:
        m: dict = {
            "t": "modes",
            "output": self.active_monitor if (monitor or self.active_monitor) != "all" else "DP-0",
            "current": [self.size[0], self.size[1]],
            "native": [self.native[0], self.native[1]],
            "modes": [[w, h] for (w, h) in self.available_modes],
            "changed": self.size != self.native or self.fitted is not None,
            "fit_scales": list(self.fit_scales),
            "monitors": list(self.monitors),
            "monitor": monitor or self.active_monitor,
        }
        if self.fitted is not None:
            m["fitted"] = list(self.fitted)
        return m

    async def start(self) -> int:
        self.server = await asyncio.start_server(self._handle_client, self.bind_host, self.port)
        sock = self.server.sockets[0]
        self.port = sock.getsockname()[1]
        self.log(f"FakeHost listening on http://{self.bind_host}:{self.port} ({len(self.pictures)} frames)")
        return self.port

    async def stop(self) -> None:
        for s in list(self.sessions):
            s.close(4004)
        for ws in list(self.audio_sockets):
            ws.close(4003)
        if self.server is not None:
            self.server.close()
            await self.server.wait_closed()
            self.server = None

    def apply_command(self, line: str) -> bool:
        """Applies one stdin fault-injection command. Returns False if 'quit'."""
        parts = line.strip().split(" ", 1)
        if not parts or not parts[0]:
            return True
        cmd = parts[0]
        arg = parts[1] if len(parts) > 1 else ""
        if cmd == "clip":
            self.host_clip = arg
            for s in list(self.sessions):
                s.send_json({"t": "clip", "text": arg})
        elif cmd == "cur":
            cid = int(arg) if arg.isdigit() else 2
            for s in list(self.sessions):
                s.send_cursor(cid)
        elif cmd == "modes":
            if "x" in arg:
                w_s, h_s = arg.split("x", 1)
                if w_s.isdigit() and h_s.isdigit():
                    req_size = (int(w_s), int(h_s))
                    if req_size in self.fixtures_by_size:
                        self.size = req_size
                        self.pictures = self.fixtures_by_size[req_size]
            for s in list(self.sessions):
                s.send_json(self.modes_message(s.monitor))
        elif cmd in ("notice", "error"):
            lvl = "error" if cmd == "error" else "info"
            for s in list(self.sessions):
                s.send_json({"t": "notice", "level": lvl, "text": arg or cmd})
        elif cmd == "kick":
            for s in list(self.sessions):
                s.send_json({"t": "bye", "reason": "disconnected by host"})
                s.close(4003)
        elif cmd == "restart":
            for s in list(self.sessions):
                s.close(4004)
        elif cmd == "drop":
            for s in list(self.sessions):
                s.drop()
        elif cmd == "stall":
            self.silent_until = now_ms() + 8000.0
            self.log("stalled for 8 s")
        elif cmd == "lock":
            self.locked_until = now_ms() + 30_000.0
            self.log("locked for 30 s")
        elif cmd == "quit":
            return False
        return True

    async def _handle_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=10.0)
        except Exception:
            writer.close()
            return
        if len(raw) > MAX_HEADER:
            writer.close()
            return
        lines = raw.decode("latin-1").split("\r\n")
        req_parts = lines[0].split(" ")
        if len(req_parts) != 3:
            writer.close()
            return
        method, target, _ = req_parts
        headers: dict[str, str] = {}
        for ln in lines[1:]:
            if ":" in ln:
                k, v = ln.split(":", 1)
                headers[k.strip().lower()] = v.strip()

        parsed = urlsplit(target)
        path = parsed.path
        query = parsed.query

        if method == "GET" and path == "/api/info":
            _http_json(
                writer,
                200,
                {
                    "app": "darpan",
                    "ver": "1.5.0",
                    "proto": 1,
                    "host": self.name,
                    "url": f"http://{self.bind_host}:{self.port}",
                },
            )
            await writer.drain()
            writer.close()
            return

        if method == "GET" and path in ("/ws", "/audio") and headers.get("upgrade", "").lower() == "websocket":
            key = headers.get("sec-websocket-key", "")
            accept = base64.b64encode(hashlib.sha1((key + WS_GUID.decode()).encode()).digest()).decode()
            resp = (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
            )
            writer.write(resp.encode("latin-1"))
            await writer.drain()
            ws = WebSocketConn(reader, writer, is_client=False)
            if path == "/ws":
                session = FakeSession(self, ws)
                await session.run()
            else:
                await self._run_audio_ws(ws)
            return

        if path.startswith("/fs/"):
            await self._handle_fs(method, path, query, headers, reader, writer)
            return

        _http_json(writer, 404, {"e": "notfound"})
        await writer.drain()
        writer.close()

    async def _run_audio_ws(self, ws: WebSocketConn) -> None:
        try:
            msg = await asyncio.wait_for(ws.recv(), timeout=5.0)
        except asyncio.TimeoutError:
            ws.close(4001)
            return
        if msg is None or not msg[0]:
            ws.close(4001)
            return
        try:
            obj = json.loads(msg[1].decode("utf-8"))
        except Exception:
            ws.close(4001)
            return
        token = obj.get("token")
        now = time.monotonic()
        exp = self.audio_tokens.pop(token, None) if isinstance(token, str) else None
        if obj.get("t") != "auth" or exp is None or now > exp:
            ws.close(4001)
            return

        ws.send_json({"t": "ok"})
        await ws.w.drain()
        self.audio_sockets.append(ws)

        async def sender() -> None:
            slot = 0
            first = True
            while not ws.closed:
                slot = (slot + 1) & 0xFFFFFFFF
                phase = slot % 400
                if phase < 300:
                    flags = FLAG_AUDIO_FIRST if first else 0
                    pkt = OPUS_TONE_PACKETS[phase % len(OPUS_TONE_PACKETS)]
                    if now_ms() >= self.silent_until:
                        ws.send_binary(AUDIO_HDR.pack(0x03, flags, slot, now_us()) + pkt)
                        try:
                            await ws.w.drain()
                        except Exception:
                            break
                    first = False
                else:
                    first = True
                await asyncio.sleep(0.01)

        task = asyncio.create_task(sender())
        try:
            while await ws.recv() is not None:
                pass
        finally:
            task.cancel()
            if ws in self.audio_sockets:
                self.audio_sockets.remove(ws)

    # ---- /fs/* implementation (PROTOCOL.md §7.1) ----

    def _resolve_fs_path(self, raw_path: str) -> tuple[str, Path] | None:
        if not raw_path.startswith("/") or "\x00" in raw_path:
            return None
        norm = posixpath.normpath(raw_path)
        if not norm.startswith("/"):
            return None
        rel = norm.lstrip("/")
        full = (self.fs_root / rel).resolve()
        root = self.fs_root.resolve()
        try:
            full.relative_to(root)
        except ValueError:
            return None
        return norm, full

    def _etag(self, st: os.stat_result) -> str:
        return f'"{st.st_size:x}-{int(st.st_mtime_ns):x}"'

    def _unique_path(self, target: Path) -> Path:
        if not target.exists():
            return target
        name = target.name
        dot = name.rfind(".")
        if dot > 0:
            stem, suffix = name[:dot], name[dot:]
        else:
            stem, suffix = name, ""
        n = 1
        while True:
            cand = target.with_name(f"{stem} ({n}){suffix}")
            if not cand.exists():
                return cand
            n += 1

    async def _handle_fs(
        self,
        method: str,
        path: str,
        query: str,
        headers: dict[str, str],
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
    ) -> None:
        try:
            q_raw = parse_qs(query, keep_blank_values=True, strict_parsing=False)
            q = {k: v[0] for k, v in q_raw.items()}
            ticket_path: str | None = None
            if method in ("GET", "HEAD") and path == "/fs/file" and "ticket" in q:
                entry = self.fs_tickets.pop(q["ticket"], None)
                if entry is None or time.monotonic() > entry[1]:
                    _http_json(writer, 401, {"e": "token"})
                    await writer.drain()
                    writer.close()
                    return
                ticket_path = entry[0]
            else:
                auth_hdr = headers.get("authorization", "")
                tok = auth_hdr[7:] if auth_hdr.startswith("Bearer ") else ""
                if not tok or tok not in self.fs_tokens:
                    _http_json(writer, 401, {"e": "token"})
                    await writer.drain()
                    writer.close()
                    return

            req_path = ticket_path if ticket_path is not None else q.get("path", "")
            resolved = self._resolve_fs_path(req_path)
            if resolved is None:
                _http_json(writer, 400, {"e": "invalid"})
                await writer.drain()
                writer.close()
                return
            norm_path, local_path = resolved

            if method == "GET" and path == "/fs/list":
                if not local_path.exists():
                    _http_json(writer, 404, {"e": "notfound"})
                elif not local_path.is_dir():
                    _http_json(writer, 409, {"e": "notdir"})
                else:
                    deep = q.get("deep") == "1"
                    entries = self._scan_dir(local_path, deep)
                    _http_json(writer, 200, {"path": norm_path, "entries": entries, "more": False})
            elif method == "POST" and path == "/fs/mkdir":
                if local_path.exists():
                    _http_json(writer, 409, {"e": "exists"})
                elif not local_path.parent.is_dir():
                    _http_json(writer, 404, {"e": "notfound"})
                else:
                    local_path.mkdir()
                    _http_json(writer, 201, {"path": norm_path})
            elif method == "POST" and path == "/fs/ticket":
                if not local_path.exists():
                    _http_json(writer, 404, {"e": "notfound"})
                elif local_path.is_dir():
                    _http_json(writer, 409, {"e": "isdir"})
                else:
                    ticket = secrets.token_urlsafe(24)
                    self.fs_tickets[ticket] = (norm_path, time.monotonic() + 60.0)
                    _http_json(writer, 200, {"ticket": ticket})
            elif method in ("GET", "HEAD") and path == "/fs/file":
                if not local_path.exists():
                    _http_json(writer, 404, {"e": "notfound"})
                elif local_path.is_dir():
                    _http_json(writer, 409, {"e": "isdir"})
                else:
                    st = local_path.stat()
                    data = local_path.read_bytes()
                    etag = self._etag(st)
                    last_mod = email.utils.formatdate(st.st_mtime, usegmt=True)
                    extra = [
                        f"ETag: {etag}",
                        f"Last-Modified: {last_mod}",
                        "Accept-Ranges: bytes",
                        "Content-Type: application/octet-stream",
                    ]
                    if ticket_path is not None:
                        fname = quote(local_path.name)
                        extra.append(f"Content-Disposition: attachment; filename*=UTF-8''{fname}")

                    status = 200
                    body = data
                    rng = headers.get("range", "")
                    if_range = headers.get("if-range", "")
                    if rng.startswith("bytes=") and (not if_range or if_range == etag):
                        spec = rng[6:].split(",", 1)[0]
                        if "-" in spec:
                            a_s, b_s = spec.split("-", 1)
                            start = int(a_s) if a_s else 0
                            end = int(b_s) if b_s else len(data) - 1
                            if start >= len(data) or start > end:
                                writer.write(
                                    _http_head(416, [f"Content-Range: bytes */{len(data)}", "Content-Length: 0"])
                                )
                                await writer.drain()
                                writer.close()
                                return
                            end = min(end, len(data) - 1)
                            status = 206
                            body = data[start : end + 1]
                            extra.append(f"Content-Range: bytes {start}-{end}/{len(data)}")
                    extra.append(f"Content-Length: {len(body)}")
                    writer.write(_http_head(status, extra))
                    if method == "GET":
                        writer.write(body)
            elif method == "PUT" and path == "/fs/file":
                cl_hdr = headers.get("content-length")
                if cl_hdr is None or not cl_hdr.isdigit():
                    _http_json(writer, 411, {"e": "length"})
                elif not local_path.parent.is_dir():
                    _http_json(writer, 404, {"e": "notfound"})
                else:
                    exists_mode = q.get("exists", "fail")
                    length = int(cl_hdr)
                    if local_path.exists() and exists_mode == "fail":
                        _http_json(writer, 409, {"e": "exists"})
                    elif local_path.is_dir() and exists_mode != "rename":
                        _http_json(writer, 409, {"e": "isdir"})
                    else:
                        body = await reader.readexactly(length) if length else b""
                        final_local = self._unique_path(local_path) if exists_mode == "rename" else local_path
                        tmp_local = final_local.with_name(f".{final_local.name}.tmp-{secrets.token_hex(4)}")
                        tmp_local.write_bytes(body)
                        os.replace(tmp_local, final_local)
                        rel_posix = "/" + final_local.resolve().relative_to(self.fs_root.resolve()).as_posix()
                        _http_json(writer, 201, {"path": rel_posix})
            else:
                _http_json(writer, 405, {"e": "invalid"})
            await writer.drain()
        except Exception:
            try:
                _http_json(writer, 500, {"e": "failed"})
                await writer.drain()
            except Exception:
                pass
        finally:
            writer.close()

    def _scan_dir(self, base: Path, deep: bool) -> list[dict]:
        entries: list[dict] = []
        if not deep:
            for de in sorted(os.scandir(base), key=lambda e: e.name.casefold()):
                entries.append(self._dir_entry(de.name, de))
            entries.sort(key=lambda e: (e["type"] != "d", e["name"].casefold()))
            return entries
        stack: list[tuple[Path, str]] = [(base, "")]
        while stack:
            cur_dir, prefix = stack.pop()
            items = sorted(os.scandir(cur_dir), key=lambda e: e.name.casefold())
            subdirs: list[tuple[Path, str]] = []
            for de in items:
                e = self._dir_entry(prefix + de.name, de)
                entries.append(e)
                if e["type"] == "d" and not e["link"]:
                    subdirs.append((Path(de.path), prefix + de.name + "/"))
            stack.extend(reversed(subdirs))
        return entries

    def _dir_entry(self, name: str, de: os.DirEntry) -> dict:
        try:
            st = de.stat()
            kind = "d" if stat.S_ISDIR(st.st_mode) else "f" if stat.S_ISREG(st.st_mode) else "o"
            size = st.st_size if kind == "f" else 0
            mtime = int(st.st_mtime)
        except OSError:
            kind, size, mtime = "o", 0, 0
        return {"name": name, "type": kind, "size": size, "mtime": mtime, "link": de.is_symlink()}


class FakeSession:
    def __init__(self, host: FakeHost, ws: WebSocketConn):
        self.host = host
        self.ws = ws
        self.sid = secrets.token_hex(4)
        self.nonce = os.urandom(32)
        self.authed = False
        self.caps: set[str] = set()
        self.monitor = host.active_monitor
        self.fs_token: str | None = None
        self.cursors_sent: set[int] = set()

        self.stream_id = 0
        self.seq = 0
        self.pic_idx = 0
        self.fps = 60
        self.bitrate = 0
        self.gpu = "lean"
        self.streaming = False
        self.force_kf = False
        self.inflight: dict[int, float] = {}
        self.video_task: asyncio.Task | None = None
        self.uploads: dict[int, tuple[Path, int, bytearray]] = {}

    def send_json(self, obj: dict) -> None:
        if now_ms() >= self.host.silent_until:
            self.ws.send_json(obj)

    def send_binary(self, data: bytes) -> None:
        if now_ms() >= self.host.silent_until:
            self.ws.send_binary(data)

    def send_cursor(self, cid: int) -> None:
        if cid == 0:
            self.send_json({"t": "cur", "id": 0})
            return
        if cid not in self.cursors_sent and cid in CURSOR_PNGS:
            self.cursors_sent.add(cid)
            self.send_json({"t": "cur", "id": cid, "w": 16, "h": 16, "hx": 1, "hy": 1, "png": CURSOR_PNGS[cid]})
        else:
            self.send_json({"t": "cur", "id": cid})

    def close(self, code: int) -> None:
        self._stop_video()
        self.ws.close(code)

    def drop(self) -> None:
        self._stop_video()
        self.ws.drop()

    def _stop_video(self) -> None:
        self.streaming = False
        if self.video_task is not None:
            self.video_task.cancel()
            self.video_task = None

    def _start_video(self) -> None:
        self._stop_video()
        self.stream_id = (self.stream_id % 0xFFFF) + 1
        self.seq = 0
        self.pic_idx = 0
        self.inflight.clear()
        self.streaming = True
        self.send_json(
            {
                "t": "stream",
                "id": self.stream_id,
                "codec": "h264",
                "w": self.host.size[0],
                "h": self.host.size[1],
                "fps": self.fps,
                "enc": "nvenc",
                "api": "cuda" if self.gpu == "full" else "vulkan",
                "chroma": 420,
            }
        )
        self.video_task = asyncio.create_task(self._video_loop())

    async def _video_loop(self) -> None:
        try:
            while self.streaming and not self.ws.closed:
                now = now_ms()
                if self.inflight and (now - min(self.inflight.values())) > 3000.0:
                    self.inflight.clear()
                    self.force_kf = True
                if len(self.inflight) < 4 and now >= self.host.silent_until:
                    if self.force_kf:
                        self.pic_idx = 0
                        self.force_kf = False
                    au, is_idr = self.host.pictures[self.pic_idx]
                    flags = FLAG_KEY if (is_idr or self.pic_idx == 0) else 0
                    seq = self.seq
                    self.seq = (self.seq + 1) & 0xFFFFFFFF
                    self.pic_idx = (self.pic_idx + 1) % len(self.host.pictures)
                    self.inflight[seq] = now
                    self.send_binary(VIDEO_HDR.pack(0x01, flags, self.stream_id, seq, now_us()) + au)
                    try:
                        await self.ws.w.drain()
                    except Exception:
                        break
                await asyncio.sleep(1.0 / max(1, self.fps))
        except asyncio.CancelledError:
            pass

    async def run(self) -> None:
        self.send_json(
            {
                "t": "hello",
                "proto": 1,
                "app": "darpan",
                "ver": "1.5.0",
                "host": self.host.name,
                "kdf": {
                    "alg": "pbkdf2-sha256",
                    "salt": base64.b64encode(self.host.salt).decode("ascii"),
                    "iter": self.host.iterations,
                },
                "nonce": base64.b64encode(self.nonce).decode("ascii"),
            }
        )
        await self.ws.w.drain()

        try:
            while True:
                timeout = None if self.authed else 10.0
                try:
                    msg = await asyncio.wait_for(self.ws.recv(), timeout=timeout)
                except asyncio.TimeoutError:
                    self.close(4002)
                    break
                if msg is None:
                    break
                is_text, payload = msg
                if is_text:
                    if now_ms() < self.host.silent_until:
                        continue
                    try:
                        obj = json.loads(payload.decode("utf-8"))
                    except Exception:
                        continue
                    if isinstance(obj, dict):
                        self._handle_msg(obj)
                        if not self.ws.closed:
                            try:
                                await self.ws.w.drain()
                            except (ConnectionError, OSError):
                                break
                else:
                    self._handle_binary(payload)
                    if not self.ws.closed:
                        try:
                            await self.ws.w.drain()
                        except (ConnectionError, OSError):
                            break
        finally:
            self._stop_video()
            if self.fs_token is not None:
                self.host.fs_tokens.discard(self.fs_token)
            if self in self.host.sessions:
                self.host.sessions.remove(self)

    def _handle_msg(self, m: dict) -> None:
        t = m.get("t")
        if not self.authed:
            if t == "auth":
                self._authenticate(m)
            return

        if t == "start":
            self.fps = max(1, min(120, int(m.get("fps", 60))))
            self.bitrate = max(0, int(m.get("bitrate", 0)))
            if m.get("gpu") in ("lean", "full"):
                self.gpu = m["gpu"]
            self._start_video()
        elif t == "stop":
            self._stop_video()
        elif t == "cfg":
            if isinstance(m.get("fps"), int):
                self.fps = max(1, min(120, m["fps"]))
            if isinstance(m.get("bitrate"), int):
                self.bitrate = max(0, m["bitrate"])
            if m.get("gpu") in ("lean", "full"):
                self.gpu = m["gpu"]
        elif t == "kf":
            self.force_kf = True
        elif t == "ack":
            if m.get("id") == self.stream_id and isinstance(m.get("n"), int):
                n = m["n"]
                self.inflight = {k: v for k, v in self.inflight.items() if k > n}
        elif t == "ping":
            self.send_json({"t": "pong", "c": m.get("c", 0), "s": now_us()})
        elif t == "modes":
            self.send_json(self.host.modes_message(self.monitor))
        elif t == "monitor":
            name = m.get("name")
            valid = {"all"} | {mon["name"] for mon in self.host.monitors}
            if isinstance(name, str) and name in valid:
                target_size = self.host.fixture_size
                if name != "all":
                    for mon in self.host.monitors:
                        if mon["name"] == name:
                            target_size = (mon["w"], mon["h"])
                            break
                if target_size not in self.host.fixtures_by_size:
                    self.send_json({"t": "notice", "level": "error", "text": f"monitor {name}: no fixture for {target_size[0]}x{target_size[1]}"})
                    return
                self.monitor = name
                self.host.active_monitor = name
                self.host.size = target_size
                self.host.pictures = self.host.fixtures_by_size[target_size]
                self.send_json({"t": "screen", "w": self.host.size[0], "h": self.host.size[1]})
                self.send_json(self.host.modes_message(self.monitor))
                if self.streaming:
                    self._start_video()
        elif t == "res":
            if isinstance(m.get("fit"), list) and len(m["fit"]) == 2:
                scale = int(m.get("scale", 200))
                # FakeHost replays a pre-encoded fixture: clamp fit dimensions to fixture_size so
                # fitted, screen, and stream always match the encoded H.264 picture dimensions.
                w, h = self.host.fixture_size
                self.host.fitted = [w, h, scale]
                self.host.size = (w, h)
                self.host.pictures = self.host.fixtures_by_size[(w, h)]
                self.send_json({"t": "screen", "w": w, "h": h})
                self.send_json(self.host.modes_message(self.monitor))
                if self.streaming:
                    self._start_video()
            elif m.get("native") is True:
                self.host.fitted = None
                self.host.size = self.host.native
                self.host.pictures = self.host.fixtures_by_size[self.host.native]
                self.send_json({"t": "screen", "w": self.host.size[0], "h": self.host.size[1]})
                self.send_json(self.host.modes_message(self.monitor))
                if self.streaming:
                    self._start_video()
            elif isinstance(m.get("w"), int) and isinstance(m.get("h"), int):
                req_size = (m["w"], m["h"])
                if req_size not in self.host.fixtures_by_size:
                    self.send_json(
                        {"t": "notice", "level": "error", "text": f"resolution change failed: no mode {m['w']}x{m['h']}"}
                    )
                    return
                self.host.fitted = None
                self.host.size = req_size
                self.host.pictures = self.host.fixtures_by_size[req_size]
                self.send_json({"t": "screen", "w": self.host.size[0], "h": self.host.size[1]})
                self.send_json(self.host.modes_message(self.monitor))
                if self.streaming:
                    self._start_video()
        elif t == "clip":
            text = m.get("text")
            if isinstance(text, str):
                self.host.host_clip = text
                for other in self.host.sessions:
                    if other is not self:
                        other.send_json({"t": "clip", "text": text})
        elif t == "audio":
            if m.get("on") is True:
                tok = base64.b64encode(os.urandom(32)).decode("ascii")
                self.host.audio_tokens[tok] = time.monotonic() + 10.0
                self.send_json(
                    {
                        "t": "audio",
                        "token": tok,
                        "codec": "opus",
                        "rate": 48000,
                        "channels": 2,
                        "frame_ms": 10,
                        "pre_skip": 120,
                    }
                )
        elif t == "fs":
            if self.fs_token is None:
                self.fs_token = secrets.token_urlsafe(32)
                self.host.fs_tokens.add(self.fs_token)
            self.send_json(
                {
                    "t": "fs",
                    "token": self.fs_token,
                    "home": self.host.fs_home,
                    "inbox": self.host.fs_inbox,
                }
            )
        elif t == "fput":
            fid = m.get("id")
            size = m.get("size")
            name = os.path.basename(str(m.get("name", "file")).replace("\\", "/")) or "file"
            if isinstance(fid, int) and isinstance(size, int) and size >= 0 and fid not in self.uploads:
                dest = self.host._unique_path(self.host.fs_root / "srv" / "fake" / "Desktop" / name)
                self.uploads[fid] = (dest, size, bytearray())
                self.send_json({"t": "fok", "id": fid})
                if size == 0:
                    dest.write_bytes(b"")
                    self.uploads.pop(fid, None)
                    self.send_json({"t": "fdone", "id": fid, "path": f"/srv/fake/Desktop/{dest.name}"})
            else:
                self.send_json({"t": "ferr", "id": fid or 0, "e": "rejected"})
        elif t == "fabort":
            if isinstance(m.get("id"), int):
                self.uploads.pop(m["id"], None)

    def _handle_binary(self, payload: bytes) -> None:
        if len(payload) < 5 or payload[0] != 0x02:
            return
        fid = struct.unpack(">I", payload[1:5])[0]
        up = self.uploads.get(fid)
        if up is None:
            return
        dest, total, buf = up
        chunk = payload[5:]
        if len(buf) + len(chunk) > total:
            self.uploads.pop(fid, None)
            self.send_json({"t": "ferr", "id": fid, "e": "too much data"})
            return
        buf.extend(chunk)
        self.send_json({"t": "fack", "id": fid, "n": len(buf)})
        if len(buf) == total:
            dest.write_bytes(bytes(buf))
            self.uploads.pop(fid, None)
            self.send_json({"t": "fdone", "id": fid, "path": f"/srv/fake/Desktop/{dest.name}"})

    def _authenticate(self, m: dict) -> None:
        now = now_ms()
        if self.host.locked_until > now:
            retry = int((self.host.locked_until - now + 999) // 1000)
            self.send_json({"t": "denied", "reason": "locked", "retry": retry})
            self.close(4001)
            return
        expected = base64.b64encode(auth_proof(self.host.key, self.nonce)).decode("ascii")
        if not hmac.compare_digest(str(m.get("proof", "")), expected):
            self.host.failures += 1
            if self.host.failures >= 5:
                self.host.locked_until = now + 30_000.0 * (2 ** (self.host.failures - 5))
            retry = int((self.host.locked_until - now + 999) // 1000) if self.host.locked_until > now else 0
            self.send_json({"t": "denied", "reason": "password", "retry": retry})
            self.close(4001)
            return
        if len(self.host.sessions) >= self.host.max_sessions:
            self.send_json({"t": "denied", "reason": "busy", "retry": 5})
            self.close(4005)
            return

        self.host.failures = 0
        self.authed = True
        self.caps = {c for c in m.get("caps", []) if isinstance(c, str)}
        self.monitor = "DP-0" if "monitors" in self.caps else "all"
        self.host.sessions.append(self)
        self.send_json(
            {
                "t": "ok",
                "sid": self.sid,
                "screen": {"w": self.host.size[0], "h": self.host.size[1]},
                "codecs": ["h264"],
                "caps": ["clip", "files", "text", "cursor", "res", "fs", "audio"],
                "url": f"http://{self.host.bind_host}:{self.host.port}",
                "enc": "nvenc",
                "gpu": "FakeHost",
            }
        )
        self.send_json(self.host.modes_message(self.monitor))
        self.send_cursor(1)
        self.send_json({"t": "clip", "text": self.host.host_clip})


# ---- Built-in stdlib self-check client ----

async def _http_req(
    host: str, port: int, method: str, target: str, headers: dict[str, str] | None = None, body: bytes = b""
) -> tuple[int, dict[str, str], bytes]:
    reader, writer = await asyncio.open_connection(host, port)
    try:
        hdrs = {"Host": f"{host}:{port}", "Connection": "close", **(headers or {})}
        if body or method == "PUT":
            hdrs.setdefault("Content-Length", str(len(body)))
        head = f"{method} {target} HTTP/1.1\r\n" + "".join(f"{k}: {v}\r\n" for k, v in hdrs.items()) + "\r\n"
        writer.write(head.encode("latin-1") + body)
        await writer.drain()
        raw_head = await reader.readuntil(b"\r\n\r\n")
        lines = raw_head.decode("latin-1").split("\r\n")
        status = int(lines[0].split(" ", 2)[1])
        resp_hdrs: dict[str, str] = {}
        for ln in lines[1:]:
            if ":" in ln:
                k, v = ln.split(":", 1)
                resp_hdrs[k.strip().lower()] = v.strip()
        resp_body = await reader.read() if method != "HEAD" else b""
        return status, resp_hdrs, resp_body
    finally:
        writer.close()


async def _ws_connect(host: str, port: int, path: str) -> WebSocketConn:
    reader, writer = await asyncio.open_connection(host, port)
    key = base64.b64encode(os.urandom(16)).decode("ascii")
    req = (
        f"GET {path} HTTP/1.1\r\n"
        f"Host: {host}:{port}\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\n"
        "Sec-WebSocket-Version: 13\r\n\r\n"
    )
    writer.write(req.encode("latin-1"))
    await writer.drain()
    head = await reader.readuntil(b"\r\n\r\n")
    if not head.startswith(b"HTTP/1.1 101"):
        writer.close()
        raise RuntimeError(f"WS upgrade failed: {head!r}")
    return WebSocketConn(reader, writer, is_client=True)


async def _recv_json(ws: WebSocketConn, timeout: float = 5.0) -> dict:
    msg = await asyncio.wait_for(ws.recv(), timeout=timeout)
    assert msg is not None and msg[0], f"expected text JSON frame, got {msg!r}"
    return json.loads(msg[1].decode("utf-8"))


async def run_self_check() -> int:
    host = FakeHost(port=0, password="check-password", quiet=True)
    port = await host.start()
    checks: list[tuple[str, bool, str]] = []

    def check(name: str, cond: bool, detail: str = "") -> None:
        checks.append((name, bool(cond), detail))
        print(f"  {'PASS' if cond else 'FAIL'} {name:<42} {detail}")

    try:
        # 1. GET /api/info
        st, _, body = await _http_req("127.0.0.1", port, "GET", "/api/info")
        info = json.loads(body.decode("utf-8"))
        check("/api/info", st == 200 and info["app"] == "darpan" and info["proto"] == 1, f"port={port}")

        # 2. Bad password -> denied + close 4001
        bad = await _ws_connect("127.0.0.1", port, "/ws")
        _ = await _recv_json(bad)
        bad.send_json({"t": "auth", "proof": base64.b64encode(b"\x00" * 32).decode(), "client": "self-check"})
        await bad.w.drain()
        denied = await _recv_json(bad)
        eof = await asyncio.wait_for(bad.recv(), timeout=2.0)
        check("bad password denied + 4001", denied.get("t") == "denied" and eof is None and bad.close_code == 4001)

        # 3. Valid auth + monitors cap -> ok, modes (fit_scales & monitors), cur, clip
        ws = await _ws_connect("127.0.0.1", port, "/ws")
        hello = await _recv_json(ws)
        salt = base64.b64decode(hello["kdf"]["salt"])
        nonce = base64.b64decode(hello["nonce"])
        key = derive_key("check-password", salt, hello["kdf"]["iter"])
        proof = base64.b64encode(auth_proof(key, nonce)).decode()
        ws.send_json({"t": "auth", "proof": proof, "client": "self-check", "ver": "1.5.0", "caps": ["monitors"]})
        await ws.w.drain()

        ok_msg = await _recv_json(ws)
        modes_msg = await _recv_json(ws)
        cur_msg = await _recv_json(ws)
        clip_msg = await _recv_json(ws)
        check(
            "auth + initial state",
            ok_msg["t"] == "ok"
            and modes_msg["t"] == "modes"
            and modes_msg["fit_scales"] == [100, 125, 150, 175, 200]
            and len(modes_msg["monitors"]) == 2
            and modes_msg["monitor"] == "DP-0"
            and cur_msg["t"] == "cur"
            and cur_msg.get("png") is not None
            and clip_msg["t"] == "clip",
        )

        # 4. start -> stream + binary 0x01 VIDEO keyframe + ack
        ws.send_json({"t": "start", "codec": "h264", "fps": 60, "bitrate": 15000, "gpu": "lean"})
        await ws.w.drain()
        stream_msg = await _recv_json(ws)
        v_is_text, v_bytes = await asyncio.wait_for(ws.recv(), timeout=3.0)
        kind, flags, sid, seq, _cap = VIDEO_HDR.unpack_from(v_bytes, 0)
        nals = split_annexb_nals(v_bytes[VIDEO_HDR.size :])
        nal_types = [n[0] & 0x1F for n in nals]
        ws.send_json({"t": "ack", "id": sid, "n": seq})
        await ws.w.drain()
        check(
            "video stream + 0x01 IDR fixture frame",
            stream_msg["t"] == "stream"
            and not v_is_text
            and kind == 0x01
            and (flags & FLAG_KEY) != 0
            and 7 in nal_types
            and 8 in nal_types
            and 5 in nal_types,
            f"stream={sid} nal_types={nal_types}",
        )

        # 5. monitor switch -> screen + modes + new stream id
        ws.send_json({"t": "monitor", "name": "HDMI-1"})
        await ws.w.drain()
        got_mon = False
        got_new_stream = False
        for _ in range(16):
            item = await asyncio.wait_for(ws.recv(), timeout=3.0)
            if item and item[0]:
                o = json.loads(item[1].decode())
                if o.get("t") == "modes" and o.get("monitor") == "HDMI-1":
                    got_mon = True
                if o.get("t") == "stream" and o.get("id") > sid:
                    got_new_stream = True
                    sid = o["id"]
                if got_mon and got_new_stream:
                    break
        check("monitor switch restarts stream", got_mon and got_new_stream, f"new_stream={sid}")

        # 6. stop video + ping/pong + res.fit (consistent with 640x360 fixture)
        ws.send_json({"t": "stop"})
        ws.send_json({"t": "ping", "c": 123.45})
        ws.send_json({"t": "res", "fit": [1280, 720], "scale": 150})
        await ws.w.drain()
        got_pong = False
        got_fit = False
        for _ in range(16):
            item = await asyncio.wait_for(ws.recv(), timeout=3.0)
            if item and item[0]:
                o = json.loads(item[1].decode())
                if o.get("t") == "pong" and o.get("c") == 123.45:
                    got_pong = True
                if o.get("t") == "modes" and o.get("fitted") == [640, 360, 150]:
                    got_fit = True
                if got_pong and got_fit:
                    break
        check("ping/pong + res.fit", got_pong and got_fit)

        # 7. Audio socket: request token -> /audio auth -> receive 0x03 Opus packet with FIRST
        ws.send_json({"t": "audio", "on": True})
        await ws.w.drain()
        audio_info = None
        for _ in range(12):
            item = await asyncio.wait_for(ws.recv(), timeout=3.0)
            if item and item[0]:
                o = json.loads(item[1].decode())
                if o.get("t") == "audio":
                    audio_info = o
                    break
        aws = await _ws_connect("127.0.0.1", port, "/audio")
        aws.send_json({"t": "auth", "token": audio_info["token"]})
        await aws.w.drain()
        aok = await _recv_json(aws)
        a_is_text, a_bytes = await asyncio.wait_for(aws.recv(), timeout=3.0)
        akind, aflags, aseq, _acap = AUDIO_HDR.unpack_from(a_bytes, 0)
        apkt = a_bytes[AUDIO_HDR.size :]
        aws.close(1000)
        check(
            "/audio 0x03 10ms Opus stream",
            aok.get("t") == "ok" and not a_is_text and akind == 0x03 and (aflags & FLAG_AUDIO_FIRST) != 0 and len(apkt) > 20,
            f"seq={aseq} opus_bytes={len(apkt)}",
        )

        # 8. /fs/* endpoints: token, mkdir, PUT fail/409/rename, list + deep, GET Range + If-Range, ticket
        ws.send_json({"t": "fs"})
        await ws.w.drain()
        fs_msg = await _recv_json(ws)
        auth_h = {"Authorization": f"Bearer {fs_msg['token']}"}

        st, _, _ = await _http_req("127.0.0.1", port, "POST", "/fs/mkdir?path=/srv/fake/sub", auth_h)
        st_put1, _, _ = await _http_req("127.0.0.1", port, "PUT", "/fs/file?path=/srv/fake/sub/a.bin&exists=fail", auth_h, b"0123456789")
        st_conflict, _, _ = await _http_req("127.0.0.1", port, "PUT", "/fs/file?path=/srv/fake/sub/a.bin&exists=fail", auth_h, b"x")
        st_ren, _, ren_b = await _http_req("127.0.0.1", port, "PUT", "/fs/file?path=/srv/fake/sub/a.bin&exists=rename", auth_h, b"ren")
        st_list, _, list_b = await _http_req("127.0.0.1", port, "GET", "/fs/list?path=/srv/fake&deep=1", auth_h)
        st_get, get_h, get_b = await _http_req("127.0.0.1", port, "GET", "/fs/file?path=/srv/fake/sub/a.bin", auth_h)
        etag = get_h.get("etag", "")
        st_206, _, b_206 = await _http_req(
            "127.0.0.1", port, "GET", "/fs/file?path=/srv/fake/sub/a.bin", {**auth_h, "Range": "bytes=4-", "If-Range": etag}
        )
        st_200_stale, _, b_200 = await _http_req(
            "127.0.0.1", port, "GET", "/fs/file?path=/srv/fake/sub/a.bin", {**auth_h, "Range": "bytes=4-", "If-Range": '"stale"'}
        )
        st_tkt, _, tkt_b = await _http_req("127.0.0.1", port, "POST", "/fs/ticket?path=/srv/fake/sub/a.bin", auth_h)
        ticket = json.loads(tkt_b.decode())["ticket"]
        st_dl1, _, dl_b = await _http_req("127.0.0.1", port, "GET", f"/fs/file?ticket={ticket}")
        st_dl2, _, _ = await _http_req("127.0.0.1", port, "GET", f"/fs/file?ticket={ticket}")
        check(
            "/fs/* list/mkdir/PUT/Range/If-Range/ticket",
            st == 201
            and st_put1 == 201
            and st_conflict == 409
            and st_ren == 201
            and json.loads(ren_b)["path"] == "/srv/fake/sub/a (1).bin"
            and st_list == 200
            and any(e["name"] == "sub/a.bin" for e in json.loads(list_b)["entries"])
            and st_get == 200
            and get_b == b"0123456789"
            and st_206 == 206
            and b_206 == b"456789"
            and st_200_stale == 200
            and b_200 == b"0123456789"
            and st_tkt == 200
            and st_dl1 == 200
            and dl_b == b"0123456789"
            and st_dl2 == 401,
        )

        # 9. Fault injection: clip, cur, modes, kick (4003), restart (4004), lock (4001)
        host.apply_command("clip injected-clip")
        host.apply_command("cur 2")
        host.apply_command("modes")
        await ws.w.drain()
        c_m = await _recv_json(ws)
        u_m = await _recv_json(ws)
        m_m = await _recv_json(ws)
        host.apply_command("kick")
        bye_m = await _recv_json(ws)
        kick_eof = await asyncio.wait_for(ws.recv(), timeout=2.0)
        check(
            "fault injection: clip/cur/modes/kick(4003)",
            c_m == {"t": "clip", "text": "injected-clip"}
            and u_m["t"] == "cur"
            and u_m["id"] == 2
            and m_m["t"] == "modes"
            and bye_m["t"] == "bye"
            and kick_eof is None
            and ws.close_code == 4003,
        )

        # restart -> 4004
        ws2 = await _ws_connect("127.0.0.1", port, "/ws")
        h2 = await _recv_json(ws2)
        p2 = base64.b64encode(auth_proof(key, base64.b64decode(h2["nonce"]))).decode()
        ws2.send_json({"t": "auth", "proof": p2, "client": "self-check"})
        await ws2.w.drain()
        for _ in range(4):
            await _recv_json(ws2)
        host.apply_command("restart")
        r_eof = await asyncio.wait_for(ws2.recv(), timeout=2.0)
        check("fault injection: restart(4004)", r_eof is None and ws2.close_code == 4004)

        # lock -> denied/locked + 4001
        host.apply_command("lock")
        ws3 = await _ws_connect("127.0.0.1", port, "/ws")
        h3 = await _recv_json(ws3)
        p3 = base64.b64encode(auth_proof(key, base64.b64decode(h3["nonce"]))).decode()
        ws3.send_json({"t": "auth", "proof": p3, "client": "self-check"})
        await ws3.w.drain()
        l_den = await _recv_json(ws3)
        l_eof = await asyncio.wait_for(ws3.recv(), timeout=2.0)
        check(
            "fault injection: lock(4001)",
            l_den.get("t") == "denied" and l_den.get("reason") == "locked" and l_eof is None and ws3.close_code == 4001,
        )
    finally:
        await host.stop()
        host.cleanup()

    failed = [name for (name, ok, _) in checks if not ok]
    print(f"\nfake_host self-check: {len(checks) - len(failed)}/{len(checks)} passed")
    return 1 if failed else 0


async def run_server(args: argparse.Namespace) -> int:
    host = FakeHost(
        host="127.0.0.1",
        port=args.port,
        password=args.password,
        name=args.name,
        fixture_path=Path(args.fixture),
        fs_root=Path(args.fs_root) if args.fs_root else None,
        max_sessions=args.max_sessions,
    )
    await host.start()
    loop = asyncio.get_running_loop()
    stop_ev = asyncio.Event()

    def stdin_reader() -> None:
        try:
            for line in sys.stdin:
                keep_going = True

                def _apply(ln: str = line) -> None:
                    nonlocal keep_going
                    if not host.apply_command(ln):
                        stop_ev.set()

                loop.call_soon_threadsafe(_apply)
                if not keep_going:
                    break
        except Exception:
            pass

    if not args.no_stdin:
        t = threading.Thread(target=stdin_reader, daemon=True)
        t.start()

    try:
        await stop_ev.wait()
    except (KeyboardInterrupt, asyncio.CancelledError):
        pass
    finally:
        await host.stop()
        host.cleanup()
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Cross-platform stdlib Darpan v1 fake host")
    ap.add_argument("--port", type=int, default=47491)
    ap.add_argument("--password", default=os.environ.get("FAKEHOST_PASSWORD", "darpan-test"))
    ap.add_argument("--name", default="fakehost")
    ap.add_argument("--fixture", default=str(DEFAULT_FIXTURE))
    ap.add_argument("--fs-root", default=None)
    ap.add_argument("--max-sessions", type=int, default=4)
    ap.add_argument("--no-stdin", action="store_true")
    ap.add_argument("--self-check", action="store_true", help="run built-in protocol self-test and exit")
    args = ap.parse_args()
    if args.self_check:
        return asyncio.run(run_self_check())
    return asyncio.run(run_server(args))


if __name__ == "__main__":
    raise SystemExit(main())
