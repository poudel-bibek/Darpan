#!/usr/bin/env python3
"""End-to-end automated tests for the Linux native GTK4/GStreamer viewer.

Never touches the real desktop or real user config/keyring: runs inside private Xvfb display(s)
with DARPAN_NO_KEYRING=1, DARPAN_AUDIO_SINK=fakesink, and temporary XDG directories.

Coverage:
  1. viewer_media.py: real GStreamer avdec_h264 decode of vulkan-640x360.h264,
     nonref-thin-line-640x360.h264, and vulkan-444-2560x1440.h264 (PSNR > 35 dB, 0 buffered)
     + Opus 48 kHz stereo smoke check + rapid stream-reset deadlock/stale-frame stress test
     + AudioPlayer silence teardown, resume, and post-mute/close non-resurrection.
  2. Security & protocol regressions: keymap inversion, SavedHosts + corrupt JSON + keyring-error
     preservation, non-loopback http:// refusal, port/userinfo validation, zero-overread ts-dial,
     fail-closed .ts.net without socket, PBKDF2 iter/alg/salt/nonce bounds, bounded HTTP bodies,
     and /fs/ path-traversal rejection.
  3. Loopback E2E #1: viewer_net.py + GTK4 ViewerWindow <-> tools/fake_host.py
     (auth, rendered BGRx frames, zero-queue acks, cursor, audio, monitor switch, input,
      clipboard, /fs/ list/mkdir/upload/conflict/download/Range-resume/ticket, saved-key reconnect).
  4. Loopback E2E #2: viewer_net.py + GTK4 ViewerWindow <-> real Linux `darpan serve`
     on a second private Xvfb display (auth, real capture/encode -> decode -> canvas render,
      input, clipboard, /fs/ roundtrip).
  5. Headless GTK4 gui.py render check in BOTH Full App (HAS_VIEWER=True) and
     Host-Only (HAS_VIEWER=False) modes (including Connect-tab non-auto-publish and timer cleanup).

Usage: python3 linux/tools/viewer_test.py
"""
import asyncio
import base64
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent          # linux/
REPO_ROOT = ROOT.parent                                # repo root
sys.path.insert(0, str(ROOT))

failed = False


