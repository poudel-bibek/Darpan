"""darpan command line."""
import argparse
import asyncio
import ctypes.util
import getpass
import importlib.util
import json
import logging
import os
import shutil
import signal
import subprocess
import sys
import time

from . import auth, config, control, login_screen, tailscale

log = logging.getLogger("darpan")


def _serve(args):
    logging.basicConfig(level=logging.DEBUG if args.verbose else logging.INFO,
                        format="%(levelname).1s %(name)s: %(message)s", stream=sys.stderr)
    from .session import Hub
    from .web import Server
    config.ensure_dirs()
    cfg = config.load()
    if args.port:
        cfg["port"] = args.port
    hub = Hub(cfg)
    if not hub.auth.configured:
        hub.auth.generate()
        log.info("generated an access password — run `darpan status` to see it")

    async def main():
        await hub.start()
        server = Server(hub, cfg)
        await server.start()
        ctl = await control.serve(hub)
        stop = asyncio.Event()
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            loop.add_signal_handler(sig, stop.set)
        await stop.wait()
        log.info("shutting down")
        await server.close()                 # no new viewers meanwhile
        ctl.close()
        hub.kick(code=4004, reason="host shutting down")
        await asyncio.sleep(0.3)
        for s in list(hub.sessions):
            await s._close()
        if hub.jobs:                         # a resolution change under way finishes first; one that drags on
            _, late = await asyncio.wait(hub.jobs, timeout=15)   # stops after the tool it's running
            for t in late:
                t.cancel()
            if late:
                await asyncio.wait(late)
        await hub.session_ended(now=True)   # put the resolution back before we go, not 10 s later
        if hub.screen:
            await hub.screen.settle()        # (and the desktop icons it rescales)
        logging.shutdown()
        os._exit(0)                          # everything is put back: a thread still blocked mustn't hold the stop up

    asyncio.run(main())


def _status(args):
    store = auth.AuthStore()
    print("Darpan %s on %s" % (config.VERSION, config.hostname()))
    try:
        st = control.request("status")
        enc = ("NVENC on " + st["encoder"]) if st.get("encoder") else "x264 (software)"
        if st.get("restart_for_gpu"):
            enc += "; restart to use the GPU after the NVIDIA driver update"
        print("  Host service : running on port %d, encoder %s" % (st["port"], enc))
    except OSError:
        st = None
        print("  Host service : NOT running  (start it: systemctl --user start darpan)")
    ts = tailscale.summary()
    state = ts.get("state")
    if state == "Running":
        print("  Network      : Tailscale connected%s" % (" as " + ts["user"] if ts.get("user") else ""))
        if tailscale.serving(st["port"] if st else config.load()["port"]):
            print("  Address      : %s" % (ts.get("url") or "?"))
        else:
            print("  Address      : not published yet — run `darpan setup` (or click Publish in the app)")
    elif state == "stopped":
        print("  Network      : Tailscale not running  (systemctl --user start darpan-net)")
    else:
        print("  Network      : Tailscale %s  (run: darpan setup)" % state)
    pw = store.visible_password()
    if pw:
        print("  Password     : %s   (change with: darpan password --set)" % pw)
    else:
        print("  Password     : %s" % ("set by you (hidden)" if store.configured else "NOT SET — run: darpan password --set"))
    if st:
        ss = st.get("sessions") or []
        print("  Sessions     : %d" % len(ss))
        for s in ss:
            print("    • %s from %s since %s%s" % (s["client"], s["source"], time.strftime("%H:%M", time.localtime(s["since"])),
                                              " — streaming %dx%d%s" % (s["w"], s["h"], {"vulkan": ", standard encoder",
                                              "cuda": ", more-GPU encoder", "software": ", software encoder"}.get(s.get("api"), ""))
                                              if s["streaming"] else ""))


def _password(args):
    store = auth.AuthStore()
    if args.generate:
        pw = store.generate()
        print("New password: %s" % pw)
    elif args.set:
        while True:
            a = getpass.getpass("New password (min 8 chars): ")
            if len(a) < 8:
                print("Too short.")
                continue
            if getpass.getpass("Repeat: ") != a:
                print("Didn't match.")
                continue
            store.set_password(a)
            break
        print("Password changed.")
    else:
        pw = store.visible_password()
        print(pw if pw else ("(a custom password is set; use --set to change it)" if store.configured else "(no password set)"))
        return
    try:
        control.request("reload")
    except OSError:
        pass


