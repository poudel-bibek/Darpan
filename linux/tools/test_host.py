#!/usr/bin/env python3
"""End-to-end test of the host against an isolated Xvfb display. Never touches the real
desktop. Starts: Xvfb, a probe window (logs input + repaints on key press), the host
daemon with throw-away XDG dirs; then speaks PROTOCOL.md as a client and checks results.

    python3 tools/test_host.py [--display :99] [--port 47490]
"""
import argparse
import asyncio
import base64
import ctypes
import ctypes.util
import hashlib
import hmac
import json
import os
import pwd
import re
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# Stand-ins for the tools a fit uses, all logging to one file so the order shows: nvidia-settings answers the
# MetaMode query as an NVIDIA driver would, gsettings keeps GNOME's scale in a file, xrandr is the real one but
# reports the desktop as big as the last MetaMode made it (until a mode change), as on NVIDIA.
FAKE_NVIDIA_SETTINGS = r'''#!/usr/bin/env python3
import os, re, sys
if "-q" in sys.argv:
    print("id=50, switchable=yes, source=RandR :: DPY-1: 1920x1080_60 @1920x1080 +0+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0}")
else:
    open(os.environ["DARPAN_FAKE_TOOL_LOG"], "a").write("nvidia-settings " + " ".join(sys.argv[1:]) + "\n")
    if "ViewPortIn=1234x" in " ".join(sys.argv):     # a size the driver refuses
        sys.exit("ERROR: Error assigning value")
    m = re.search(r"ViewPortIn=(\d+)x(\d+)", " ".join(sys.argv))
    if m:
        open(os.environ["DARPAN_FAKE_TOOL_LOG"] + ".screen", "w").write("%s x %s" % m.groups())
'''
FAKE_GSETTINGS = r'''#!/usr/bin/env python3
import os, sys
log = os.environ["DARPAN_FAKE_TOOL_LOG"]
if sys.argv[1] == "get":
    print("uint32 " + (open(log + ".scale").read() if os.path.exists(log + ".scale") else "0"))
else:
    open(log + ".scale", "w").write(sys.argv[-1])
    open(log, "a").write("gsettings " + " ".join(sys.argv[1:]) + "\n")
'''
FAKE_XRANDR = r'''#!/bin/sh
case "$*" in
--query*|--verbose*) if [ -f "$DARPAN_FAKE_TOOL_LOG.screen" ]; then
    REAL_XRANDR "$@" | sed "1s/current [0-9]* x [0-9]*/current $(cat "$DARPAN_FAKE_TOOL_LOG.screen")/"; exit
  fi ;;
*) echo "xrandr $*" >> "$DARPAN_FAKE_TOOL_LOG"; rm -f "$DARPAN_FAKE_TOOL_LOG.screen" ;;
esac
exec REAL_XRANDR "$@"
'''
FAKE_PW_RECORD = r'''#!/usr/bin/env python3
# Stand-in for pw-record in tests: writes a WAV header, then paced 48 kHz stereo s16 PCM on stdout:
# 1 s of a 1 kHz tone, 0.3 s of digital silence, repeated. Logs its arguments and when it's started.
import math, os, struct, sys, time
with open(os.environ["DARPAN_FAKE_PW_LOG"], "a") as f:
    f.write("START " + " ".join(sys.argv[1:]) + "\n")
if os.path.exists(os.environ["DARPAN_FAKE_PW_LOG"] + ".fail"):   # PipeWire broken
    sys.exit(1)
out = sys.stdout.buffer
out.write(b"RIFF" + struct.pack("<I", 0xFFFFFFFF) + b"WAVEfmt " + struct.pack("<IHHIIHH", 16, 1, 2, 48000, 48000 * 4, 4, 16)
          + b"data" + struct.pack("<I", 0xFFFFFFFF))
tone = b"".join(struct.pack("<hh", v, v) for v in (int(9000 * math.sin(2 * math.pi * 1000 * i / 48000)) for i in range(480)))
t0, n = time.monotonic(), 0
while True:
    k = n % 130                                  # 130 chunks of 10 ms: 100 tone, then 30 silent
    out.write(tone if k < 100 else bytes(len(tone)))
    out.flush()
    n += 1
    time.sleep(max(0.0, t0 + n * 0.01 - time.monotonic()))
'''

PROBE_APP = r'''
import ctypes, sys, time
x = ctypes.CDLL("libX11.so.6")
x.XOpenDisplay.restype = ctypes.c_void_p; x.XOpenDisplay.argtypes = [ctypes.c_char_p]
d = x.XOpenDisplay(None)
x.XDefaultScreen.argtypes = [ctypes.c_void_p]; s = x.XDefaultScreen(d)
x.XRootWindow.restype = ctypes.c_ulong; x.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
x.XCreateSimpleWindow.restype = ctypes.c_ulong
x.XCreateSimpleWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int]*2 + [ctypes.c_uint]*3 + [ctypes.c_ulong]*2
W, H = int(sys.argv[1]), int(sys.argv[2])
win = x.XCreateSimpleWindow(d, x.XRootWindow(d, s), 0, 0, W, H, 0, 0, 0x202020)
x.XSelectInput.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_long]
x.XSelectInput(d, win, (1<<0)|(1<<1)|(1<<2)|(1<<3)|(1<<6)|(1<<15)|(1<<17))
x.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]; x.XMapWindow(d, win)
print("WIN %d" % win, flush=True)
x.XDefaultGC.restype = ctypes.c_void_p; x.XDefaultGC.argtypes = [ctypes.c_void_p, ctypes.c_int]
gc = x.XDefaultGC(d, s)
x.XSetForeground.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_ulong]
x.XFillRectangle.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint]
x.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
x.XFlush.argtypes = [ctypes.c_void_p]
x.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
x.XLookupKeysym.restype = ctypes.c_ulong; x.XLookupKeysym.argtypes = [ctypes.c_void_p, ctypes.c_int]
x.XLookupString.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p]
x.XRefreshKeyboardMapping.argtypes = [ctypes.c_void_p]
# Colour bars for the colour-accuracy check (left half), a key-press flash area (right half)
BARS = [0xff0000, 0x00ff00, 0x0000ff, 0xffffff, 0x808080, 0x300a24, 0xffff00, 0x00ffff]
def paint(flash):
    bw = (W // 2) // len(BARS)
    for i, c in enumerate(BARS):
        x.XSetForeground(d, gc, c); x.XFillRectangle(d, win, gc, i * bw, 0, bw, H)
    x.XSetForeground(d, gc, flash); x.XFillRectangle(d, win, gc, W // 2, 0, W - W // 2, H)
    x.XFlush(d)
ev = (ctypes.c_long * 24)()
colors = [0x202020, 0xe0e0e0]; n = 0
while True:
    x.XNextEvent(d, ev)
    t = ev[0] & 0x7f
    if t == 12:   # Expose
        paint(colors[n % 2])
    elif t == 19:  # MapNotify
        x.XSetInputFocus(d, win, 1, 0); x.XFlush(d)
    elif t == 2:   # KeyPress
        buf = ctypes.create_string_buffer(16)
        k = x.XLookupString(ctypes.byref(ev), buf, 16, None, None)
        kc = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_uint * 22)).contents[21]
        n += 1; paint(colors[n % 2])
        st = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_uint * 22)).contents[20]
        print("KEY press keycode=%d state=%d text=%r" % (kc, st, buf.raw[:k].decode("latin-1")), flush=True)
    elif t == 3:
        kc = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_uint * 22)).contents[21]
        print("KEY release keycode=%d" % kc, flush=True)
    elif t in (4, 5):
        b = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_uint * 22)).contents[21]
        print("BUTTON %s %d" % ("press" if t == 4 else "release", b), flush=True)
    elif t == 34:  # MappingNotify: refresh the keymap, as every real toolkit does
        x.XRefreshKeyboardMapping(ctypes.byref(ev))
    elif t == 6:
        xy = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_int * 24)).contents
        print("MOTION %d %d" % (xy[16], xy[17]), flush=True)
'''


