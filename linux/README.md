# Darpan — Linux app & host

```text
darpan/       Python app & daemon (stdlib + PyGObject only):
              - Host: HTTP/WebSocket server, auth, sessions, congestion control, X11 input
                (XTest), cursor (XFixes), clipboard, xrandr, Tailscale LocalAPI client, CLI
              - Native viewer (Full App edition): GTK 4 + libadwaita viewer window & Connect tab,
                GStreamer H.264 (4:2:0 + 4:4:4) and Opus audio, Tailscale ts-dial client, /fs/
                file browser, async libsecret/private saved-key store
native/       darpan-capture: C, damage-driven XShm capture → Vulkan Video (NVENC) H.264; CUDA as fallback
              (headers vendored in third_party/, so no -dev packages are needed to build)
web/          browser client (plain JS, WebCodecs), served by the daemon
packaging/    build-deb.sh (--edition full|host|all), systemd user units, desktop entries,
              maintainer scripts, apt-index.sh
tools/        end-to-end host, viewer, browser, quality, and APT tests
```

## Editions (Full App vs Host Only)

Linux ships two mutually exclusive standalone `.deb` packages:

* **Full App (`darpan`, `Darpan-Linux-Full-amd64.deb`)**: GTK 4 / libadwaita app with **Connect**
  (native Linux viewer) and **Share this PC** (host) tabs, plus `darpan connect <origin>` and
  `darpan viewer-self-test`. Adds `gstreamer1.0-libav` (`avdec_h264`) for low-latency H.264 / 4:4:4
  decoding and recommends `gir1.2-secret-1` for GNOME Keyring saved keys.
* **Host Only (`darpan-host`, `Darpan-Linux-Host-amd64.deb`)**: Shares this Linux desktop with
  Mac, Windows, Linux, or any browser without installing the native viewer or decoder dependencies.

Switching between `darpan` and `darpan-host` preserves your password, Tailscale state, and
login-screen configuration (`postrm purge` is the only hook that tears down login-screen settings).

## How a frame travels

1. The X server reports damage → `darpan-capture` wakes (it sleeps in `poll()` otherwise).
2. If the daemon has granted a credit: `XShmGetImage` into a shared-memory segment. The GPU imports
   that segment (`VK_EXT_external_memory_host`), a compute shader (`rgb2nv12.comp`) turns BGRx into
   NV12, and Vulkan Video encodes it on NVENC (`vkenc.c`: ultra-low-latency tuning, quality level 2 of 7, CBR with a 4-frame
   VBV, 1 reference frame, infinite GOP, IDR on demand). That's about 40 MB of VRAM at 2560×1440.
   Without Vulkan Video, the segment is `cuMemHostRegister`-pinned, copied by DMA into a CUDA buffer
   and encoded by NVENC through CUDA, whose context alone takes about 200 MB. With a compositor most
   damage is identical pixels, so the GPU compares each frame with the last first (in the shader,
   or with a small CUDA kernel), and an identical one isn't encoded or sent.
3. The access unit goes to the daemon over a pipe and out on the WebSocket with one
   scatter-gather write (TCP_NODELAY).
4. The client decodes it (GStreamer `avdec_h264` slice-threaded with 0 buffered frames / WebCodecs /
   VideoToolbox / Media Foundation), draws it the moment it exists, and acks.
   One credit per ack: a slow link means fewer frames, never a queue. A delay-based AIMD
   controller adapts the bitrate; after the screen settles six "refresh" frames sharpen text.

## Build & run from source

```bash
make -C native                              # → native/darpan-capture
python3 -m darpan serve -v                  # host daemon; web client at http://127.0.0.1:47470
python3 -m darpan gui                       # native GTK4 Connect + Share window
python3 -m darpan connect http://127.0.0.1:47470   # open native viewer directly
bash packaging/build-deb.sh --edition all   # → ../dist/Darpan-Linux-{Full,Host}-amd64.deb
```

## Tests (never touch the real desktop — they run on a private Xvfb display)

```bash
python3 tools/viewer_test.py          # native GTK4 viewer: H.264/4:4:4/Opus decode, fake_host & real host E2E, Full vs Host UI
python3 tools/test_host.py            # protocol/input/clipboard/upload/latency checks
node tools/webclient_test.mjs         # headless Chrome ↔ real host end-to-end checks
python3 tools/apt_test.py             # dual-package APT index, upgrades, darpan <-> darpan-host switching, postrm purge, updater
python3 tools/capture_exit_test.py    # darpan-capture: exits when X goes away; Vulkan, no XShm, CUDA; VRAM
python3 tools/quality_test.py         # picture quality (PSNR) of both encoder routes, scrolling and settled
```

## The login screen

`darpan login-screen on` (or the switch in the window) runs `packaging/login-screen-setup` as root
through pkexec, for the calling user only. It marks the user in `/etc/darpan/login-screen.d/`, enables
lingering, so the user's services start at boot, and sets `WaylandEnable=false` for GDM (marked, so
`off` undoes exactly that). Then:

1. At boot, `darpan-login-screen.target` (conditioned on the mark) brings up the socket and Tailscale.
   The host starts on the first connection. Until a screen exists it closes signed-in viewers with
   4004, and they retry.
2. GDM's login screen runs `login-screen-access` from its autostart, as its own user. It grants each
   marked user access with `xhost +SI:localuser:<user>`, which covers every process of that user.
   The host finds that X server by its socket's owner (`gdm`) and accepts it only if the connection's
   peer credentials say GDM's user runs it. The capture helper can't share memory with an X server run by another user, so it
   copies frames over the X connection.
3. At login, `darpan-desktop.service` restarts the host, which then finds the desktop's `DISPLAY`.
   The socket and Tailscale are `StopWhenUnneeded=`: the login-screen target keeps them up past a
   logout, while for everyone else they stop with the desktop session, as before.

## Updates

Installed hosts and apps update through the system's updater. Both packages ship identical
`/etc/apt/sources.list.d/darpan.sources`, pointing at `releases/latest/download/` of this repository,
and the public keyring `/etc/apt/keyrings/darpan-archive-keyring.gpg` (both conffiles: `apt remove`
keeps them, `purge` removes them). Each release carries a signed flat APT index covering both
`darpan_amd64.deb` and `darpan-host_amd64.deb`:

```bash
GNUPGHOME=~/.config/darpan-release/gnupg bash packaging/apt-index.sh \
    ../dist/darpan_amd64.deb ../dist/darpan-host_amd64.deb <dir>
```

Upload `Packages` and `InRelease` from `<dir>` with the `.deb`s to the **draft** release, then publish it,
so `latest` switches atomically. The private key stays on the release machine: keep a backup of
`~/.config/darpan-release`, because with a new key existing installs stop trusting new releases until
the package is reinstalled by hand.
