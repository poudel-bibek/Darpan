"""Remote screen resolution control through xrandr, and with NVIDIA's nvidia-settings, a desktop of any size.

A client may switch the host's monitor to a smaller mode (bigger text on a laptop, less
to encode), or have the desktop fit its window exactly (the monitor keeps its own mode and the GPU
scales the desktop onto it), drawn at GNOME's 100 % or 200 %. The original mode and scale are written
to disk before the first change and restored when the last session ends — or on the next daemon
start if we crashed in between.
"""
import asyncio
import json
import logging
import os
import re
import signal
import struct

from . import config

log = logging.getLogger("darpan.screen")

_MODE_RE = re.compile(r"^\s+(\d+)x(\d+)\s+(.*)$")
_OUT_RE = re.compile(r"^(\S+) connected( primary)?(?: (\d+)x(\d+)\+(\d+)\+(\d+))?")
_VMODE_RE = re.compile(r"^\s+(.+?)\s+\((0x[0-9a-f]+)\)\s+([\d.]+)MHz(.*)$")  # xrandr --verbose (any name, spaces too)
_SIZE_RE = re.compile(r"\s(?:width|height)\s+(\d+)\s.*\stotal\s+(\d+)")       # its h: and v: lines
SCALE_KEY = ("org.gnome.desktop.interface", "scaling-factor")   # GNOME on X11: 1 or 2 (0 = automatic)
FIT_SCALES = [100, 125, 150, 175, 200]  # 125-175: GNOME draws at 200 % on a desktop that much bigger,
                                        # and the capture scales it down to the window's size
FIT_MAX = 4096                   # a side, at most: H.264 on NVENC goes no bigger
FIT_SETTLE_S = 0.6               # let GNOME Shell & apps finish rescaling before streaming frames


async def _run(display, *cmd):
    env = dict(os.environ, DISPLAY=display) if display else None
    try:
        proc = await asyncio.create_subprocess_exec(*cmd, env=env, stdout=asyncio.subprocess.PIPE,
                                                    stderr=asyncio.subprocess.PIPE)
    except FileNotFoundError:
        raise RuntimeError("%s isn't installed" % cmd[0])
    talk = asyncio.ensure_future(proc.communicate())
    try:
        await asyncio.wait({talk}, timeout=10)
    except asyncio.CancelledError:           # (the host stopping): it finishes all the same, as an xrandr stopped
        await asyncio.shield(asyncio.wait({talk}, timeout=10))   # half-way can leave the monitor without a mode
        await _reap(proc, talk)
        raise
    if await _reap(proc, talk):
        raise RuntimeError("%s timed out" % cmd[0])
    out, err = talk.result()
    if proc.returncode:
        raise RuntimeError("%s failed: %s" % (" ".join(cmd), err.decode(errors="replace").strip()))
    return out.decode(errors="replace")


async def _reap(proc, talk):
    """Kills a tool that hangs (True), then waits for its pipes to close while the event loop still runs."""
    if talk.done():
        return False
    try:
        proc.kill()
    except ProcessLookupError:               # it had just finished
        pass
    await asyncio.shield(talk)
    return True


def _unframed(meta, w, h):
    """NVIDIA's MetaMode without a fit's frame: the desktop the size of its ViewPortOut, put in the middle of the
    w×h mode (bars either side), is what an xrandr mode change leaves of a fit, and it must not become the
    "original" every restore puts back. Only the frame goes; any other setting (rotation, composition) stays."""
    vin = re.search(r"ViewPortIn=(\d+)x(\d+)", meta)
    vout = re.search(r"ViewPortOut=(\d+)x(\d+)\+(\d+)\+(\d+)", meta)
    if (not (vin and vout) or vout.group(3, 4) == ("0", "0") or vin.groups() != vout.group(1, 2)
            or vin.groups() == (str(w), str(h))):   # (a desktop already w×h, centred unscaled, is the user's own)
        return meta
    meta = re.sub(r"@\d+x\d+", "@%dx%d" % (w, h), meta, count=1)
    return meta.replace(vin.group(0), "ViewPortIn=%dx%d" % (w, h)).replace(vout.group(0), "ViewPortOut=%dx%d+0+0" % (w, h))


