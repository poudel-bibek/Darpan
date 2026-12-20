"""The Hub owns everything shared (X11, auth, clipboard, cursor, screen mode); each
WebSocket gets a Session that speaks PROTOCOL.md."""
import asyncio
import base64
import collections
import json
import logging
import math
import os
import re
import secrets
import struct
import time
import zlib

from . import audio
from . import auth, capture, config, files, keymap, tailscale
from .clipboard import Clipboard
from .screen import Screen
from .x11 import BUTTONS, X11, find_display, png_rgba, scale_rgba

log = logging.getLogger("darpan.session")

VHDR = struct.Struct(">BBHIQ")
FILE_HDR = struct.Struct(">BI")
UPLOAD_QUEUE_MAX = 2 << 20      # received but not yet written, per upload (clients keep ≤ 512 KiB)
AUTH_TIMEOUT = 10               # s to sign in; clients connect only once they have the password
UNAUTHED_MAX = 32               # connections not yet signed in, in total and per source
UNAUTHED_PER_SOURCE = 4
AUDIO_TOKEN_TTL = 10            # s to open /audio with a token
SHIFT_KC = keymap.x_keycode("ShiftLeft")
# WM_CLASS names of terminal emulators: there ⌘+letter means Ctrl+Shift+letter (copy, paste, tabs)
TERMINALS = {"gnome-terminal-server", "gnome-terminal", "org.gnome.terminal", "org.gnome.ptyxis", "ptyxis", "kgx",
             "org.gnome.console", "kitty", "alacritty", "org.wezfurlong.wezterm", "xterm", "uxterm", "konsole",
             "tilix", "com.gexperts.tilix", "terminator", "xfce4-terminal", "foot", "st-256color", "urxvt",
             "terminology", "guake", "com.mitchellh.ghostty"}


def _b64(b):
    return base64.b64encode(b).decode()