class WS:
    """Minimal WebSocket client (masking, text/binary)."""

    def __init__(self, r, w):
        self.r, self.w = r, w
        self.answer_pings = True     # False: a peer whose TCP is alive but whose app is gone

    @classmethod
    async def connect(cls, host, port, path="/ws"):
        r, w = await asyncio.open_connection(host, port)
        key = base64.b64encode(os.urandom(16)).decode()
        w.write(("GET %s HTTP/1.1\r\nHost: %s:%d\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                 "Sec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\n\r\n" % (path, host, port, key)).encode())
        head = await r.readuntil(b"\r\n\r\n")
        assert head.startswith(b"HTTP/1.1 101"), head
        return cls(r, w)

    def send(self, obj=None, binary=None):
        data, op = (binary, 2) if binary is not None else (json.dumps(obj).encode(), 1)
        self.frame(op, data)

    def frame(self, op, data):
        self.w.write(self.encode(op, data))

    def send_together(self, *objs):
        """Several text messages in one write: the host reads them all without pausing in between."""
        self.w.write(b"".join(self.encode(1, json.dumps(o).encode()) for o in objs))

    @staticmethod
    def encode(op, data):
        mask = os.urandom(4)
        n = len(data)
        hdr = bytes([0x80 | op]) + (bytes([0x80 | n]) if n < 126 else (bytes([0xFE]) + struct.pack(">H", n) if n < 65536 else bytes([0xFF]) + struct.pack(">Q", n)))
        m = int.from_bytes((mask * (n // 4 + 1))[:n], "little")
        payload = (int.from_bytes(data, "little") ^ m).to_bytes(n, "little") if n else b""
        return hdr + mask + payload

    async def recv(self):
        while True:
            b0, b1 = await self.r.readexactly(2)
            n = b1 & 0x7F
            if n == 126:
                n = struct.unpack(">H", await self.r.readexactly(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", await self.r.readexactly(8))[0]
            data = await self.r.readexactly(n)
            op = b0 & 0x0F
            if op == 9:              # ping
                if self.answer_pings:
                    self.frame(10, data)
                continue
            if op != 10:             # pong: nothing to do
                break
        if op == 8:
            return ("close", struct.unpack(">H", data[:2])[0] if len(data) >= 2 else None)
        if op == 1:
            return ("text", json.loads(data))
        return ("binary", data)


async def http(port, method, target, headers=None, body=b""):
    """One request on its own connection: (status, lower-cased headers, body)."""
    r, w = await asyncio.open_connection("127.0.0.1", port)
    h = {"Host": "127.0.0.1:%d" % port, "Connection": "close"}
    if body or method in ("PUT", "POST"):
        h["Content-Length"] = str(len(body))
    h.update(headers or {})
    w.write(("%s %s HTTP/1.1\r\n%s\r\n" % (method, target, "".join("%s: %s\r\n" % kv for kv in h.items()))).encode() + body)
    head = await asyncio.wait_for(r.readuntil(b"\r\n\r\n"), 10)
    lines = head.decode("latin-1").split("\r\n")
    hdrs = {k.strip().lower(): v.strip() for k, _, v in (l.partition(":") for l in lines[1:] if l)}
    data = b"" if method == "HEAD" else await asyncio.wait_for(r.read(), 10)
    w.close()
    return int(lines[0].split()[1]), hdrs, data


async def fs_checks(port, tmp, pw, ok, caps):
    """PROTOCOL.md §7.1: every endpoint and every error code."""
    from urllib.parse import quote
    ok("ok.caps offers fs", "fs" in caps, str(caps))
    c = await WS.connect("127.0.0.1", port)
    _, h = await c.recv()
    c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py fs"})
    while (await c.recv())[1].get("t") != "ok":
        pass
    c.send({"t": "fs"})
    m = {}
    while m.get("t") != "fs":
        kind, m = await asyncio.wait_for(c.recv(), 5)
        m = m if kind == "text" else {}
    tok = m.get("token", "")
    ok("fs token", len(tok) >= 43 and m.get("home") == tmp and m.get("inbox") == os.path.join(tmp, "Desktop"),
       "home %s, inbox …%s" % (m.get("home") == tmp, m.get("inbox", "")[-8:]))
    A = {"Authorization": "Bearer " + tok}
    base = os.path.join(tmp, "fs-tree")
    os.makedirs(os.path.join(base, "sub", "deeper"))
    with open(os.path.join(base, "a.txt"), "wb") as f:
        f.write(b"hello world\n")
    with open(os.path.join(base, "sub", "b.bin"), "wb") as f:
        f.write(bytes(100))
    open(os.path.join(base, "sub", "deeper", "c.txt"), "w").close()
    os.symlink("sub", os.path.join(base, "link"))
    os.mkfifo(os.path.join(base, "pipe"))
    os.close(os.open(os.fsencode(base) + b"/bad\xff.txt", os.O_CREAT | os.O_WRONLY, 0o644))
    with open(os.path.join(base, "big.bin"), "wb") as f:
        f.truncate(256 << 20)                               # sparse: no disk used
    Q = lambda p: quote(p, safe="")
    J = lambda b: json.loads(b or b"{}")

    st, hd, b = await http(port, "GET", "/fs/list?path=" + Q(base))
    ok("fs: no token → 401", st == 401 and J(b).get("e") == "token" and "bearer" in hd.get("www-authenticate", "").lower(), st)
    wrong = ("y" if tok[0] == "x" else "x") + tok[1:]      # (1 token in 64 starts with x)
    st, _, b = await http(port, "GET", "/fs/list?path=" + Q(base), {"Authorization": "Bearer " + wrong})
    ok("fs: wrong token → 401", st == 401, st)

    st, _, b = await http(port, "GET", "/fs/list?path=" + Q(base), A)
    ents = {e["name"]: e for e in J(b).get("entries", [])}
    order = [e["name"] for e in J(b).get("entries", [])]
    ok("fs list", st == 200 and set(ents) == {"sub", "link", "a.txt", "pipe", "big.bin"}
       and ents["sub"]["type"] == "d" and not ents["sub"]["link"] and ents["link"]["type"] == "d" and ents["link"]["link"]
       and ents["a.txt"]["type"] == "f" and ents["a.txt"]["size"] == 12 and ents["pipe"]["type"] == "o"
       and order[:2] == ["link", "sub"] and J(b).get("more") is False, "%s %s" % (st, order))
    st, _, b = await http(port, "GET", "/fs/list?deep=1&path=" + Q(base), A)
    names = [e["name"] for e in J(b).get("entries", [])]
    ok("fs deep list", st == 200 and {"sub/b.bin", "sub/deeper", "sub/deeper/c.txt", "link"} <= set(names)
       and not any(n.startswith("link/") for n in names) and names.index("sub") < names.index("sub/b.bin")
       and names.index("sub/deeper") < names.index("sub/deeper/c.txt"), str(names)[:90])
    codes = []
    for target in ("/fs/list?path=" + Q("fs-tree"), "/fs/list?path=" + Q(base + "/missing"),
                   "/fs/list?path=" + Q(base + "/a.txt"), "/fs/nope?path=" + Q(base)):
        st, _, b = await http(port, "GET", target, A)
        codes.append((st, J(b).get("e")))
    ok("fs: relative, missing, not a dir, unknown", codes == [(400, "invalid"), (404, "notfound"), (409, "notdir"),
                                                          (404, "notfound")], str(codes))

    a = os.path.join(base, "a.txt")
    st, hd, b = await http(port, "GET", "/fs/file?path=" + Q(a), A)
    etag = hd.get("etag", "")
    ok("fs get", st == 200 and b == b"hello world\n" and etag.startswith('"') and hd.get("accept-ranges") == "bytes"
       and "GMT" in hd.get("last-modified", ""), "%s %r" % (st, b[:20]))
    st, hd, b = await http(port, "HEAD", "/fs/file?path=" + Q(a), A)
    ok("fs head", st == 200 and hd.get("content-length") == "12" and b == b"", st)
    got = []
    for rng, extra in (("bytes=6-", {}), ("bytes=0-4", {}), ("bytes=6-", {"If-Range": etag}),
                       ("bytes=6-", {"If-Range": '"stale"'})):
        st, hd, b = await http(port, "GET", "/fs/file?path=" + Q(a), dict(A, Range=rng, **extra))
        got.append((st, b, hd.get("content-range")))
    ok("fs range + If-Range", got == [(206, b"world\n", "bytes 6-11/12"), (206, b"hello", "bytes 0-4/12"),
                                      (206, b"world\n", "bytes 6-11/12"), (200, b"hello world\n", None)], str(got))
    st, hd, b = await http(port, "GET", "/fs/file?path=" + Q(a), dict(A, Range="bytes=50-"))
    ok("fs: range past the end → 416", st == 416 and J(b).get("e") == "range" and hd.get("content-range") == "bytes */12", st)
    t0 = time.monotonic()
    st1, _, b1 = await http(port, "GET", "/fs/file?path=" + Q(base + "/sub"), A)
    st2, _, b2 = await http(port, "GET", "/fs/file?path=" + Q(base + "/pipe"), A)
    ok("fs: directory, pipe refused", (st1, J(b1).get("e"), st2, J(b2).get("e")) == (409, "isdir", 409, "notfile")
       and time.monotonic() - t0 < 2, "%s %s in %.1f s" % (J(b1), J(b2), time.monotonic() - t0))

    up = os.path.join(base, "up.txt")
    res = []
    for mode, body in (("fail", b"abc"), ("fail", b"no"), ("replace", b"xyz"), ("rename", b"123")):
        st, _, b = await http(port, "PUT", "/fs/file?exists=%s&path=%s" % (mode, Q(up)), A, body)
        res.append((st, J(b).get("path") or J(b).get("e")))
    ok("fs put: fail, exists, replace, rename", res == [(201, up), (409, "exists"), (201, up),
                                                       (201, os.path.join(base, "up (1).txt"))]
       and open(up, "rb").read() == b"xyz" and open(os.path.join(base, "up (1).txt"), "rb").read() == b"123", str(res))
    res = []
    for target in ("/fs/file?path=" + Q(base + "/nodir/x.txt"), "/fs/file?exists=maybe&path=" + Q(up),
                   "/fs/file?exists=replace&path=" + Q(base + "/sub")):
        st, _, b = await http(port, "PUT", target, A, b"data")
        res.append((st, J(b).get("e")))
    ok("fs put: no parent, bad mode, onto a dir", res == [(404, "notfound"), (400, "invalid"), (409, "isdir")], str(res))
    r, w = await asyncio.open_connection("127.0.0.1", port)       # an upload cut off halfway leaves nothing
    w.write(("PUT /fs/file?path=%s HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nAuthorization: Bearer %s\r\nContent-Length: 1000000\r\n\r\n"
             % (Q(base + "/cut.bin"), port, tok)).encode() + bytes(300000))
    await w.drain()
    await asyncio.sleep(0.3)
    w.transport.abort()
    await asyncio.sleep(0.5)
    parts = [f for f in os.listdir(base) if f.startswith(".darpan-upload-")]
    ok("fs put: aborted upload leaves nothing", not parts and not os.path.exists(base + "/cut.bin"), str(parts))
    # a PUT without Content-Length is refused: an empty file must never replace the target
    r, w = await asyncio.open_connection("127.0.0.1", port)
    w.write(("PUT /fs/file?exists=replace&path=%s HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nAuthorization: Bearer %s\r\n"
             "Connection: close\r\n\r\n" % (Q(up), port, tok)).encode())
    answer = await asyncio.wait_for(r.read(), 10)
    w.close()
    ok("fs put: no Content-Length refused", answer.startswith(b"HTTP/1.1 411") and open(up, "rb").read() == b"xyz",
       answer[:30].decode("latin-1"))
    # refused before its body is read: a big upload still gets its answer, not a reset
    r, w = await asyncio.open_connection("127.0.0.1", port)
    w.write(("PUT /fs/file?exists=fail&path=%s HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nAuthorization: Bearer %s\r\n"
             "Content-Length: %d\r\nConnection: close\r\n\r\n" % (Q(up), port, tok, 4 << 20)).encode())

    async def pour():
        try:
            for _ in range(64):
                w.write(bytes(64 << 10))
                await w.drain()
        except ConnectionError:
            pass
    pouring = asyncio.ensure_future(pour())
    try:
        answer = await asyncio.wait_for(r.read(), 10)
    except ConnectionError as e:
        answer = repr(e).encode()
    pouring.cancel()
    w.close()
    ok("fs put: refused big upload still answered", answer.startswith(b"HTTP/1.1 409"), answer[:30].decode("latin-1", "replace"))

    res = []
    for p in (base + "/newdir", base + "/newdir", base + "/nodir/newdir"):
        st, _, b = await http(port, "POST", "/fs/mkdir?path=" + Q(p), A)
        res.append((st, J(b).get("path") or J(b).get("e")))
    ok("fs mkdir", res == [(201, base + "/newdir"), (409, "exists"), (404, "notfound")] and os.path.isdir(base + "/newdir"),
       str(res))

    st, _, b = await http(port, "POST", "/fs/ticket?path=" + Q(a), A)
    ticket = J(b).get("ticket", "")
    st1, hd1, b1 = await http(port, "GET", "/fs/file?ticket=" + Q(ticket))
    st2, _, b2 = await http(port, "GET", "/fs/file?ticket=" + Q(ticket))
    st3, _, b3 = await http(port, "POST", "/fs/ticket?path=" + Q(base + "/sub"), A)
    ok("fs ticket: once, as an attachment", st == 200 and st1 == 200 and b1 == b"hello world\n"
       and hd1.get("content-disposition", "").startswith("attachment")
       and "filename*=UTF-8''a.txt" in hd1.get("content-disposition", "")
       and st2 == 401 and (st3, J(b3).get("e")) == (409, "isdir"), "%s %s %s %s" % (st, st1, st2, st3))

    st1, _, b1 = await http(port, "GET", "/fs/list?path=" + Q(base), dict(A, Origin="https://evil.example"))
    st2, _, _ = await http(port, "GET", "/fs/list?path=" + Q(base), dict(A, Origin="http://127.0.0.1:%d" % port))
    ok("fs: foreign origin refused", (st1, J(b1).get("e"), st2) == (403, "denied", 200), "%s %s" % (st1, st2))

    async def stuck_download():
        """A download the client doesn't read: the host stays busy sending it."""
        r, w = await asyncio.open_connection("127.0.0.1", port)
        w.write(("GET /fs/file?path=%s HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nAuthorization: Bearer %s\r\n\r\n"
                 % (Q(base + "/big.bin"), port, tok)).encode())
        await r.readuntil(b"\r\n\r\n")
        return r, w
    stuck = [await stuck_download() for _ in range(4)]
    await asyncio.sleep(0.3)
    st1, _, b1 = await http(port, "GET", "/fs/list?path=" + Q(base), A)
    for _, w in stuck:
        w.transport.abort()
    await asyncio.sleep(0.5)
    st2, _, _ = await http(port, "GET", "/fs/list?path=" + Q(base), A)
    ok("fs: a 5th request at once → 429", (st1, J(b1).get("e"), st2) == (429, "busy", 200), "%s then %s" % (st1, st2))

    r, w = await stuck_download()                                  # the session ends: its transfer stops
    c.w.close()
    got, t0 = 0, time.monotonic()
    try:
        while time.monotonic() - t0 < 5:
            chunk = await asyncio.wait_for(r.read(1 << 20), 5)
            if not chunk:
                break
            got += len(chunk)
            await asyncio.sleep(0.05)                               # slower than the host sends
    except (ConnectionError, asyncio.TimeoutError):
        pass
    w.close()
    st, _, _ = await http(port, "GET", "/fs/list?path=" + Q(base), A)
    ok("fs: session end stops transfers and the token", got < (256 << 20) and st == 401,
       "%d MiB of 256 read, then %s" % (got >> 20, st))


def proof_for(password, hello):
    salt = base64.b64decode(hello["kdf"]["salt"])
    key = hashlib.pbkdf2_hmac("sha256", password.encode(), salt, hello["kdf"]["iter"], 32)
    return base64.b64encode(hmac.new(key, b"darpan-auth-v1" + base64.b64decode(hello["nonce"]), hashlib.sha256).digest()).decode()


def decode_frames(frames, png_path):
    import gi
    gi.require_version("Gst", "1.0")
    from gi.repository import Gst
    Gst.init(None)
    p = Gst.parse_launch("appsrc name=src format=time caps=video/x-h264,stream-format=byte-stream,alignment=au "
                         "! avdec_h264 ! videoconvert ! video/x-raw,format=RGB ! appsink name=sink sync=false")
    src, sink = p.get_by_name("src"), p.get_by_name("sink")
    p.set_state(Gst.State.PLAYING)
    for i, au in enumerate(frames):
        b = Gst.Buffer.new_wrapped(au)
        b.pts = i * 16_666_667
        src.emit("push-buffer", b)
    src.emit("end-of-stream")
    last = None
    while True:
        s = sink.emit("try-pull-sample", 3 * Gst.SECOND)
        if s is None:
            break
        last = s
    p.set_state(Gst.State.NULL)
    caps = last.get_caps().get_structure(0)
    w, h = caps.get_value("width"), caps.get_value("height")
    ok, mi = last.get_buffer().map(Gst.MapFlags.READ)
    from PIL import Image
    img = Image.frombytes("RGB", (w, h), bytes(mi.data))
    img.save(png_path)
    return img


async def run(args, tmp, probe_log):
    results = []

    def ok(name, cond, detail=""):
        results.append((name, bool(cond)))
        print("  %s %-34s %s" % ("PASS" if cond else "FAIL", name, detail), flush=True)

    pw = open(os.path.join(tmp, "config", "darpan", "password.txt")).read().strip()

    async def pump(ws, seconds, want=None):
        """Read for `seconds`, acking every frame. Returns (frames, first text msg of type `want`)."""
        n, found = 0, None
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            try:
                kind, m = await asyncio.wait_for(ws.recv(), max(0.01, end - time.monotonic()))
            except asyncio.TimeoutError:
                break
            if kind == "binary":
                n += 1
                _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
                ws.send({"t": "ack", "id": sid, "n": seq})
            elif kind == "text" and want and m.get("t") == want and found is None:
                found = m
                if want != "*":
                    break
        return n, found

    # wrong password must be denied
    ws = await WS.connect("127.0.0.1", args.port)
    kind, hello = await ws.recv()
    ws.send({"t": "auth", "proof": proof_for("wrong-password", hello), "client": "test"})
    kind, m = await ws.recv()
    ok("wrong password denied", kind == "text" and m.get("t") == "denied" and m.get("reason") == "password", str(m))

    ws = await WS.connect("127.0.0.1", args.port)
    kind, hello = await ws.recv()
    ok("hello", hello.get("t") == "hello" and hello["kdf"]["iter"] >= 100000)
    ws.send({"t": "auth", "proof": proof_for(pw, hello), "client": "test_host.py"})
    msgs = {}
    t_start = None
    frames, keyframes, sizes, arrivals = [], 0, [], []
    stream = None
    seen_cursor = False
    pong = None
    end = time.monotonic() + 3
    while time.monotonic() < end:
        try:
            kind, m = await asyncio.wait_for(ws.recv(), 0.5)
        except asyncio.TimeoutError:
            continue
        if kind == "text":
            msgs.setdefault(m["t"], m)
            if m["t"] == "ok":
                ok("authenticated", True, "screen %sx%s enc=%s" % (m["screen"]["w"], m["screen"]["h"], m.get("enc")))
                t_start = time.monotonic()
                ws.send({"t": "start", "codec": "h264", "fps": 60, "bitrate": 0})
                ws.send({"t": "ping", "c": time.time() * 1000})
            elif m["t"] == "stream":
                stream = m
            elif m["t"] == "cur":
                seen_cursor = True
            elif m["t"] == "pong":
                pong = m
        elif kind == "binary":
            kind_b, flags, sid, seq, ts = struct.unpack(">BBHIQ", m[:16])
            if not frames:
                ok("first frame latency", True, "%.0f ms from start (incl. encoder init)" % ((time.monotonic() - t_start) * 1000))
            frames.append(m[16:])
            keyframes += flags & 1
            sizes.append(len(m) - 16)
            ws.send({"t": "ack", "id": sid, "n": seq})
            if len(frames) >= 3:
                break
    ok("stream announced", stream and stream["w"] > 0, str(stream))
    ok("first frame is key frame", frames and frames and keyframes >= 1, "sizes %s" % sizes[:5])
    ok("pong", pong is not None)
    ok("modes (xrandr)", "modes" in msgs, str(msgs.get("modes", ""))[:80])
    ok("clipboard snapshot always sent", msgs.get("clip", {}).get("text") == "", repr(msgs.get("clip")))

    # decode + colour accuracy on the bars
    img = decode_frames(frames, os.path.join(tmp, "frame.png"))
    W, H = img.size
    bars = [0xff0000, 0x00ff00, 0x0000ff, 0xffffff, 0x808080, 0x300a24, 0xffff00, 0x00ffff]
    bw = (args.probe_w // 2) // len(bars)
    worst = 0
    for i, c in enumerate(bars):
        want = ((c >> 16) & 255, (c >> 8) & 255, c & 255)
        got = img.getpixel((i * bw + bw // 2, H // 2))
        worst = max(worst, max(abs(a - b) for a, b in zip(want, got)))
    ok("colour accuracy", worst <= 6, "worst channel error %d/255 (saved %s)" % (worst, os.path.join(tmp, "frame.png")))

    # input: move, click, keys → probe app log
    def log_lines():
        with open(probe_log) as f:
            return f.read().splitlines()

    ws.send({"t": "mm", "x": 100, "y": 120})
    ws.send({"t": "mb", "b": 0, "d": True})
    ws.send({"t": "mb", "b": 0, "d": False})
    ws.send({"t": "wh", "dx": 0, "dy": 240})
    await pump(ws, 0.3)
    lines = log_lines()
    ok("pointer motion", any(l == "MOTION 100 120" for l in lines), [l for l in lines if l.startswith("MOTION")][-1:])
    ok("left click", "BUTTON press 1" in lines and "BUTTON release 1" in lines)
    ok("wheel 2 notches down", lines.count("BUTTON press 5") == 2)

    # key-to-frame latency: every key press repaints half the window
    lat = []
    for i in range(10):
        # drain anything pending
        while True:
            try:
                kind, m = await asyncio.wait_for(ws.recv(), 0.05)
                if kind == "binary":
                    _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
                    ws.send({"t": "ack", "id": sid, "n": seq})
            except asyncio.TimeoutError:
                break
        t0 = time.monotonic()
        ws.send({"t": "key", "c": "KeyA", "d": True})
        while True:
            kind, m = await asyncio.wait_for(ws.recv(), 2)
            if kind == "binary":
                _, flags, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
                ws.send({"t": "ack", "id": sid, "n": seq})
                if not flags & 2:
                    lat.append((time.monotonic() - t0) * 1000)
                    break
        ws.send({"t": "key", "c": "KeyA", "d": False})
        await asyncio.sleep(0.15)
    lat.sort()
    ok("key → new frame (host side)", lat and lat[len(lat) // 2] < 30,
       "median %.1f ms, min %.1f, max %.1f (inject+render+capture+encode+send)" % (lat[len(lat) // 2], lat[0], lat[-1]))
    lines = log_lines()
    ok("key text 'a'", any("text='a'" in l for l in lines))

    # shifted text through the typing path, including a non-layout character
    ws.send({"t": "txt", "s": "Hi✓"})
    await pump(ws, 0.5)
    lines = log_lines()
    typed = [l for l in lines if l.startswith("KEY press")]
    ok("txt typing", any("text='H'" in l for l in typed) and any("text='i'" in l for l in typed), typed[-4:])

    # > 8 distinct non-layout characters: every spare keycode gets reused along the way
    greek = "αβγδεζηθικλμα"
    mark = len(log_lines())
    ws.send({"t": "txt", "s": greek})
    await pump(ws, 1.0)
    typed = "".join(l.split("text=", 1)[1][1:-1].encode("latin-1").decode("utf-8", "replace")
                    for l in log_lines()[mark:] if l.startswith("KEY press") and "text=''" not in l)
    ok("typing reuses spare keycodes safely", typed == greek, repr(typed))

    # repeat: down, down, down, up  → three presses delivered
    before = sum(1 for l in log_lines() if "KEY press" in l)
    for _ in range(3):
        ws.send({"t": "key", "c": "KeyB", "d": True})
    ws.send({"t": "key", "c": "KeyB", "d": False})
    await pump(ws, 0.3)
    after = sum(1 for l in log_lines() if "KEY press" in l)
    ok("client-driven key repeat", after - before == 3, "%d presses" % (after - before))

    # clipboard client → host
    ws.send({"t": "clip", "text": "hello from test ✓"})
    await pump(ws, 0.5)
    out = subprocess.run(["xclip", "-o", "-selection", "clipboard"], env=dict(os.environ, DISPLAY=args.display),
                         capture_output=True, text=True, timeout=3).stdout
    ok("clipboard client→host", out == "hello from test ✓", repr(out))

    # paste ordering: a clip must be applied before any later message (e.g. the paste key)
    ws.send({"t": "clip", "text": "ordered paste 7"})
    ws.send({"t": "ping", "c": 1})
    _, pong2 = await pump(ws, 3, want="pong")
    out2 = subprocess.run(["xclip", "-o", "-selection", "clipboard"], env=dict(os.environ, DISPLAY=args.display),
                          capture_output=True, text=True, timeout=3).stdout
    ok("clip applied before next message", pong2 is not None and out2 == "ordered paste 7", repr(out2))

    # clipboard host → client
    subprocess.run(["xclip", "-i", "-selection", "clipboard"], input="from host 42", text=True,
                   env=dict(os.environ, DISPLAY=args.display), timeout=3)
    _, m = await pump(ws, 2, want="clip")
    got = m and m["text"]
    ok("clipboard host→client", got == "from host 42", repr(got))

    # file upload
    payload = os.urandom(700_000)
    ws.send({"t": "fput", "id": 7, "name": "../evil/../test.bin", "size": len(payload)})
    for off in range(0, len(payload), 256 * 1024):
        ws.send(binary=struct.pack(">BI", 2, 7) + payload[off:off + 256 * 1024])
    path = None
    end = time.monotonic() + 3
    while time.monotonic() < end and not path:
        kind, m = await asyncio.wait_for(ws.recv(), 2)
        if kind == "text" and m["t"] == "fdone":
            path = m["path"]
        elif kind == "binary":
            _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
            ws.send({"t": "ack", "id": sid, "n": seq})
    ok("file upload (path sanitised)", path and os.path.basename(path) == "test.bin" and open(path, "rb").read() == payload, path)

    # idle: no damage → no frames (after the quality-refresh frames of the last change, about 2 s)
    await pump(ws, 2.5)
    n, _ = await pump(ws, 1.5)
    ok("static screen sends nothing", n == 0, "%d frames in 1.5 s" % n)

    # kf twice within a second: the second is deferred, not dropped
    await pump(ws, 0.8)
    ws.send({"t": "kf"})
    await asyncio.sleep(0.2)
    ws.send({"t": "kf"})
    keys, end = 0, time.monotonic() + 2.0
    while time.monotonic() < end:
        try:
            kind, m = await asyncio.wait_for(ws.recv(), 0.3)
        except asyncio.TimeoutError:
            continue
        if kind == "binary":
            _, flags, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
            ws.send({"t": "ack", "id": sid, "n": seq})
            keys += flags & 1
    ok("key-frame requests coalesce, never drop", keys >= 2, "%d key frames" % keys)

    # a long non-ASCII name (> 255 bytes) must save cleanly and leave no temp file behind
    long_name = "日本語のファイル" * 20 + ".txt"
    ws.send({"t": "fput", "id": 9, "name": long_name, "size": 5})
    ws.send(binary=struct.pack(">BI", 2, 9) + b"hello")
    _, done = await pump(ws, 3, want="fdone")
    dl = os.path.join(tmp, "Desktop")
    leftovers = [f for f in os.listdir(dl) if f.endswith(".part")]
    ok("long non-ASCII upload name", done and os.path.exists(done["path"]) and not leftovers
       and len(os.path.basename(done["path"]).encode()) <= 255, (done or {}).get("path", "")[-40:])

    # dropped files land on the desktop itself, wherever user-dirs.dirs puts it
    dirs = os.path.join(tmp, "config", "user-dirs.dirs")
    with open(dirs, "w") as f:
        f.write('XDG_DESKTOP_DIR="$HOME/Bureau"\n')
    ws.send({"t": "fput", "id": 12, "name": "note.txt", "size": 2})
    ws.send(binary=struct.pack(">BI", 2, 12) + b"hi")
    _, done = await pump(ws, 3, want="fdone")
    os.remove(dirs)
    ok("upload lands on the XDG desktop", done and done.get("path") == os.path.join(tmp, "Bureau", "note.txt"),
       (done or {}).get("path", "")[-40:])

    # uploads: far past the un-acked window is refused (memory stays bounded), and an upload
    # aborted the moment it starts leaves no partial file (its writer never ran)
    ws.send({"t": "fput", "id": 10, "name": "flood.bin", "size": 4 << 20})
    ws.send(binary=struct.pack(">BI", 2, 10) + bytes(3 << 20))
    _, err = await pump(ws, 3, want="ferr")
    ok("upload past the window refused", err and err.get("id") == 10 and "flow control" in err.get("e", ""), str(err)[:70])
    ws.send_together({"t": "fput", "id": 11, "name": "gone.bin", "size": 1000}, {"t": "fabort", "id": 11})
    await pump(ws, 0.8)
    leftovers = [f for f in os.listdir(dl) if f.endswith(".part")]
    ok("fput + immediate fabort: no partial file", not leftovers and not os.path.exists(os.path.join(dl, "gone.bin")),
       str(leftovers))

    await fs_checks(args.port, tmp, pw, ok, msgs["ok"]["caps"])

    def capture_pids():
        r = subprocess.run(["pgrep", "-f", "darpan-capture .*--display %s" % args.display], capture_output=True, text=True)
        return [int(p) for p in r.stdout.split()]

    ws.send({"t": "stop"})
    await pump(ws, 0.5)
    for p in capture_pids():
        os.kill(p, 9)                     # encoder dies while the viewer is hidden
    await pump(ws, 3)
    ok("paused viewer: encoder stays down", not capture_pids(), "pids %s" % capture_pids())
    ws.send({"t": "start", "codec": "h264", "fps": 60, "bitrate": 0})
    got_stream, frames2 = None, 0
    end = time.monotonic() + 4
    while time.monotonic() < end and not frames2:
        try:
            kind, m = await asyncio.wait_for(ws.recv(), 0.5)
        except asyncio.TimeoutError:
            continue
        if kind == "text" and m["t"] == "stream":
            got_stream = m
        elif kind == "binary":
            _, flags, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
            ws.send({"t": "ack", "id": sid, "n": seq})
            frames2 += flags & 1
    ok("start after pause brings it back", got_stream is not None and frames2 >= 1 and len(capture_pids()) == 1,
       "stream %s, key frames %d" % (got_stream and got_stream["id"], frames2))

    # start/stop/start in one burst must leave exactly one encoder
    for t in ("start", "stop", "start"):
        ws.send({"t": t, "codec": "h264", "fps": 60, "bitrate": 0})
    await pump(ws, 2.5)
    ok("start/stop/start burst: one encoder", len(capture_pids()) == 1, "pids %s" % capture_pids())

    # Origin: null (sandboxed iframe / data: URL) must be refused
    r, w = await asyncio.open_connection("127.0.0.1", args.port)
    w.write(("GET /ws HTTP/1.1\r\nHost: 127.0.0.1:%d\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
             "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOrigin: null\r\n\r\n" % args.port).encode())
    line = (await r.readline()).decode().strip()
    w.close()
    ok("Origin: null refused", " 403 " in line, line)

    # sound: token on the main socket, packets on /audio, Opus that decodes to the tone
    ok("audio in capabilities", "audio" in msgs.get("ok", {}).get("caps", []), str(msgs.get("ok", {}).get("caps")))
    ws.send({"t": "audio", "on": True})
    _, grant = await pump(ws, 2, want="audio")
    ok("audio token granted", grant and grant.get("token") and grant.get("codec") == "opus" and grant.get("frame_ms") == 10,
       str({k: v for k, v in (grant or {}).items() if k != "token"}))
    snd = await WS.connect("127.0.0.1", args.port, "/audio")
    snd.send({"t": "auth", "token": grant["token"]})
    kind, m = await snd.recv()
    ok("audio socket accepted", kind == "text" and m.get("t") == "ok", str(m))
    opus = ctypes.CDLL(ctypes.util.find_library("opus"))
    opus.opus_decoder_create.restype = ctypes.c_void_p
    opus.opus_decoder_create.argtypes = [ctypes.c_int32, ctypes.c_int, ctypes.POINTER(ctypes.c_int)]
    opus.opus_decode.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int32, ctypes.POINTER(ctypes.c_int16), ctypes.c_int, ctypes.c_int]
    dec = opus.opus_decoder_create(48000, 2, ctypes.byref(ctypes.c_int()))
    pcm = (ctypes.c_int16 * (5760 * 2))()
    pkts, samples, t_first, t_last = [], [], None, None

    async def listen(c, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            try:
                kind, data = await asyncio.wait_for(c.recv(), max(0.01, end - time.monotonic()))
            except asyncio.TimeoutError:
                break
            if kind == "binary":
                pkts.append((time.monotonic(), data))

    await asyncio.gather(listen(snd, 3.0), pump(ws, 3.0))
    heads = [struct.unpack(">BBIQ", d[:14]) for _, d in pkts]
    for _, d in pkts:
        n = opus.opus_decode(dec, d[14:], len(d) - 14, pcm, 5760, 0)
        samples.extend(pcm[0:n * 2:2])
    good = [h for h in heads if h[0] == 3]
    firsts = [i for i, h in enumerate(heads) if h[1] & 1]
    jumps = [b[2] - a[2] for a, b in zip(heads, heads[1:]) if b[2] - a[2] > 1]
    zc = sum(1 for a, b in zip(samples[4800:], samples[4801:]) if (a < 0) != (b < 0))
    tone_secs = max(1, len(samples) - 4800) / 48000
    ok("audio packets: kind 3, ~100/s", len(good) == len(pkts) and 150 <= len(pkts) <= 260, "%d packets in 3 s" % len(pkts))
    ok("audio decodes to the 1 kHz tone", abs(zc / 2 / tone_secs - 1000) < 60, "%.0f Hz" % (zc / 2 / tone_secs))
    ok("silence not sent; restart flagged", jumps and all(28 <= j <= 32 for j in jumps) and len(firsts) >= 2 and firsts[0] == 0,
       "gaps %s, first-flags at %s" % (jumps, firsts[:4]))
    started = open(os.path.join(tmp, "pw.log")).read()
    ok("pw-record: passive monitor capture", "stream.capture.sink = true" in started and "node.passive = true" in started
       and started.count("START") == 1, started.strip()[:90])
    snd2 = await WS.connect("127.0.0.1", args.port, "/audio")
    snd2.send({"t": "auth", "token": grant["token"]})
    kind, m = await snd2.recv()
    ok("audio token is single-use", kind == "close" and m == 4001, str(m))
    idle = [await WS.connect("127.0.0.1", args.port, "/audio") for _ in range(4)]   # never sign in
    extra = await WS.connect("127.0.0.1", args.port, "/audio")
    kind, m = await extra.recv()
    ok("/audio: unauthenticated sockets capped per source", kind == "close" and m == 4005, str(m))
    for c in idle + [extra]:
        c.w.close()
    # PipeWire restarting ends pw-record: the host starts a new one for the listener
    subprocess.run(["pkill", "-f", os.path.join(tmp, "bin", "pw-record")])
    pkts.clear()
    await asyncio.gather(listen(snd, 4.0), pump(ws, 4.0))
    restarted = open(os.path.join(tmp, "pw.log")).read().count("START")
    ok("capture restarts after pw-record exits", restarted == 2 and len(pkts) > 50, "%d starts, %d packets after" % (restarted, len(pkts)))
    snd.w.close()
    await asyncio.sleep(1.0)
    left = subprocess.run(["pgrep", "-f", os.path.join(tmp, "bin", "pw-record")], capture_output=True, text=True).stdout.split()
    ok("capture stops when nobody listens", not left, "pids %s" % left)
    # ⌘ shortcuts: a flagged ⌘+letter becomes Ctrl+Shift+letter in a terminal window only; ⌃ stays Ctrl
    sys.path.insert(0, args.root)
    from darpan import keymap as darpan_keymap
    kc_c, kc_a = darpan_keymap.x_keycode("KeyC"), darpan_keymap.x_keycode("KeyA")
    win_id = next(int(l.split()[1]) for l in open(probe_log) if l.startswith("WIN "))

    class XClassHint(ctypes.Structure):
        _fields_ = [("res_name", ctypes.c_char_p), ("res_class", ctypes.c_char_p)]

    xl = ctypes.CDLL("libX11.so.6")
    xl.XOpenDisplay.restype = ctypes.c_void_p
    xl.XOpenDisplay.argtypes = [ctypes.c_char_p]
    xl.XSetClassHint.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.POINTER(XClassHint)]
    xl.XFlush.argtypes = xl.XCloseDisplay.argtypes = [ctypes.c_void_p]
    xd = xl.XOpenDisplay(args.display.encode())

    def set_class(name, cls):
        xl.XSetClassHint(xd, win_id, ctypes.byref(XClassHint(name, cls)))
        xl.XFlush(xd)

    async def press_state(code, kc, ctrl, cmd):
        mark = len(open(probe_log).readlines())
        if ctrl:
            ws.send({"t": "key", "c": "ControlLeft", "d": True})
        ws.send(dict({"t": "key", "c": code, "d": True}, **({"cmd": True} if cmd else {})))
        ws.send({"t": "key", "c": code, "d": False})
        if ctrl:
            ws.send({"t": "key", "c": "ControlLeft", "d": False})
        await pump(ws, 0.4)
        return [int(l.split("state=")[1].split()[0]) for l in open(probe_log).readlines()[mark:]
                if l.startswith("KEY press keycode=%d " % kc)]

    set_class(b"probe", b"Probe")
    plain = await press_state("KeyC", kc_c, True, True)
    set_class(b"xterm", b"XTerm")
    term = await press_state("KeyC", kc_c, True, True)
    ctrl = await press_state("KeyC", kc_c, True, False)
    # two overlapping ⌘ letters in a terminal: Shift stays down until the last one is released
    mark = len(open(probe_log).readlines())
    ws.send({"t": "key", "c": "ControlLeft", "d": True})
    ws.send({"t": "key", "c": "KeyC", "d": True, "cmd": True})
    ws.send({"t": "key", "c": "KeyA", "d": True, "cmd": True})
    ws.send({"t": "key", "c": "KeyC", "d": False})
    ws.send({"t": "key", "c": "KeyA", "d": True, "cmd": True})     # a repeat of the key still held
    ws.send({"t": "key", "c": "KeyA", "d": False})
    ws.send({"t": "key", "c": "ControlLeft", "d": False})
    await pump(ws, 0.4)
    overlap = [int(l.split("state=")[1].split()[0]) for l in open(probe_log).readlines()[mark:]
               if l.startswith("KEY press keycode=%d " % kc_a)]
    after = await press_state("KeyA", kc_a, False, False)
    set_class(b"probe", b"Probe")
    # A compositor repaints the whole screen whenever anything animates: identical repaints aren't
    # sent, also right after a change, while the encoder still refines it (NVENC's two-pass rate
    # control never encodes an unchanged picture as all P_Skip). Noise, below the probe window,
    # gives it detail to refine for a long time; then the same pixels are put again and again.
    xl.XDefaultScreen.argtypes = [ctypes.c_void_p]
    xl.XRootWindow.restype = ctypes.c_ulong
    xl.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
    xl.XDefaultVisual.restype = ctypes.c_void_p
    xl.XDefaultVisual.argtypes = [ctypes.c_void_p, ctypes.c_int]
    xl.XCreateGC.restype = ctypes.c_void_p
    xl.XCreateGC.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p]
    xl.XCreateImage.restype = ctypes.c_void_p
    xl.XCreateImage.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_int,
                                ctypes.c_char_p, ctypes.c_uint, ctypes.c_uint, ctypes.c_int, ctypes.c_int]
    xl.XPutImage.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_void_p] + [ctypes.c_int] * 4 + [ctypes.c_uint] * 2
    xl.XClearArea.argtypes = [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int] * 2 + [ctypes.c_uint] * 2 + [ctypes.c_int]
    scr = xl.XDefaultScreen(xd)
    root = xl.XRootWindow(xd, scr)
    noise = os.urandom(400 * 240 * 4)
    img = xl.XCreateImage(xd, xl.XDefaultVisual(xd, scr), 24, 2, 0, noise, 400, 240, 32, 400 * 4)
    gc = xl.XCreateGC(xd, root, 0, None)

    def put_noise():
        xl.XPutImage(xd, root, gc, img, 0, 0, 1400, 780, 400, 240)
        xl.XFlush(xd)
    put_noise()
    await pump(ws, 0.2)                                     # the change itself
    changes = 0                                              # frames since that aren't refreshes
    for _ in range(60):
        put_noise()
        end = time.monotonic() + 1 / 60
        while (left := end - time.monotonic()) > 0:
            try:
                kind, m = await asyncio.wait_for(ws.recv(), left)
            except asyncio.TimeoutError:
                break
            if kind == "binary":
                _, flags, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
                ws.send({"t": "ack", "id": sid, "n": seq})
                changes += not flags & 2
    xl.XClearArea(xd, root, 1400, 780, 400, 240, 0)
    xl.XCloseDisplay(xd)
    ok("⌘C outside terminals: Ctrl+C", plain == [4], "state %s" % plain)
    ok("⌘C in a terminal: Ctrl+Shift+C", term == [5], "state %s" % term)
    ok("⌃C in a terminal stays Ctrl+C", ctrl == [4], "state %s" % ctrl)
    ok("overlapping ⌘ letters keep Shift", overlap == [5, 5], "states %s" % overlap)
    ok("no Shift left behind", after == [0], "state %s" % after)
    ok("identical repaints send nothing", changes == 0, "%d frames, besides refreshes, for 60 repaints" % changes)

    # PipeWire broken for good: after 3 quick failures the listener is closed (1011), and further
    # requests are refused for a while instead of starting pw-record again and again
    marker = os.path.join(tmp, "pw.log") + ".fail"
    open(marker, "w").close()
    ws.send({"t": "audio", "on": True})
    _, grant = await pump(ws, 2, want="audio")
    snd = await WS.connect("127.0.0.1", args.port, "/audio")
    snd.send({"t": "auth", "token": grant["token"]})
    code, end = None, time.monotonic() + 12
    while code is None and time.monotonic() < end:
        try:
            kind, m = await asyncio.wait_for(snd.recv(), max(0.01, end - time.monotonic()))
            if kind == "close":
                code = m
        except asyncio.TimeoutError:
            break
        except (asyncio.IncompleteReadError, ConnectionError):
            break
    ws.send({"t": "audio", "on": True})
    _, again = await pump(ws, 2, want="audio")
    os.unlink(marker)
    ok("broken PipeWire: listener closed, then refused", code == 1011 and again and again.get("error") == "unavailable",
       "close %s, then %s" % (code, again))

    # liveness: a peer that stops answering pings is dropped; one that answers is kept, even idle
    async def session(answer=True):
        c = await WS.connect("127.0.0.1", args.port)
        c.answer_pings = answer
        _, h = await c.recv()
        c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py"})
        while (await c.recv())[1].get("t") != "ok":
            pass
        return c

    async def gone(c, seconds):
        """True once the host closes or drops c within `seconds` (reading drains what's queued)."""
        end = time.monotonic() + seconds
        try:
            while time.monotonic() < end:
                kind, _ = await asyncio.wait_for(c.recv(), max(0.01, end - time.monotonic()))
                if kind == "close":
                    return True
        except (asyncio.IncompleteReadError, ConnectionError):
            return True
        except asyncio.TimeoutError:
            pass
        return False

    dead = await session(answer=False)
    live = await session()
    t0 = time.monotonic()
    await asyncio.gather(pump(live, 8), pump(ws, 8))   # dead reads nothing meanwhile: no pongs
    live_ok = not await gone(live, 0.2)
    ok("silent peer dropped", await gone(dead, 1), "after %.0f s; host log: %s" % (time.monotonic() - t0,
       "no reply" in open(os.path.join(tmp, "host.log")).read()))
    ok("answering idle peer kept", live_ok)

    # watchdog: a peer that answers pings but never acks gets back-off resyncs, not one every 3 s
    live.send({"t": "start", "codec": "h264", "fps": 60, "bitrate": 0})
    log_path = os.path.join(tmp, "host.log")
    before = open(log_path).read().count("ack watchdog")

    async def drain(c):                        # reads (answering pings) but never acks
        try:
            while True:
                await c.recv()
        except (asyncio.IncompleteReadError, ConnectionError):
            pass

    reader = asyncio.ensure_future(drain(live))
    end = time.monotonic() + 16
    while time.monotonic() < end:              # keep the screen changing
        ws.send({"t": "key", "c": "KeyZ", "d": True})
        ws.send({"t": "key", "c": "KeyZ", "d": False})
        await pump(ws, 0.25)
    reader.cancel()
    resyncs = open(log_path).read().count("ack watchdog") - before
    ok("watchdog backs off", 1 <= resyncs <= 2, "%d resyncs in 16 s (without back-off: 4)" % resyncs)
    frozen = [l.strip() for l in open(log_path) if "picture frozen" in l]
    ok("a freeze is logged once, with what the viewer was doing", len(frozen) == 1 and "last word from the viewer" in frozen[0],
       frozen[-1][-110:] if frozen else "no line")
    # a freeze with our own socket backed up (the network) is noted too, though there's no resync then; a pause
    # ends a freeze instead of counting the hidden time
    from darpan.session import Session as Sess
    import types
    logged, keyframes = [], []
    async def note(*a):
        logged.append(a)
    f3 = types.SimpleNamespace(sid="t", inflight={7: (time.monotonic() - 4.0, 1000)}, freeze_at=None, freezes=[],
                               wd_after=3.0, ws=types.SimpleNamespace(buffered=900 * 1024, last_rx=time.monotonic() - 4.0),
                               _task=lambda c: asyncio.ensure_future(c), cap=types.SimpleNamespace(
                                   keyframe=lambda: keyframes.append(1), pause=lambda: None), paused_at=None,
                               _credit=lambda n: None, wants=False)
    f3._log_freeze = note
    f3._end_freeze = lambda by: Sess._end_freeze(f3, by)
    Sess._watchdog(f3, time.monotonic())
    await asyncio.sleep(0)
    backed_up = f3.freeze_at is not None and logged and logged[0][3] == 900 * 1024 and not keyframes
    Sess.on_stop(f3, {})
    ok("a freeze while the link is backed up is noted; a pause ends it", backed_up and f3.freeze_at is None and
       len(f3.freezes) == 1 and 3.9 < f3.freezes[0] < 5, "%s %s %s" % (logged, keyframes, f3.freezes))
    closed = [l.strip() for l in open(log_path) if " closed after " in l]
    ok("each session ends with a summary", bool(closed) and "Mbit/s on average" in closed[-1] and "path" in closed[-1],
       closed[-1][-120:] if closed else "no line")
    live.w.close()

    # close: gives up on a peer that never takes the data (the flush never finishes)
    class StuckTransport:
        aborted = closing = False
        def is_closing(self): return self.closing
        def get_write_buffer_size(self): return 1 << 20
        def close(self): self.closing = True       # waits for a flush that never comes
        def abort(self): self.aborted = True

    class StuckWriter:
        def __init__(self, t): self.transport = t
        def writelines(self, parts): pass
        def close(self): self.transport.close()

    sys.path.insert(0, args.root)
    from darpan import web as darpan_web
    stuck = StuckTransport()
    darpan_web.WebSocket(None, StuckWriter(stuck)).close(4003, "disconnected by host")
    await asyncio.sleep(3.3)
    ok("close aborts a stuck peer", stuck.aborted, "after 3 s")

    # an NVIDIA driver update before a restart: the loaded module and the libraries differ
    from darpan import capture as darpan_capture
    nv_k, nv_l = os.path.join(tmp, "nvidia-version"), os.path.join(tmp, "libcuda.so.1")
    with open(nv_k, "w") as f:
        f.write("NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.91.07  Release Build  (b)  2026\n")
    darpan_capture.NV_KERNEL, darpan_capture.NV_LIB = nv_k, nv_l
    seen = []
    for lib in ("libcuda.so.595.91.07", "libcuda.so.600.12"):
        os.symlink(lib, nv_l)
        seen.append(darpan_capture.driver_restart_needed())
        os.remove(nv_l)
    seen.append(darpan_capture.driver_restart_needed())     # no NVIDIA libraries
    darpan_capture.NV_KERNEL = os.path.join(tmp, "no-nvidia-module")
    os.symlink("libcuda.so.600.12", nv_l)
    seen.append(darpan_capture.driver_restart_needed())     # no NVIDIA kernel module
    os.remove(nv_l)
    ok("GPU: restart note after a driver update", seen == [False, True, False, False], seen)

    # the Linux window's Update button: only for a newer version APT already knows about
    from darpan import update as darpan_update
    aptbin = os.path.join(tmp, "aptbin")
    os.makedirs(aptbin)
    with open(os.path.join(aptbin, "apt-cache"), "w") as f:
        f.write('#!/bin/sh\nprintf "darpan:\\n  Installed: %s\\n  Candidate: %s\\n" "$FAKE_HAVE" "$FAKE_NEW"\n')
    os.chmod(os.path.join(aptbin, "apt-cache"), 0o755)
    path = os.environ["PATH"]
    os.environ["PATH"] = aptbin + os.pathsep + path
    seen = []
    for have, new in (("1.4.0", "1.4.1"), ("1.4.1", "1.4.1"), ("1.4.1", "1.4.0"), ("(none)", "1.4.1")):
        os.environ.update(FAKE_HAVE=have, FAKE_NEW=new)
        seen.append(darpan_update.available())
    os.environ["PATH"] = path
    ok("update: offered only when newer", seen == ["1.4.1", None, None, None], seen)

    # at most 4 connections per source may wait unauthenticated; a 5th is told "busy"
    waiting = []
    for _ in range(4):
        c = await WS.connect("127.0.0.1", args.port)
        await c.recv()                         # hello
        waiting.append(c)
    extra = await WS.connect("127.0.0.1", args.port)
    kind, m = await extra.recv()
    ok("unauthenticated connections capped per source", kind == "text" and m.get("reason") == "busy", str(m)[:60])
    for c in waiting + [extra]:
        c.w.close()
    await asyncio.sleep(0.3)
    again = await WS.connect("127.0.0.1", args.port)
    kind, m = await again.recv()
    ok("cap frees up when they close", kind == "text" and m.get("t") == "hello", m.get("t"))
    again.w.close()

    # the rate controller: a delay spike cuts the bitrate once. A static desktop sends no frames, so no
    # acks come back: a few such seconds bring it back to where it was, no higher. Content that uses
    # the bits takes it on up to the ceiling.
    from darpan.session import RateControl
    t0 = time.monotonic()
    rc = RateControl(12000, 15000, 60)
    for i in range(8):
        rc.on_ack(t0 + 0.05 * i, 0.030, 1000)                 # the path's own RTT
    for i in range(8):
        rc.on_ack(t0 + 0.4 + 0.05 * i, 0.300, 1000)           # a Wi-Fi hiccup: RTT spikes
    rc.tick(t0 + 0.8)
    cut, now, quiet = rc.kbps, t0 + 0.8, []
    for step in range(24):                                      # 12 s of a static desktop: no frames, no acks
        now += 0.5
        rc.tick(now)
        quiet.append(rc.kbps)
    for step in range(12):                                      # then scrolling: frames use the bitrate
        now += 0.5
        for i in range(15):
            rc.on_ack(now - 0.45 + 0.03 * i, 0.031, 800)
        rc.sent = rc.kbps * 1000 // 8 * 4 // 10                 # 80 % of it, over the half-second tick
        rc.tick(now)
    ok("bitrate: one cut for a spike, back while quiet, up while used",
       cut == 8400 and min(quiet) == cut and quiet[-1] == 12000 and rc.kbps == 15000,
       "%d → %d → %d → %d" % (12000, cut, quiet[-1], rc.kbps))

    # More GPU: a warm resume on the other route restarts instead; no GPU memory for it → the lean route first
    import collections
    import types
    from darpan.session import Session
    sent, tasks = [], []
    fake = types.SimpleNamespace(
        params={"gpu": True}, hub=types.SimpleNamespace(no_vulkan=False, cfg={"fps": 60, "gpu": 0}), sid=0, paused_at=1.0,
        cap=types.SimpleNamespace(fps_=60, cuda=False), errors=collections.deque(), x264_until=0.0, x264_backoff=60.0,
        ws=types.SimpleNamespace(closed=False, send_json=sent.append), _resume=lambda: tasks.append("resume"),
        _full_colour=lambda: False, short=set(), recheck_at=0.0, recheck_s=30.0, came_back=set(), told=set(),
        _task=lambda c: (c.close(), tasks.append("restart")), _start_capture=lambda restart=False: asyncio.sleep(0),
        wants=True)
    fake._fall_back_to_x264 = lambda why: Session._fall_back_to_x264(fake, why)
    fake._cuda = lambda: Session._cuda(fake)
    fake._short_of_memory = lambda what: Session._short_of_memory(fake, what)
    fake._tell = lambda what, text: Session._tell(fake, what, text)
    Session.on_start(fake, {"fps": 60, "gpu": "full"})
    Session.on_start(fake, {"fps": 60, "gpu": "lean"})
    ok("warm resume only on the same route", tasks == ["restart", "resume"], tasks)
    import darpan.capture as capture_mod
    real_free = capture_mod.gpu_free_mib
    free_mib = [100]                                                # a GPU full of training
    capture_mod.gpu_free_mib = lambda index=0: free_mib[0]
    fake.params, fake.paused_at, tasks[:] = {"gpu": True}, None, []
    Session._cap_exit(fake, "no-nvenc")
    lean = fake.short == {"gpu"} and fake.params["gpu"] and not fake.x264_until and sent and sent[-1]["t"] == "notice"
    Session._cap_exit(fake, "no-nvenc")
    ok("more GPU out of memory: lean first, then software", lean and fake.short == {"gpu", "nvenc"} and
       fake.x264_until > 0 and tasks == ["restart"] * 2, "%s %s" % (sent, tasks))

    # the memory comes back in steps: room for the standard encoder first (without the software back-off), More GPU later
    free_mib[0], tasks[:] = 300, []
    Session._recheck_gpu(fake, 100.0)
    partial = fake.short == {"gpu"} and fake.x264_until == 0.0 and tasks == ["restart"] and not fake._cuda()
    tasks[:] = []
    Session._recheck_gpu(fake, 130.0)
    still = fake.short == {"gpu"} and not tasks and fake.recheck_at == 160.0
    free_mib[0] = 2000
    Session._recheck_gpu(fake, 160.0)
    ok("GPU memory back: the standard encoder at 300 MiB free, More GPU at 2000", partial and still and not fake.short
       and tasks == ["restart"] and fake._cuda(), "%s %s" % (fake.short, tasks))

    # near the line (training's memory moves): More GPU back, then out again: no second notice, and a look less often
    free_mib[0], sent[:] = 100, []
    now0 = time.monotonic()
    Session._cap_exit(fake, "no-nvenc")
    ok("flapping near the line: told once, then looked at less often", fake.short == {"gpu"} and not sent and
       fake.recheck_s == 60.0 and fake.recheck_at >= now0 + 59, "%s %s %.0f" % (fake.short, sent, fake.recheck_s))

    # a failure with memory to spare isn't a shortage: More GPU off for this connection, software with its back-off,
    # no "comes back by itself", no re-checks
    free_mib[0], sent[:], tasks[:] = 20000, [], []
    fake.params, fake.short, fake.x264_until, fake.x264_backoff = {"gpu": True}, set(), 0.0, 60.0
    Session._cap_exit(fake, "no-nvenc")
    Session._cap_exit(fake, "no-nvenc")
    ok("a GPU failure with memory to spare: no memory notice, no re-checks", not fake.params["gpu"] and not fake.short
       and fake.x264_until > 0 and [m["text"] for m in sent] == ["Can't use more of the Linux computer's GPU on this connection"],
       "%s %s" % (fake.short, sent))

    # full colour asked for but the stream came up 4:2:0: with the GPU full, say so and look again later; with
    # plenty free, this GPU just can't encode 4:4:4, so say nothing
    def came_up_420(free):
        free_mib[0] = free
        f2 = types.SimpleNamespace(
            sid=0, stream_id=1, short=set(), recheck_at=0.0, recheck_s=30.0, came_back=set(), told=set(),
            params={"fps": 60, "gpu": False}, rc=types.SimpleNamespace(kbps=30000),
            hub=types.SimpleNamespace(cfg={"gpu": 0}), _full_colour=lambda: True, sent=[],
            cap=types.SimpleNamespace(encoder="nvenc", api="vulkan", chroma=420))
        f2.ws = types.SimpleNamespace(send_json=f2.sent.append)
        f2._short_of_memory = lambda what: Session._short_of_memory(f2, what)
        f2._tell = lambda what, text: Session._tell(f2, what, text)
        f2._stream_msg = lambda w, h: {"t": "stream"}
        Session._cap_started(f2, 2560, 1440, "nvenc")
        return f2.short, [m["t"] for m in f2.sent]
    full, roomy = came_up_420(40), came_up_420(20000)
    capture_mod.gpu_free_mib = real_free
    ok("full colour off for lack of GPU memory: a notice, then a look again", full == ({"444"}, ["stream", "notice"]) and
       roomy == (set(), ["stream"]), "%s; with room: %s" % (full, roomy))

    # changing the password ends existing sessions
    env = dict(os.environ, XDG_CONFIG_HOME=os.path.join(tmp, "config"), XDG_RUNTIME_DIR=os.path.join(tmp, "run"),
               XDG_STATE_HOME=os.path.join(tmp, "state"), XDG_DATA_HOME=os.path.join(tmp, "data"), HOME=tmp,
               PYTHONPATH=args.root)
    subprocess.run([sys.executable, "-m", "darpan", "password", "--generate"], env=env, cwd=args.root,
                   capture_output=True, timeout=20)
    code = None
    end = time.monotonic() + 4
    while time.monotonic() < end and code is None:
        try:
            kind, m = await asyncio.wait_for(ws.recv(), 0.5)
            if kind == "close":
                code = m
        except asyncio.TimeoutError:
            pass
        except (asyncio.IncompleteReadError, ConnectionError):
            break
    ok("password change ends sessions", code == 4003, "close code %s" % code)
    ws.w.close()

    pw = open(os.path.join(tmp, "config", "darpan", "password.txt")).read().strip()   # the new one

    # the screen to serve: the desktop's, else, once turned on, the login screen's (GDM's user runs it)
    from darpan import login_screen as darpan_login, x11 as darpan_x11
    me = pwd.getpwuid(os.getuid()).pw_name
    free = [n for n in range(400, 500) if not os.path.exists("/tmp/.X11-unix/X%d" % n)
            and not os.path.exists("/tmp/.X%d-lock" % n)]
    socks, marks = os.path.join(tmp, "x11-unix"), os.path.join(tmp, "login-screen.d")
    os.makedirs(socks)
    os.makedirs(marks)
    os.symlink("/tmp/.X11-unix/X" + args.display[1:], os.path.join(socks, "X" + args.display[1:]))
    saved = darpan_x11.X11_SOCKETS, darpan_x11.LOGIN_USER, darpan_login.DIR, os.environ.get("DISPLAY"), darpan_x11._owner
    darpan_x11.X11_SOCKETS, darpan_login.DIR = socks, marks
    try:
        os.environ["DISPLAY"] = args.display
        seen = [darpan_x11.find_display()]                   # the desktop
        os.environ["DISPLAY"] = ":%d" % free[0]              # gone (logged out)
        darpan_x11.LOGIN_USER = me                            # as if GDM ran the test display
        seen.append(darpan_x11.find_display())               # not turned on: nothing
        open(os.path.join(marks, me), "w").close()
        seen.append(darpan_x11.find_display())               # turned on: the login screen
        os.environ["DISPLAY"] = args.display                 # a stale DISPLAY now the login screen's
        seen.append(darpan_x11.find_display())
        os.environ["DISPLAY"] = ":%d" % free[0]
        darpan_x11.LOGIN_USER, darpan_x11._owner = "root", lambda n: "root"
        seen.append(darpan_x11.find_display())               # the socket file says root, the server isn't
    finally:
        darpan_x11.X11_SOCKETS, darpan_x11.LOGIN_USER, darpan_login.DIR = saved[:3]
        darpan_x11._owner = saved[4]
        os.environ.pop("DISPLAY", None) if saved[3] is None else os.environ.update(DISPLAY=saved[3])
    ok("screen: the desktop, else the login screen if on", seen == [(args.display, False), None, (args.display, True),
                                                                    (args.display, True), None], seen)

    # no screen yet (the computer is starting up): a signed-in viewer hears 4004 and retries, then gets it
    port2 = args.port + 7
    env2 = dict(args.host_env, DISPLAY=":%d" % free[1], XDG_RUNTIME_DIR=os.path.join(tmp, "run2"),
                XDG_STATE_HOME=os.path.join(tmp, "state2"))
    os.makedirs(env2["XDG_RUNTIME_DIR"], mode=0o700)
    host2 = subprocess.Popen([sys.executable, "-m", "darpan", "serve", "--port", str(port2), "-v"], env=env2,
                             cwd=args.root, stdout=open(os.path.join(tmp, "host2.log"), "w"), stderr=subprocess.STDOUT)
    xvfb2 = None

    async def sign_in(port):
        c = await WS.connect("127.0.0.1", port)
        _, h = await c.recv()
        c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py"})
        while True:
            kind, m = await asyncio.wait_for(c.recv(), 10)
            if kind == "close" or m.get("t") == "ok":
                c.w.close()
                return m if kind == "close" else "ok"
    try:
        for _ in range(100):
            try:
                (await asyncio.open_connection("127.0.0.1", port2))[1].close()
                break
            except OSError:
                await asyncio.sleep(0.1)
        os.makedirs(os.path.join(tmp, "run3"), mode=0o700)
        quit3 = subprocess.Popen([sys.executable, "-m", "darpan", "serve", "--port", str(port2 + 1)],
                                 env=dict(env2, XDG_RUNTIME_DIR=os.path.join(tmp, "run3")), cwd=args.root,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        await asyncio.sleep(1.5)
        quit3.terminate()
        out3 = quit3.communicate(timeout=10)[0].decode(errors="replace")
        ok("no screen: stops cleanly", quit3.returncode == 0 and "Traceback" not in out3, out3.strip()[-120:])
        before = await sign_in(port2)
        xvfb2 = subprocess.Popen(["Xvfb", ":%d" % free[1], "-screen", "0", "800x600x24", "-nolisten", "tcp"],
                                 stderr=subprocess.DEVNULL)
        for _ in range(50):
            if os.path.exists("/tmp/.X11-unix/X%d" % free[1]):
                break
            await asyncio.sleep(0.1)
        after = await sign_in(port2)
        ok("no screen yet: 4004, then the screen once there", (before, after, host2.poll()) == (4004, "ok", None),
           "%s, then %s" % (before, after))
    finally:
        host2.terminate()
        host2.wait(5)
        if xvfb2:
            xvfb2.terminate()
            xvfb2.wait(5)

    # login-screen-setup (root, through pkexec): GDM on Xorg while anyone has it on, then undone exactly
    import importlib.machinery
    import importlib.util
    import types
    loader = importlib.machinery.SourceFileLoader("lss", os.path.join(ROOT, "packaging", "login-screen-setup"))
    lss = importlib.util.module_from_spec(importlib.util.spec_from_loader("lss", loader))
    loader.exec_module(lss)
    calls = []
    lss.subprocess = types.SimpleNamespace(run=lambda a, **k: calls.append(a[1:]))   # no real loginctl
    lss.GDM_CONF, lss.DIR = os.path.join(tmp, "custom.conf"), os.path.join(tmp, "ls.d")
    ubuntu = "[daemon]\n# Uncomment the line below to force the login screen to use Xorg\n#WaylandEnable=false\n\n[security]\n"
    with open(lss.GDM_CONF, "w") as f:
        f.write(ubuntu)
    conf = []
    for step in (lambda: lss.on("darpan-test-a"), lambda: lss.on("darpan-test-b"), lambda: lss.off("darpan-test-a"),
                 lambda: lss.off("darpan-test-b")):
        step()
        conf.append(open(lss.GDM_CONF).read())
    explicit = "[daemon]\nWaylandEnable=true\n"
    edits = (lss.xorg_on(explicit) == "[daemon]\n%s\nWaylandEnable=false\n%sWaylandEnable=true\n" % (lss.MARK, lss.KEPT),
             lss.xorg_off(lss.xorg_on(explicit)) == explicit,
             lss.xorg_on("[daemon]\nWaylandEnable=false\n") == "[daemon]\nWaylandEnable=false\n",
             lss.xorg_off(lss.xorg_on("[chooser]\n")) == "[chooser]\n\n[daemon]\n")
    # Vulkan Video breaking after it started: the host carries on through CUDA, not software
    port3 = args.port + 9
    env3 = dict(args.host_env, XDG_RUNTIME_DIR=os.path.join(tmp, "run4"), XDG_STATE_HOME=os.path.join(tmp, "state4"),
                DARPAN_TEST_VULKAN_FAIL="1")
    os.makedirs(env3["XDG_RUNTIME_DIR"], mode=0o700)
    log3 = os.path.join(tmp, "host3.log")
    host3 = subprocess.Popen([sys.executable, "-m", "darpan", "serve", "--port", str(port3), "-v"], env=env3,
                             cwd=args.root, stdout=open(log3, "w"), stderr=subprocess.STDOUT)
    got, stopped = 0, -1.0
    try:
        for _ in range(100):
            try:
                (await asyncio.open_connection("127.0.0.1", port3))[1].close()
                break
            except OSError:
                await asyncio.sleep(0.1)
        c = await WS.connect("127.0.0.1", port3)
        _, h = await c.recv()
        c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py"})
        while (await asyncio.wait_for(c.recv(), 10))[1].get("t") != "ok":
            pass
        c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 0})
        got, _ = await pump(c, 4.0)
        stop_at = time.monotonic()
        host3.terminate()                               # a viewer still watching
        await asyncio.get_running_loop().run_in_executor(None, host3.wait, 10)
        stopped = time.monotonic() - stop_at
        c.w.close()
    finally:
        host3.terminate()
        host3.wait(5)
    said = open(log3).read()
    ok("the host stops at once with a viewer watching", stopped < 3 and host3.returncode == 0 and "Traceback" not in said,
       "%.1f s, exit %s" % (stopped, host3.returncode))
    ok("Vulkan fails: NVENC through CUDA, not software", got > 0 and "NVENC through CUDA from now on" in said
       and "software encoding" not in said, "%d frames after the failure" % got)

    ok("login-screen-setup: Xorg while anyone has it on, undone",
       lss.MARK + "\nWaylandEnable=false\n" in conf[0] and conf[0] == conf[1] == conf[2] and conf[3] == ubuntu
       and not os.path.exists(lss.DIR) and all(edits) and calls == [["enable-linger", "darpan-test-a"],
       ["enable-linger", "darpan-test-b"], ["disable-linger", "darpan-test-a"], ["disable-linger", "darpan-test-b"]],
       "%s %s" % (edits, calls))
    # "Use more of the Linux computer's GPU": the viewer picks NVENC through CUDA; off again, Vulkan Video
    def routes():
        out = subprocess.run([sys.executable, "-m", "darpan", "status"], env=args.host_env, cwd=args.root,
                             capture_output=True, text=True, timeout=20).stdout
        return "full" if "more-GPU encoder" in out else "lean" if "standard encoder" in out else out.strip()[-80:]
    c = await WS.connect("127.0.0.1", args.port)
    _, h = await c.recv()
    c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py gpu"})
    while (await asyncio.wait_for(c.recv(), 10))[1].get("t") != "ok":
        pass
    c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 0, "gpu": "full"})
    await pump(c, 2.0)
    first = routes()
    c.send({"t": "cfg", "gpu": "lean"})
    await pump(c, 2.5)
    second = routes()
    c.w.close()
    ok("more GPU on: CUDA; off: Vulkan", (first, second) == ("full", "lean"), "%s, then %s" % (first, second))

    # full colour: 4:4:4 for a viewer that decodes it, at Higher Quality; below that, 4:2:0 again. A viewer
    # that doesn't say it decodes 4:4:4 never gets it.
    plain = await WS.connect("127.0.0.1", args.port)
    _, h = await plain.recv()
    plain.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py 420"})
    while (await asyncio.wait_for(plain.recv(), 10))[1].get("t") != "ok":
        pass
    plain.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 30000})
    _, plain_stream = await pump(plain, 3.0, "stream")
    plain.w.close()
    c = await WS.connect("127.0.0.1", args.port)
    _, h = await c.recv()
    c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py 444", "caps": ["h264-444"]})
    while (await asyncio.wait_for(c.recv(), 10))[1].get("t") != "ok":
        pass
    c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 30000})
    full, pics = None, []
    end = time.monotonic() + 5
    while time.monotonic() < end and len(pics) < 3:
        kind, m = await asyncio.wait_for(c.recv(), 5)
        if kind == "text" and m["t"] == "stream":
            full = m
        elif kind == "binary":
            _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
            c.send({"t": "ack", "id": sid, "n": seq})
            pics.append(m[16:])
    img = decode_frames(pics, os.path.join(tmp, "frame444.png"))
    worst444 = max(max(abs(a - b) for a, b in zip(((c_ >> 16) & 255, (c_ >> 8) & 255, c_ & 255),
                                                  img.getpixel((i * bw + bw // 2, img.size[1] // 2))))
                   for i, c_ in enumerate(bars))
    c.send({"t": "cfg", "bitrate": 15000})
    _, lower = await pump(c, 3.0, "stream")
    c.w.close()
    c = await WS.connect("127.0.0.1", args.port)                # an absurd bitrate: the host's own limit
    _, h = await c.recv()
    c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py huge"})
    while (await asyncio.wait_for(c.recv(), 10))[1].get("t") != "ok":
        pass
    c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 10 ** 9})
    await pump(c, 2.0, "stream")
    c.w.close()
    ok("full colour: 4:4:4 at Higher Quality", full and full.get("chroma") == 444 and worst444 <= 6 and
       lower and lower.get("chroma") == 420, "%s, colour error %d/255; then %s" % (
           full and {k: full.get(k) for k in ("chroma", "api")}, worst444, lower and lower.get("chroma")))
    ok("full colour only when asked for", plain_stream and plain_stream.get("chroma") == 420,
       "a viewer without h264-444 at 30 Mbit/s: %s" % (plain_stream and plain_stream.get("chroma")))
    streams = [l.split(": stream ")[1] for l in open(os.path.join(tmp, "host.log")) if ": stream " in l]
    ok("the chosen quality from the first frame, a new one at once; automatic starts at 12 Mbit/s",
       any(s.endswith("4:4:4, 30 fps, 30000 kbit/s\n") for s in streams) and
       any(s.endswith("4:2:0, 30 fps, 15000 kbit/s\n") for s in streams) and
       any(s.endswith("4:2:0, 60 fps, 12000 kbit/s\n") for s in streams) and
       any(s.endswith("30 fps, 200000 kbit/s\n") for s in streams), "".join(streams[-4:]).strip())

    # each kind of client gets back the resolution it chose last time; Native forgets it. The test display
    # offers only 1920×1080, so count the host's switches to it.
    pw = open(os.path.join(tmp, "config", "darpan", "password.txt")).read().strip()
    res_file = os.path.join(tmp, "state", "darpan", "resolutions.json")

    def switches():                       # (the only mode there is: "already at" it counts as a switch)
        text = open(os.path.join(tmp, "host.log")).read()
        return text.count("switching screen to 1920x1080") + text.count("screen already at 1920x1080")

    async def visit(msg=None):
        c = await WS.connect("127.0.0.1", args.port)
        _, h = await c.recv()
        c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py"})
        c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 2000})
        await pump(c, 1.0)
        if msg:
            c.send(msg)
            await pump(c, 1.0)
        c.w.close()
        await asyncio.sleep(1.0)          # nobody connected: the host goes back to native
        return switches() - base, json.load(open(res_file)) if os.path.exists(res_file) else None
    base = switches()
    seen = [await visit({"t": "res", "w": 1920, "h": 1080}), await visit(), await visit({"t": "res", "native": True}),
            await visit()]
    ok("each client gets its last resolution back", seen == [(1, {"test_host.py": [1920, 1080]}),
       (2, {"test_host.py": [1920, 1080]}), (3, {}), (3, {})], seen)

    # only a viewer that watches changes the screen: one that is merely connected (a hidden window, a Mac that
    # reconnects by itself) has its choice saved, applied once it starts; and a choice sent just before leaving
    # is still saved (the change is the host's, not cancelled with the session)
    c = await WS.connect("127.0.0.1", args.port)
    _, h = await c.recv()
    c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py hidden"})
    await pump(c, 1.0)
    at = switches()
    c.send({"t": "res", "w": 1920, "h": 1080})
    await pump(c, 1.0)
    hidden = switches() - at, json.load(open(res_file)).get("test_host.py hidden")
    c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 2000})
    await pump(c, 1.0)
    shown = switches() - at
    c.send({"t": "res", "native": True})
    c.send({"t": "res", "w": 1920, "h": 1080})
    c.w.close()
    await asyncio.sleep(1.0)
    left = json.load(open(res_file)).get("test_host.py hidden")
    ok("only a watching viewer changes the screen; a choice sent while leaving is kept",
       hidden == (0, [1920, 1080]) and shown == 1 and left == [1920, 1080],
       "connected: %s; watching: %d switch(es); sent while leaving: %s" % (hidden, shown, left))

    # another device right after, with no choice of its own, gets the original back at once, not the last viewer's
    host_log = os.path.join(tmp, "host.log")
    restores = open(host_log).read().count("restoring screen to")

    async def device(name, msg=None):
        c = await WS.connect("127.0.0.1", args.port)
        _, h = await c.recv()
        c.send({"t": "auth", "proof": proof_for(pw, h), "client": name})
        c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 2000})
        await pump(c, 1.0)
        if msg:
            c.send(msg)
            await pump(c, 1.0)
        c.w.close()
    await device("test_host.py A", {"t": "res", "w": 1920, "h": 1080})
    # (the test screen has one mode, so A's choice switched nothing: write what a real switch leaves behind)
    with open(os.path.join(tmp, "state", "darpan", "screen.json"), "w") as f:
        json.dump({"output": "screen", "w": 1920, "h": 1080, "rate": 0.0}, f)
    await device("test_host.py B")
    await asyncio.sleep(0.5)
    ok("another device within the delay gets the original, not the last viewer's",
       open(host_log).read().count("restoring screen to") - restores == 1,
       "%d restore(s)" % (open(host_log).read().count("restoring screen to") - restores))

    # the resolution goes back a while after the last viewer leaves, so a quick reconnect finds it as it was
    import darpan.session as session_mod
    restored, hub = [], types.SimpleNamespace(sessions=set(), x=object(), _repeat_off=False, _screen=asyncio.Lock(),
                                              login_screen=False, _restoring=None, _restore_at=0.0, _rescale=lambda: None,
                                              _restore_wake=asyncio.Event())
    hub.watchers = lambda: session_mod.Hub.watchers(hub)

    class Viewer:
        def __init__(self, watching, ever_watched=None):
            self.watching = watching
            self.ever_watched = watching if ever_watched is None else ever_watched
            self.gone = False
    hub.holders = lambda: session_mod.Hub.holders(hub)
    hub._restore_soon = lambda after, now=False: session_mod.Hub._restore_soon(hub, after, now)
    marker = os.path.join(tmp, "screen-state.json")
    open(marker, "w").write("{}")

    async def fake_restore():
        restored.append(time.monotonic())
    hub.screen = types.SimpleNamespace(state_file=marker, restore=fake_restore)
    hub._restore_later = lambda forced=False: session_mod.Hub._restore_later(hub, forced=forced)
    real_after, session_mod.RESTORE_AFTER_S = session_mod.RESTORE_AFTER_S, 0.3
    await session_mod.Hub.session_ended(hub)            # the last viewer leaves ...
    await asyncio.sleep(0.05)
    hub.sessions.add(Viewer(True))                      # ... is back at once ...
    await asyncio.sleep(0.1)
    hub.sessions.clear()                                # ... and gone again while the first timer still runs
    left = time.monotonic()
    await session_mod.Hub.session_ended(hub)
    await asyncio.sleep(0.2)                            # past the first deadline, not the new one
    kept = not restored
    await asyncio.sleep(0.4)
    session_mod.RESTORE_AFTER_S = real_after
    ok("resolution back only after a while without viewers, counted from the last departure",
       kept and len(restored) == 1 and restored[0] - left >= 0.29,
       "quick reconnect kept it: %s; restored %d time(s), %.2f s after the last departure" % (
           kept, len(restored), restored[0] - left if restored else -1))
    restored.clear()                                    # the host stopping: at once, even with a paused holder
    session_mod.RESTORE_AFTER_S = 0.3
    hub.sessions = {Viewer(False, ever_watched=True)}
    await session_mod.Hub.session_ended(hub)            # paused holder keeps resolution during normal disconnect ...
    stop_at = time.monotonic()
    await session_mod.Hub.session_ended(hub, now=True)  # ... but host shutdown forces restore at once
    hub.sessions = set()
    session_mod.RESTORE_AFTER_S = real_after
    ok("on shutdown the resolution goes back at once", len(restored) == 1 and restored[0] - stop_at < 0.1,
       "%d restore(s), %.2f s after the stop" % (len(restored), restored[0] - stop_at if restored else -1))
    # Default (PAUSED_RESTORE_S is None): a freshly connected viewer that never watched does not hold
    # another viewer's resolution, whereas a viewer that watched and then paused (e.g. another Space)
    # keeps its fitted resolution until it disconnects.
    restored.clear()
    session_mod.RESTORE_AFTER_S, real_paused = 0.2, session_mod.PAUSED_RESTORE_S
    session_mod.PAUSED_RESTORE_S = None
    never_watched = Viewer(False, ever_watched=False)
    hub.sessions = {never_watched}
    await session_mod.Hub.session_ended(hub)            # another viewer leaves; this one never watched
    await asyncio.sleep(0.35)
    idle = len(restored)
    paused_viewer = Viewer(False, ever_watched=True)
    hub.sessions = {paused_viewer}
    session_mod.Hub.stopped_watching(hub)               # watched earlier, now paused in another Space
    await session_mod.Hub.session_ended(hub)            # another viewer leaves while paused_viewer still holds
    await asyncio.sleep(0.35)
    kept_while_paused = len(restored) == idle
    hub.sessions = set()                                # now the paused viewer disconnects
    closed_at = time.monotonic()
    await session_mod.Hub.session_ended(hub)
    await asyncio.sleep(0.35)
    restored_on_close = len(restored) == idle + 1 and restored[-1] - closed_at >= 0.19
    ok("default pause keeps fitted resolution while connected, restores on disconnect; never-watched doesn't hold",
       idle == 1 and kept_while_paused and restored_on_close,
       "never-watched: %d restore(s); kept while paused: %s; restored on disconnect: %s" % (
           idle, kept_while_paused, restored_on_close))
    # Opt-in PAUSED_RESTORE_S still restores after the configured delay, unless the viewer looks again
    # or disconnects sooner.
    restored.clear()
    session_mod.RESTORE_AFTER_S, session_mod.PAUSED_RESTORE_S = 0.1, 0.3
    viewer = Viewer(True)
    hub.sessions = {viewer}
    viewer.watching = False
    session_mod.Hub.stopped_watching(hub)               # it pauses ...
    await asyncio.sleep(0.1)
    viewer.watching = True                              # ... looks again ...
    await asyncio.sleep(0.3)
    kept = len(restored) == 0
    viewer.watching = False
    paused_at = time.monotonic()
    session_mod.Hub.stopped_watching(hub)               # ... and pauses for good
    await asyncio.sleep(0.45)
    opt_in_ok = kept and len(restored) == 1 and restored[0] - paused_at >= 0.29
    # a window that pauses, then closes: back after the close's delay, not the pause's
    hub.sessions = set()
    session_mod.RESTORE_AFTER_S, session_mod.PAUSED_RESTORE_S = 0.1, 5.0
    session_mod.Hub.stopped_watching(hub)
    await asyncio.sleep(0.05)
    closed_at = time.monotonic()
    await session_mod.Hub.session_ended(hub)
    await asyncio.sleep(0.3)
    closed = restored[1] - closed_at if len(restored) == 2 else -1
    session_mod.RESTORE_AFTER_S, session_mod.PAUSED_RESTORE_S = real_after, real_paused
    ok("opt-in PAUSED_RESTORE_S restores after pause delay unless resumed or closed sooner",
       opt_in_ok and 0.09 <= closed < 0.25,
       "kept: %s, restores: %d, closed: %.2f s" % (kept, len(restored), closed))
    # a tool under way when its task is cancelled (the host stopping) finishes: an xrandr stopped half-way can
    # leave the monitor without a mode
    import darpan.screen as screen_mod
    mark = os.path.join(tmp, "tool-finished")
    tool = asyncio.ensure_future(screen_mod._run(None, "sh", "-c", "sleep 0.4; echo done > " + mark))
    await asyncio.sleep(0.1)
    tool.cancel()
    try:
        await tool
    except asyncio.CancelledError:
        pass
    ok("a display tool finishes though its task is cancelled", tool.cancelled() and os.path.exists(mark),
       "cancelled: %s, finished: %s" % (tool.cancelled(), os.path.exists(mark)))

    # fit: the desktop exactly the viewer's size at 200 %: GNOME's scale first (it reads it only when the monitors
    # change), then NVIDIA's MetaMode with the desktop fitted into the monitor's own mode; native undoes both,
    # the scale first again, and clears the scaling; so does a mode, even the one the screen already reports
    c = await WS.connect("127.0.0.1", args.port)
    _, h = await c.recv()
    c.send({"t": "auth", "proof": proof_for(pw, h), "client": "test_host.py fit"})
    c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 2000})   # (only a watching viewer changes the screen)
    _, before = await pump(c, 1.5, "modes")
    await pump(c, 1.0)                          # (modes again: the visits above left a restore pending)
    c.send({"t": "res", "fit": [1600, 1000], "scale": 200})
    _, fitted = await pump(c, 2.0, "modes")
    c.send({"t": "res", "fit": [1600, 1000], "scale": 200})    # the same again (a reconnect): nothing switches
    await pump(c, 1.0, "modes")
    c.send({"t": "res", "fit": [5000, 3001], "scale": 200})     # too big for H.264, and odd: 4096 a side, even
    _, big = await pump(c, 2.0, "modes")
    c.send({"t": "res", "native": True})
    _, after = await pump(c, 2.0, "modes")
    c.send({"t": "res", "fit": [2000, 1200], "scale": 200})
    await pump(c, 2.0, "modes")
    c.send({"t": "res", "w": 1920, "h": 1080})                   # RandR's current mode: still a switch, to undo the fit
    _, moded = await pump(c, 2.0, "modes")
    # GNOME reads its scale only when the desktop changes size: a scale change that keeps the size takes a step
    # to another size first (else the shell keeps the old scale and apps take the new one: menus cut off)
    c.send({"t": "res", "fit": [1920, 1080], "scale": 200})     # the size the desktop is already
    _, same = await pump(c, 2.0, "modes")
    c.send({"t": "res", "fit": [1920, 1080], "scale": 100})     # the same size, another scale
    _, rescaled = await pump(c, 2.0, "modes")
    c.send({"t": "res", "native": True})                        # back to a mode of the same size
    await pump(c, 2.0, "modes")
    # 150 %: a desktop 4/3 as big drawn at 200 %, which the stream shows scaled down to the size asked for (the
    # capture starts again with --size though the test screen keeps its size), and what a viewer is told it sees
    c.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 4000})
    await pump(c, 2.0, "stream")
    c.send({"t": "res", "fit": [1600, 1000], "scale": 150})
    got, end = {}, time.monotonic() + 6                         # (in any order)
    while time.monotonic() < end and len(got) < 3:
        try:
            kind, m = await asyncio.wait_for(c.recv(), max(0.01, end - time.monotonic()))
        except asyncio.TimeoutError:
            break
        if kind == "binary":
            _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
            c.send({"t": "ack", "id": sid, "n": seq})
        elif m.get("t") in ("modes", "stream", "screen"):
            got.setdefault(m["t"], m)
    frac, frac_stream, frac_screen = got.get("modes"), got.get("stream"), got.get("screen")
    v = await WS.connect("127.0.0.1", args.port)
    _, vh = await v.recv()
    v.send({"t": "auth", "proof": proof_for(pw, vh), "client": "test_host.py fit viewer"})
    _, seen = await pump(v, 2.0, "ok")
    v.w.close()
    c.send({"t": "res", "native": True})
    await pump(c, 2.0, "modes")
    c.send({"t": "res", "fit": [1234, 800], "scale": 200})      # refused by the driver: not 200 % on the old desktop
    _, refused = await pump(c, 2.0, "notice")
    c.w.close()
    tools = [l.strip() for l in open(os.path.join(tmp, "tools.log"))] if os.path.exists(os.path.join(tmp, "tools.log")) else []
    order = [l for l in tools if not l.startswith("xrandr --output screen --mode 1920x1080 --rate") or "--transform none" in l]
    want = ["gsettings set org.gnome.desktop.interface scaling-factor 2",
            "nvidia-settings --assign CurrentMetaMode=DPY-1: nvidia-auto-select @1600x1000 +0+0 "
            "{ViewPortIn=1600x1000, ViewPortOut=1728x1080+96+0}",
            "gsettings set org.gnome.desktop.interface scaling-factor 0"]
    seq = [l for l in order if l.startswith(("gsettings", "nvidia-settings")) and "1234x" not in l][:5]
    once = sum("@1600x1000" in l for l in tools) == 1
    undone = [l for l in tools if l.startswith("gsettings")][-2:] == [
        "gsettings set org.gnome.desktop.interface scaling-factor 2", "gsettings set org.gnome.desktop.interface scaling-factor 0"]
    undone = undone and [l for l in tools if l.startswith("nvidia-settings")][-1] == (   # the MetaMode as it was, too
        "nvidia-settings --assign CurrentMetaMode=DPY-1: 1920x1080_60 @1920x1080 +0+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0}")
    got = len(seq) == 5 and [seq[0], seq[1], seq[4]] == want and seq[2] == want[0] and seq[3].startswith(
        "nvidia-settings --assign CurrentMetaMode=DPY-1: nvidia-auto-select @4096x2458 +0+0 {ViewPortIn=4096x2458,")
    cleared = any(re.fullmatch(r"xrandr --output screen --mode 0x[0-9a-f]+ --transform none", l) for l in tools)
    tail = tools[next((k for k, l in enumerate(tools) if "@2000x1200" in l), len(tools)):]
    steps = tools[max(0, next((k for k, l in enumerate(tools) if "@1920x1078" in l), len(tools)) - 1):]
    steps = [("s" + l.split()[-1]) if l.startswith("gsettings") else "mode" if l.startswith("xrandr --output")
             else "orig" if "1920x1080_60" in l else re.search(r"@\d+x\d+", l).group()
             for l in steps[:next((k for k, l in enumerate(steps) if "1234x" in l), len(steps))]]
    # (native puts NVIDIA's MetaMode back as it was, not just a mode: xrandr can keep a fit's frame)
    stepped = steps[:9] == ["s2", "@1920x1078", "@1920x1080", "s1", "@1920x1078", "@1920x1080", "s0", "@1920x1078", "orig"]
    first_mode = next((k for k, l in enumerate(tail) if l.startswith("xrandr --output screen --mode")), len(tail))
    unfit = ("gsettings set org.gnome.desktop.interface scaling-factor 0" in tail and any(
        re.fullmatch(r"xrandr --output screen --mode 0x[0-9a-f]+ --transform none", l) for l in tail)
        and any("1920x1080_60" in l for l in tail[:first_mode]))    # NVIDIA's frame off before the mode
    # two displays: no fit offered (a MetaMode names every display; assigning one would turn the other off)
    real_run = screen_mod._run

    async def two_displays(display, *cmd):
        return ("id=50 :: DPY-1: 2560x1440_60 @2560x1440 +0+0 {ViewPortIn=2560x1440, ViewPortOut=2560x1440+0+0}, "
                "DPY-2: 1920x1080_60 @1920x1080 +2560+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0}")
    screen_mod._run = two_displays
    two = await screen_mod.Screen(":0")._metamode()
    screen_mod._run = real_run
    ok("two displays: no fit offered", two is None, repr(two))
    # a MetaMode recorded while framed (a fit's ViewPortOut that an xrandr mode change left behind) is put back
    # filling its mode: else every restore brings the bars back, and every fit after it records them again
    framed = screen_mod._unframed("DPY-1: nvidia-auto-select @2304x1440 +0+0 {ViewPortIn=2304x1440, "
                                  "ViewPortOut=2304x1440+568+0}", 3440, 1440)
    kept = screen_mod._unframed("DPY-1: 2560x1440_60 @2304x1440 +0+0 {ViewPortIn=2304x1440, ViewPortOut=2304x1440+128+0, "
                                "ForceCompositionPipeline=On}", 2560, 1440)     # (its other settings stay)
    own = ["DPY-1: 1920x1080_60 @1920x1080 +0+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0}",   # not framed:
           "DPY-1: nvidia-auto-select @3440x1440 +0+0 {ViewPortIn=3440x1440, ViewPortOut=3360x1400+40+20}"]   # as is
    centred = "DPY-1: 1920x1080 @1920x1080 +0+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+760+180}"   # the user's own
    ok("a restore never puts a fit's frame back (the desktop in the middle, bars either side)",
       framed == "DPY-1: nvidia-auto-select @3440x1440 +0+0 {ViewPortIn=3440x1440, ViewPortOut=3440x1440+0+0}" and
       kept == "DPY-1: 2560x1440_60 @2560x1440 +0+0 {ViewPortIn=2560x1440, ViewPortOut=2560x1440+0+0, "
               "ForceCompositionPipeline=On}" and [screen_mod._unframed(m, 3440, 1440) for m in own] == own and
       screen_mod._unframed(centred, 1920, 1080) == centred,
       "%s | %s" % (framed, kept))
    # after a scale change, Ubuntu's desktop icons start again (their menu otherwise keeps the old scale, cut off):
    # this user's on this display only, never the real desktop's (a stand-in on a display nobody uses)
    icons = "/usr/share/gnome-shell/extensions/ding-stand-in/app/ding.js"
    nap = [sys.executable, "-c", "import time; time.sleep(30)"]
    mine = subprocess.Popen(nap + [icons, "-E"], env=dict(os.environ, DISPLAY=":987"))      # (the host's ":987.0")
    other = subprocess.Popen(nap + [icons, "-E"], env=dict(os.environ, DISPLAY=":988"))     # another display's
    lookalike = subprocess.Popen(nap + ["/tmp/ding.js"], env=dict(os.environ, DISPLAY=":987"))
    await asyncio.sleep(0.3)
    await screen_mod._restart_desktop_icons(":987.0", delay=0)
    ends = []
    for p in (mine, other, lookalike):
        try:
            p.wait(2)
        except subprocess.TimeoutExpired:
            pass
        ends.append(p.poll() is not None)
        if p.poll() is None:
            p.kill()
            p.wait()
    ok("after a scale change, the desktop icons on this display start again, nothing else", ends == [True, False, False], ends)
    ran_late = []

    async def pending():
        await asyncio.sleep(0.2)
        ran_late.append(True)
    stopping = screen_mod.Screen(":0")
    stopping._icons = asyncio.ensure_future(pending())
    await stopping.settle()
    ok("a host stopping still restarts the desktop icons it rescaled", ran_late == [True], ran_late)
    # a mode its output refuses (xrandr --verbose lists modes attached to no output after the last one): by size and rate
    calls = []

    async def refusing(display, *args):
        calls.append(args)
        if "0x99" in args:
            raise RuntimeError("xrandr: cannot find mode 0x99")
        return ""
    real_xrandr, screen_mod._xrandr = screen_mod._xrandr, refusing
    await screen_mod._switch(":0", "eDP-2", "0x99", 2560, 1600, 60.0)
    screen_mod._xrandr = real_xrandr
    ok("a refused mode xid falls back to size and rate",
       calls == [("--output", "eDP-2", "--mode", "0x99", "--transform", "none"),
                 ("--output", "eDP-2", "--mode", "2560x1600", "--rate", "60.00", "--transform", "none")], calls)
    # a mode GNOME knows: a laptop panel had two 60 Hz modes 0.0001 Hz apart; mutter keeps the first listed (a
    # later one with the preferred mode's flags would replace it), and xrandr --rate picked the other: no monitor
    # in GNOME, and the shell crashed at the next click on the top bar
    panel = """Screen 0: minimum 8 x 8, current 2560 x 1600, maximum 32767 x 32767
eDP-2 connected primary 2560x1600+0+0 (0x48) normal (normal left inverted right x axis y axis) 344mm x 215mm
\tIdentifier: 0x42
  2560x1600 (0x46) 777.322MHz -HSync -VSync +preferred
        h: width  2560 start 2608 end 2640 total 2720 skew    0 clock 285.78KHz
        v: height 1600 start 1603 end 1609 total 1732           clock 165.00Hz
  2560x1600 (0x47) 282.670MHz +HSync -VSync +preferred
        h: width  2560 start 2608 end 2640 total 2720 skew    0 clock 103.92KHz
        v: height 1600 start 1603 end 1609 total 1732           clock  60.00Hz
  2560x1600 (0x48) 268.634MHz +HSync -VSync *current
        h: width  2560 start 2608 end 2640 total 2720 skew    0 clock  98.76KHz
        v: height 1600 start 1603 end 1609 total 1646           clock  60.00Hz
  1920x1440 (0x4b) 234.006MHz -HSync +VSync
        h: width  1920 start 2048 end 2256 total 2600 skew    0 clock  90.00KHz
        v: height 1440 start 1441 end 1444 total 1500           clock  60.00Hz
HDMI-1 disconnected (normal left inverted right x axis y axis)
"""
    kept, cur = screen_mod._mutter_modes(panel, "eDP-2")
    flagless = screen_mod._mutter_modes(panel.replace("(0x48) 268.634MHz +HSync -VSync", "(0x48) 268.634MHz -HSync -VSync"),
                                        "eDP-2")[0]                  # (the preferred mode's flags)
    twin = screen_mod._mutter_modes(panel.replace("  1920x1440 (0x4b)", "  2560x1600 (0x4a) 777.322MHz -HSync -VSync\n"
        "        h: width  2560 start 2608 end 2640 total 2720 skew    0 clock 285.78KHz\n"
        "        v: height 1600 start 1603 end 1609 total 1732           clock 165.00Hz\n  1920x1440 (0x4b)"), "eDP-2")[0]
    named = screen_mod._mutter_modes(panel.replace("  2560x1600 (0x46)", "  2560x1600-165-custom (0x45) 777.322MHz -HSync -VSync\n"
        "        h: width  2560 start 2608 end 2640 total 2720 skew    0 clock 285.78KHz\n"
        "        v: height 1600 start 1603 end 1609 total 1732           clock 165.00Hz\n  2560x1600 (0x46)"), "eDP-2")[0]
    spaced = screen_mod._mutter_modes(panel.replace("  2560x1600 (0x46)", "  My mode (0x44) 777.322MHz -HSync -VSync\n"
        "        h: width  2560 start 2608 end 2640 total 2720 skew    0 clock 285.78KHz\n"
        "        v: height 1600 start 1603 end 1609 total 1732           clock 165.00Hz\n  2560x1600 (0x46)"), "eDP-2")[0]
    picks = [screen_mod._pick(kept, 2560, 1600, 60.0), screen_mod._pick(kept, 2560, 1600, 165.0),
             screen_mod._pick(kept, 1920, 1440, 60.0), screen_mod._pick(flagless, 2560, 1600, 60.0),
             screen_mod._pick(twin, 2560, 1600, 165.0),          # (the preferred mode itself is never replaced)
             screen_mod._pick(named, 2560, 1600, 165.0),         # (a custom-named mode counts, sized as mutter does)
             screen_mod._pick(spaced, 2560, 1600, 165.0)]        # (a name with a space too)
    ok("modes are picked as GNOME keeps them (of two alike to a thousandth of a Hz, its own)",
       picks == ["0x47", "0x46", "0x4b", "0x48", "0x46", "0x45", "0x44"] and cur == "0x48" and len(kept) == 3,
       "%s, current %s, %d kept" % (picks, cur, len(kept)))
    # fit on a screen another driver drives (Intel's, on a hybrid laptop): xrandr scales the desktop onto the biggest
    # mode no bigger than it either way (GNOME puts a screen smaller than its mode back a second later)
    laptop_verbose = panel.replace("  1920x1440 (0x4b)", "  1920x1200 (0x4c) 154.000MHz +HSync -VSync\n"
        "        h: width  1920 start 1968 end 2000 total 2080 skew    0 clock  74.04KHz\n"
        "        v: height 1200 start 1203 end 1209 total 1235           clock  59.95Hz\n  1920x1440 (0x4b)")
    laptop_query = ("Screen 0: minimum 320 x 200, current 1920 x 1440, maximum 16384 x 16384\n"
                    "eDP-2 connected primary 1920x1440+0+0 (normal left inverted right x axis y axis) 344mm x 215mm\n"
                    "   2560x1600    165.00 +  60.00 +  60.00\n   1920x1200     59.95\n   1920x1440     60.00*\n"
                    "HDMI-1 disconnected (normal left inverted right x axis y axis)\n")
    ran = []

    async def laptop(display, *cmd):
        ran.append(" ".join(cmd))
        if cmd[0] == "nvidia-settings":
            raise RuntimeError("nvidia-settings failed: ERROR: No targets match target specification")
        if cmd[:2] == ("gsettings", "get"):
            return "uint32 0"
        if cmd[0] == "xrandr":
            return {"--query": laptop_query, "--verbose": laptop_verbose,
                    "--listproviders": "Providers: number : 2\nProvider 0: id: 0x45 cap: 0x9, Source Output, Sink Offload "
                    "crtcs: 4 outputs: 3 associated providers: 1 name:modesetting\nProvider 1: id: 0x209 cap: 0x2, "
                    "Sink Output crtcs: 4 outputs: 8 associated providers: 1 name:NVIDIA-G0"}.get(cmd[1], "")
        return ""
    real_run, screen_mod._run = screen_mod._run, laptop
    real_settle, screen_mod.FIT_SETTLE_S = screen_mod.FIT_SETTLE_S, 0.15
    state_was = os.environ.get("XDG_STATE_HOME")
    os.environ["XDG_STATE_HOME"] = os.path.join(tmp, "randr-state")          # (its own screen.json)
    try:
        lap = screen_mod.Screen(":0")
        offered = (await lap.query()).get("fit_scales")
        t0 = time.monotonic()
        await lap.fit(3158, 1322, 200)                          # the Mac's window: wider, but shorter than the panel
        fit_change_dt = time.monotonic() - t0
        short = [c for c in ran if c.startswith(("xrandr --output", "gsettings set"))]
        ran.clear()
        t1 = time.monotonic()
        await lap.fit(3158, 1322, 200)                          # already fitted: instant no-op, no settle sleep
        fit_noop_dt = time.monotonic() - t1
        noop_ran = list(ran)
        ran.clear()
        await lap.fit(3360, 2100, 200)                          # full screen: bigger than the panel both ways
        full = [c for c in ran if c.startswith("xrandr --output")]
        try:
            await lap.fit(640, 480, 100)                        # smaller than every mode
            tiny = "fitted"
        except ValueError as e:
            tiny = str(e)
    finally:
        screen_mod._run = real_run
        screen_mod.FIT_SETTLE_S = real_settle
        if state_was is None:
            os.environ.pop("XDG_STATE_HOME", None)
        else:
            os.environ["XDG_STATE_HOME"] = state_was
    ok("fit without NVIDIA: xrandr scales the desktop onto a mode no bigger than it (Intel's driver)",
       offered == [100, 125, 150, 175, 200] and short == ["gsettings set org.gnome.desktop.interface scaling-factor 2",
       "xrandr --output eDP-2 --mode 0x4c --scale-from 3158x1322"] and full == ["xrandr --output eDP-2 --mode 0x47 --scale-from 3360x2100"]
       and lap.fitted == [3360, 2100, 200] and "no mode of eDP-2 fits inside 640x480" in tiny,
       "%s | %s | %s | %s" % (offered, short, full, tiny))
    ok("screen.fit waits FIT_SETTLE_S on a real change and skips it when already fitted",
       fit_change_dt >= 0.14 and fit_noop_dt < 0.05 and not noop_ran and lap.is_fitted_to(3360, 2100, 200)
       and not lap.is_fitted_to(3158, 1322, 200),
       "change=%.3fs, noop=%.3fs, noop_ran=%s" % (fit_change_dt, fit_noop_dt, noop_ran))
    # needs_resolution_restore skips round-tripping xrandr when already fitted (unless _screen is busy)
    fit_hub = types.SimpleNamespace(
        login_screen=False,
        sessions=set(),
        screen=lap,
        _screen=asyncio.Lock(),
        _restoring=None,
        _saved_resolutions=lambda: {"Darpan for Mac on macOS": {"fit": [3360, 2100], "scale": 200}},
    )
    fit_viewer = Viewer(True)
    fit_viewer.client = "Darpan for Mac 2.2.3 on macOS"
    fit_hub.sessions.add(fit_viewer)
    fit_hub.watchers = lambda: session_mod.Hub.watchers(fit_hub)
    skip_when_fitted = not session_mod.Hub.needs_resolution_restore(fit_hub, fit_viewer)
    async with fit_hub._screen:
        wait_when_busy = session_mod.Hub.needs_resolution_restore(fit_hub, fit_viewer)
    fit_hub._saved_resolutions = lambda: {"Darpan for Mac on macOS": {"fit": [1920, 1080], "scale": 100}}
    need_when_diff = session_mod.Hub.needs_resolution_restore(fit_hub, fit_viewer)
    # is_fitted_to clamping parity (> FIT_MAX, odd dims, invalid scale)
    clamp_scr = screen_mod.Screen(":0")
    clamp_scr.fitted = [4096, 2458, 200]
    clamp_ok = clamp_scr.is_fitted_to(5000, 3001, 200) and not clamp_scr.is_fitted_to(5000, 3001, 133)
    ok("needs_resolution_restore skips xrandr when already fitted (respecting lock) and clamps like fit()",
       skip_when_fitted and wait_when_busy and need_when_diff and clamp_ok,
       "skip=%s, busy=%s, diff=%s, clamp=%s" % (skip_when_fitted, wait_when_busy, need_when_diff, clamp_ok))
    # Live fit mutes capture across FIT_SETTLE_S even if darpan-capture exits on "resize" mid-fit
    fit_events = []
    class FakeFitCap:
        def __init__(self, encoder="nvenc", size=None):
            self.encoder = encoder
            self.size = size
        def pause(self):
            fit_events.append("pause")
    class FakeFitSess:
        def __init__(self, cap):
            self.cap = cap
            self.paused_at = None
            self._fit_paused = False
            self.wants = True
            self.watching = True
            self.gone = False
            self.w = 1920
            self.h = 1080
            self.client = "Darpan for Mac 2.2.3 on macOS"
            self.ws = types.SimpleNamespace(closed=False, send_json=lambda m: None)
            self.params = {"fps": 60, "bitrate": 15000, "gpu": False}
        def _task(self, coro):
            fit_events.append("restart")
            coro.close()
        async def _start_capture(self, restart=False):
            pass
        def _resume(self):
            fit_events.append("resume")
    live_cap = FakeFitCap("nvenc")
    live_sess = FakeFitSess(live_cap)
    async def fake_live_fit(w, h, sc):
        # Simulate darpan-capture seeing ConfigureNotify and exiting mid-fit before FIT_SETTLE_S completes.
        session_mod.Session._cap_exit(live_sess, "resize")
        fit_events.append("after_resize_exit:" + str(live_sess.cap is None) + ":" + str(live_sess._fit_paused))
    live_hub = types.SimpleNamespace(
        login_screen=False,
        _screen=asyncio.Lock(),
        sessions={live_sess},
        res_file=os.path.join(tmp, "live-fit-res.json"),
        screen=types.SimpleNamespace(
            valid_fit=screen_mod.Screen.valid_fit,
            is_fitted_to=lambda w, h, sc: False,
            fit=fake_live_fit,
        ),
        _saved_resolutions=lambda: {},
        _rescale=lambda: set(),
        refresh_modes=lambda broadcast=False: asyncio.sleep(0),
    )
    await session_mod.Hub.change_resolution(live_hub, live_sess, {"fit": [2560, 1600], "scale": 200})
    ok("live fit mutes resize-exit until after settle, then restarts once cleanly",
       fit_events == ["pause", "after_resize_exit:True:True", "restart"] and not live_sess._fit_paused,
       "events=%s, fit_paused=%s" % (fit_events, live_sess._fit_paused))
    ok("fit at the size the desktop already is: a step to another size, so GNOME reads the scale",
       stepped and same and same.get("fitted") == [1920, 1080, 200] and rescaled and rescaled.get("fitted") == [1920, 1080, 100],
       "%s | %s | %s" % (steps, same and same.get("fitted"), rescaled and rescaled.get("fitted")))
    ok("fit at 150 %: a desktop 4/3 as big at 200 %, streamed scaled to the size asked for",
       frac and frac.get("fitted") == [1600, 1000, 150] and any("@2132x1332" in l for l in tools) and frac_stream
       and (frac_stream.get("w"), frac_stream.get("h")) == (1600, 1000) and seen and seen.get("screen") == {"w": 1600, "h": 1000}
       and frac_screen and (frac_screen.get("w"), frac_screen.get("h")) == (1600, 1000),
       "%s | %s | %s | %s" % (frac and frac.get("fitted"), frac_stream and (frac_stream.get("w"), frac_stream.get("h")),
                              seen and seen.get("screen"), frac_screen))
    import darpan.session as session_mod
    early = session_mod.Session._xy(types.SimpleNamespace(w=0, h=0, hub=types.SimpleNamespace(
        x=types.SimpleNamespace(size=(2132, 1332)), screen=types.SimpleNamespace(scaled=(1600, 1000)))), {"x": 1599, "y": 999})
    ok("input before the first stream maps from the size the viewer was told", early == (2130, 1330), early)
    from darpan.x11 import scale_rgba
    half = scale_rgba(4, 4, bytes([255, 0, 0, 255] * 2 + [0, 0, 0, 0] * 2) * 4, 0.5)
    edge = scale_rgba(2, 1, bytes([255, 255, 255, 255, 0, 0, 0, 0]), 0.5)
    ok("pointer images scale with the picture, weighted by alpha (no dark edges)",
       half == (2, 2, bytes([255, 0, 0, 255, 0, 0, 0, 0]) * 2) and edge == (1, 1, bytes([255, 255, 255, 128])),
       "%s | %s" % (half, edge))
    ok("fit: GNOME's scale, then the desktop size; native or a mode undoes both", before and before.get("fit_scales") == [100, 125, 150, 175, 200]
       and fitted and fitted.get("fitted") == [1600, 1000, 200] and after and "fitted" not in after and got and cleared
       and big and big.get("fitted") == [4096, 2458, 200] and once and undone and refused is not None
       and moded and "fitted" not in moded and unfit,
       "%s | %s | %s | %s" % (before and before.get("fit_scales"), fitted and fitted.get("fitted"), big and big.get("fitted"), seq))

    # on_start restore-order fix (Root Cause 2): when a remembered/pending resolution restore is needed,
    # restore_resolution completes BEFORE _start_capture starts (and an intervening stop cancels start).
    order_log = []

    async def fake_restore_job():
        order_log.append("restore_begin")
        await asyncio.sleep(0.08)
        order_log.append("restore_end")

    async def fake_start_cap(restart=False):
        order_log.append("capture_start")

    rs = types.SimpleNamespace(
        params=None, wants=False, gone=False, cap=None, paused_at=None, crop=None, _start_gen=0,
        ws=types.SimpleNamespace(send_json=lambda m: None), _cuda=lambda: False, _full_colour=lambda: False,
        _capture_size=lambda: None, _resume=lambda: order_log.append("resume"), _start_capture=fake_start_cap,
        hub=types.SimpleNamespace(cfg={"fps": 60}, needs_resolution_restore=lambda s: True,
                                  started_watching=lambda s: asyncio.ensure_future(fake_restore_job()),
                                  stopped_watching=lambda: None))
    rs._task = lambda c: asyncio.ensure_future(c)
    rs._start_after_restore = lambda job, warm, gen: session_mod.Session._start_after_restore(rs, job, warm, gen)
    session_mod.Session.on_start(rs, {"fps": 60})
    await asyncio.sleep(0.15)
    seq_ok = order_log == ["restore_begin", "restore_end", "capture_start"]
    order_log.clear()
    rs.wants = False
    session_mod.Session.on_start(rs, {"fps": 60})
    await asyncio.sleep(0.02)
    session_mod.Session.on_stop(rs, {})               # paused before restore finished: must not start capture
    await asyncio.sleep(0.12)
    cancel_ok = order_log == ["restore_begin", "restore_end"]
    ok("on_start sequences resolution restore before first capture (unit)", seq_ok and cancel_ok,
       "order=%s cancel=%s" % (seq_ok, order_log))

    # Live e2e restore-order check: save a 150 % Fit (1600×1000), restore Native, reconnect & start →
    # the very first `stream` must already be 1600×1000 (no Native 1920×1080 flash before Fit).
    c1 = await WS.connect("127.0.0.1", args.port)
    _, h1 = await c1.recv()
    c1.send({"t": "auth", "proof": proof_for(pw, h1), "client": "test_host.py restore-order"})
    c1.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 4000})
    await pump(c1, 1.5, "stream")
    c1.send({"t": "res", "fit": [1600, 1000], "scale": 150})
    await pump(c1, 2.0, "modes")
    c1.send({"t": "stop"})
    c1.w.close()
    await asyncio.sleep(0.2)
    # Another client with no saved choice restores Native immediately.
    rst = await WS.connect("127.0.0.1", args.port)
    _, hr = await rst.recv()
    rst.send({"t": "auth", "proof": proof_for(pw, hr), "client": "test_host.py native-reset"})
    rst.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 2000})
    await pump(rst, 1.5, "stream")
    rst.send({"t": "res", "native": True})
    await pump(rst, 1.5, "modes")
    rst.w.close()
    await asyncio.sleep(0.2)
    # Now restore-order reconnects and starts watching: first stream must be 1600×1000, never 1920×1080!
    c2 = await WS.connect("127.0.0.1", args.port)
    _, h2 = await c2.recv()
    c2.send({"t": "auth", "proof": proof_for(pw, h2), "client": "test_host.py restore-order"})
    _, ok2 = await pump(c2, 2.0, "ok")
    c2.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 4000})
    seen_streams = []
    end = time.monotonic() + 3.0
    while time.monotonic() < end:
        try:
            kind, m = await asyncio.wait_for(c2.recv(), max(0.05, end - time.monotonic()))
        except asyncio.TimeoutError:
            break
        if kind == "text" and m.get("t") == "stream":
            seen_streams.append((m.get("w"), m.get("h")))
        elif kind == "binary":
            _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
            c2.send({"t": "ack", "id": sid, "n": seq})
            if seen_streams:
                break
    c2.send({"t": "res", "native": True})
    await pump(c2, 1.5, "modes")
    c2.w.close()
    ok("on_start restore-order: first stream is already fitted (no Native→Fit flash)",
       ok2 and ok2.get("screen") == {"w": 1920, "h": 1080} and seen_streams and seen_streams[0] == (1600, 1000),
       "ok.screen=%s, streams=%s" % (ok2 and ok2.get("screen"), seen_streams))

    # Multi-monitor e2e: 3840×1080 Xvfb with two 1920×1080 outputs (DP-1 +0+0 primary, DP-2 +1920+0).
    # Verifies: default primary vs legacy "all", switching monitors (stream id increments, decoded colour),
    # pointer offset (+1920), zero frames on unviewed-monitor damage, switching back to "all",
    # invalid monitor rejection, and X264Capture crop + BT.709/sRGB VUI.
    mm_disp_n = next(n for n in range(200, 300) if not os.path.exists("/tmp/.X11-unix/X%d" % n)
                     and not os.path.exists("/tmp/.X%d-lock" % n))
    mm_disp = ":%d" % mm_disp_n
    mm_port = args.port + 11
    mm_xvfb = subprocess.Popen(["Xvfb", mm_disp, "-screen", "0", "3840x1080x24", "-nolisten", "tcp", "-noreset"],
                               stderr=subprocess.DEVNULL)
    mm_procs = [mm_xvfb]
    try:
        for _ in range(50):
            if os.path.exists("/tmp/.X11-unix/X%d" % mm_disp_n):
                break
            await asyncio.sleep(0.05)
        mm_bin = os.path.join(tmp, "mm-bin")
        os.makedirs(mm_bin)
        mm_xrandr = """#!/bin/sh
if [ "$1" = "--query" ]; then
cat <<'EOF'
Screen 0: minimum 8 x 8, current 3840 x 1080, maximum 16384 x 16384
DP-1 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 530mm x 300mm
   1920x1080     60.00*+
   1280x720      60.00
DP-2 connected 1920x1080+1920+0 (normal left inverted right x axis y axis) 530mm x 300mm
   1920x1080     60.00*+
   1280x720      60.00
HDMI-1 disconnected (normal left inverted right x axis y axis)
EOF
exit 0
fi
exit 0
"""
        mm_nvset = """#!/bin/sh
echo "id=50 :: DPY-1: 1920x1080_60 @1920x1080 +0+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0}, DPY-2: 1920x1080_60 @1920x1080 +1920+0 {ViewPortIn=1920x1080, ViewPortOut=1920x1080+0+0}"
"""
        for tool, text in (("xrandr", mm_xrandr), ("nvidia-settings", mm_nvset)):
            p_tool = os.path.join(mm_bin, tool)
            with open(p_tool, "w") as f:
                f.write(text)
            os.chmod(p_tool, 0o755)
        mm_env = dict(args.host_env, DISPLAY=mm_disp, PATH=mm_bin + os.pathsep + os.environ.get("PATH", ""),
                      XDG_RUNTIME_DIR=os.path.join(tmp, "mm-run"), XDG_STATE_HOME=os.path.join(tmp, "mm-state"))
        os.makedirs(mm_env["XDG_RUNTIME_DIR"], mode=0o700)
        mm_probe_log = os.path.join(tmp, "mm-probe.log")
        mm_probe_code = r'''
import ctypes, sys
x = ctypes.CDLL("libX11.so.6")
x.XOpenDisplay.restype = ctypes.c_void_p; x.XOpenDisplay.argtypes = [ctypes.c_char_p]
d = x.XOpenDisplay(None)
x.XDefaultScreen.argtypes = [ctypes.c_void_p]; s = x.XDefaultScreen(d)
x.XRootWindow.restype = ctypes.c_ulong; x.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
x.XCreateSimpleWindow.restype = ctypes.c_ulong
x.XCreateSimpleWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int]*2 + [ctypes.c_uint]*3 + [ctypes.c_ulong]*2
win = x.XCreateSimpleWindow(d, x.XRootWindow(d, s), 0, 0, 3840, 1080, 0, 0, 0x0)
x.XSelectInput.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_long]
x.XSelectInput(d, win, (1<<2)|(1<<3)|(1<<6)|(1<<15))
x.XMapWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]; x.XMapWindow(d, win)
x.XDefaultGC.restype = ctypes.c_void_p; x.XDefaultGC.argtypes = [ctypes.c_void_p, ctypes.c_int]
gc = x.XDefaultGC(d, s)
x.XSetForeground.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_ulong]
x.XFillRectangle.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint]
x.XFlush.argtypes = [ctypes.c_void_p]; x.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
def paint():
    x.XSetForeground(d, gc, 0xe02020); x.XFillRectangle(d, win, gc, 0, 0, 1920, 1080)
    x.XSetForeground(d, gc, 0x2040e0); x.XFillRectangle(d, win, gc, 1920, 0, 1920, 1080)
    x.XFlush(d)
ev = (ctypes.c_long * 24)()
while True:
    x.XNextEvent(d, ev)
    t = ev[0] & 0x7f
    if t == 12:
        paint()
    elif t == 6:
        xy = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_int * 24)).contents
        print("MOTION %d %d" % (xy[16], xy[17]), flush=True)
    elif t == 4:
        b = ctypes.cast(ctypes.byref(ev), ctypes.POINTER(ctypes.c_uint * 22)).contents[21]
        print("BUTTON press %d" % b, flush=True)
'''
        mm_probe = subprocess.Popen([sys.executable, "-c", mm_probe_code], env=mm_env,
                                    stdout=open(mm_probe_log, "w"), stderr=subprocess.STDOUT)
        mm_procs.append(mm_probe)
        mm_host = subprocess.Popen([sys.executable, "-m", "darpan", "serve", "--port", str(mm_port), "-v"],
                                   env=mm_env, cwd=args.root,
                                   stdout=open(os.path.join(tmp, "mm-host.log"), "w"), stderr=subprocess.STDOUT)
        mm_procs.append(mm_host)
        for _ in range(80):
            try:
                (await asyncio.open_connection("127.0.0.1", mm_port))[1].close()
                break
            except OSError:
                await asyncio.sleep(0.1)

        # (a) Legacy client (no "monitors" cap) gets full 3840×1080 and monitor="all"
        leg = await WS.connect("127.0.0.1", mm_port)
        _, hl = await leg.recv()
        leg.send({"t": "auth", "proof": proof_for(pw, hl), "client": "legacy-mm"})
        leg_msgs = {}
        for _ in range(10):
            kind, m = await asyncio.wait_for(leg.recv(), 5)
            if kind == "text":
                leg_msgs[m["t"]] = m
                if "ok" in leg_msgs and "modes" in leg_msgs:
                    break
        leg.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 4000})
        _, leg_stream = await pump(leg, 3.0, "stream")
        leg.w.close()
        ok("multi-monitor: legacy client gets full screen (all)",
           leg_msgs.get("ok", {}).get("screen") == {"w": 3840, "h": 1080} and
           leg_msgs.get("modes", {}).get("monitor") == "all" and
           len(leg_msgs.get("modes", {}).get("monitors", [])) == 2 and
           "fit_scales" not in leg_msgs.get("modes", {}) and
           leg_stream and (leg_stream.get("w"), leg_stream.get("h")) == (3840, 1080),
           "ok=%s monitor=%s stream=%s" % (leg_msgs.get("ok", {}).get("screen"),
                                           leg_msgs.get("modes", {}).get("monitor"), leg_stream))

        # (b) Client with "monitors" cap defaults to primary DP-1 (red, 1920×1080)
        mc = await WS.connect("127.0.0.1", mm_port)
        _, hm = await mc.recv()
        mc.send({"t": "auth", "proof": proof_for(pw, hm), "client": "modern-mm", "caps": ["monitors"]})
        m_msgs = {}
        for _ in range(10):
            kind, m = await asyncio.wait_for(mc.recv(), 5)
            if kind == "text":
                m_msgs[m["t"]] = m
                if "ok" in m_msgs and "modes" in m_msgs:
                    break
        mc.send({"t": "start", "codec": "h264", "fps": 30, "bitrate": 4000})

        async def collect_stream(ws_c, wait_id_gt=0):
            st, aus = None, []
            t_end = time.monotonic() + 5.0
            while time.monotonic() < t_end and (st is None or len(aus) < 2):
                kind, m = await asyncio.wait_for(ws_c.recv(), max(0.05, t_end - time.monotonic()))
                if kind == "text" and m.get("t") == "stream" and m.get("id", 0) > wait_id_gt:
                    st = m
                    aus.clear()
                elif kind == "binary":
                    _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
                    ws_c.send({"t": "ack", "id": sid, "n": seq})
                    if st and sid == st["id"]:
                        aus.append(m[16:])
            return st, aus

        st1, aus1 = await collect_stream(mc)
        img1 = decode_frames(aus1, os.path.join(tmp, "mm-dp1.png"))
        px1 = img1.getpixel((960, 540))
        ok("multi-monitor: monitors cap defaults to primary DP-1",
           m_msgs.get("ok", {}).get("screen") == {"w": 1920, "h": 1080} and
           m_msgs.get("modes", {}).get("monitor") == "DP-1" and
           st1 and (st1["w"], st1["h"]) == (1920, 1080) and
           px1[0] > 200 and px1[1] < 50 and px1[2] < 50,
           "screen=%s stream=%s px=%s" % (m_msgs.get("ok", {}).get("screen"), st1, px1))

        # (c) Switch to DP-2: stream id increments, decoded colour is blue, pointer offset +1920
        mc.send({"t": "monitor", "name": "DP-2"})
        sw_modes, sw_screen, st2, aus2 = None, None, None, []
        t_end = time.monotonic() + 5.0
        while time.monotonic() < t_end and (st2 is None or len(aus2) < 2 or sw_modes is None):
            kind, m = await asyncio.wait_for(mc.recv(), max(0.05, t_end - time.monotonic()))
            if kind == "text":
                if m.get("t") == "modes":
                    sw_modes = m
                elif m.get("t") == "screen":
                    sw_screen = m
                elif m.get("t") == "stream" and m.get("id", 0) > st1["id"]:
                    st2 = m
                    aus2.clear()
            elif kind == "binary":
                _, _, sid, seq, _ = struct.unpack(">BBHIQ", m[:16])
                mc.send({"t": "ack", "id": sid, "n": seq})
                if st2 and sid == st2["id"]:
                    aus2.append(m[16:])
        img2 = decode_frames(aus2, os.path.join(tmp, "mm-dp2.png"))
        px2 = img2.getpixel((960, 540))
        ok("multi-monitor: switch to DP-2 restarts stream and decodes DP-2",
           st2 and st2["id"] > st1["id"] and (st2["w"], st2["h"]) == (1920, 1080) and
           sw_screen == {"t": "screen", "w": 1920, "h": 1080} and
           sw_modes and sw_modes.get("monitor") == "DP-2" and sw_modes.get("output") == "DP-2" and
           px2[0] < 50 and px2[2] > 200,
           "id %s→%s modes.monitor=%s px=%s" % (st1["id"], st2 and st2["id"], sw_modes and sw_modes.get("monitor"), px2))

        # (d) Pointer click on DP-2 lands at x + 1920
        mc.send({"t": "mm", "x": 100, "y": 120})
        mc.send({"t": "mb", "b": 0, "d": True})
        mc.send({"t": "mb", "b": 0, "d": False})
        await pump(mc, 0.4)
        plines = open(mm_probe_log).read().splitlines()
        ok("multi-monitor: pointer offset on DP-2 lands at (2020, 120)",
           "MOTION 2020 120" in plines and "BUTTON press 1" in plines,
           [l for l in plines if l.startswith("MOTION")][-2:])

        # (e) Zero unviewed-monitor damage: drain settled refreshes, paint DP-1 repeatedly → 0 frames;
        # then paint DP-2 → frame arrives immediately!
        await pump(mc, 2.5)
        xl2 = ctypes.CDLL("libX11.so.6")
        xl2.XOpenDisplay.restype = ctypes.c_void_p; xl2.XOpenDisplay.argtypes = [ctypes.c_char_p]
        xl2.XDefaultScreen.argtypes = [ctypes.c_void_p]
        xl2.XRootWindow.restype = ctypes.c_ulong; xl2.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
        xl2.XCreateGC.restype = ctypes.c_void_p; xl2.XCreateGC.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p]
        xl2.XSetForeground.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_ulong]
        xl2.XFillRectangle.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint]
        xl2.XFlush.argtypes = xl2.XCloseDisplay.argtypes = [ctypes.c_void_p]
        xd2 = xl2.XOpenDisplay(mm_disp.encode())
        r2 = xl2.XRootWindow(xd2, xl2.XDefaultScreen(xd2))
        gc2 = xl2.XCreateGC(xd2, r2, 0, None)
        # Note: probe window covers root, so paint via a small override-redirect child or clear/fill on root;
        # use XCreateSimpleWindow on DP-1 then DP-2 so XDamage fires visibly on the root drawable!
        xl2.XCreateSimpleWindow.restype = ctypes.c_ulong
        xl2.XCreateSimpleWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int]*2 + [ctypes.c_uint]*3 + [ctypes.c_ulong]*2
        xl2.XMapWindow.argtypes = xl2.XDestroyWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
        w_dp1 = xl2.XCreateSimpleWindow(xd2, r2, 100, 100, 300, 300, 0, 0, 0x00ff00)
        xl2.XMapWindow(xd2, w_dp1)
        xl2.XFlush(xd2)
        for i in range(15):
            xl2.XSetForeground(xd2, gc2, 0x00ff00 if i % 2 else 0xffff00)
            xl2.XFillRectangle(xd2, w_dp1, gc2, 0, 0, 300, 300)
            xl2.XFlush(xd2)
            await asyncio.sleep(0.03)
        unviewed_frames, _ = await pump(mc, 0.8)
        xl2.XDestroyWindow(xd2, w_dp1)
        w_dp2 = xl2.XCreateSimpleWindow(xd2, r2, 2020, 100, 300, 300, 0, 0, 0x00ff00)
        xl2.XMapWindow(xd2, w_dp2)
        xl2.XSetForeground(xd2, gc2, 0xffff00)
        xl2.XFillRectangle(xd2, w_dp2, gc2, 0, 0, 300, 300)
        xl2.XFlush(xd2)
        viewed_frames, _ = await pump(mc, 0.8)
        xl2.XDestroyWindow(xd2, w_dp2)
        xl2.XFlush(xd2)
        xl2.XCloseDisplay(xd2)
        if st2 and st2.get("enc") == "nvenc":
            ok("multi-monitor: unviewed monitor activity emits 0 frames",
               unviewed_frames == 0 and viewed_frames >= 1,
               "unviewed=%d, viewed=%d" % (unviewed_frames, viewed_frames))
        else:
            ok("multi-monitor: viewed monitor emits frames (x264 polls continuously)",
               viewed_frames >= 1, "unviewed=%d, viewed=%d" % (unviewed_frames, viewed_frames))

        # (f) Unknown monitor returns error notice; switching to "all" restores full 3840×1080
        mc.send({"t": "monitor", "name": "NOPE-9"})
        _, bad_mon = await pump(mc, 1.5, "notice")
        mc.send({"t": "monitor", "name": "all"})
        st3, aus3 = await collect_stream(mc, wait_id_gt=st2["id"])
        img3 = decode_frames(aus3, os.path.join(tmp, "mm-all.png"))
        px_l, px_r = img3.getpixel((400, 540)), img3.getpixel((3000, 540))
        mc.w.close()
        ok("multi-monitor: switch to 'all' restores full screen; invalid name rejected",
           bad_mon and bad_mon.get("level") == "error" and
           st3 and st3["id"] > st2["id"] and (st3["w"], st3["h"]) == (3840, 1080) and
           px_l[0] > 200 and px_r[2] > 200,
           "bad=%s stream=%s L=%s R=%s" % (bad_mon and bad_mon.get("level"), st3, px_l, px_r))

        # (g) X264Capture crop + BT.709/sRGB VUI on the same 3840×1080 dual-monitor Xvfb
        x264_frames, x264_started = [], asyncio.Event()
        x264_wh = []
        xc = darpan_capture.X264Capture(
            mm_disp, 30, 4000, 4,
            on_start=lambda w, h, e: (x264_wh.append((w, h)), x264_started.set()),
            on_frame=lambda fl, ts, cu, eu, data: x264_frames.append(data),
            on_exit=lambda r: None, crop=(1920, 0, 1920, 1080))
        await xc.start()
        try:
            await asyncio.wait_for(x264_started.wait(), 5)
            await asyncio.sleep(0.3)
        finally:
            await xc.stop()
        x264_img = decode_frames(x264_frames[:2], os.path.join(tmp, "mm-x264.png")) if x264_frames else None
        x264_px = x264_img.getpixel((960, 540)) if x264_img else (0, 0, 0)
        # Verify decoded caps carry BT.709/sRGB VUI (colorimetry=2:3:7:1)
        import gi
        gi.require_version("Gst", "1.0")
        from gi.repository import Gst
        Gst.init(None)
        vp = Gst.parse_launch("appsrc name=src caps=video/x-h264,stream-format=byte-stream,alignment=au "
                              "! avdec_h264 ! appsink name=sink sync=false")
        vp.set_state(Gst.State.PLAYING)
        vp.get_by_name("src").emit("push-buffer", Gst.Buffer.new_wrapped(x264_frames[0]))
        vp.get_by_name("src").emit("end-of-stream")
        vsmp = vp.get_by_name("sink").emit("try-pull-sample", 5 * Gst.SECOND)
        vcol = vsmp.get_caps().get_structure(0).get_value("colorimetry") if vsmp else None
        vp.set_state(Gst.State.NULL)
        ok("x264 crop captures DP-2 (1920×1080) with BT.709/sRGB VUI",
           x264_wh == [(1920, 1080)] and x264_px[2] > 200 and x264_px[0] < 50 and vcol == "2:3:7:1",
           "wh=%s px=%s colorimetry=%s" % (x264_wh, x264_px, vcol))
    finally:
        for p in reversed(mm_procs):
            p.terminate()
            try:
                p.wait(3)
            except subprocess.TimeoutExpired:
                p.kill()

    # >4096 px dual-QHD Xvfb (4480×1440) cropped to 2560×1440+1920+0 on both Vulkan and CUDA NVENC
    if msgs.get("ok", {}).get("enc") != "nvenc":
        print("  SKIP %-34s %s" % ("NVENC --crop on >4096 px screen", "no NVENC on this host"), flush=True)
        return all(r for _, r in results), results
    wide_n = next(n for n in range(300, 390) if not os.path.exists("/tmp/.X11-unix/X%d" % n)
                  and not os.path.exists("/tmp/.X%d-lock" % n))
    wide_disp = ":%d" % wide_n
    wide_xvfb = subprocess.Popen(["Xvfb", wide_disp, "-screen", "0", "4480x1440x24", "-nolisten", "tcp", "-noreset"],
                                 stderr=subprocess.DEVNULL)
    try:
        for _ in range(50):
            if os.path.exists("/tmp/.X11-unix/X%d" % wide_n):
                break
            await asyncio.sleep(0.05)
        xl3 = ctypes.CDLL("libX11.so.6")
        xl3.XOpenDisplay.restype = ctypes.c_void_p; xl3.XOpenDisplay.argtypes = [ctypes.c_char_p]
        xl3.XDefaultScreen.argtypes = [ctypes.c_void_p]
        xl3.XRootWindow.restype = ctypes.c_ulong; xl3.XRootWindow.argtypes = [ctypes.c_void_p, ctypes.c_int]
        xl3.XCreateGC.restype = ctypes.c_void_p; xl3.XCreateGC.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p]
        xl3.XSetForeground.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_ulong]
        xl3.XFillRectangle.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_uint, ctypes.c_uint]
        xl3.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]; xl3.XCloseDisplay.argtypes = [ctypes.c_void_p]
        xd3 = xl3.XOpenDisplay(wide_disp.encode())
        r3 = xl3.XRootWindow(xd3, xl3.XDefaultScreen(xd3))
        gc3 = xl3.XCreateGC(xd3, r3, 0, None)
        xl3.XSetForeground(xd3, gc3, 0x20c020); xl3.XFillRectangle(xd3, r3, gc3, 0, 0, 1920, 1440)
        xl3.XSetForeground(xd3, gc3, 0x9030d0); xl3.XFillRectangle(xd3, r3, gc3, 1920, 0, 2560, 1440)
        xl3.XSync(xd3, 0)
        xl3.XCloseDisplay(xd3)
        cap_bin = os.path.join(args.root, "native", "darpan-capture")
        wide_ok = []
        for api_name, extra_env in (("vulkan", {}), ("cuda", {"DARPAN_NVENC_CUDA": "1"})):
            cp = subprocess.Popen([cap_bin, "--display", wide_disp, "--fps", "30", "--bitrate", "8000",
                                   "--credits", "2", "--crop", "2560x1440+1920+0"],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                  env=dict(os.environ, **extra_env))
            try:
                aus_w, got_api = [], None
                for _ in range(4):
                    hdr = await asyncio.wait_for(asyncio.get_running_loop().run_in_executor(None, cp.stdout.read, 24), 10)
                    if len(hdr) < 24:
                        break
                    ln, fl = struct.unpack("<II", hdr[:8])
                    pay = await asyncio.get_running_loop().run_in_executor(None, cp.stdout.read, ln)
                    if fl & 0x80000000:
                        info = json.loads(pay)
                        if info.get("ev") == "start":
                            got_api = (info.get("api"), info.get("w"), info.get("h"))
                    else:
                        aus_w.append(pay)
                        break
                cp.stdin.write(b"q\n"); cp.stdin.flush(); cp.wait(5)
            finally:
                if cp.poll() is None:
                    cp.kill(); cp.wait()
            wimg = decode_frames(aus_w, os.path.join(tmp, "wide-%s.png" % api_name)) if aus_w else None
            wpx = wimg.getpixel((1280, 720)) if wimg else (0, 0, 0)
            wide_ok.append((got_api == (api_name, 2560, 1440) and abs(wpx[0] - 0x90) < 15 and abs(wpx[1] - 0x30) < 15 and abs(wpx[2] - 0xd0) < 15,
                            got_api, wpx))
        ok("NVENC --crop succeeds on >4096 px screen (Vulkan + CUDA)",
           all(w[0] for w in wide_ok), str([(w[1], w[2]) for w in wide_ok]))
    finally:
        wide_xvfb.terminate()
        wide_xvfb.wait(5)

    return all(r for _, r in results), results


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--display", default=None, help="default: a free display chosen by Xvfb")
    ap.add_argument("--port", type=int, default=47490)
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--root", default=ROOT, help="tree to test (e.g. an extracted .deb's opt/darpan)")
    ap.add_argument("--serve", action="store_true", help="set everything up, print JSON, wait (for browser tests)")
    ap.add_argument("--socket-activate", action="store_true", help="hand the host its socket like systemd does")
    args = ap.parse_args()
    args.probe_w, args.probe_h = 1280, 720
    tmp = tempfile.mkdtemp(prefix="darpan-test-")
    signal.signal(signal.SIGTERM, lambda *a: sys.exit(2))   # make sure `finally` cleanup runs
    procs = []
    if not args.display:
        n = next(n for n in range(80, 400) if not os.path.exists("/tmp/.X11-unix/X%d" % n)
                 and not os.path.exists("/tmp/.X%d-lock" % n))
        args.display = ":%d" % n
        procs.append(subprocess.Popen(["Xvfb", args.display, "-screen", "0", "1920x1080x24", "-nolisten", "tcp"],
                                      stderr=subprocess.DEVNULL))
        for _ in range(50):
            if os.path.exists("/tmp/.X11-unix/X%d" % n):
                break
            time.sleep(0.1)
    fakebin = os.path.join(tmp, "bin")
    os.makedirs(fakebin)
    for tool, text in (("pw-record", FAKE_PW_RECORD), ("nvidia-settings", FAKE_NVIDIA_SETTINGS),
                       ("gsettings", FAKE_GSETTINGS), ("xrandr", FAKE_XRANDR.replace("REAL_XRANDR", shutil.which("xrandr")))):
        with open(os.path.join(fakebin, tool), "w") as f:
            f.write(text)
        os.chmod(os.path.join(fakebin, tool), 0o755)
    env = dict(os.environ, DISPLAY=args.display, XDG_CONFIG_HOME=os.path.join(tmp, "config"),
               PATH=fakebin + os.pathsep + os.environ.get("PATH", ""), DARPAN_FAKE_PW_LOG=os.path.join(tmp, "pw.log"),
               DARPAN_FAKE_TOOL_LOG=os.path.join(tmp, "tools.log"),
               XDG_STATE_HOME=os.path.join(tmp, "state"), XDG_DATA_HOME=os.path.join(tmp, "data"),
               XDG_RUNTIME_DIR=os.path.join(tmp, "run"), HOME=tmp, PYTHONPATH=args.root)
    os.makedirs(env["XDG_RUNTIME_DIR"], mode=0o700)
    os.makedirs(os.path.join(tmp, "config", "darpan"), mode=0o700)
    with open(os.path.join(tmp, "config", "darpan", "config.json"), "w") as f:
        json.dump({"ping_every": 1, "silent_limit": 6}, f)     # liveness in seconds, not minutes
    try:
        probe_log = os.path.join(tmp, "probe.log")
        probe = subprocess.Popen([sys.executable, "-c", PROBE_APP, str(args.probe_w), str(args.probe_h)], env=env,
                                 stdout=open(probe_log, "w"), stderr=subprocess.STDOUT)
        procs.append(probe)
        host_log = open(os.path.join(tmp, "host.log"), "w")
        cmd = [sys.executable, "-m", "darpan", "serve", "--port", str(args.port), "-v"]
        if args.socket_activate:   # exercise the sd_listen_fds path (darpan.socket in production)
            keep = ["DISPLAY", "HOME", "PATH", "PYTHONPATH", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME",
                    "XDG_RUNTIME_DIR", "DARPAN_FAKE_PW_LOG", "DARPAN_FAKE_TOOL_LOG"]   # it starts children with a clean environment
            cmd = ["systemd-socket-activate", "-l", "127.0.0.1:%d" % args.port] + [a for k in keep for a in ("-E", k)] + cmd
        host = subprocess.Popen(cmd, env=env,
                                stdout=host_log, stderr=subprocess.STDOUT, cwd=args.root)
        procs.append(host)
        if args.socket_activate:   # the socket exists before the host: the first connection starts it
            import socket as _s
            for _ in range(50):
                try:
                    _s.create_connection(("127.0.0.1", args.port), 0.5).close()
                    break
                except OSError:
                    time.sleep(0.1)
        for _ in range(50):
            time.sleep(0.2)
            if os.path.exists(os.path.join(tmp, "config", "darpan", "password.txt")):
                try:
                    import socket
                    socket.create_connection(("127.0.0.1", args.port), 0.2).close()
                    break
                except OSError:
                    pass
        if args.serve:
            pw = open(os.path.join(tmp, "config", "darpan", "password.txt")).read().strip()
            print(json.dumps({"port": args.port, "password": pw, "display": args.display, "probe_log": probe_log,
                              "tmp": tmp, "host_log": os.path.join(tmp, "host.log")}), flush=True)
            signal.signal(signal.SIGINT, lambda *a: sys.exit(0))
            restart = []
            signal.signal(signal.SIGUSR1, lambda *a: restart.append(1))
            while True:
                if restart:                      # browser test: host restart → client must reconnect
                    restart.clear()
                    host.terminate()
                    host.wait(10)
                    host = subprocess.Popen(cmd, env=env, stdout=host_log, stderr=subprocess.STDOUT, cwd=args.root)
                    procs.append(host)
                elif host.poll() is not None:
                    return 1
                time.sleep(0.2)
        print("Darpan host test on %s (tmp %s)" % (args.display, tmp))
        args.host_env = env
        good, _ = asyncio.run(run(args, tmp, probe_log))
        print("\nRESULT:", "ALL PASS" if good else "FAILURES")
        return 0 if good else 1
    finally:
        signal.signal(signal.SIGINT, signal.SIG_IGN)     # a repeated Ctrl-C must not cut cleanup short
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        for p in reversed(procs):
            p.terminate()
            try:
                p.wait(3)
            except subprocess.TimeoutExpired:
                p.kill()
        if not args.keep:
            shutil.rmtree(tmp, ignore_errors=True)
        else:
            print("kept", tmp)


if __name__ == "__main__":
    sys.exit(main())