async def _xrandr(display, *args):
    return await _run(display, "xrandr", *args)


def _native(text, output):
    """The monitor's own mode (xrandr marks it "+", NVIDIA's nvidia-auto-select), else the largest offered."""
    on, largest = False, None
    for line in text.splitlines():
        m = _OUT_RE.match(line)
        if m or not line.startswith(" "):
            on = bool(m) and m.group(1) == output
            continue
        mm = _MODE_RE.match(line) if on else None
        if mm:
            wh = (int(mm.group(1)), int(mm.group(2)))
            if "+" in mm.group(3):
                return wh
            largest = max(largest or wh, wh, key=lambda m: m[0] * m[1])
    return largest


def _f32(v):
    return struct.unpack("f", struct.pack("f", v))[0]


def _mutter_modes(verbose, output):
    """The output's modes as GNOME's mutter keeps them, from `xrandr --verbose`: ([(xid, w, h, refresh)], the
    current mode's xid). Mutter (meta-monitor.c, GNOME 46 and later) names a mode WxH@<refresh to 3 decimals>,
    computed in single precision, and keeps one per name: the first listed, unless a later one has exactly the
    flags of the preferred mode (the output's first) and another name than it. A monitor left on a mode it
    dropped has no logical monitor in GNOME, and a click on the top bar then crashes the shell (a laptop panel
    with two 60 Hz modes 0.0001 Hz apart did that)."""
    kept, order, current, mine, preferred = {}, [], None, False, None
    lines = verbose.splitlines()
    for i, line in enumerate(lines):
        m = _OUT_RE.match(line)
        if m or not line.startswith((" ", "\t")):
            mine = bool(m) and m.group(1) == output
            continue
        mm = _VMODE_RE.match(line) if mine else None
        if not mm:
            continue
        xid, rest = mm.group(2), mm.group(4)
        if "*current" in rest:
            current = xid
        hv = [_SIZE_RE.search(l) for l in lines[i + 1:i + 3]]     # the size from these, as mutter takes it, not the
        if len(hv) < 2 or not all(hv):                          # name (a mode added with --newmode has its own)
            continue
        w, h = int(hv[0].group(1)), int(hv[1].group(1))
        ht, vt = float(hv[0].group(2)), float(hv[1].group(2))
        if "DoubleScan" in rest:
            vt *= 2
        if "Interlace" in rest:
            vt /= 2
        refresh = _f32(_f32(round(float(mm.group(3)) * 1e6)) / _f32(_f32(ht) * _f32(vt))) if ht and vt else 0.0
        name = "%dx%d%s@%.3f" % (w, h, "i" if "Interlace" in rest else "", refresh)
        flags = set(rest.split()) - {"*current", "+preferred"}
        if preferred is None:
            preferred = (name, flags)
        if name not in kept:
            order.append(name)
        if name not in kept or (flags == preferred[1] and name != preferred[0]):
            kept[name] = (xid, w, h, refresh)
    return [kept[n] for n in order], current


def _pick(modes, w, h, rate):
    """The xid of the w×h mode mutter keeps whose refresh is nearest rate, or None."""
    sized = [m for m in modes if (m[1], m[2]) == (w, h)]
    return min(sized, key=lambda m: abs(m[3] - rate))[0] if sized else None


async def _switch(display, output, xid, w, h, rate):
    """To the mode by its xid, or by size and rate without one, or when the xid is refused (after the last output,
    `xrandr --verbose` also lists modes attached to none, and one of those can't be set on this output)."""
    if xid:
        try:
            return await _xrandr(display, "--output", output, "--mode", xid, "--transform", "none")
        except RuntimeError as e:
            log.warning("mode %s refused (%s): by size and rate instead", xid, e)
    await _xrandr(display, "--output", output, "--mode", "%dx%d" % (w, h), "--rate", "%.2f" % rate, "--transform", "none")