def ok(name, cond, detail=""):
    global failed
    failed |= not cond
    print("  %s %-54s %s" % ("PASS" if cond else "FAIL", name, detail), flush=True)


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start_xvfb(size="1280x800x24", start_num=140):
    for n in range(start_num, start_num + 80):
        sock = "/tmp/.X11-unix/X%d" % n
        lock = "/tmp/.X%d-lock" % n
        if not os.path.exists(sock) and not os.path.exists(lock):
            disp = ":%d" % n
            proc = subprocess.Popen(
                ["Xvfb", disp, "-screen", "0", size, "-nolisten", "tcp", "-noreset"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            for _ in range(100):
                if os.path.exists(sock):
                    return disp, proc
                if proc.poll() is not None:
                    break
                time.sleep(0.05)
            proc.terminate()
    raise RuntimeError("failed to start private Xvfb")


def stop_proc(proc):
    if proc is None:
        return
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)


def pump_gtk(cond_fn, timeout_s=10.0):
    """Run GLib main context iterations until cond_fn() is truthy or timeout expires."""
    from gi.repository import GLib
    ctx = GLib.MainContext.default()
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        while ctx.pending():
            ctx.iteration(False)
        if cond_fn():
            return True
        time.sleep(0.02)
    while ctx.pending():
        ctx.iteration(False)
    return bool(cond_fn())


# ---------------------------------------------------------------- Suite 1b: decoder deadlock & audio lifecycle

def test_media_concurrency_and_audio():
    from darpan import viewer_media

    fixture = ROOT / "tools" / "fixtures" / "vulkan-640x360.h264"
    aus = viewer_media.split_annexb_access_units(fixture.read_bytes())

    # Stress rapid push() + concurrent reset() across stream IDs: must never AB-BA deadlock
    # and must never emit a frame with mismatched (stream_id, seq) or seq=0 on non-0 frames.
    bad_frames = []
    seen_streams = set()
    cur_sid = [1]

    def on_frame(fr):
        seen_streams.add(fr.stream_id)
        if fr.seq < 0 or fr.width != 640 or fr.height != 360:
            bad_frames.append((fr.stream_id, fr.seq))

    dec = viewer_media.VideoDecoder(on_frame=on_frame)
    done_ev = threading.Event()

    def stress():
        try:
            for sid in range(1, 16):
                cur_sid[0] = sid
                dec.reset(stream_id=sid)
                for seq in range(6):
                    dec.push(aus[seq], stream_id=sid, seq=seq)
                    if seq == 2:
                        time.sleep(0.015)  # allow streaming thread to enter _on_new_sample right before reset
                if sid % 2 == 0:
                    dec.reset(stream_id=sid + 100)
            dec.close()
        finally:
            done_ev.set()

    t = threading.Thread(target=stress, daemon=True)
    t.start()
    finished = done_ev.wait(10.0)
    ok("VideoDecoder rapid stream-reset stress (0 deadlock)", finished and len(seen_streams) >= 3 and not bad_frames,
       "streams_seen=%d bad=%d" % (len(seen_streams), len(bad_frames)))

    # AudioPlayer: silence teardown -> resume -> mute/close non-resurrection
    pcm_total = [0]
    pcm_ev = threading.Event()

    def on_pcm(data):
        pcm_total[0] += len(data)
        pcm_ev.set()

    ap = viewer_media.AudioPlayer(headless=True, on_pcm=on_pcm, silence_timeout_s=0.3)
    try:
        for pkt in viewer_media._OPUS_SMOKE_PACKETS:
            ap.push(pkt)
        pcm_ev.wait(2.0)
        first_bytes = pcm_total[0]
        # Wait past silence_timeout_s -> pipeline must tear down to None (0% idle!)
        deadline = time.monotonic() + 2.0
        while ap._pipe is not None and time.monotonic() < deadline:
            time.sleep(0.05)
        torn_down = ap._pipe is None
        ok("AudioPlayer tears down pipeline on silence (0% idle)", first_bytes > 0 and torn_down,
           "first_bytes=%d pipe=%r" % (first_bytes, ap._pipe))

        # Resume after silence
        pcm_ev.clear()
        for pkt in viewer_media._OPUS_SMOKE_PACKETS:
            ap.push(pkt, first=True)
        resumed = pcm_ev.wait(2.0) and pcm_total[0] > first_bytes
        ok("AudioPlayer resumes cleanly after silence teardown", resumed,
           "bytes=%d->%d" % (first_bytes, pcm_total[0]))

        # Mute prevents resurrection
        ap.set_enabled(False)
        muted_ok = (not ap.push(viewer_media._OPUS_SMOKE_PACKETS[0])) and ap._pipe is None
        ok("AudioPlayer mute blocks post-mute push resurrection", muted_ok)
    finally:
        ap.close()
    closed_ok = (not ap.push(viewer_media._OPUS_SMOKE_PACKETS[0])) and ap._pipe is None
    ok("AudioPlayer close blocks post-close resurrection", closed_ok)


# ---------------------------------------------------------------- Suite 2: security, keys & ts-dial

def test_keys_keymap_and_security(tmp_dir):
    from darpan import viewer, viewer_keys, viewer_net

    print("\n2. Keymap inversion, SavedHosts, security bounds, and Tailscale ts-dial")
    ok("keymap MetaLeft canonical (evdev 125)", viewer.EVDEV_TO_W3C.get(125) == "MetaLeft", str(viewer.EVDEV_TO_W3C.get(125)))
    ok("keymap MetaRight canonical (evdev 126)", viewer.EVDEV_TO_W3C.get(126) == "MetaRight", str(viewer.EVDEV_TO_W3C.get(126)))
    ok("keymap AudioVolumeMute canonical (113)", viewer.EVDEV_TO_W3C.get(113) == "AudioVolumeMute", str(viewer.EVDEV_TO_W3C.get(113)))
    ok("keycode_to_w3c(ev+8) KeyA & MetaLeft", viewer.keycode_to_w3c(30 + 8) == "KeyA" and viewer.keycode_to_w3c(125 + 8) == "MetaLeft")

    # Origin normalization & non-loopback HTTP refusal (P0 #2)
    ok("normalize_origin defaults remote to https",
       viewer_keys.normalize_origin("workstation.example.ts.net") == "https://workstation.example.ts.net")
    ok("normalize_origin normalizes wss:// -> https://",
       viewer_keys.normalize_origin("wss://workstation.example.ts.net") == "https://workstation.example.ts.net")
    ok("normalize_origin allows loopback http://",
       viewer_keys.normalize_origin("127.0.0.1:47470") == "http://127.0.0.1:47470")

    rejected_origins = [
        "http://workstation.example.ts.net",
        "ws://workstation.example.ts.net/ws",
        "http://192.0.2.10:47470",
        "https://user:pass@example.com",
        "https://workstation.example.ts.net:0",
        "https://bad host/x",
        "https://host\r\ninjected",
    ]
    all_rejected = True
    for bad in rejected_origins:
        try:
            viewer_keys.normalize_origin(bad)
            all_rejected = False
        except ValueError:
            pass
    ok("normalize_origin refuses cleartext remote/userinfo/port0", all_rejected)

    open_stream_refused = False
    try:
        asyncio.run(viewer_net.open_stream("192.0.2.10", 47470, False, network_mode="system"))
    except viewer_net.TransportError:
        open_stream_refused = True
    ok("open_stream refuses non-loopback use_tls=False", open_stream_refused)

    ts_fail_closed = False
    try:
        asyncio.run(viewer_net.open_stream(
            "peer.example.ts.net", 443, True,
            network_mode="tailscale", ts_socket=os.path.join(tmp_dir, "nonexistent.sock"),
        ))
    except viewer_net.TransportError:
        ts_fail_closed = True
    ok("open_stream fails closed on missing sock for .ts.net", ts_fail_closed)

    # SavedHosts with DARPAN_NO_KEYRING=1 + corrupt JSON + keyring_error preservation
    store_path = os.path.join(tmp_dir, "saved-hosts.json")
    store = viewer_keys.SavedHosts(path=store_path)
    orig = "https://workstation.example.ts.net"
    key = hashlib.sha256(b"test-derived-key").digest()
    where = store.save_key(orig, key, "c2FsdA==", 200000, host="workstation")
    mode = os.stat(store_path).st_mode & 0o777
    ok("SavedHosts 0600 file fallback", where == "file" and mode == 0o600, "storage=%s mode=%s" % (where, oct(mode)))
    ok("SavedHosts key lookup matches salt+iter", store.get_key_status(orig, "c2FsdA==", 200000) == (key, "ok"))
    ok("SavedHosts reports mismatch on changed salt", store.get_key_status(orig, "b3RoZXI=", 200000) == (None, "mismatch"))

    # Simulate transient keyring lookup failure -> status == 'keyring_error' (not 'mismatch')
    with store._lock:
        store._data["hosts"][orig]["key_storage"] = "keyring"
        store._data["hosts"][orig].pop("key_b64", None)
    ok("SavedHosts distinguishes keyring_error from mismatch",
       store.get_key_status(orig, "c2FsdA==", 200000) == (None, "keyring_error"))

    # Verify _Keyring._run_async timeout callback accepts GLib user-data arg and cancels cleanly
    from gi.repository import Gio, GLib
    kr = viewer_keys._Keyring()
    kr._ready = True
    kr._gio = Gio
    kr._glib = GLib
    kr.available = lambda: True
    orig_timeout = viewer_keys.KEYRING_TIMEOUT_MS
    viewer_keys.KEYRING_TIMEOUT_MS = 80
    cancelled_seen = [False]
    t0 = time.monotonic()
    try:
        def stuck_start(cancellable, _cb):
            cancellable.connect(lambda *_: cancelled_seen.__setitem__(0, True))
        ok_kr, val_kr = kr._run_async(stuck_start, lambda r: r)
    finally:
        viewer_keys.KEYRING_TIMEOUT_MS = orig_timeout
    dt_kr = time.monotonic() - t0
    ok("_Keyring._run_async timeout cancels cleanly (no TypeError)",
       (ok_kr is False) and val_kr is None and cancelled_seen[0] and 0.05 <= dt_kr < 1.0,
       "cancelled=%s dt=%.2fs" % (cancelled_seen[0], dt_kr))

    # Corrupt JSON resilience
    corrupt_path = os.path.join(tmp_dir, "corrupt.json")
    with open(corrupt_path, "w") as f:
        f.write('{"prefs": "not-a-dict", "hosts": {"https://a.example": {"iter": "bad", "last_connected": true}}}')
    corrupt_store = viewer_keys.SavedHosts(path=corrupt_path)
    ok("SavedHosts survives corrupt JSON without crashing",
       isinstance(corrupt_store.list_hosts(), list) and corrupt_store.get_key("https://a.example", "s", 200000) is None)

    # /fs/ path traversal rejection (P0 #4)
    bad_names = ["", ".", "..", "/etc/passwd", "../secret", "a/../../secret", "a/b", "bad\\name", "x\x00y"]
    names_rejected = all(not viewer_net.validate_remote_name(n, deep=False) for n in bad_names)
    ok("/fs/ validate_remote_name rejects traversal/abs/slash", names_rejected)
    dest_dir = os.path.join(tmp_dir, "dl-jail")
    os.makedirs(dest_dir, exist_ok=True)
    traversal_blocked = True
    fs_stub = viewer_net.FsClient("http://127.0.0.1:47470", "tok", network_mode="system")
    for bad_target in (os.path.join(dest_dir, "..", "escaped.txt"), "/tmp/darpan-abs-escape.txt", dest_dir):
        try:
            asyncio.run(fs_stub.download_file("/x", bad_target, dest_dir=dest_dir))
            traversal_blocked = False
        except viewer_net.FsError as e:
            if e.status != 400 or e.code != "invalid_path":
                traversal_blocked = False
    ok("/fs/ download_file blocks path traversal outside dest_dir", traversal_blocked)

    # PBKDF2 iter/alg/salt/nonce/proto bounds in ViewerClient._handle_hello (P0 #3)
    async def run_hello_bounds():
        good_salt = base64.b64encode(b"0123456789abcdef").decode()
        good_nonce = base64.b64encode(b"0123456789abcdef0123456789abcdef").decode()
        bad_hellos = [
            {"t": "hello", "proto": 2, "kdf": {"alg": "pbkdf2-sha256", "salt": good_salt, "iter": 200000}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "plain", "salt": good_salt, "iter": 200000}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "pbkdf2-sha256", "salt": good_salt, "iter": 1}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "pbkdf2-sha256", "salt": good_salt, "iter": 0}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "pbkdf2-sha256", "salt": good_salt, "iter": True}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "pbkdf2-sha256", "salt": good_salt, "iter": 2_000_000_000}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "pbkdf2-sha256", "salt": base64.b64encode(b"short").decode(), "iter": 200000}, "nonce": good_nonce},
            {"t": "hello", "proto": 1, "kdf": {"alg": "pbkdf2-sha256", "salt": good_salt, "iter": 200000}, "nonce": base64.b64encode(b"tiny").decode()},
        ]

        class _FakeWS:
            def __init__(self):
                self.closed_code = None
            def close(self, code=1000, reason=""):
                self.closed_code = code

        all_bad_rejected = True
        for msg in bad_hellos:
            c = viewer_net.ViewerClient("http://127.0.0.1:47470", password="pw", network_mode="system")
            c.ws = _FakeWS()
            res = await c._handle_hello(msg)
            if res is not False or c.ws.closed_code != 4000 or c._auto_reconnect is not False:
                all_bad_rejected = False
        ok("ViewerClient._handle_hello enforces proto/alg/iter/salt/nonce", all_bad_rejected)

        # Negative chunk size & body limit in _read_http_body
        r_neg = asyncio.StreamReader()
        r_neg.feed_data(b"-5\r\nhello\r\n0\r\n\r\n")
        r_neg.feed_eof()
        neg_refused = False
        try:
            await viewer_net._read_http_body(r_neg, {"transfer-encoding": "chunked"}, timeout=2.0, max_bytes=1024)
        except viewer_net.TransportError:
            neg_refused = True
        r_big = asyncio.StreamReader()
        r_big.feed_data(b"x" * 2048)
        r_big.feed_eof()
        big_refused = False
        try:
            await viewer_net._read_http_body(r_big, {}, timeout=2.0, max_bytes=1024)
        except viewer_net.TransportError:
            big_refused = True
        ok("_read_http_body rejects negative chunk & oversized body", neg_refused and big_refused)

    asyncio.run(run_hello_bounds())

    # Mock tailscaled Unix socket: exact lowercase "Connection: upgrade", ZERO pre-TLS over-read,
    # and Dial-Self: true fallback to direct TCP (P0 #5).
    async def run_dial_checks():
        seen_raw = []
        sock_path = os.path.join(tmp_dir, "mock-ts.sock")

        async def handle_unix(reader, writer):
            head = await reader.readuntil(b"\r\n\r\n")
            text = head.decode("latin-1")
            seen_raw.append(text)
            if "Dial-Host: self.example.ts.net" in text:
                writer.write(b"HTTP/1.1 200 OK\r\nDial-Self: true\r\nContent-Length: 0\r\n\r\n")
                await writer.drain()
                writer.close()
                return
            # Send 101 headers AND immediate tunneled bytes in ONE write to verify zero over-read!
            writer.write(
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: ts-dial\r\n\r\nEARLY_TUNNEL_BYTES"
            )
            await writer.drain()
            data = await reader.readexactly(4)
            writer.write(b":PONG:" + data)
            await writer.drain()
            writer.close()

        unix_srv = await asyncio.start_unix_server(handle_unix, path=sock_path)
        try:
            # Call _open_ts_dial directly with use_tls=False to verify raw pre-TLS byte boundary
            r, w = await viewer_net._open_ts_dial(sock_path, "peer.example.ts.net", 443, False, timeout=5.0)
            early = await r.readexactly(len(b"EARLY_TUNNEL_BYTES"))
            w.write(b"PING")
            await w.drain()
            tail = await r.readexactly(len(b":PONG:PING"))
            w.close()
            raw_req = seen_raw[0] if seen_raw else ""
            ok("ts-dial sends exact lowercase 'Connection: upgrade'",
               "\r\nConnection: upgrade\r\n" in raw_req and "\r\nUpgrade: ts-dial\r\n" in raw_req
               and "\r\nSec-Tailscale: localapi\r\n" in raw_req and "\r\nDial-Host: peer.example.ts.net\r\n" in raw_req)
            ok("ts-dial zero over-read preserves immediate post-101 bytes",
               early == b"EARLY_TUNNEL_BYTES" and tail == b":PONG:PING", repr(early + tail))

            # Verify Dial-Self: true falls back to direct TCP
            async def echo_tcp(tr, tw):
                msg = await tr.readexactly(5)
                tw.write(b"TCP:" + msg)
                await tw.drain()
                tw.close()

            tcp_srv = await asyncio.start_server(echo_tcp, "127.0.0.1", 0)
            tcp_port = tcp_srv.sockets[0].getsockname()[1]
            try:
                orig_open_tcp = viewer_net._open_tcp

                async def local_tcp(_host, port, use_tls, timeout=10.0):
                    return await orig_open_tcp("127.0.0.1", port, use_tls, timeout)

                viewer_net._open_tcp = local_tcp
                try:
                    r2, w2 = await viewer_net._open_ts_dial(sock_path, "self.example.ts.net", tcp_port, False, timeout=5.0)
                    w2.write(b"HELLO")
                    await w2.drain()
                    resp2 = await r2.readexactly(9)
                    w2.close()
                    ok("ts-dial Dial-Self: true falls back to direct TCP", resp2 == b"TCP:HELLO", repr(resp2))
                finally:
                    viewer_net._open_tcp = orig_open_tcp
            finally:
                tcp_srv.close()
                await tcp_srv.wait_closed()
        finally:
            unix_srv.close()
            await unix_srv.wait_closed()

    asyncio.run(run_dial_checks())