def _open_url(url):
    if shutil.which("xdg-open"):
        subprocess.Popen(["xdg-open", url], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def _setup(args):
    store = auth.AuthStore()
    print("Darpan setup\n")
    if not store.configured:
        store.generate()
    pw = store.visible_password()
    print("1. Access password: %s" % (pw or "(your own password)"))
    print("   (change any time with: darpan password --set)\n")

    print("2. Private network (Tailscale)")
    ts = tailscale.summary()
    if ts["state"] == "stopped":
        subprocess.run(["systemctl", "--user", "start", "darpan-net.service"], check=False)
        for _ in range(20):
            time.sleep(0.5)
            ts = tailscale.summary()
            if ts["state"] != "stopped":
                break
    if ts["state"] == "stopped":
        print("   tailscaled isn't running. Check: journalctl --user -u darpan-net")
        return 1
    if ts["state"] != "Running":
        url = tailscale.login(config.hostname().lower())
        if url:
            print("   Sign in (a browser window should open):\n\n      %s\n" % url)
            _open_url(url)
        print("   Waiting for sign-in", end="", flush=True)
        while True:
            time.sleep(2)
            ts = tailscale.summary()
            if ts["state"] == "Running":
                break
            print(".", end="", flush=True)
        print(" done.")
    print("   Connected%s.\n" % (" as " + ts["user"] if ts.get("user") else ""))

    print("3. Publishing the remote desktop on your tailnet (HTTPS)")
    cfg = config.load()
    while True:
        ok, msg = tailscale.serve(control.host_port(cfg["port"]))
        if ok:
            break
        if msg.startswith("https://"):
            print("   Tailscale needs HTTPS enabled for your tailnet (one click):\n\n      %s\n" % msg)
            _open_url(msg)
            input("   Press Enter after enabling it... ")
            continue
        print("   tailscale serve failed: %s" % msg)
        return 1
    ts = tailscale.summary()
    print("   Done.\n")
    print("To connect from another computer:")
    print("  • Mac or Windows: open Darpan, sign in with the same Tailscale account, click this computer")
    print("    and enter the password above.")
    print("  • Browser: sign in to Tailscale on that device, open  %s  and enter the password above."
          % (ts.get("url") or "https://<this machine>.ts.net"))
    print("\nImportant for unattended use: in https://login.tailscale.com/admin/machines open this")
    print("machine's menu and choose \"Disable key expiry\", otherwise it drops off after 180 days.")
    return 0


def _probe_gpu(gpu=0):
    """Returns (gpu_name, api) from darpan-capture --probe, or (None, None) when unavailable."""
    if not os.access(config.CAPTURE_BIN, os.X_OK):
        return None, None
    try:
        r = subprocess.run([config.CAPTURE_BIN, "--probe", "--gpu", str(gpu)],
                           capture_output=True, text=True, timeout=20)
        info = json.loads(r.stdout or "{}")
        if info.get("nvenc"):
            return info.get("gpu") or "NVIDIA GPU", info.get("api")
    except (OSError, subprocess.SubprocessError, ValueError):
        pass
    return None, None


def _doctor(args):
    ok = True

    def check(name, good, detail="", optional=False):
        nonlocal ok
        if not optional:
            ok &= bool(good)
        mark = "✓" if good else ("–" if optional else "✗")
        print("  %s %-22s %s" % (mark, name, detail))

    print("Darpan diagnostics")
    disp = os.environ.get("DISPLAY")
    check("X display", bool(disp), disp or "DISPLAY not set (is a desktop session running?)")
    try:
        from .x11 import X11
        x = X11(disp)
        check("X11 input (XTest)", True, "screen %dx%d" % x.size)
        x.close()
    except Exception as e:
        check("X11 input (XTest)", False, str(e))
    check("capture helper", os.access(config.CAPTURE_BIN, os.X_OK), config.CAPTURE_BIN)
    from . import capture
    gpu, api = _probe_gpu()
    check("NVENC", bool(gpu),
          ("%s (%s)" % (gpu, api) if api else gpu) if gpu else "unavailable — software x264 fallback will be used",
          optional=True)
    vk = ctypes.util.find_library("vulkan")
    check("Vulkan", bool(vk),
          (vk + (" (active)" if api == "vulkan" else "")) if vk else "libvulkan not found — CUDA or software fallback",
          optional=True)
    if config.load()["encoder"] != "x264" and capture.driver_restart_needed():
        check("NVIDIA driver", False, "updated but not loaded yet: restart this computer to use the GPU")
    gst = shutil.which("gst-inspect-1.0")
    r = subprocess.run([gst, "x264enc"], capture_output=True) if gst else None
    check("x264 fallback", bool(r and r.returncode == 0), "ok" if (r and r.returncode == 0) else "gstreamer1.0-plugins-ugly")
    has_pw = bool(shutil.which("pw-record"))
    has_opus = bool(ctypes.util.find_library("opus"))
    missing_snd = [n for n, present in (("pw-record", has_pw), ("libopus", has_opus)) if not present]
    check("sound", has_pw and has_opus,
          "pw-record + libopus" if not missing_snd else "missing %s — sound disabled" % ", ".join(missing_snd),
          optional=True)
    check("xclip", bool(shutil.which("xclip")))
    check("xrandr", bool(shutil.which("xrandr")))
    has_nvs = bool(shutil.which("nvidia-settings"))
    check("nvidia-settings", has_nvs,
          "ok (window-fit scaling)" if has_nvs else "not found — window-fit uses xrandr scaling if supported",
          optional=True)
    check("password", auth.AuthStore().configured)
    try:
        st = control.request("status")
        check("host service", True, "port %d" % st["port"])
    except OSError:
        check("host service", False, "not running — systemctl --user status darpan")
    ts = tailscale.summary()
    check("tailscale", ts["state"] == "Running", ts["state"] + (" " + ts["url"] if ts.get("url") else ""))
    for p in ts.get("peers", []):
        if p.get("online"):
            print("      peer %-40s %s" % (p["name"], "direct" if p["direct"] else "relayed via %s" % p.get("relay")))
    return 0 if ok else 1


def _disconnect(args):
    try:
        r = control.request("kick", sid=args.sid)
        print("Disconnected %d session(s)." % r.get("kicked", 0))
    except OSError:
        print("Host service is not running.")


def _net(args):
    ts = tailscale.summary()
    print("state   :", ts["state"])
    for k in ("user", "tailnet", "url"):
        if ts.get(k):
            print("%-8s: %s" % (k, ts[k]))
    for p in ts.get("peers", []):
        print("peer    : %-40s %s%s" % (p["name"], "online " if p["online"] else "offline",
                                       ("direct" if p["direct"] else "relay " + str(p.get("relay"))) if p["online"] else ""))


def _login_screen(args):
    if args.state and not login_screen.turn(args.state == "on"):
        return 1
    print("Login screen: " + ("on. After a restart, connect and log in from your other device." if login_screen.on()
                              else "off. After a restart, someone logs in at this computer first."))


def _gui(args):
    from . import gui
    return gui.main()


def _connect(args):
    if importlib.util.find_spec("darpan.viewer") is None:
        print("The native viewer is not included in Darpan Host. Install the Full App (`darpan`) to connect.",
              file=sys.stderr)
        return 1
    from . import viewer
    return viewer.run_connect(
        args.origin,
        password=args.password,
        network_mode="system" if args.direct else "tailscale",
    )


def _viewer_self_test(args):
    if importlib.util.find_spec("darpan.viewer_media") is None:
        print("The native viewer is not included in Darpan Host.", file=sys.stderr)
        return 1
    from . import viewer_media
    print("Darpan Linux viewer self-test")
    ok, _ = viewer_media.run_self_test(fixtures_dir=args.fixtures, verbose=True)
    print("\nRESULT:", "ALL PASS" if ok else "FAILED")
    return 0 if ok else 1


def main(argv=None):
    ap = argparse.ArgumentParser(prog="darpan", description="Darpan — fast, private remote desktop")
    sub = ap.add_subparsers(dest="cmd")
    p = sub.add_parser("serve", help="run the host (normally started automatically)")
    p.add_argument("--port", type=int)
    p.add_argument("-v", "--verbose", action="store_true")
    sub.add_parser("status", help="show address, password and sessions")
    p = sub.add_parser("password", help="show or change the access password")
    p.add_argument("--set", action="store_true", help="choose your own password")
    p.add_argument("--generate", action="store_true", help="generate a new random password")
    sub.add_parser("setup", help="first-time setup: password + Tailscale sign-in")
    sub.add_parser("doctor", help="check that everything works")
    p = sub.add_parser("disconnect", help="disconnect remote sessions")
    p.add_argument("sid", nargs="?", help="session id (default: all)")
    sub.add_parser("net", help="show private network (Tailscale) status and peers")
    p = sub.add_parser("login-screen", help="after a restart, show the login screen to your devices")
    p.add_argument("state", nargs="?", choices=("on", "off"))
    sub.add_parser("gui", help="open the Darpan window")
    p = sub.add_parser("connect", help="connect to a remote Darpan host in the native viewer")
    p.add_argument("origin", help="host address (e.g. workstation.example.ts.net or http://127.0.0.1:47470)")
    p.add_argument("--password", help="access password (omit to use saved key or prompt)")
    p.add_argument("--direct", action="store_true", help="use this PC's network instead of bundled Tailscale")
    p = sub.add_parser("viewer-self-test", help="verify native H.264/4:4:4/Opus decoding on fixtures")
    p.add_argument("--fixtures", help="path to fixture directory")
    sub.add_parser("version")
    args = ap.parse_args(argv)
    fn = {"serve": _serve, "status": _status, "password": _password, "setup": _setup, "doctor": _doctor,
          "disconnect": _disconnect, "net": _net, "login-screen": _login_screen, "gui": _gui,
          "connect": _connect, "viewer-self-test": _viewer_self_test,
          "version": lambda a: print(config.VERSION)}.get(args.cmd)
    if not fn:
        if os.environ.get("DISPLAY") and sys.stdin.isatty() is False:
            return _gui(args)
        ap.print_help()
        return 0
    return fn(args) or 0