_ICONS_RE = re.compile(rb"/extensions/[^/\0]*ding[^/\0]*/app/ding\.js(?:\0|$)")   # Ubuntu's desktop icons
ICONS_AFTER_S = 2.0              # after a scale change: once GNOME and the settings daemon have taken it


async def _restart_desktop_icons(display, delay=ICONS_AFTER_S):
    """Ubuntu's desktop icons (the DING extension's own process) don't follow a change of GNOME's scale: their
    right-click menu comes out sized for the old scale and cut off. Its extension starts it again at once when
    it ends, with the scale in effect, so end it: this user's, on this display only."""
    await asyncio.sleep(delay)
    base = re.sub(r"\.\d+$", "", display)    # ":0.0" and ":0" are the same display
    on = re.compile(rb"(?:^|\0)DISPLAY=" + re.escape(base.encode()) + rb"(?:\.\d+)?(?:\0|$)")
    for pid in os.listdir("/proc"):
        try:
            if not pid.isdigit() or os.stat("/proc/" + pid).st_uid != os.getuid():
                continue
            with open("/proc/%s/cmdline" % pid, "rb") as f:
                if not _ICONS_RE.search(f.read()):
                    continue
            with open("/proc/%s/environ" % pid, "rb") as f:
                if not on.search(f.read()):
                    continue
            os.kill(int(pid), signal.SIGTERM)
            log.info("desktop icons restarted for the new scale (pid %s)", pid)
        except OSError:                  # gone meanwhile, or not ours
            pass
        except Exception:
            log.exception("desktop icons not restarted")


def _screen_size(text):
    """The desktop's size ("Screen 0: minimum 8 x 8, current 3360 x 2100, …"), or None."""
    m = re.search(r"current (\d+) x (\d+)", text)
    return (int(m.group(1)), int(m.group(2))) if m else None


def _parse_outputs(text):
    """All connected outputs from `xrandr --query`, with active geometry (`rect`) when enabled."""
    outputs = []
    cur = None
    for line in text.splitlines():
        m = _OUT_RE.match(line)
        if m:
            rect = (int(m.group(5)), int(m.group(6)), int(m.group(3)), int(m.group(4))) if m.group(3) else None
            cur = {"name": m.group(1), "primary": bool(m.group(2)), "rect": rect, "modes": [], "current": None}
            outputs.append(cur)
            continue
        if not line.startswith(" "):
            cur = None
            continue
        if cur is None:
            continue
        m = _MODE_RE.match(line)
        if not m:
            continue
        w, h = int(m.group(1)), int(m.group(2))
        rates = []
        for tok in m.group(3).split():
            num = re.match(r"(\d+(?:\.\d+)?)", tok)
            if not num:
                continue
            r = float(num.group(1))
            rates.append(r)
            if "*" in tok:
                cur["current"] = (w, h, r)
        cur["modes"].append((w, h, rates))
    return outputs


def _monitors_list(outputs):
    """Active connected outputs with their position and size on the X screen."""
    active = [o for o in outputs if o["rect"] is not None]
    has_primary = any(o["primary"] for o in active)
    return [
        {"name": o["name"], "x": o["rect"][0], "y": o["rect"][1], "w": o["rect"][2], "h": o["rect"][3],
         "primary": o["primary"] or (not has_primary and i == 0)}
        for i, o in enumerate(active)
    ]


def _parse(text, output=None):
    """-> output name, current (w, h, rate) or None, [(w, h, [rates])] for `output` (or the primary output)."""
    outputs = _parse_outputs(text)
    if not outputs:
        return None, None, []
    if output:
        out = next((o for o in outputs if o["name"] == output), None)
        if out:
            return out["name"], out["current"], out["modes"]
    out = next((o for o in outputs if o["primary"]), outputs[0])
    return out["name"], out["current"], out["modes"]