def _desktop_dir():
    """Where dropped files land: on the desktop itself (XDG_DESKTOP_DIR, normally ~/Desktop)."""
    d = None
    try:
        with open(os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"), "user-dirs.dirs")) as f:
            for line in f:
                if line.startswith("XDG_DESKTOP_DIR="):
                    d = os.path.expandvars(line.split("=", 1)[1].strip().strip('"'))
    except OSError:
        pass
    return d or os.path.expanduser("~/Desktop")


FULL_COLOUR_KBPS = 25000                    # Higher Quality (30 Mbit/s) and Max get 4:4:4
MAX_KBPS = 200000                           # the highest bitrate a viewer may choose (darpan-capture's own limit)
NEED_MIB = {"gpu": 512, "nvenc": 192, "444": 256}   # free GPU memory before More GPU (~280 MiB), the GPU at
                                                    # all, or 4:4:4 is tried again
RECHECK_S = 30.0                            # how often, while one of them is off for lack of it
RESTORE_AFTER_S = 10.0                      # the resolution goes back this long after the last viewer leaves
PAUSED_RESTORE_S = None                     # keep fitted resolution while a viewer stays connected (e.g. another Space);
                                            # set to seconds to restore during long pauses instead


class RateControl:
    """Delay-based AIMD. The moment frames start queueing somewhere on the path (ack RTT
    rises above the recent minimum by more than the frame's own serialisation time) the
    bitrate drops. It probes upward while the content uses the bits, and after a few calm
    seconds it also goes back to where it was before the last cut: a desktop is mostly quiet,
    and one Wi-Fi hiccup mustn't leave every later screen change encoded at a fraction of the
    chosen quality. Only acks carry news: a quiet screen sends no frames, so none come back, and
    a tick without any is calm, whatever the last estimate said."""

    CALM = 3.0                              # s without queueing before a quiet picture climbs back

    def __init__(self, start, cap, fps):
        self.cap = max(500, cap)
        self.kbps = min(start, self.cap)
        self.floor = min(1500, self.cap)
        self.fps = fps
        self.win = collections.deque()      # monotonic deque of (t, rtt) for a 10 s min
        self.min_rtt = None
        self.q = 0.0
        self.sent = 0
        self.acks = 0                       # since the last tick
        self.before_cut = self.kbps         # where a quiet climb stops
        self.last = self.calm_since = time.monotonic()

    def on_ack(self, now, rtt, size):
        w = self.win
        while w and w[-1][1] >= rtt:
            w.pop()
        w.append((now, rtt))
        while now - w[0][0] > 10:
            w.popleft()
        self.min_rtt = w[0][1]
        q = rtt - self.min_rtt - size * 8.0 / (self.kbps * 1000.0)
        self.q += 0.25 * ((q if q > 0 else 0.0) - self.q)
        self.acks += 1

    def tick(self, now):
        dt = now - self.last
        if dt < 0.5:
            return None
        used = self.sent * 8 / dt / 1000.0
        self.sent = 0
        self.last = now
        if not self.acks:                   # nothing came back: the last estimate is old news
            self.q = 0.0
        self.acks = 0
        old = self.kbps
        if self.q >= 0.010:
            self.calm_since = now
        if self.q > 0.045:
            self.before_cut = self.kbps
            self.kbps = max(self.floor, int(self.kbps * 0.7))
        elif self.q < 0.010:
            if used > 0.6 * self.kbps:                     # the content uses the bits: probe upward
                self.kbps = min(self.cap, int(self.kbps * 1.15) + 250)
            elif now - self.calm_since >= self.CALM:       # quiet: back to before the last cut, no higher
                self.kbps = max(self.kbps, min(self.cap, self.before_cut, int(self.kbps * 1.15) + 250))
        return self.kbps if self.kbps != old else None

    def window(self):
        if self.min_rtt is None:
            return 4
        return max(3, min(12, math.ceil(self.min_rtt * self.fps) + 2))


class Upload:
    def __init__(self, fid, name, size):
        self.fid, self.size, self.n = fid, size, 0
        name = os.path.basename(str(name).replace("\\", "/"))
        name = re.sub(r"[\x00-\x1f\x7f]", "", name).strip()
        name = name.encode()[:200].decode("utf-8", "ignore").strip()   # ≤ 200 bytes (NAME_MAX is 255)
        if name in ("", ".", ".."):
            name = "file"
        self.name = name
        self.dir = _desktop_dir()
        os.makedirs(self.dir, exist_ok=True)
        self.tmp = os.path.join(self.dir, ".darpan-upload-%s.part" % secrets.token_hex(6))
        self.f = open(self.tmp, "xb")
        self.received = 0                  # bytes accepted from the socket (≥ n, the bytes on disk)
        self.q = asyncio.Queue()           # chunks waiting for the writer (received - n bytes)
        self.task = None

    def write(self, data):
        self.f.write(data)
        self.n += len(data)

    def finish(self):
        self.f.close()
        base, ext = os.path.splitext(self.name)
        path, i = os.path.join(self.dir, self.name), 1
        while os.path.exists(path):
            path = os.path.join(self.dir, "%s (%d)%s" % (base, i, ext))
            i += 1
        os.rename(self.tmp, path)
        return path

    def abort(self):
        try:
            self.f.close()
            os.unlink(self.tmp)
        except OSError:
            pass


class Session:
    def __init__(self, hub, ws, source, headers):
        self.hub, self.ws, self.source = hub, ws, source
        self.sid = secrets.token_hex(6)
        self.ua = headers.get("user-agent", "")[:160]
        self.ts_user = headers.get("tailscale-user-login")
        self.client = self.ua
        self.caps = set()               # what the viewer can do beyond the basics (auth's "caps")
        self.since = time.time()
        self.authed = False
        self.gone = False                 # closed (_close runs once)
        self.wants = False                # the viewer shows the picture: between its start and its stop
        self.ever_watched = False         # started watching at least once (holds resolution while paused)
        # video
        self.cap = None
        self.stream_id = 0
        self.seq = 0
        self.w = self.h = 0
        self.monitor = "all"             # chosen monitor name, or "all" for the combined X screen
        self.crop = None                 # (x, y, w, h) monitor rectangle, or None (whole screen)
        self._start_gen = 0
        self.params = None
        self.paused_at = None
        self._fit_paused = False          # temporarily muted while screen.fit() changes resolution/scale
        self.inflight = {}
        self.window = 4
        self.withhold = 0
        self.rc = None
        self.errors = collections.deque()
        self.x264_until = 0.0            # NVENC failed (e.g. VRAM full): software until then, then retry
        self.x264_backoff = 60.0
        self.short = set()               # "gpu" (More GPU), "nvenc" (the GPU at all), "444" (full colour): off
                                         # for lack of GPU memory, until it has room again
        self.recheck_at = 0.0
        self.recheck_s = RECHECK_S       # doubles each time something that came back has to go again
        self.came_back = set()
        self.told = set()                # each kind of "GPU memory is full" notice once a connection
        self.last_kf = 0.0
        self.wd_after = 3.0              # ack watchdog: 3 s, doubling while acks stay away
        self.last_ping = 0.0
        self.busy = False                # awaiting a slow handler (typing a long text)
        self._kf_pending = False
        self._cap_lock = asyncio.Lock()  # start/stop/restart never overlap (no orphaned encoders)
        self.stats = [0, 0, 0, 0]   # frames, bytes, cap_us, enc_us  (this second)
        self.total = [0, 0]              # frames, bytes: the whole session, for its summary
        self.freeze_at = None            # when the oldest unacked frame of a freeze went out
        self.freezes = []                # how long each lasted (s)
        self.path0 = None                # the tailnet path at the start: "direct" or "relay <region>"
        self.last_stats = time.monotonic()
        # input
        self.keys = set()
        self.cmd_shift = set()           # keys pressed with a Shift we added (⌘ in a terminal)
        self.buttons = set()
        self.wacc = [0, 0]
        self.cursors_sent = set()
        self.uploads = {}
        self.tasks = set()
        self.sound = set()               # this viewer's /audio sockets

    # ------------------------------------------------------------------ lifecycle
    async def run(self):
        hub, ws = self.hub, self.ws
        nonce = os.urandom(32)
        salt = hub.auth.salt or os.urandom(16)
        ws.send_json({"t": "hello", "proto": config.PROTO, "app": config.APP, "ver": config.VERSION,
                      "host": config.hostname(), "nonce": _b64(nonce),
                      "kdf": {"alg": "pbkdf2-sha256", "salt": _b64(salt), "iter": hub.auth.iterations}})
        deadline = time.monotonic() + AUTH_TIMEOUT
        try:
            while True:
                msg = await asyncio.wait_for(ws.recv(), max(0.1, deadline - time.monotonic()))
                if msg is None:
                    return
                if not msg[0]:
                    continue
                m = json.loads(msg[1])
                if not isinstance(m, dict) or m.get("t") != "auth":
                    continue
                if not self._authenticate(m, nonce):
                    return
                break
        except asyncio.TimeoutError:
            hub.limiter.failure(self.source)   # holding a connection without signing in counts too
            ws.close(4002, "auth timeout")
            return
        except ValueError:
            ws.close(4000, "bad message")
            return

        if not await hub.attach():
            ws.close(4004, "no screen yet")
            return
        hub.sessions.add(self)
        hub._active.set()
        try:
            self._welcome()
            while True:
                msg = await ws.recv()
                if msg is None:
                    break
                if msg[0]:
                    try:
                        m = json.loads(msg[1])
                        h = self.HANDLERS.get(m.get("t")) if isinstance(m, dict) else None
                        if h:
                            r = h(self, m)
                            if r is not None:   # ordering matters (e.g. clip before the paste key)
                                self.busy = True    # frames from the peer wait unread meanwhile
                                try:
                                    await r
                                finally:
                                    self.busy = False
                                    ws.last_rx = time.monotonic()
                    except (ValueError, TypeError, KeyError) as e:
                        log.debug("bad message from %s: %s", self.sid, e)
                    except Exception:
                        log.exception("handler failed for %r", msg[1][:80])
                else:
                    try:
                        self._on_binary(msg[1])
                    except Exception:
                        log.exception("binary handler failed")
        finally:
            await self._close()

    def _authenticate(self, m, nonce):
        hub, ws = self.hub, self.ws
        wait = hub.limiter.retry_after(self.source)
        if wait:
            ws.send_json({"t": "denied", "reason": "locked", "retry": wait})
            ws.close(4001, "locked")
            return False
        if not hub.auth.configured:
            ws.send_json({"t": "denied", "reason": "no_password", "retry": 0})
            ws.close(4001, "no password set")
            return False
        if not hub.auth.verify(nonce, m.get("proof", "")):
            hub.limiter.failure(self.source)
            log.warning("bad password from %s (%s)", self.source, self.ua[:60])
            ws.send_json({"t": "denied", "reason": "password", "retry": hub.limiter.retry_after(self.source)})
            ws.close(4001, "bad password")
            return False
        if len(hub.sessions) >= hub.cfg["max_sessions"]:
            ws.send_json({"t": "denied", "reason": "busy", "retry": 5})
            ws.close(4005, "too many sessions")
            return False
        hub.limiter.success(self.source)
        self.authed = True
        hub.unauthed -= 1
        hub._unauthed_done(self.source)
        self.client = str(m.get("client") or self.ua)[:120]
        caps = m.get("caps")
        self.caps = {c for c in caps if isinstance(c, str)} if isinstance(caps, list) else set()
        log.info("session %s: %s from %s%s", self.sid, self.client, self.source,
                 " (%s)" % self.ts_user if self.ts_user else "")
        self._task(self._note_path())
        return True

    def _init_monitor(self):
        mons = self.hub.monitors
        if len(mons) > 1 and "monitors" in self.caps:
            self.monitor = next((m["name"] for m in mons if m.get("primary")), mons[0]["name"])
        elif len(mons) == 1 and "monitors" in self.caps:
            self.monitor = mons[0]["name"]
        else:
            self.monitor = "all"
        self.crop = self._compute_crop(mons)

    def _compute_crop(self, monitors):
        """(x, y, w, h) for the selected monitor when it is a sub-rectangle of the X screen, else None."""
        if not self.monitor or self.monitor == "all" or not monitors:
            return None
        m = next((m for m in monitors if m["name"] == self.monitor), None)
        if not m:
            return None
        sw, sh = self.hub.x.size
        w, h = m["w"] & ~1, m["h"] & ~1
        if m["x"] == 0 and m["y"] == 0 and w == (sw & ~1) and h == (sh & ~1):
            return None
        if m["x"] < 0 or m["y"] < 0 or w < 2 or h < 2 or m["x"] + w > sw or m["y"] + h > sh:
            return None
        return (m["x"], m["y"], w, h)

    def _screen_size(self):
        if self.crop:
            return self.crop[2], self.crop[3]
        return self.hub.screen.scaled or self.hub.x.size

    def _capture_size(self):
        return None if self.crop else self.hub.screen.scaled

    def _modes_msg(self):
        hub = self.hub
        if hub.outputs is not None:
            out = None if self.monitor == "all" else self.monitor
            m = hub.screen.modes_for(hub.outputs, hub.monitors, output=out)
        elif hub.modes:
            m = dict(hub.modes)
        else:
            return None
        m["t"] = "modes"
        m["monitor"] = self.monitor
        return m

    def _welcome(self):
        hub = self.hub
        hub._refresh_url()
        self._init_monitor()
        w, h = self._screen_size()              # what the viewer sees: selected monitor, or scaled at 125-175 %
        self.ws.send_json({"t": "ok", "sid": self.sid, "screen": {"w": w, "h": h}, "codecs": ["h264"],
                           "caps": ["clip", "files", "text", "cursor", "res", "fs"] + (["audio"] if hub.audio_ok else []),
                           "url": hub.url,
                           "enc": "nvenc" if hub.encoder else "x264", "gpu": hub.encoder})
        modes = self._modes_msg()
        if modes:
            self.ws.send_json(modes)
        if hub.cursor_dirty:
            hub._update_cursor()
        self.send_cursor(hub.cursor_id)
        self._task(hub.send_clipboard(self))

    async def _close(self):
        if self.gone:
            return
        self.gone = True
        hub = self.hub
        hub.sessions.discard(self)
        for t in [t for t, (s, _) in hub.audio_tokens.items() if s is self]:
            del hub.audio_tokens[t]
        hub.files.forget(self)             # its file token dies and its transfers stop
        for ws in list(self.sound):
            ws.close(4003, "session ended")
        writers = [u.task for u in self.uploads.values() if u.task]
        for t in list(self.tasks):
            t.cancel()
        await asyncio.gather(*writers, return_exceptions=True)   # they delete their partial files
        self.uploads.clear()
        await self._stop_capture()
        self._release_all()
        if self.authed:
            if self.freeze_at is not None:
                self.freezes.append(time.monotonic() - self.freeze_at)
            secs = max(1.0, time.time() - self.since)
            fz = self.freezes
            log.info("session %s closed after %d min: %d frames, %.1f Mbit/s on average, %s; path %s → %s", self.sid,
                     round(secs / 60), self.total[0], self.total[1] * 8 / secs / 1e6,
                     "%d freeze%s (%.0f s in all, longest %.1f s)" % (len(fz), "" if len(fz) == 1 else "s", sum(fz), max(fz))
                     if fz else "no freezes", self.path0 or "?", await self._path() or "?")
        await hub.session_ended()

    async def _path(self):
        """How the viewer's traffic travels the tailnet: "direct" or "relay <region>"; None if it can't tell."""
        st = await asyncio.to_thread(tailscale.status)
        for p in ((st or {}).get("Peer") or {}).values():
            if self.source in (p.get("TailscaleIPs") or []):
                return "direct" if p.get("CurAddr") else "relay %s" % (p.get("Relay") or "?")
        return None

    async def _note_path(self):
        self.path0 = await self._path()

    def _watchdog(self, now):
        oldest = min(t for t, _ in self.inflight.values())
        if now - oldest > 3.0 and self.freeze_at is None:     # a freeze, whatever its cause
            self.freeze_at = oldest
            self._task(self._log_freeze(now - oldest, len(self.inflight), now - self.ws.last_rx, self.ws.buffered))
        # Acks stopped: resync from a key frame so we never deadlock — unless the socket itself
        # is backed up (link stalled): queueing more frames would only add latency.
        if now - oldest > self.wd_after and self.ws.buffered < 256 * 1024:
            log.info("session %s: ack watchdog, resyncing (next after %d s)", self.sid, min(30, self.wd_after * 2))
            k = len(self.inflight)
            self.inflight.clear()
            self._credit(k)
            self.cap.keyframe()
            self.wd_after = min(30.0, self.wd_after * 2)   # a peer that never acks gets fewer key frames

    def _end_freeze(self, by):
        """A pause or a new stream ends a freeze too (its frames are dropped): count it up to now."""
        if self.freeze_at is not None:
            self.freezes.append(time.monotonic() - self.freeze_at)
            log.info("session %s: picture frozen until %s, %.1f s", self.sid, by, self.freezes[-1])
            self.freeze_at = None

    async def _log_freeze(self, frozen, unacked, quiet, queued):
        # Did the viewer go quiet altogether (the network, or the Mac asleep), or keep talking but stop acking frames
        # (its decoder or display)? Was our own socket backed up? And did the traffic go direct or through a relay?
        log.info("session %s: picture frozen %.1f s: %d frames unacked, last word from the viewer %.1f s ago, "
                 "%d KiB waiting to be sent, path %s", self.sid, frozen, unacked, quiet, queued // 1024,
                 await self._path() or "?")

    def _task(self, coro):
        t = asyncio.get_running_loop().create_task(coro)
        self.tasks.add(t)
        t.add_done_callback(self.tasks.discard)
        return t

    @property
    def watching(self):
        """Showing the picture: streaming and not paused. Only a viewer that watches sets the resolution; one that
        is merely connected (a window hidden, a Mac reconnecting by itself) leaves the desktop as it is."""
        return self.wants and not self.gone

    def kick(self, code=4003, reason="disconnected by host"):
        self.ws.send_json({"t": "bye", "reason": reason})
        self.ws.close(code, reason)

    # ------------------------------------------------------------------ video
    def on_start(self, m):
        if m.get("codec", "h264") != "h264":
            self.ws.send_json({"t": "notice", "level": "error", "text": "unsupported codec"})
            return
        fps = int(m.get("fps") or self.hub.cfg["fps"])
        self.params = {"fps": max(1, min(120, fps)), "bitrate": max(0, min(MAX_KBPS, int(m.get("bitrate") or 0))),
                       "gpu": m.get("gpu") == "full"}
        self._start_gen = getattr(self, "_start_gen", 0) + 1
        gen = self._start_gen
        warm = (self.cap and self.paused_at is not None and self.cap.fps_ == self.params["fps"] and
                getattr(self.cap, "cuda", None) in (None, self._cuda()) and
                getattr(self.cap, "c444", None) in (None, self._full_colour()) and
                getattr(self.cap, "crop", None) == getattr(self, "crop", None))
        restore_job = None
        if not self.wants:
            self.wants = True
            self.ever_watched = True
            restore_job = self.hub.started_watching(self)
        if getattr(self, "_fit_paused", False):
            # A live screen.fit() is settling; its finally block will resume or restart capture.
            return
        if restore_job is not None and self.hub.needs_resolution_restore(self):
            # Sequence remembered/pending resolution restore before the first capture starts, so
            # returning from a paused Space doesn't flash Native -> Fit.
            self._task(self._start_after_restore(restore_job, warm, gen))
        elif warm:
            self._resume()
        else:
            self._task(self._start_capture())

    async def _start_after_restore(self, restore_job, warm, gen):
        try:
            await asyncio.shield(restore_job)
        except Exception:
            pass
        if self.gone or not self.wants or gen != self._start_gen:
            return
        if (warm and self.cap and self.paused_at is not None and self.cap.fps_ == self.params["fps"] and
                getattr(self.cap, "cuda", None) in (None, self._cuda()) and
                getattr(self.cap, "c444", None) in (None, self._full_colour()) and
                getattr(self.cap, "size", None) == self._capture_size() and
                getattr(self.cap, "crop", None) == self.crop):
            self._resume()
        else:
            await self._start_capture()

    def on_stop(self, m):
        self._start_gen = getattr(self, "_start_gen", 0) + 1
        if self.cap and self.paused_at is None:
            self._end_freeze("a pause")
            self.paused_at = time.monotonic()   # keep the encoder warm for a quick resume
            self.cap.pause()
        if self.wants:
            self.wants = False
            self.hub.stopped_watching()

    def on_cfg(self, m):
        if not self.params:
            return
        if "gpu" in m and (m["gpu"] == "full") != self.params["gpu"]:
            self.params["gpu"] = m["gpu"] == "full"
            self.short.discard("gpu")                       # chosen again: try again
            if self.cap and self.paused_at is None and not getattr(self, "_fit_paused", False) and self.cap.encoder == "nvenc":
                self._task(self._start_capture(restart=True))   # the other encoder; a key frame follows
            # (on the software fallback it applies at the next NVENC retry)
        if "fps" in m:
            self.params["fps"] = max(1, min(120, int(m["fps"])))
            if self.cap:
                self.cap.fps(self.params["fps"])
            if self.rc:
                self.rc.fps = self.params["fps"]
        if "bitrate" in m:
            b = max(0, min(MAX_KBPS, int(m["bitrate"])))
            self.params["bitrate"] = b
            if self.rc:
                self.rc.cap = b or self.hub.cfg["max_kbps"]
                # a newly chosen quality applies at once; the rate still drops if the path can't carry it
                self.rc.kbps = self.rc.before_cut = self.rc.cap if b else min(self.rc.kbps, self.rc.cap)
                if self.cap:
                    self.cap.bitrate(self.rc.kbps)
            if not self._full_colour():
                self.short.discard("444")
            if (self.cap and self.paused_at is None and not getattr(self, "_fit_paused", False) and self.cap.encoder == "nvenc" and
                    self.cap.c444 != self._full_colour()):
                self._task(self._start_capture(restart=True))   # full colour on or off: a key frame follows

    def on_kf(self, m):
        # At most one forced key frame per second, but never drop a request: with an infinite
        # GOP a dropped one would leave the client waiting for a key frame forever.
        if not self.cap or getattr(self, "_fit_paused", False):
            return
        wait = self.last_kf + 1.0 - time.monotonic()
        if wait <= 0:
            self.last_kf = time.monotonic()
            self.cap.keyframe()
        elif not self._kf_pending:
            self._kf_pending = True

            def later():
                self._kf_pending = False
                if self.cap:
                    self.last_kf = time.monotonic()
                    self.cap.keyframe()
            asyncio.get_running_loop().call_later(wait, later)

    def on_ack(self, m):
        if m.get("id") != self.stream_id:
            return
        n = m.get("n")
        ent = self.inflight.pop(n, None)
        if ent is None:
            return
        now = time.monotonic()
        give = 1
        for s in [s for s in self.inflight if s < n]:   # frames the client skipped
            del self.inflight[s]
            give += 1
        self.wd_after = 3.0
        if self.freeze_at is not None:
            self.freezes.append(now - self.freeze_at)
            log.info("session %s: picture moving again after %.1f s", self.sid, now - self.freeze_at)
            self.freeze_at = None
        self.rc.on_ack(now, now - ent[0], ent[1])
        self._credit(give)

    def _credit(self, n):
        if self.withhold:
            k = min(self.withhold, n)
            self.withhold -= k
            n -= k
        if n and self.cap and self.paused_at is None and not getattr(self, "_fit_paused", False):
            self.cap.credit(n)

    async def _start_capture(self, restart=False):
        async with self._cap_lock:
            await self._stop_capture_locked()
            await self._start_capture_locked(restart)

    async def _start_capture_locked(self, restart):
        hub, p = self.hub, self.params
        cfg = hub.cfg
        cap_kbps = p["bitrate"] or cfg["max_kbps"]
        if not self.rc or not restart:
            # The quality the viewer chose, from the first frame: starting lower and climbing meant a desktop
            # (mostly quiet, so it never "used" the bits) stayed at the start rate whatever was chosen. The
            # rate still drops the moment the path queues. Only "automatic" starts lower and climbs.
            self.rc = RateControl(cap_kbps if p["bitrate"] else cfg["start_kbps"], cap_kbps, p["fps"])
        self.window = self.rc.window()
        self.withhold = 0
        use_nvenc = hub.encoder and time.monotonic() >= self.x264_until and cfg["encoder"] != "x264"
        cls = capture.NvencCapture if use_nvenc else capture.X264Capture
        kw = {"preset": cfg["preset"], "gpu": cfg["gpu"], "cuda": self._cuda(),
              "chroma444": self._full_colour()} if use_nvenc else {}
        fps = p["fps"] if use_nvenc else min(p["fps"], 30)   # software encoding: spare the CPU
        self.stream_id = (self.stream_id % 0xFFFF) + 1
        self.seq = 0
        self._end_freeze("a new stream")
        self.inflight.clear()
        self.wd_after = 3.0
        self.paused_at = None
        mine = []

        def current(fn):            # a replaced capture's queued frames and events are stale
            return lambda *a: fn(*a) if mine and mine[0] is self.cap else None

        self.cap = cls(hub.display, fps, self.rc.kbps, self.window, on_start=current(self._cap_started),
                       on_frame=current(self._cap_frame), on_exit=current(self._cap_exit),
                       size=self._capture_size(), crop=self.crop, **kw)
        mine.append(self.cap)
        try:
            await self.cap.start()
        except Exception as e:
            log.exception("capture start failed")
            self.ws.send_json({"t": "notice", "level": "error", "text": "screen capture failed: %s" % e})
            self.cap = None

    async def _stop_capture(self):
        async with self._cap_lock:
            await self._stop_capture_locked()

    async def _stop_capture_locked(self):
        cap, self.cap = self.cap, None
        if cap:
            await cap.stop()

    def _resume(self):
        self.paused_at = None
        self.withhold = 0                 # fresh window: a shrink pending from before the pause is moot
        self.stream_id = (self.stream_id % 0xFFFF) + 1
        self.seq = 0
        self.inflight.clear()
        self.wd_after = 3.0
        self.ws.send_json(self._stream_msg(self.w, self.h))
        self.cap.keyframe()
        self.cap.refresh()
        self.cap.credit(self.window)

    def _cuda(self):
        """NVENC through CUDA: once Vulkan Video failed, or for More GPU while the GPU has the memory for it."""
        return self.hub.no_vulkan or (self.params["gpu"] and "gpu" not in self.short)

    def _full_colour(self):
        """4:4:4 for a viewer that decodes it, at Higher Quality and Max: past 4:2:0's ceiling
        (about 34.7 dB on coloured text at any bitrate) for about 2 ms more encoding a frame."""
        return "h264-444" in self.caps and (self.params["bitrate"] or self.hub.cfg["max_kbps"]) >= FULL_COLOUR_KBPS

    def _stream_msg(self, w, h):
        return {"t": "stream", "id": self.stream_id, "codec": "h264", "w": w, "h": h, "fps": self.params["fps"],
                "enc": self.cap.encoder, "api": self.cap.api, "chroma": self.cap.chroma}

    def _cap_started(self, w, h, enc):
        self.w, self.h = w, h
        log.info("session %s: stream %d: %dx%d %s via %s, %s, %d fps, %d kbit/s", self.sid, self.stream_id, w, h,
                 self.cap.encoder, self.cap.api, "4:4:4" if self.cap.chroma == 444 else "4:2:0", self.params["fps"],
                 self.rc.kbps)
        self.ws.send_json(self._stream_msg(w, h))
        if self.cap.encoder == "nvenc" and self.cap.chroma != 444 and self._full_colour() and "444" not in self.short:
            if self._short_of_memory("444"):   # (with room to spare, this GPU just can't encode 4:4:4: say nothing)
                log.warning("session %s: no GPU memory for full colour — 4:2:0 until there is", self.sid)
                self._tell("444", "Full colour is off for now: the Linux computer's GPU memory is full. It comes back "
                           "by itself when there's room.")

    def _cap_frame(self, flags, ts, cap_us, enc_us, data):
        if self.paused_at is not None or getattr(self, "_fit_paused", False) or self.ws.closed:
            return
        seq = self.seq
        self.seq = (seq + 1) & 0xFFFFFFFF
        n = len(data)
        self.inflight[seq] = (time.monotonic(), n)
        self.ws.send_binary(VHDR.pack(1, flags & 3, self.stream_id, seq, ts), data)
        self.rc.sent += n
        st = self.stats
        st[0] += 1
        st[1] += n
        self.total[0] += 1
        self.total[1] += n
        st[2] += cap_us
        st[3] += enc_us

    def _cap_exit(self, reason):
        if self.ws.closed or not self.params:
            return
        now = time.monotonic()
        if reason == "resize":
            delay = 0.3
        elif reason == "no-nvenc" and self._cuda() and not self.hub.no_vulkan:
            if self._short_of_memory("gpu"):
                log.warning("session %s: no GPU memory for the more-GPU encoder — the standard one until there is",
                            self.sid)
                self._tell("gpu", "Can't use more of the Linux computer's GPU right now: its memory is full. "
                           "Darpan switches over by itself when there's room.")
            else:                                  # not memory: CUDA can't do it here, so not on this connection
                log.warning("session %s: the more-GPU encoder failed — the standard one instead", self.sid)
                self.params["gpu"] = False
                self.ws.send_json({"t": "notice", "level": "info",
                                   "text": "Can't use more of the Linux computer's GPU on this connection"})
            delay = 0
        elif reason == "no-nvenc":
            self._fall_back_to_x264("NVENC unavailable")
            if self._short_of_memory("nvenc"):
                self._tell("nvenc", "The Linux computer's GPU memory is full, so it's encoding on its processor for "
                           "now. Darpan switches back by itself when there's room.")
            delay = 0
        elif reason == "vulkan":                   # the same NVENC through CUDA, for as long as we run
            log.warning("session %s: Vulkan Video failed — NVENC through CUDA from now on", self.sid)
            self.hub.no_vulkan = True
            delay = 0
        else:
            self.errors.append(now)
            while self.errors and now - self.errors[0] > 60:
                self.errors.popleft()
            if len(self.errors) >= 3 and time.monotonic() >= self.x264_until:
                self._fall_back_to_x264("NVENC keeps failing")
            delay = min(5, len(self.errors))
        if self.paused_at is not None or getattr(self, "_fit_paused", False):
            # The viewer is hidden or muted during a live fit: leave the encoder down until resume/settle.
            self.cap = None
            return

        async def later():
            await asyncio.sleep(delay)
            if not self.ws.closed:
                await self._start_capture(restart=True)
        self._task(later())

    def _short_of_memory(self, what):
        """After a failed encoder start: if the GPU really is short of memory, note it, to look again later (less
        often each time a comeback fails: training's memory moves, and a host near the line would flap). A
        failure with memory to spare is something else."""
        free = capture.gpu_free_mib(self.hub.cfg["gpu"])
        if free is None or free >= NEED_MIB[what]:
            return False
        if what in self.came_back:                       # back, and gone again: look less often
            self.recheck_s = min(8 * RECHECK_S, 2 * self.recheck_s)
        self.came_back.discard(what)
        self.short.add(what)
        self.recheck_at = time.monotonic() + self.recheck_s
        return True

    def _tell(self, what, text):
        if what not in self.told:
            self.told.add(what)
            self.ws.send_json({"t": "notice", "level": "info", "text": text})

    def _recheck_gpu(self, now):
        """More GPU, the GPU itself or full colour went for lack of GPU memory: bring back whatever fits again."""
        self.recheck_at = now + self.recheck_s
        free = capture.gpu_free_mib(self.hub.cfg["gpu"])
        back = {k for k in self.short if free is not None and free >= NEED_MIB[k]}
        if back:
            log.info("session %s: GPU memory free again (%d MiB): %s back", self.sid, free,
                     ", ".join({"gpu": "More GPU", "nvenc": "the GPU", "444": "full colour"}[k] for k in sorted(back)))
            if "nvenc" in back:
                self.x264_until = 0.0            # don't wait out the software back-off
            self.short -= back
            self.came_back |= back
            self._task(self._start_capture(restart=True))

    def _fall_back_to_x264(self, why):
        log.warning("session %s: %s — software encoding for %d s, then NVENC again", self.sid, why,
                    self.x264_backoff)
        self.x264_until = time.monotonic() + self.x264_backoff
        self.x264_backoff = min(900.0, self.x264_backoff * 2)

    def tick(self, now):
        """Once a second: liveness, stats, congestion control, watchdog, idle encoder teardown."""
        cfg = self.hub.cfg
        if not self.busy and now - self.ws.last_rx > cfg["silent_limit"]:
            # Every WebSocket client answers pings, so silence this long means the peer is gone
            # (e.g. a killed process whose connection never closed). Free its encoder now.
            log.info("session %s: no reply for %d s, closing", self.sid, cfg["silent_limit"])
            self.ws.abort()
            return
        if now - self.last_ping >= cfg["ping_every"]:
            self.last_ping = now
            self.ws.ping()
        if not self.cap or getattr(self, "_fit_paused", False):
            return
        if (self.cap.encoder == "x264" and self.hub.encoder and self.x264_until and now >= self.x264_until
                and self.paused_at is None and not self._cap_lock.locked()):
            self.x264_until = 0.0                      # retry NVENC (training may have freed VRAM)
            self._task(self._start_capture(restart=True))
            return
        if self.paused_at is not None:
            if now - self.paused_at > 15:
                self._task(self._stop_capture())
            return
        if self.short and now >= self.recheck_at and not self._cap_lock.locked():
            self._recheck_gpu(now)
            return
        new = self.rc.tick(now)
        if new is not None:
            self.cap.bitrate(new)
        win = self.rc.window()
        if win > self.window:
            self._credit(win - self.window)
        elif win < self.window:
            self.withhold += self.window - win
        self.window = win
        if self.inflight:
            self._watchdog(now)
        f, b, c, e = self.stats
        dt = now - self.last_stats
        self.last_stats = now
        if f:
            self.ws.send_json({"t": "stats", "fps": round(f / dt, 1), "kbps": int(b * 8 / dt / 1000),
                               "cap_ms": round(c / f / 1000, 2), "enc_ms": round(e / f / 1000, 2),
                               "br": self.rc.kbps, "win": self.window,
                               "rtt": round((self.rc.min_rtt or 0) * 1000, 1), "q": round(self.rc.q * 1000, 1)})
        self.stats = [0, 0, 0, 0]

    # ------------------------------------------------------------------ input
    def _xy(self, m):
        crop = getattr(self, "crop", None)
        if crop:
            ox, oy, sw, sh = crop
        else:
            ox, oy = 0, 0
            sw, sh = self.hub.x.size
        x, y = int(m["x"]), int(m["y"])
        bw, bh = (self.w, self.h) if self.w else ((sw, sh) if crop else (self.hub.screen.scaled or (sw, sh)))
        if (bw, bh) != (sw, sh):
            x, y = x * sw // bw, y * sh // bh
        return ox + max(0, min(sw - 1, x)), oy + max(0, min(sh - 1, y))

    def on_mm(self, m):
        self.hub.x.motion(*self._xy(m))

    def on_mb(self, m):
        b = BUTTONS.get(m.get("b"))
        if not b:
            return
        down = bool(m.get("d"))
        if "x" in m:
            self.hub.x.motion(*self._xy(m))
        (self.buttons.add if down else self.buttons.discard)(b)
        self.hub.x.button(b, down)

    def on_wh(self, m):
        for i, (neg, pos) in enumerate(((4, 5), (6, 7))):
            v = int(m.get("dy" if i == 0 else "dx", 0))
            if not v:
                continue
            self.wacc[i] += max(-120 * 50, min(120 * 50, v))
            clicks = int(self.wacc[i] / 120)
            if clicks:
                self.wacc[i] -= clicks * 120
                self.hub.x.wheel(pos if clicks > 0 else neg, abs(clicks))

    def on_key(self, m):
        kc = keymap.x_keycode(m.get("c"))
        if kc is None:
            return
        down = bool(m.get("d"))
        self.hub.begin_control()
        x = self.hub.x
        if down and kc in self.keys:
            # Client-driven auto-repeat. With host auto-repeat off the X server ignores a
            # press of a key that is already down, so each repeat is sent as up+down.
            x.key(kc, False)
        elif (down and m.get("cmd") and str(m.get("c")).startswith("Key") and SHIFT_KC not in self.keys
              and any(n in TERMINALS for n in x.focused_class())):
            # ⌘+letter (sent as Ctrl) in a terminal is the terminal's shortcut, Ctrl+Shift+letter;
            # ⌃ stays the shell's Ctrl. The Shift lasts until this key goes up.
            x.key(SHIFT_KC, True)
            self.cmd_shift.add(kc)
        (self.keys.add if down else self.keys.discard)(kc)
        x.key(kc, down)
        if not down and kc in self.cmd_shift:
            self.cmd_shift.discard(kc)
            # the last ⌘ letter lets go of our Shift; never one the user is holding
            if not self.cmd_shift and SHIFT_KC not in self.keys:
                x.key(SHIFT_KC, False)

    def on_rel(self, m):
        self._release_all()

    def _release_all(self):
        x = self.hub.x
        for kc in self.keys:
            x.key(kc, False)
        if self.cmd_shift:
            x.key(SHIFT_KC, False)
            self.cmd_shift.clear()
        for b in self.buttons:
            x.button(b, False)
        self.keys.clear()
        self.buttons.clear()

    def on_txt(self, m):
        s = str(m.get("s", ""))[:4096]
        if s:
            return self.hub.type_text(s)   # awaited: later keys can't overtake the text

    def on_clip(self, m):
        # Awaited by the receive loop: the host clipboard holds the new text before the next
        # message (typically the paste shortcut) is injected.
        text = m.get("text")
        if isinstance(text, str) and len(text) <= 1 << 20:
            return self.hub.set_clipboard(text, self)

    def on_ping(self, m):
        self.ws.send_json({"t": "pong", "c": m.get("c"), "s": int(time.monotonic() * 1e6)})

    def send_cursor(self, cid):
        if cid is None:
            return
        full = self.hub.cursor_cache.get(cid)
        if cid and full and cid not in self.cursors_sent:
            self.cursors_sent.add(cid)
            self.ws.send_json(full)
        else:
            self.ws.send_json({"t": "cur", "id": cid})

    # ------------------------------------------------------------------ resolution & monitors
    def on_res(self, m):
        self.hub.job(self.hub.change_resolution(self, m))   # (not a session task: see Hub.job)

    def on_modes(self, m):
        self._task(self.hub.refresh_modes(send_to=self))

    def on_monitor(self, m):
        if self.hub.login_screen:
            return
        name = m.get("name")
        if not isinstance(name, str):
            return
        mons = self.hub.monitors
        if name != "all" and not any(o["name"] == name for o in mons):
            self.ws.send_json({"t": "notice", "level": "error", "text": "unknown monitor: %s" % name})
            return
        old_mon, old_crop = self.monitor, self.crop
        self.monitor = name
        self.crop = self._compute_crop(mons)
        if self.monitor == old_mon and self.crop == old_crop:
            msg = self._modes_msg()
            if msg:
                self.ws.send_json(msg)
            return
        w, h = self._screen_size()
        self.w, self.h = w, h
        self.ws.send_json({"t": "screen", "w": w, "h": h})
        msg = self._modes_msg()
        if msg:
            self.ws.send_json(msg)
        if self.cap:
            self._task(self._stop_capture() if self.paused_at is not None else self._start_capture(restart=True))

    # ------------------------------------------------------------------ sound
    def on_audio(self, m):
        hub = self.hub
        if not m.get("on"):
            for ws in list(self.sound):
                ws.close(1000)
            return
        try:
            if not hub.audio_ok:
                raise OSError("no PipeWire or libopus")
            if time.monotonic() < hub.audio_retry_at:
                raise OSError("capture kept failing; trying again later")
            if hub.audio_pre_skip is None:
                hub.audio_pre_skip = audio.lookahead()
        except OSError as e:
            log.info("sound unavailable: %s", e)
            self.ws.send_json({"t": "audio", "error": "unavailable"})
            return
        self.ws.send_json({"t": "audio", "token": _b64(hub.audio_token(self)), "codec": "opus", "rate": audio.RATE,
                           "channels": audio.CHANNELS, "frame_ms": 10, "pre_skip": hub.audio_pre_skip})

    # ------------------------------------------------------------------ uploads
    def on_fs(self, m):
        self.ws.send_json(self.hub.files.hello(self, _desktop_dir()))

    def on_fput(self, m):
        fid, size = int(m.get("id", 0)) & 0xFFFFFFFF, int(m.get("size", -1))
        if fid in self.uploads or not 0 <= size <= 64 << 30 or len(self.uploads) >= 8:
            self.ws.send_json({"t": "ferr", "id": fid, "e": "rejected"})
            return
        try:
            up = Upload(fid, m.get("name", "file"), size)
        except OSError as e:
            self.ws.send_json({"t": "ferr", "id": fid, "e": str(e)})
            return
        self.uploads[fid] = up
        up.task = self._task(self._upload_writer(up))
        self.ws.send_json({"t": "fok", "id": fid})

    def on_fabort(self, m):
        up = self.uploads.pop(int(m.get("id", 0)), None)
        if up:
            self._cancel_upload(up)

    def _cancel_upload(self, up):
        # A task cancelled before it ever ran skips its own cleanup, so remove the partial file once
        # the task is done either way; by then any in-flight write has finished (abort is idempotent).
        up.task.add_done_callback(lambda _t: up.abort())
        up.task.cancel()

    async def _upload_writer(self, up):
        """Disk writes happen on a worker thread, so a slow disk (checkpointing, writeback) never
        stalls video or input; each fack is sent once its bytes are actually written."""
        loop = asyncio.get_running_loop()
        try:
            while up.n < up.size:
                chunk = await up.q.get()
                fut = loop.run_in_executor(None, up.write, chunk)
                try:
                    await asyncio.shield(fut)
                except asyncio.CancelledError:
                    try:
                        await fut                  # let the in-flight write finish before cleanup
                    except Exception:
                        pass
                    raise
                self.ws.send_json({"t": "fack", "id": up.fid, "n": up.n})
            self._finish_upload(up)
        except OSError as e:
            self.uploads.pop(up.fid, None)
            up.abort()
            self.ws.send_json({"t": "ferr", "id": up.fid, "e": str(e)})
        except asyncio.CancelledError:
            up.abort()
            raise

    def _on_binary(self, data):
        if len(data) < FILE_HDR.size or data[0] != 2:
            return
        _, fid = FILE_HDR.unpack_from(data)
        up = self.uploads.get(fid)
        if not up:
            return
        chunk = data[FILE_HDR.size:]
        if up.received + len(chunk) > up.size:
            self.uploads.pop(fid)
            self._cancel_upload(up)
            self.ws.send_json({"t": "ferr", "id": fid, "e": "too much data"})
            return
        if up.received + len(chunk) - up.n > UPLOAD_QUEUE_MAX:
            # PROTOCOL.md §7 allows 1 MiB un-acked: a client far past it would fill our memory
            self.uploads.pop(fid)
            self._cancel_upload(up)
            self.ws.send_json({"t": "ferr", "id": fid, "e": "flow control: too much un-acked data"})
            return
        up.received += len(chunk)
        up.q.put_nowait(chunk)

    def _finish_upload(self, up):
        self.uploads.pop(up.fid, None)
        try:
            path = up.finish()
        except OSError as e:
            up.abort()                    # never leave a hidden full-size .part behind
            self.ws.send_json({"t": "ferr", "id": up.fid, "e": str(e)})
            return
        log.info("session %s uploaded %s (%d bytes)", self.sid, path, up.size)
        self.ws.send_json({"t": "fdone", "id": up.fid, "path": path})

    HANDLERS = {
        "start": on_start, "stop": on_stop, "cfg": on_cfg, "kf": on_kf, "ack": on_ack,
        "mm": on_mm, "mb": on_mb, "wh": on_wh, "key": on_key, "rel": on_rel, "txt": on_txt,
        "clip": on_clip, "ping": on_ping, "res": on_res, "modes": on_modes, "monitor": on_monitor,
        "fput": on_fput, "fabort": on_fabort, "audio": on_audio, "fs": on_fs,
    }


def _kind(session):
    """The kind of client, e.g. "Darpan for Mac on macOS" or "Chrome on Windows": its name without
    version numbers. Remembered choices are keyed by it, so no address is stored."""
    return re.sub(r"\s*\d+(?:\.\d+)+", "", session.client).strip()


class Hub:
    def __init__(self, cfg):
        self.cfg = cfg
        self.auth = auth.AuthStore()
        self.limiter = auth.RateLimiter()
        self.sessions = set()
        self.unauthed = 0
        self.display = None
        self.login_screen = False        # nobody is logged in: we show the login screen
        self.x = None
        self.encoder = None
        self.no_vulkan = False           # Vulkan Video broke once: encode through CUDA
        self.url = None
        self.modes = None
        self.outputs = None
        self.monitors = []
        self.clip = None
        self.clip_text = None
        self.cursor_id = None
        self.cursor_cache = collections.OrderedDict()
        self.screen = None
        self.repeat_marker = os.path.join(config.state_dir(), "autorepeat-off")
        self.res_file = os.path.join(config.state_dir(), "resolutions.json")   # each device's last choice
        self._repeat_off = False
        self._cursor_pending = False
        self.cursor_dirty = True       # shapes/clipboard are only read while someone is connected
        self._scaled_was = None        # the scaled size viewers were last told of (125-175 %), see _rescale
        self.clip_dirty = True
        self._clip_task = None
        self._active = asyncio.Event()
        self._url_at = -1e9
        self._restore_keymap = None
        self._typing = asyncio.Lock()
        self._screen = asyncio.Lock()     # set_mode / restore never interleave
        self.jobs = set()                 # display changes, run to the end whoever asked (see job)
        self._restoring = None            # the pending put-it-back, after the last viewer left ...
        self._restore_at = 0.0            # ... at this time (each departure pushes it out)
        self._restore_wake = asyncio.Event()   # ... or brings it in: the waiting looks at the new time
        self.unauthed_by = collections.Counter()
        self.audio_ok = audio.available()
        self.audio_pre_skip = None
        self.audio_tokens = {}           # token -> (session, expiry): single use, 10 s
        self.listeners = {}              # /audio socket -> [session, dropped since last packet]
        self.sound = None                # audio.Capture while anyone listens
        self.audio_fails = 0
        self.audio_retry_at = 0.0
        self.files = files.Files(self)    # /fs/ requests (PROTOCOL.md §7.1)
        self.loop = None

    async def start(self):
        self.loop = asyncio.get_running_loop()
        await self.attach()
        if self.cfg["encoder"] in ("auto", "nvenc"):
            self.encoder = await capture.probe_nvenc(self.cfg["gpu"])
        log.info("encoder: %s", ("NVENC on " + self.encoder) if self.encoder else "x264 (software)")
        self.loop.create_task(self._housekeeping())
        self._refresh_url()

    async def attach(self):
        """Take the screen: the desktop, or before anyone logs in, the login screen. False while
        there is none yet (the computer is starting up); every sign-in looks again. When the X
        server goes away (log in, log out), so do we, and systemd starts us afresh."""
        if self.x:
            return True
        found = find_display()
        if not found:
            return False
        self.display, self.login_screen = found
        self.clip, self.screen = Clipboard(self.display), Screen(self.display)
        self.x = X11(self.display)
        self.x.on_cursor = self._on_cursor
        self.x.on_clipboard = self._on_clipboard
        self.x.on_resize = self._on_resize
        self.x.watch(self.loop)
        if os.path.exists(self.repeat_marker):     # we crashed while a session had control
            self.x.set_autorepeat(True)
            os.unlink(self.repeat_marker)
        log.info("screen: %s%s", self.display, " (login screen)" if self.login_screen else "")
        if not self.login_screen:                  # the login screen keeps its own resolution
            await self.screen.restore()
            await self.refresh_modes()
        return True

    def info(self):
        self._refresh_url()
        return {"app": config.APP, "ver": config.VERSION, "proto": config.PROTO,
                "host": config.hostname(), "url": self.url}

    def _refresh_url(self):
        """Lazily (at most once a minute, off the event loop) learn our https://…ts.net address."""
        now = time.monotonic()
        if now - self._url_at < (60 if self.url else 5):   # retry fast until Tailscale is up
            return
        self._url_at = now

        def fetch():
            st = tailscale.summary()
            return st.get("url") if st.get("state") == "Running" else None

        fut = self.loop.run_in_executor(None, fetch)
        fut.add_done_callback(lambda f: setattr(self, "url", f.result()) if not f.exception() else None)

    # ---------------------------------------------------------------- sound
    def audio_token(self, session):
        now = time.monotonic()
        for t in [t for t, (_, exp) in self.audio_tokens.items() if exp < now]:
            del self.audio_tokens[t]
        for t in [t for t, (s, _) in self.audio_tokens.items() if s is session][:-1]:
            del self.audio_tokens[t]                        # at most 2 live tokens per session
        token = secrets.token_bytes(32)
        self.audio_tokens[token] = (session, now + AUDIO_TOKEN_TTL)
        return token

    async def handle_audio(self, ws, source):
        """A viewer's sound socket: its first message is {"t":"auth","token":…}, then packets flow."""
        if self.unauthed >= UNAUTHED_MAX or self.unauthed_by[source] >= UNAUTHED_PER_SOURCE:
            ws.close(4005, "busy")
            return
        self.unauthed += 1
        self.unauthed_by[source] += 1
        session = None
        try:
            msg = await asyncio.wait_for(ws.recv(), 5)
            m = json.loads(msg[1]) if msg and msg[0] else {}
            token = base64.b64decode(m.get("token", ""), validate=True) if isinstance(m, dict) else b""
            ent = self.audio_tokens.pop(token, None)         # single use
            if ent and ent[1] >= time.monotonic() and ent[0] in self.sessions:
                session = ent[0]
        except (asyncio.TimeoutError, ValueError, TypeError):
            pass
        finally:
            self.unauthed -= 1
            self._unauthed_done(source)
        if not session:                   # a 256-bit token can't be guessed: no lockout for this
            ws.close(4001, "denied")
            return
        ws.send_json({"t": "ok"})
        self.listeners[ws] = [session, True]          # its first packet carries FIRST
        session.sound.add(ws)
        try:
            if self.sound is None:
                try:
                    self._audio_start()
                except OSError as e:                         # e.g. pw-record gone since startup
                    log.warning("sound: %s", e)
                    self._audio_exited(0)                    # the same back-off as a capture that died
            while await ws.recv() is not None:               # nothing to read; wait for the close
                pass
        finally:
            self.listeners.pop(ws, None)
            session.sound.discard(ws)
            if not self.listeners and self.sound:
                self.sound.stop()
                self.sound = None
            if not ws.closed:
                ws.close(1000)

    def _audio_start(self):
        self.sound = audio.Capture(self.loop, self._audio_packet, self._audio_exited)
        try:
            self.sound.start()
        except OSError:
            self.sound = None
            raise

    def _audio_exited(self, ran):
        # PipeWire restarted, say: start again for the listeners, but give up after 3 quick failures
        self.sound = None
        self.audio_fails = 0 if ran > 5 else self.audio_fails + 1
        if self.listeners and self.audio_fails < 3:
            self.loop.call_later(2, self._audio_retry)
        else:
            self.audio_retry_at = time.monotonic() + 60     # no restart loop while PipeWire is broken
            self.audio_fails = 0
            for ws in list(self.listeners):
                ws.close(1011, "sound unavailable")

    def _audio_retry(self):
        if self.sound is None and self.listeners:
            try:
                self._audio_start()
            except OSError as e:
                log.warning("sound: %s", e)
                self._audio_exited(0)

    def _audio_packet(self, pkt):
        for ws, ent in self.listeners.items():
            if ws.buffered > 32 * 1024:          # a slow link: drop sound rather than delay it
                ent[1] = True
                continue
            out = pkt
            if ent[1]:                           # packets were dropped: the client restarts its buffer
                out = pkt[:1] + bytes((pkt[1] | audio.FIRST,)) + pkt[2:]
                ent[1] = False
            ws.send_binary(out)

    def _unauthed_done(self, source):
        self.unauthed_by[source] -= 1
        if self.unauthed_by[source] <= 0:
            del self.unauthed_by[source]

    async def handle(self, ws, source, headers):
        if self.unauthed >= UNAUTHED_MAX or self.unauthed_by[source] >= UNAUTHED_PER_SOURCE:
            ws.send_json({"t": "denied", "reason": "busy", "retry": 5})
            ws.close(4005, "busy")
            return
        s = Session(self, ws, source, headers)
        self.unauthed += 1          # Session decrements both the moment it authenticates
        self.unauthed_by[source] += 1
        try:
            await s.run()
        except Exception:
            log.exception("session crashed")
        finally:
            if not s.authed:
                self.unauthed -= 1
                self._unauthed_done(source)
            if not ws.closed:
                ws.close(1000)

    async def _housekeeping(self):
        """1 Hz tick while someone is connected; fully asleep otherwise."""
        while True:
            if not self.sessions:
                self._active.clear()
                await self._active.wait()
            await asyncio.sleep(1)
            now = time.monotonic()
            for s in list(self.sessions):
                try:
                    s.tick(now)
                except Exception:
                    log.exception("tick failed")

    def job(self, coro):
        """A display change (resolution, fit, restore) as the hub's own task: a viewer leaving cancels its session's
        tasks, and a change cancelled half-way could leave the monitor without a mode (GNOME then has no monitor,
        and a click on the top bar crashes the shell)."""
        t = asyncio.get_running_loop().create_task(coro)
        self.jobs.add(t)
        t.add_done_callback(self.jobs.discard)
        return t

    def watchers(self):
        return {s for s in self.sessions if s.watching}

    def holders(self):
        """Connected sessions that have watched at least once (a hidden background reconnect that
        never started watching does not hold another viewer's resolution)."""
        return {s for s in self.sessions if not getattr(s, "gone", False) and (s.watching or getattr(s, "ever_watched", False))}

    def started_watching(self, session):
        """A viewer shows the picture (again): its resolution, if it's the only one watching."""
        return self.job(self.restore_resolution(session))

    def needs_resolution_restore(self, session):
        """True when restore_resolution(session) may change the screen before the first capture should start."""
        if self.login_screen or self.watchers() != {session}:
            return False
        mode = self._saved_resolutions().get(_kind(session))
        if mode:
            screen_busy = bool(getattr(self, "_screen", None) and self._screen.locked())
            if (not screen_busy and isinstance(mode, dict) and isinstance(mode.get("fit"), list)
                    and len(mode["fit"]) == 2 and getattr(self.screen, "is_fitted_to", None)):
                try:
                    if self.screen.is_fitted_to(int(mode["fit"][0]), int(mode["fit"][1]), int(mode["scale"])):
                        return False
                except (ValueError, TypeError, KeyError):
                    pass
            return True
        return bool(self._restoring and not self._restoring.done() and os.path.exists(self.screen.state_file))

    def stopped_watching(self):
        """A viewer hid its window: keep its fitted resolution while it stays connected unless
        PAUSED_RESTORE_S is configured, so switching Spaces never triggers a resize jerk."""
        if PAUSED_RESTORE_S is not None and not self.watchers():
            self._restore_soon(PAUSED_RESTORE_S)

    async def session_ended(self, now=False):
        """A viewer left: with nobody left holding the resolution, it goes back a little later, or
        with `now` (the host is stopping and a pending restore would be cancelled with it), at once."""
        if not self.x:
            return
        if not self.sessions and self._repeat_off:
            self.x.set_autorepeat(True)
            self._repeat_off = False
            try:
                os.unlink(self.repeat_marker)
            except FileNotFoundError:
                pass
        if not now and (self.watchers() or (PAUSED_RESTORE_S is None and self.holders())):
            return
        self._restore_soon(0 if now else RESTORE_AFTER_S, now)
        if now:
            await self._restoring

    def _restore_soon(self, after, now=False):
        self._restore_at = time.monotonic() + after
        self._restore_wake.set()              # a sooner time counts too: a pause's 5 min, then the window closed
        if now and self._restoring and not self._restoring.done():
            self._restoring.cancel()
        if now or not self._restoring or self._restoring.done():
            self._restoring = asyncio.get_running_loop().create_task(self._restore_later(forced=bool(now)))

    async def _restore_later(self, forced=False):
        # A little later, not at once: a quick reconnect (the Mac waking up, a dropped link, a short look) finds the
        # screen as it left it, instead of two mode switches that make the desktop rearrange its windows.
        while (wait := self._restore_at - time.monotonic()) > 0:
            self._restore_wake.clear()
            try:
                await asyncio.wait_for(self._restore_wake.wait(), wait)
            except asyncio.TimeoutError:
                pass
        async with self._screen:
            if not forced and (self.watchers() or (PAUSED_RESTORE_S is None and self.holders())):
                return
            if not self.login_screen and os.path.exists(self.screen.state_file):
                try:
                    await self.screen.restore()
                except Exception:
                    log.exception("resolution restore failed")
                self._rescale()                   # (the pointer image, scaled no more)

    # ---------------------------------------------------------------- keyboard
    def begin_control(self):
        # Remote key repeat is driven by the client; host auto-repeat on top of network
        # jitter would turn a delayed key-up into a burst of phantom characters.
        if not self._repeat_off and self.x.autorepeat():
            config.write_private(self.repeat_marker, "1\n")
            self.x.set_autorepeat(False)
            self._repeat_off = True

    async def type_text(self, s):
        """Type arbitrary Unicode. Layout characters use their real key; others borrow one of the
        spare keycodes. A repeated character reuses its keycode; once every spare is taken, pause
        so apps consume the earlier keys before a keycode is rebound to something else."""
        x = self.x
        async with self._typing:
            if self._restore_keymap:
                self._restore_keymap.cancel()
            bound, free = {}, x.spare_keycodes
            spares = bool(free)            # none at all: skip what has no key instead of stalling
            for ch in s:
                ks = x._keysym(ch)
                k = x.layout_key(ks)
                if k:
                    x.tap(k[0], k[1], SHIFT_KC)
                    continue
                kc = bound.get(ks)
                if kc is None:
                    if not spares:
                        continue
                    if not free:
                        x.sync()
                        await asyncio.sleep(0.05)
                        bound, free = {}, x.spare_keycodes
                        if not free:
                            continue          # no spare keycodes at all on this server
                    kc = free.pop()
                    x.map_spare(kc, ks)
                    x.sync()
                    bound[ks] = kc
                x.tap(kc, False, SHIFT_KC)
            x.sync()
            self._restore_keymap = self.loop.call_later(0.3, x.restore_keymap)

    # ---------------------------------------------------------------- cursor
    def _on_cursor(self):
        if not self.sessions:
            self.cursor_dirty = True
            return
        if not self._cursor_pending:
            self._cursor_pending = True
            self.loop.call_soon(self._update_cursor)

    def _update_cursor(self):
        self._cursor_pending = False
        self.cursor_dirty = False
        img = self.x.cursor_image()
        if not img or img[5] is None:
            cid = 0
        else:
            serial, w, h, hx, hy, rgba = img
            if self.screen.scaled:                  # the picture is scaled down (125-175 %): the pointer with it
                k = self.screen.fitted[2] / 200
                w, h, rgba = scale_rgba(w, h, rgba, k)
                hx, hy = min(w - 1, round(hx * k)), min(h - 1, round(hy * k))
            cid = (zlib.crc32(rgba, zlib.crc32(struct.pack("<HHHH", w, h, hx, hy))) & 0x7FFFFFFF) or 1
            if cid not in self.cursor_cache:
                self.cursor_cache[cid] = {"t": "cur", "id": cid, "w": w, "h": h, "hx": hx, "hy": hy,
                                          "png": _b64(png_rgba(w, h, rgba))}
                while len(self.cursor_cache) > 128:
                    self.cursor_cache.popitem(last=False)
        if cid == self.cursor_id:
            return
        self.cursor_id = cid
        for s in self.sessions:
            s.send_cursor(cid)

    # ---------------------------------------------------------------- clipboard
    def _on_clipboard(self, owner):
        if not self.sessions:          # never read the clipboard when nobody is connected
            self.clip_dirty = True
            return
        if self._clip_task and not self._clip_task.done():
            self._clip_task.cancel()
        self._clip_task = self.loop.create_task(self._read_clipboard())

    async def _read_clipboard(self):
        await asyncio.sleep(0.05)
        text = await self.clip.read()
        if text is None or text == self.clip_text:
            return
        self.clip_text = text
        for s in self.sessions:
            s.ws.send_json({"t": "clip", "text": text})

    async def send_clipboard(self, session):
        if self.clip_dirty:
            self.clip_dirty = False
            self.clip_text = await self.clip.read()
        # Always, even when empty: clients skip the first clip after `ok` as the snapshot.
        session.ws.send_json({"t": "clip", "text": self.clip_text or ""})

    async def set_clipboard(self, text, origin):
        if text == self.clip_text:
            return
        self.clip_text = text
        await self.clip.write(text)
        for s in self.sessions:
            if s is not origin:
                s.ws.send_json({"t": "clip", "text": text})

    # ---------------------------------------------------------------- screen
    def _on_resize(self, w, h):
        w, h = self.screen.scaled or (w, h)
        for s in self.sessions:
            if not s.crop:
                s.ws.send_json({"t": "screen", "w": w, "h": h})
            if s.cap and s.cap.encoder == "x264" and not getattr(s, "_fit_paused", False):      # ximagesrc keeps its old size: restart it
                s._task(s._stop_capture() if s.paused_at is not None else s._start_capture(restart=True))
        self.loop.create_task(self.refresh_modes(broadcast=True))

    def _rescale(self):
        """After a resolution change: streams scaled to another size than the screen is now scaled to start
        again, and the size viewers see is announced (a desktop that kept its size sends no resize); the
        pointer image follows."""
        if self.screen.scaled != self._scaled_was:
            self._scaled_was = self.screen.scaled
            for s in self.sessions:
                w, h = s._screen_size()
                s.ws.send_json({"t": "screen", "w": w, "h": h})
        restarted = set()
        for s in self.sessions:
            want = s._capture_size()
            if s.cap and s.cap.size != want:
                restarted.add(s)
                s._task(s._stop_capture() if s.paused_at is not None else s._start_capture(restart=True))
        self._on_cursor()
        return restarted

    async def refresh_modes(self, send_to=None, broadcast=False):
        if self.login_screen:
            return
        try:
            outputs, monitors = await self.screen.snapshot()
            self.outputs, self.monitors = outputs, monitors
            self.modes = self.screen.modes_for(outputs, monitors)
        except Exception as e:
            log.info("xrandr unavailable: %s", e)
            return
        names = {m["name"] for m in self.monitors}
        for s in list(self.sessions):
            old_crop = s.crop
            if s.monitor != "all" and s.monitor not in names:
                if len(self.monitors) > 1 and "monitors" in s.caps:
                    s.monitor = next((m["name"] for m in self.monitors if m.get("primary")), self.monitors[0]["name"])
                elif len(self.monitors) == 1 and "monitors" in s.caps:
                    s.monitor = self.monitors[0]["name"]
                else:
                    s.monitor = "all"
            s.crop = s._compute_crop(self.monitors)
            if s.crop != old_crop:
                w, h = s._screen_size()
                s.w, s.h = w, h
                s.ws.send_json({"t": "screen", "w": w, "h": h})
                if s.cap:
                    s._task(s._stop_capture() if s.paused_at is not None else s._start_capture(restart=True))
        targets = self.sessions if broadcast else ([send_to] if send_to else [])
        for s in targets:
            msg = s._modes_msg()
            if msg:
                s.ws.send_json(msg)

    async def change_resolution(self, session, m):
        if self.login_screen:
            return
        watching = False
        paused_for_fit = []
        try:
            if m.get("fit"):                # the desktop exactly the viewer's size, at its scale
                choice = {"fit": [int(m["fit"][0]), int(m["fit"][1])], "scale": int(m.get("scale", 200))}
            elif not m.get("native"):
                choice = [int(m["w"]), int(m["h"])]
            async with self._screen:
                watching = session.watching
                if not watching:            # a hidden window doesn't change the desktop: it applies on its start
                    log.info("resolution choice of %s saved for when it watches", _kind(session))
                elif m.get("native"):
                    await self.screen.restore()
                elif m.get("fit"):
                    valid = (not getattr(self.screen, "valid_fit", None) or
                             self.screen.valid_fit(*choice["fit"], choice["scale"]))
                    already = (getattr(self.screen, "is_fitted_to", None) and
                               self.screen.is_fitted_to(*choice["fit"], choice["scale"]))
                    if valid and not already:
                        # Mute active streams while xrandr/GNOME rescales so viewers never see
                        # half-resized top-left quadrant / black-void frames.
                        for s in list(self.sessions):
                            if s.cap and s.paused_at is None and not getattr(s, "_fit_paused", False):
                                s._fit_paused = True
                                s.cap.pause()
                                paused_for_fit.append((s, s.cap))
                    await self.screen.fit(*choice["fit"], choice["scale"])
                else:
                    out = None if session.monitor in (None, "all") else session.monitor
                    await self.screen.set_mode(*choice, output=out)
            saved = self._saved_resolutions()
            if m.get("native"):
                saved.pop(_kind(session), None)
            else:
                saved[_kind(session)] = choice
            config.write_private(self.res_file, json.dumps(saved))
        except (ValueError, KeyError, TypeError, IndexError, RuntimeError) as e:
            log.warning("resolution change for %s failed: %s", _kind(session), e)
            session.ws.send_json({"t": "notice", "level": "error", "text": "resolution change failed: %s" % e})
        finally:
            for s, _ in paused_for_fit:
                s._fit_paused = False
            restarted = set()
            if watching or not session.gone:    # (a viewer gone before its change began: only its choice is saved)
                restarted = self._rescale() or set()
            for s, old_cap in paused_for_fit:
                if s in restarted or not s.wants or s.gone or s.paused_at is not None:
                    continue
                if s.cap is None or old_cap.encoder == "x264" or not (s.w and s.h):
                    s._task(s._start_capture(restart=True))
                elif s.cap is old_cap:
                    s._resume()
        if watching or not session.gone:
            await self.refresh_modes(broadcast=True)

    def _saved_resolutions(self):
        try:
            with open(self.res_file) as f:
                saved = json.load(f)
            return saved if isinstance(saved, dict) else {}
        except (OSError, ValueError):
            return {}

    async def restore_resolution(self, session):
        """A device that starts watching gets back the resolution it chose last time, unless someone else watches."""
        mode = self._saved_resolutions().get(_kind(session))
        if self.login_screen:
            return
        if not mode:                      # no choice of its own: not the last viewer's either, if it's still up
            if self._restoring and not self._restoring.done():
                async with self._screen:
                    if self.watchers() == {session} and os.path.exists(self.screen.state_file):
                        await self.screen.restore()
                self._rescale()
                await self.refresh_modes(broadcast=True)
            return
        try:
            async with self._screen:
                if self.watchers() != {session}:
                    return
                if isinstance(mode, dict):
                    w, h, sc = int(mode["fit"][0]), int(mode["fit"][1]), int(mode["scale"])
                    if getattr(self.screen, "is_fitted_to", None) and self.screen.is_fitted_to(w, h, sc):
                        return
                    await self.screen.fit(w, h, sc)
                else:
                    out = None if session.monitor in (None, "all") else session.monitor
                    await self.screen.set_mode(int(mode[0]), int(mode[1]), output=out)
        except (ValueError, TypeError, IndexError, KeyError, RuntimeError) as e:   # e.g. another monitor now
            log.info("last resolution of %s not restored: %s", _kind(session), e)
            return
        self._rescale()
        await self.refresh_modes(broadcast=True)

    # ---------------------------------------------------------------- control API
    def status(self):
        return {"sessions": [{"sid": s.sid, "client": s.client, "source": s.source, "user": s.ts_user,
                              "since": int(s.since), "streaming": bool(s.cap and s.paused_at is None),
                              "paused": s.paused_at is not None,
                              "w": s.w, "h": s.h, "kbps": s.rc.kbps if s.rc else None,
                              "enc": s.cap.encoder if s.cap else None, "api": s.cap.api if s.cap else None,
                              "chroma": s.cap.chroma if s.cap else None}
                             for s in self.sessions],
                "encoder": self.encoder, "restart_for_gpu": self.cfg["encoder"] != "x264" and capture.driver_restart_needed(),
                "url": self.url, "port": self.cfg["port"],
                "password_set": self.auth.configured}

    def kick(self, sid=None, code=4003, reason="disconnected by host"):
        n = 0
        for s in list(self.sessions):
            if sid is None or s.sid == sid:
                s.kick(code, reason)
                n += 1
        return n