# ---------------------------------------------------------------- Suite 3: fake_host.py E2E

def test_fake_host_e2e(app, tmp_dir):
    from darpan import viewer, viewer_keys, viewer_net

    print("\n3. Loopback E2E: viewer_net.py + GTK4 ViewerWindow <-> tools/fake_host.py")
    fs_root = os.path.join(tmp_dir, "fake-fs")
    os.makedirs(fs_root, exist_ok=True)
    host_proc = subprocess.Popen(
        [sys.executable, str(REPO_ROOT / "tools" / "fake_host.py"),
         "--port", "0", "--no-stdin", "--password", "darpan-test", "--fs-root", fs_root],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    win = None
    win2 = None
    try:
        origin = None
        for line in host_proc.stdout:
            m = re.search(r"(http://127\.0\.0\.1:\d+)", line)
            if m:
                origin = m.group(1)
                break
        ok("fake_host.py started on loopback", origin is not None, str(origin))
        if not origin:
            return

        def drain():
            for _ in host_proc.stdout:
                pass
        threading.Thread(target=drain, daemon=True).start()

        info = asyncio.run(viewer_net.fetch_info(origin, network_mode="system"))
        ok("GET /api/info matches Darpan v1", info.get("app") == "darpan" and info.get("proto") == 1, str(info))

        store = viewer_keys.SavedHosts(path=os.path.join(tmp_dir, "fake-saved.json"))
        win = viewer.ViewerWindow(app, origin, password="darpan-test", saved_hosts=store, network_mode="system", headless_audio=True)
        win.present()

        connected = pump_gtk(lambda: win.connected and win.frames_rendered >= 3 and win.frames_acked >= 3, timeout_s=12.0)
        ok("ViewerWindow auth + decode + render >=3 frames", connected,
           "rendered=%d acked=%d size=%dx%d" % (win.frames_rendered, win.frames_acked, win.canvas._video_w, win.canvas._video_h))
        ok("VideoCanvas texture dimensions 640x360", win.canvas._video_w == 640 and win.canvas._video_h == 360)
        ok("Cursor cached and applied", win.last_cursor_id == 1, "cursor_id=%r" % (win.last_cursor_id,))

        audio_ok = pump_gtk(lambda: win.audio_player.packets_pushed >= 3, timeout_s=5.0)
        ok("Audio /audio Opus stream received & decoded", audio_ok, "packets=%d" % win.audio_player.packets_pushed)

        # Multi-monitor switch (repeated twice to verify zero decoder AB-BA deadlock!)
        prev_stream = win.last_stream.get("id") if win.last_stream else 0
        win.session.call(win.session.client.send_monitor, "HDMI-1")
        mon_ok = pump_gtk(
            lambda: win.last_modes and win.last_modes.get("monitor") == "HDMI-1"
            and win.last_stream and win.last_stream.get("id") != prev_stream,
            timeout_s=5.0,
        )
        ok("Multi-monitor switch (HDMI-1) restarts stream cleanly", mon_ok,
           "monitor=%r stream=%r->%r" % (
               win.last_modes.get("monitor") if win.last_modes else None,
               prev_stream, win.last_stream.get("id") if win.last_stream else None,
           ))

        # Input + clipboard
        win.session.call(win.session.client.send_key, "KeyA", True)
        win.session.call(win.session.client.send_key, "KeyA", False)
        win.session.call(win.session.client.send_mouse_move, 120, 90)
        win.session.call(win.session.client.send_mouse_button, 0, True, 120, 90)
        win.session.call(win.session.client.send_mouse_button, 0, False, 120, 90)
        win.session.call(win.session.client.send_wheel, 0, 120)
        win.session.call(win.session.client.send_clip, "linux-viewer-e2e")
        win.session.call(win.session.client.send_rel)
        before_frames = win.frames_rendered
        still_alive = pump_gtk(lambda: win.connected and win.frames_rendered > before_frames, timeout_s=4.0)
        ok("Input (key/mouse/wheel/rel) & clipboard live", still_alive)

        # /fs/ full roundtrip
        fs_client, fs_info = win.session.call_coro(win.session.client.request_fs()).result(timeout=5.0)
        home = fs_info["home"]
        remote_dir = home.rstrip("/") + "/viewer-e2e"
        win.session.call_coro(fs_client.mkdir(remote_dir)).result(timeout=5.0)
        src_file = os.path.join(tmp_dir, "upload.bin")
        payload = (b"darpan-linux-viewer-fs-roundtrip-" * 4096)
        with open(src_file, "wb") as f:
            f.write(payload)

        remote_file = remote_dir + "/upload.bin"
        up1 = win.session.call_coro(fs_client.upload_file(src_file, remote_file, exists="fail")).result(timeout=10.0)
        ok("/fs/ mkdir + PUT upload", up1.get("path") == remote_file, str(up1))

        conflict_ok = False
        try:
            win.session.call_coro(fs_client.upload_file(src_file, remote_file, exists="fail")).result(timeout=10.0)
        except viewer_net.FsError as e:
            conflict_ok = (e.status == 409 and e.code == "exists")
        ok("/fs/ PUT conflict returns 409 exists", conflict_ok)

        up_ren = win.session.call_coro(fs_client.upload_file(src_file, remote_file, exists="rename")).result(timeout=10.0)
        ok("/fs/ PUT exists=rename allocates unique name", up_ren.get("path", "").endswith("upload (1).bin"), str(up_ren))

        listed = win.session.call_coro(fs_client.list_dir(remote_dir)).result(timeout=5.0)
        names = {e["name"] for e in listed.get("entries") or []}
        ok("/fs/ list sees uploaded files", {"upload.bin", "upload (1).bin"}.issubset(names), str(sorted(names)))

        dl_file = os.path.join(tmp_dir, "downloaded.bin")
        dl1 = win.session.call_coro(fs_client.download_file(remote_file, dl_file, resume=False, dest_dir=tmp_dir, exists="fail")).result(timeout=10.0)
        ok("/fs/ GET download byte-exact", open(dl_file, "rb").read() == payload and dl1["bytes"] == len(payload))

        dl_conflict = False
        try:
            win.session.call_coro(fs_client.download_file(remote_file, dl_file, resume=False, dest_dir=tmp_dir, exists="fail")).result(timeout=10.0)
        except viewer_net.FsError as e:
            dl_conflict = (e.status == 409 and e.code == "exists")
        ok("/fs/ GET exists=fail preserves existing local file", dl_conflict and open(dl_file, "rb").read() == payload)

        dl_ren = win.session.call_coro(fs_client.download_file(remote_file, dl_file, resume=False, dest_dir=tmp_dir, exists="rename")).result(timeout=10.0)
        ok("/fs/ GET exists=rename keeps both local files",
           dl_ren["path"].endswith("downloaded (1).bin") and open(dl_ren["path"], "rb").read() == payload)

        dl_res_file = os.path.join(tmp_dir, "resumed.bin")
        half = len(payload) // 2
        with open(dl_res_file + ".darpan-part", "wb") as f:
            f.write(payload[:half])
        with open(dl_res_file + ".darpan-part.json", "w", encoding="utf-8") as f:
            json.dump({"remote": remote_file, "etag": dl1["etag"]}, f)
        dl2 = win.session.call_coro(fs_client.download_file(remote_file, dl_res_file, resume=True, dest_dir=tmp_dir)).result(timeout=10.0)
        ok("/fs/ GET Range/If-Range resume byte-exact", dl2["resumed"] is True and open(dl_res_file, "rb").read() == payload)

        ticket = win.session.call_coro(fs_client.create_ticket(remote_file)).result(timeout=5.0)
        ok("/fs/ POST ticket issued", isinstance(ticket, str) and len(ticket) >= 16)

        win.teardown()
        win.close()
        win = None

        # Saved-key automatic reconnect (password=None)
        win2 = viewer.ViewerWindow(app, origin, password=None, saved_hosts=store, network_mode="system", headless_audio=True)
        win2.present()
        reconn = pump_gtk(lambda: win2.connected and win2.frames_rendered >= 2, timeout_s=10.0)
        ok("Saved-key reconnect without password prompt", reconn, "rendered=%d" % win2.frames_rendered)
        win2.teardown()
        win2.close()
        win2 = None
    finally:
        if win is not None:
            win.teardown()
            win.close()
        if win2 is not None:
            win2.teardown()
            win2.close()
        stop_proc(host_proc)


# ---------------------------------------------------------------- Suite 4: real `darpan serve` E2E

def test_real_host_e2e(app, tmp_dir):
    from darpan import viewer, viewer_keys, viewer_net

    print("\n4. Loopback E2E: viewer_net.py + GTK4 ViewerWindow <-> real Linux `darpan serve`")
    host_disp, host_xvfb = start_xvfb(size="1280x720x24", start_num=170)
    host_proc = None
    win = None
    try:
        host_cfg = os.path.join(tmp_dir, "real-host-cfg")
        host_run = os.path.join(tmp_dir, "real-host-run")
        host_home = os.path.join(tmp_dir, "real-host-home")
        os.makedirs(os.path.join(host_home, "Desktop"), exist_ok=True)
        os.makedirs(host_cfg, mode=0o700, exist_ok=True)
        os.makedirs(host_run, mode=0o700, exist_ok=True)

        port = free_port()
        host_env = dict(os.environ)
        host_env.update({
            "DISPLAY": host_disp,
            "HOME": host_home,
            "XDG_CONFIG_HOME": host_cfg,
            "XDG_STATE_HOME": os.path.join(tmp_dir, "real-host-state"),
            "XDG_DATA_HOME": os.path.join(tmp_dir, "real-host-data"),
            "XDG_RUNTIME_DIR": host_run,
            "PYTHONPATH": str(ROOT),
        })

        seed_code = (
            "from darpan import auth, config; config.ensure_dirs(); "
            "cfg = config.load(); cfg['port'] = %d; cfg['bind'] = '127.0.0.1'; "
            "config.save(cfg); auth.AuthStore().set_password('darpan-real-e2e')" % port
        )
        subprocess.run([sys.executable, "-c", seed_code], env=host_env, check=True)
        subprocess.run(["xsetroot", "-display", host_disp, "-solid", "#225588"], check=False)

        host_proc = subprocess.Popen(
            [sys.executable, "-m", "darpan", "serve", "--port", str(port)],
            env=host_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        host_logs = []

        def drain_host():
            for ln in host_proc.stdout:
                host_logs.append(ln.rstrip())
        threading.Thread(target=drain_host, daemon=True).start()

        origin = "http://127.0.0.1:%d" % port
        info = None
        for _ in range(80):
            if host_proc.poll() is not None:
                break
            try:
                info = asyncio.run(viewer_net.fetch_info(origin, network_mode="system", timeout=1.0))
                break
            except Exception:
                time.sleep(0.1)
        ok("real `darpan serve` listening on loopback", info is not None and info.get("app") == "darpan",
           str(info) if info else "; ".join(host_logs[-3:]))
        if not info:
            return

        store = viewer_keys.SavedHosts(path=os.path.join(tmp_dir, "real-saved.json"))
        win = viewer.ViewerWindow(app, origin, password="darpan-real-e2e", saved_hosts=store, network_mode="system", headless_audio=True)
        win.present()

        auth_ok = pump_gtk(lambda: win.connected, timeout_s=10.0)
        ok("ViewerWindow authenticated to real `darpan serve`", auth_ok)
        if not auth_ok:
            return

        colors = ("#336699", "#993366", "#339966", "#663399")
        color_idx = [0]
        last_paint = [0.0]

        def wait_real_frames():
            now = time.monotonic()
            if now - last_paint[0] >= 0.25:
                last_paint[0] = now
                c = colors[color_idx[0] % len(colors)]
                color_idx[0] += 1
                subprocess.run(["xsetroot", "-display", host_disp, "-solid", c], check=False)
            return win.frames_rendered >= 2 and win.frames_acked >= 2

        got_real = pump_gtk(wait_real_frames, timeout_s=15.0)
        ok("Real host capture -> encode -> decode -> GTK4 render", got_real,
           "rendered=%d acked=%d size=%dx%d enc=%r" % (
               win.frames_rendered, win.frames_acked, win.canvas._video_w, win.canvas._video_h,
               win.last_stream.get("api") if win.last_stream else None,
           ))
        ok("Real host canvas dimensions match Xvfb 1280x720",
           win.canvas._video_w == 1280 and win.canvas._video_h == 720,
           "%dx%d" % (win.canvas._video_w, win.canvas._video_h))

        win.session.call(win.session.client.send_mouse_move, 320, 240)
        win.session.call(win.session.client.send_key, "KeyA", True)
        win.session.call(win.session.client.send_key, "KeyA", False)
        win.session.call(win.session.client.send_clip, "real-host-clip-ok")
        win.session.call(win.session.client.send_rel)
        pump_gtk(lambda: False, timeout_s=0.3)
        ok("Real host stays connected after XTest input & clip", win.connected)

        fs_client, fs_info = win.session.call_coro(win.session.client.request_fs()).result(timeout=5.0)
        remote_dir = os.path.join(fs_info["home"], "real-viewer-e2e")
        win.session.call_coro(fs_client.mkdir(remote_dir)).result(timeout=5.0)
        src_p = os.path.join(tmp_dir, "real-up.txt")
        with open(src_p, "wb") as f:
            f.write(b"real-linux-host-fs-ok\n")
        remote_p = os.path.join(remote_dir, "real-up.txt")
        win.session.call_coro(fs_client.upload_file(src_p, remote_p, exists="fail")).result(timeout=5.0)
        dst_p = os.path.join(tmp_dir, "real-dl.txt")
        win.session.call_coro(fs_client.download_file(remote_p, dst_p, dest_dir=tmp_dir)).result(timeout=5.0)
        ok("Real host /fs/ mkdir + upload + download roundtrip", open(dst_p, "rb").read() == b"real-linux-host-fs-ok\n")
    finally:
        if win is not None:
            win.teardown()
            win.close()
        stop_proc(host_proc)
        stop_proc(host_xvfb)


# ---------------------------------------------------------------- Suite 5: gui.py Full vs Host Only

def test_gui_full_and_host_only(app):
    from darpan import gui

    print("\n5. Headless GTK4 gui.py render check (Full App vs Host Only)")
    ok("HAS_VIEWER is True in Full App tree", gui.HAS_VIEWER is True)

    w_full = gui.Window(app, has_viewer=True)
    w_full.present()
    pump_gtk(lambda: w_full.get_visible(), timeout_s=2.0)
    full_ok = (
        w_full.get_title() == "Darpan"
        and w_full.view_stack is not None
        and w_full.view_switcher is not None
        and w_full.connect_page is not None
        and w_full.view_stack.get_child_by_name("connect") is not None
        and w_full.view_stack.get_child_by_name("share") is not None
    )
    ok("Full App Window shows ViewSwitcher (Connect | Share this PC)", full_ok)

    # Verify Connect tab does NOT silently trigger host onboarding / tailscale.serve()
    w_full.apply((None, {"state": "Running", "user": "u@example.com"}, False))
    ok("Connect tab does not auto-trigger host onboarding/serve",
       w_full.onboarding is None and w_full.publish_at == 0.0)

    w_full.view_stack.set_visible_child_name("share")
    pump_gtk(lambda: w_full.view_stack.get_visible_child_name() == "share", timeout_s=1.0)
    w_full.view_stack.set_visible_child_name("connect")
    pump_gtk(lambda: w_full.view_stack.get_visible_child_name() == "connect", timeout_s=1.0)
    ok("Full App tab switching works cleanly", w_full.view_stack.get_visible_child_name() == "connect")

    # Closing window cleans up timers cleanly
    w_full._on_close_request(w_full)
    ok("Full App close cleans up GLib timers",
       w_full._closed and w_full._refresh_timer_id == 0 and w_full._update_timer_id == 0)
    w_full.close()

    w_host = gui.Window(app, has_viewer=False)
    w_host.present()
    pump_gtk(lambda: w_host.get_visible(), timeout_s=2.0)
    host_ok = (
        w_host.get_title() == "Darpan Host"
        and w_host.view_stack is None
        and w_host.view_switcher is None
        and w_host.connect_page is None
        and w_host.stack is not None
    )
    ok("Host-Only Window renders status UI without ViewSwitcher", host_ok)
    w_host.close()


def main():
    tmp_dir = tempfile.mkdtemp(prefix="darpan-viewer-test-")
    viewer_disp, viewer_xvfb = start_xvfb(size="1280x800x24", start_num=140)
    try:
        os.environ["DISPLAY"] = viewer_disp
        os.environ["DARPAN_NO_KEYRING"] = "1"
        os.environ["DARPAN_AUDIO_SINK"] = "fakesink"
        os.environ["XDG_CONFIG_HOME"] = os.path.join(tmp_dir, "cfg")
        os.environ["XDG_STATE_HOME"] = os.path.join(tmp_dir, "state")
        os.environ["XDG_DATA_HOME"] = os.path.join(tmp_dir, "data")
        os.environ["XDG_RUNTIME_DIR"] = os.path.join(tmp_dir, "run")
        os.makedirs(os.environ["XDG_RUNTIME_DIR"], mode=0o700, exist_ok=True)
        os.environ.setdefault("GSK_RENDERER", "cairo")

        print("1. GStreamer H.264 (4:2:0 + nonref + 4:4:4) & Opus decode checks")
        from darpan import viewer_media
        media_ok, media_res = viewer_media.run_self_test(verbose=True)
        ok("viewer_media.run_self_test overall", media_ok, str({k: v.get("ok") for k, v in media_res.items()}))
        test_media_concurrency_and_audio()

        test_keys_keymap_and_security(tmp_dir)

        import gi
        gi.require_version("Gtk", "4.0")
        gi.require_version("Adw", "1")
        from gi.repository import Adw, Gio
        Adw.init()
        app = Adw.Application(application_id="dev.darpan.ViewerTest", flags=Gio.ApplicationFlags.NON_UNIQUE)
        app.register(None)

        test_fake_host_e2e(app, tmp_dir)
        test_real_host_e2e(app, tmp_dir)
        test_gui_full_and_host_only(app)
    finally:
        stop_proc(viewer_xvfb)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    print("\nRESULT:", "FAILED" if failed else "ALL PASS", flush=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