class Screen:
    def __init__(self, display):
        self.display = display
        self.state_file = os.path.join(config.state_dir(), "screen.json")
        self._fits = None                # how the desktop can be any size here ("nvidia", "randr" or False); asked once
        self.fitted = None               # [w, h, scale] while a fit is in effect
        self.scaled = None               # (w, h): what the capture scales the desktop to (125-175 %), else None
        self._icons = None               # the pending desktop icons restart (see _restart_desktop_icons)

    async def snapshot(self):
        """One `xrandr --query` parsed into (outputs, monitors), caching fit capability once."""
        outputs = _parse_outputs(await _xrandr(self.display, "--query"))
        monitors = _monitors_list(outputs)
        if self._fits is None:
            self._fits = await self._kind() or False
        return outputs, monitors

    def modes_for(self, outputs, monitors, output=None):
        """The `modes` payload for `output` (or the primary output), including all active `monitors`."""
        out_rec = next((o for o in outputs if o["name"] == output), None) if output else None
        if not out_rec and outputs:
            out_rec = next((o for o in outputs if o["primary"]), outputs[0])
        name = out_rec["name"] if out_rec else None
        current = out_rec["current"] if out_rec else None
        modes = out_rec["modes"] if out_rec else []
        seen, lst = set(), []
        for w, h, _ in modes:
            if (w, h) not in seen:
                seen.add((w, h))
                lst.append([w, h])
        lst.sort(key=lambda m: -m[0] * m[1])
        # "native" = what {"t":"res","native":true} restores: the mode saved before the first
        # remote change for this output, else the current mode (not simply the largest one offered).
        native = None
        try:
            with open(self.state_file) as f:
                orig = json.load(f)
            if orig.get("output") == name:
                native = [orig["w"], orig["h"]]
            elif name and name in (orig.get("extra") or {}):
                ex = orig["extra"][name]
                native = [ex["w"], ex["h"]]
        except (OSError, ValueError, KeyError, TypeError):
            pass
        if native is None:
            native = list(current[:2]) if current else (lst[0] if lst else None)
        out = {"output": name, "current": list(current[:2]) if current else None,
               "native": native, "modes": lst[:24], "changed": os.path.exists(self.state_file),
               "monitors": monitors}
        if self._fits and len(monitors) <= 1:
            out["fit_scales"] = FIT_SCALES
        if self.fitted:
            out["fitted"] = self.fitted
        return out

    async def query(self, output=None):
        outputs, monitors = await self.snapshot()
        return self.modes_for(outputs, monitors, output=output)

    async def _metamode(self):
        """NVIDIA's current MetaMode ("DPY-1: 2560x1440_60 @2560x1440 +0+0 {…}"), or None without NVIDIA."""
        try:
            out = await _run(self.display, "nvidia-settings", "-q", "CurrentMetaMode", "-t")
        except RuntimeError:
            return None
        meta = out.strip().split(" :: ", 1)[-1]
        # one display only: a MetaMode names every display, and assigning one with fewer turns the rest off
        # (several monitors is a project of its own)
        return meta if re.match(r"^[\w-]+:", meta) and len(re.findall(r"(?:^|,\s*)[\w-]+:\s", meta)) == 1 else None

    async def _kind(self):
        """How this computer makes its desktop any size: "nvidia" (a MetaMode, when NVIDIA drives the screen),
        "randr" (xrandr's own scaling, when another driver does: Intel's on a hybrid laptop), or None. One
        monitor only either way."""
        if await self._metamode():
            return "nvidia"
        try:
            text, providers = await _xrandr(self.display, "--query"), await _xrandr(self.display, "--listproviders")
        except RuntimeError:
            return None
        one = sum(1 for line in text.splitlines() if _OUT_RE.match(line)) == 1
        return "randr" if one and re.search(r"Source Output.*name:(?!NVIDIA)", providers) else None

    def _remember(self, name, current, meta=None, **more):
        """Write down what to restore, before the first change (with NVIDIA, its MetaMode too: an xrandr mode alone
        can keep a fit's frame, the desktop in the middle of the monitor); more (e.g. GNOME's scale) when first
        changed."""
        try:
            with open(self.state_file) as f:
                orig = json.load(f)
        except (OSError, ValueError):
            orig = {"output": name, "w": current[0], "h": current[1], "rate": current[2]}
            if meta:
                orig["meta"] = meta
        if orig.get("output") != name:
            orig.setdefault("extra", {}).setdefault(name, {"w": current[0], "h": current[1], "rate": current[2]})
        for k, v in more.items():
            orig.setdefault(k, v)
        config.write_private(self.state_file, json.dumps(orig))
        return orig

    async def _assign(self, meta, native, w, h):
        """NVIDIA's MetaMode for a w×h desktop, scaled onto the monitor's own mode (as large as fits)."""
        k = min(native[0] / w, native[1] / h)
        ow, oh = int(w * k) // 2 * 2, int(h * k) // 2 * 2
        await _run(self.display, "nvidia-settings", "--assign", "CurrentMetaMode=%s: nvidia-auto-select @%dx%d "
                   "+0+0 {ViewPortIn=%dx%d, ViewPortOut=%dx%d+%d+%d}" % (meta.split(":", 1)[0], w, h, w, h, ow, oh,
                                                                      (native[0] - ow) // 2, (native[1] - oh) // 2))

    async def _scale_to(self, meta, mode, name, native, w, h, step=False):
        """The desktop w×h: NVIDIA's MetaMode, or xrandr scaling it onto `mode`. A step goes 2 px off first (up for
        xrandr, which must stay no smaller than the mode)."""
        if meta:
            await self._assign(meta, native, w, h - 2 if step else h)
        else:
            await _xrandr(self.display, "--output", name, "--mode", mode[0], "--scale-from", "%dx%d" % (w, h + 2 if step else h))

    @staticmethod
    def valid_fit(w, h, scale):
        return scale in FIT_SCALES and 640 <= w <= 16384 and 480 <= h <= 16384

    def is_fitted_to(self, w, h, scale):
        """True when the desktop is already fitted to `(w, h, scale)` (after FIT_MAX/even clamping)."""
        if not self.valid_fit(w, h, scale):
            return False
        k = min(1.0, FIT_MAX / max(w, h))
        return self.fitted == [int(w * k) // 2 * 2, int(h * k) // 2 * 2, scale]

    async def fit(self, w, h, scale):
        """The desktop as seen exactly w×h, drawn at scale %: 100 and 200 one pixel for one, 125-175 at 200 % on a
        desktop 200/scale times bigger, which the capture scales down to w×h. The monitor keeps its own mode and
        NVIDIA scales the desktop onto it (a MetaMode with ViewPortIn). GNOME reads its scale only when the
        desktop changes size, so the scale is set first, and a desktop that stays the size it is gets a step first."""
        if scale not in FIT_SCALES or not (640 <= w <= 16384 and 480 <= h <= 16384):
            raise ValueError("can't fit %dx%d at %d %%" % (w, h, scale))
        k = min(1.0, FIT_MAX / max(w, h))            # bigger than the encoder takes: both sides down together
        w, h = int(w * k) // 2 * 2, int(h * k) // 2 * 2   # and even (4:2:0); modes' "fitted" says what it made
        if self.fitted == [w, h, scale]:
            log.info("already fitted to %dx%d at %d %%", w, h, scale)   # e.g. a reconnect: no switch, no rearranging
            return
        dw, dh = (w, h) if scale in (100, 200) else (int(w * 200 / scale) // 2 * 2, int(h * 200 / scale) // 2 * 2)
        text = await _xrandr(self.display, "--query")
        name, current, _ = _parse(text)
        native, meta = _native(text, name), await self._metamode()
        mode = None                              # without NVIDIA: the monitor mode xrandr scales the desktop onto
        if not meta and name and await self._kind() == "randr":
            # GNOME keeps a scaled desktop only if the mode is no bigger in either direction (else it puts the
            # screen back to the mode's size a second later): the biggest such mode, near 60 Hz
            inside = [m for m in _mutter_modes(await _xrandr(self.display, "--verbose"), name)[0] if m[1] <= dw and m[2] <= dh]
            if not inside:
                raise ValueError("no mode of %s fits inside %dx%d" % (name, dw, dh))
            mode = max(inside, key=lambda m: (m[1] * m[2], -abs(m[3] - 60)))
            native = mode[1:3]
        if not name or not current or not native or not (meta or mode):
            raise RuntimeError("this computer can't fit its desktop to a window (it needs one monitor, and "
                               "NVIDIA's nvidia-settings or a driver that scales)")
        scaling = int((await _run(None, "gsettings", "get", *SCALE_KEY)).split()[-1])
        orig = self._remember(name, current, meta, scaling=scaling)
        want = 1 if scale == 100 else 2
        k = min(native[0] / dw, native[1] / dh)
        ow, oh = int(dw * k) // 2 * 2, int(dh * k) // 2 * 2
        if mode:
            log.info("fitting %s to %dx%d at %d %% (a %dx%d desktop, scaled onto its %dx%d mode %s)",
                     name, w, h, scale, dw, dh, mode[1], mode[2], mode[0])
        else:
            log.info("fitting %s to %dx%d at %d %% (a %dx%d desktop; its own %dx%d shows it %dx%d)",
                     name, w, h, scale, dw, dh, *native, ow, oh)
        await _run(None, "gsettings", "set", *SCALE_KEY, str(want))
        was = self.scaled, self.fitted           # both before the desktop changes (the pointer reads them meanwhile)
        self.scaled, self.fitted = (w, h) if (dw, dh) != (w, h) else None, [w, h, scale]
        try:
            if want != scaling and _screen_size(text) == (dw, dh):  # (else the shell keeps its scale, apps don't:
                await self._scale_to(meta, mode, name, native, dw, dh, step=True)   # menus come out cut off)
            await self._scale_to(meta, mode, name, native, dw, dh)
        except RuntimeError:
            self.scaled, self.fitted = was
            await self._unscale(orig)            # not 200 % on the old desktop
            try:                                 # and the desktop as it was (a step may have changed it)
                if meta:
                    await _run(self.display, "nvidia-settings", "--assign", "CurrentMetaMode=" + meta)
                else:
                    await _switch(self.display, name, None, *current)
            except RuntimeError as e:
                log.warning("desktop not put back: %s", e)
            raise
        if want != scaling:
            self._rescaled()
        if FIT_SETTLE_S > 0:
            await asyncio.sleep(FIT_SETTLE_S)

    async def _unscale(self, orig):
        """GNOME's own scale again, before a mode change makes it read it."""
        if "scaling" in orig:
            try:
                was = int((await _run(None, "gsettings", "get", *SCALE_KEY)).split()[-1])
                await _run(None, "gsettings", "set", *SCALE_KEY, str(orig["scaling"]))
                if was != orig["scaling"]:
                    self._rescaled()
            except (RuntimeError, ValueError, IndexError) as e:
                log.warning("GNOME's scale not restored: %s", e)

    async def settle(self):
        """Before the host stops: a pending desktop icons restart still happens (else a restore at shutdown would
        leave their menu at the old scale until the next change)."""
        if self._icons and not self._icons.done():
            await self._icons

    def _rescaled(self):
        """GNOME's scale is changing: the desktop icons start again a little later, once it has (one restart for
        changes in quick succession)."""
        if self._icons:
            self._icons.cancel()
        self._icons = asyncio.ensure_future(_restart_desktop_icons(self.display or os.environ.get("DISPLAY", "")))

    async def _step(self, text, w, h):
        """Before a mode change that leaves a fitted desktop the size it is: a step to another size, so GNOME
        reads the scale just put back (it reads it only when the desktop changes size)."""
        if _screen_size(text) == (w, h):
            name = _parse(text)[0]
            native, meta = _native(text, name), await self._metamode()
            if native and meta:
                await self._assign(meta, native, w, h - 2)
            elif name and await self._kind() == "randr":
                await _xrandr(self.display, "--output", name, "--scale-from", "%dx%d" % (w, h + 2))

    async def set_mode(self, w, h, output=None):
        text = await _xrandr(self.display, "--query")
        name, current, modes = _parse(text, output=output)
        if not name or not current:
            raise RuntimeError("no active monitor")
        match = [rates for mw, mh, rates in modes if (mw, mh) == (w, h)]
        if not match:
            raise ValueError("mode %dx%d not offered by the monitor" % (w, h))
        rates = [r for rs in match for r in rs]
        # ~60 Hz is plenty for a remote view and lets the compositor do less work.
        rate = min(rates, key=lambda r: abs(r - 60))
        vmodes, vcurrent = _mutter_modes(await _xrandr(self.display, "--verbose"), name)
        xid = _pick(vmodes, w, h, rate)          # the one GNOME knows, of modes alike to a thousandth of a Hz
        if not self.fitted and (xid == vcurrent if xid else (w, h) == tuple(current[:2]) and abs(rate - current[2]) < 0.05):
            log.info("%s already at %dx%d@%.2f", name, w, h, rate)   # e.g. a reconnect before the old mode came back
            return
        orig = self._remember(name, current, None if os.path.exists(self.state_file) else await self._metamode())
        if self.fitted:
            await self._unscale(orig)
            await self._step(text, w, h)
            if orig.get("meta"):                 # NVIDIA: the fit's frame off first (a mode alone keeps it)
                await _run(self.display, "nvidia-settings", "--assign",
                           "CurrentMetaMode=" + _unframed(orig["meta"], orig["w"], orig["h"]))
        self.scaled = None
        log.info("switching %s to %dx%d@%.2f (%s)", name, w, h, rate, xid)
        await _switch(self.display, name, xid, w, h, rate)   # (--transform none: a fit's scaling, if there was one)
        self.fitted = None

    async def restore(self):
        try:
            with open(self.state_file) as f:
                orig = json.load(f)
        except FileNotFoundError:
            return
        except Exception:
            os.unlink(self.state_file)
            return
        await self._unscale(orig)
        self.scaled = None
        try:
            if "scaling" in orig:                # it was fitted
                await self._step(await _xrandr(self.display, "--query"), orig["w"], orig["h"])
            if orig.get("meta"):
                meta = _unframed(orig["meta"], orig["w"], orig["h"])
                log.info("restoring %s to %dx%d (%s)", orig["output"], orig["w"], orig["h"], meta)
                await _run(self.display, "nvidia-settings", "--assign", "CurrentMetaMode=" + meta)
            else:
                verbose = await _xrandr(self.display, "--verbose")
                xid = _pick(_mutter_modes(verbose, orig["output"])[0],
                            orig["w"], orig["h"], orig["rate"])
                log.info("restoring %s to %dx%d@%.2f (%s)", orig["output"], orig["w"], orig["h"], orig["rate"], xid)
                await _switch(self.display, orig["output"], xid, orig["w"], orig["h"], orig["rate"])
                for ex_name, ex in (orig.get("extra") or {}).items():
                    ex_xid = _pick(_mutter_modes(verbose, ex_name)[0], ex["w"], ex["h"], ex["rate"])
                    log.info("restoring %s to %dx%d@%.2f (%s)", ex_name, ex["w"], ex["h"], ex["rate"], ex_xid)
                    await _switch(self.display, ex_name, ex_xid, ex["w"], ex["h"], ex["rate"])
        except RuntimeError as e:
            log.warning("restore failed: %s", e)
            try:  # fall back to the monitor's preferred mode
                await _xrandr(self.display, "--output", orig["output"], "--auto", "--transform", "none")
            except RuntimeError:
                return
        self.fitted = None
        os.unlink(self.state_file)
