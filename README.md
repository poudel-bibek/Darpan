<p align="center"><img src="logo.svg" width="104" alt=""></p>

<h1 align="center">Darpan</h1>

<p align="center"><b>Stop paying for remote desktop.</b><br>
Darpan connects your macOS, Windows, and Linux computers from native desktop apps or any browser.
It feels local, stays private, and does zero work when nobody is connected.</p>

<p align="center"><b>Free and open source · No account with us · No subscription</b></p>

<p align="center"><a href="https://poudel-bibek.github.io/Darpan/">Website</a> · <a href="https://poudel-bibek.github.io/Darpan/changelog.html">Changelog</a> · <a href="https://github.com/poudel-bibek/Darpan/releases">Releases</a></p>

<p align="center">
<a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-2ea44f" alt="MIT license"></a>
<img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Windows%20%7C%20Linux-555" alt="Platforms: macOS, Windows, Linux">
<img src="https://img.shields.io/badge/editions-Full%20App%20%7C%20Host%20Only%20%7C%20Browser-555" alt="Editions: Full App, Host Only, Browser">
</p>

## Download

Every desktop platform comes in two builds: **Full App** *(connect to other computers and share this one)* and **Host Only** *(lightweight background agent that only lets others connect to this computer)*.

| Platform | Full App *(Connect & Share)* | Host Only *(Share this computer)* |
|---|---|---|
| **macOS**<br><sub>macOS 14+ · Apple Silicon & Intel</sub> | [**Download Full App**](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-macOS-Full.dmg)<br><sub>`Darpan-macOS-Full.dmg`</sub> | [**Download Host Only**](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-macOS-Host.dmg)<br><sub>`Darpan-macOS-Host.dmg`</sub> |
| **Windows**<br><sub>Windows 10 (2004+) & 11 · no UAC</sub> | [**Download Full App (x64)**](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Full-x64.exe)<br><sub>[ARM64 installer](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Full-arm64.exe) · [Portable x64 .zip](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Full-x64.zip) · [Portable ARM64 .zip](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Full-arm64.zip)</sub> | [**Download Host Only (x64)**](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Host-x64.exe)<br><sub>[ARM64 installer](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Host-arm64.exe) · [Portable x64 .zip](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Host-x64.zip) · [Portable ARM64 .zip](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Windows-Host-arm64.zip)</sub> |
| **Linux**<br><sub>Debian / Ubuntu x64</sub> | [**Download Full App (.deb)**](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Linux-Full-amd64.deb)<br><sub>`sudo apt install ./Darpan-Linux-Full-amd64.deb` · APT: `darpan`</sub> | [**Download Host Only (.deb)**](https://github.com/poudel-bibek/Darpan/releases/latest/download/Darpan-Linux-Host-amd64.deb)<br><sub>`sudo apt install ./Darpan-Linux-Host-amd64.deb` · APT: `darpan-host`</sub> |

Or open any host in **Chrome, Safari, Edge, or Firefox** — nothing to install. Checksums: [SHA256SUMS.txt](https://github.com/poudel-bibek/Darpan/releases/latest/download/SHA256SUMS.txt) · [All releases](https://github.com/poudel-bibek/Darpan/releases).

<p align="center"><img src="docs/demo.svg" width="880" alt="Connecting to a remote desktop in Darpan, starting a training run, and switching to full screen"></p>

## Get started

<table>
<tr>
<td width="50%" align="center" valign="top"><picture><source media="(prefers-reduced-motion: reduce)" srcset="docs/onboarding-linux-still.webp"><img src="docs/onboarding-linux.webp" width="420" alt="Setting up a Darpan host: signing in through the browser, enabling secure addresses, and reading the access password"></picture><br><sub>On the host</sub></td>
<td width="50%" align="center" valign="top"><picture><source media="(prefers-reduced-motion: reduce)" srcset="docs/onboarding-mac-still.webp"><img src="docs/onboarding-mac.webp" width="420" alt="Connecting from a Darpan viewer: signing in, choosing a computer, entering its password, and using the toolbar"></picture><br><sub>On the viewer</sub></td>
</tr>
</table>

You sign in with the Google, Apple, GitHub, or Microsoft account you already have, through
[Tailscale](https://tailscale.com)'s free private network, which is built in. There is no Darpan
account, no port forwarding, and nothing to change on your router.

1. **On the host** *(the computer you want to reach)*: install **Full App** or **Host Only** from the
   table above, open Darpan, sign in, and turn on sharing. Darpan shows the host's address and access
   password.
   * **macOS:** drag Darpan (or Darpan Host) to Applications and open it. The first time, because
     Darpan isn't notarized by Apple, click **Done**, then **Open Anyway** under System Settings →
     Privacy & Security. When you turn on sharing, grant **Screen Recording** and **Accessibility**.
   * **Windows:** run the per-user installer (no UAC prompt) or extract the portable `.zip`. Host Only
     runs in the system tray with zero WebView2 dependency and upgrades cleanly in-place to the Full
     App.
   * **Linux:** double-click the `.deb` or run `sudo apt install ./Darpan-Linux-Full-amd64.deb` (or
     `./Darpan-Linux-Host-amd64.deb`). Open **Darpan** and click **Get started**.
2. **On the viewer** *(the computer you are on)*: install the **Full App** on macOS, Windows, or Linux
   and sign in with the same account.
3. **Connect:** pick the host from your list and enter its password.

**In a browser instead:** on any device, install [Tailscale](https://tailscale.com/download), sign in
with the same account, and open the host's address in Chrome, Safari, Edge, or Firefox.

## Why Darpan

### Fast, light, and private

<table>
<tr>
<td width="33%" valign="top">
<p><img src="docs/feature-local.svg" width="100%" alt="Typing on the viewer shows up on the host desktop at once"></p>
<p><b>Feels local</b><br>About 20–30 ms screen to screen, with exact-weight GPU scaling at 125–175 % for crisp 1 px lines.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-light.svg" width="100%" alt="Darpan's CPU use drops to zero when nobody is connected"></p>
<p><b>Lightweight</b><br>0 % CPU when idle, ~40 MB GPU memory on Linux Vulkan Video, and 6 % CPU during full-screen video.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-private.svg" width="100%" alt="An unauthorized device trying to reach the host is refused"></p>
<p><b>Private</b><br>Only your devices get in, end-to-end encrypted, with no open ports.</p>
</td>
</tr>
</table>

### Works like your desktop

<table>
<tr>
<td width="33%" valign="top">
<p><img src="docs/feature-sound.svg" width="100%" alt="Audio playing on the host comes out cleanly on the viewer"></p>
<p><b>Sound</b><br>Whatever plays on the host plays on your viewer, dropping to 0 % CPU when silent.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-clipboard.svg" width="100%" alt="Copying in a remote terminal and pasting locally, then back"></p>
<p><b>Copy and paste</b><br>Copy and paste work both ways, including ⌘C and ⌘V in Linux terminals from macOS.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-dictation.svg" width="100%" alt="Dictating on the viewer lands text at the host cursor"></p>
<p><b>Dictation</b><br>Talk, and the words land straight at the remote cursor.</p>
</td>
</tr>
</table>

### Everything in reach

<table>
<tr>
<td width="33%" valign="top">
<p><img src="docs/feature-files.svg" width="100%" alt="The Files window sending and receiving files between host and viewer"></p>
<p><b>Files</b><br>Send and receive files or folders in both directions, or drop them straight onto the window.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-computers.svg" width="100%" alt="Picking a host from your list of computers"></p>
<p><b>Your computers &amp; displays</b><br>Open several hosts at once, fit “This window” at 100–200 %, and pick any monitor.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-browser.svg" width="100%" alt="Viewing a remote desktop in a web browser"></p>
<p><b>Also in a browser</b><br>Away from the desktop app? Open any host in Chrome, Safari, Edge, or Firefox.</p>
</td>
</tr>
</table>

Plus full screen, exact-window resolutions, multi-monitor selection, and a toolbar that tucks away.

## Performance

Measured between a Linux host (RTX 4090, 2560×1440) and a macOS viewer over Wi-Fi. CPU is a share of
one core.

| | Host | Viewer |
|---|---|---|
| Nobody connected | 0 % CPU, 0 MB GPU memory | — |
| Everyday use | 3 % CPU | 8–10 % CPU |
| Full-screen video with sound | 6 % CPU | 32 % CPU |
| Memory while connected | ~40 MB GPU memory (Vulkan Video) | 50–90 MB RAM |

* **Linux host & viewer:** A frame reaches the viewer about 27 ms after capture over Wi-Fi (5 ms
  capture and encode on Linux, ~4 ms hardware decode on macOS). Exact-weight GPU downscaling at
  125–175 % cuts scaled 2560×1440 → 1920×1080 Vulkan capture and upload to **2.38 ms** (**31 %
  faster** than XRender, **~42 MiB VRAM**) while holding 1 px thin-line brightness spread to
  **Δ ≤ 0.008**. On multi-monitor hosts, activity on unviewed monitors emits **0 frames**, and
  per-monitor cropping keeps wide setups within NVENC's 4096 px limit. The Linux Full App includes a
  native GTK 4 / GStreamer viewer decoding 4:2:0 and 4:4:4 H.264 with zero buffered frames.
* **Windows host & viewer:** Verified automatically on real GitHub Actions Windows x64
  (`windows-latest`) and Windows 11 ARM64 (`windows-11-arm`) runners — `darpan-host.exe` Media
  Foundation H.264 encode→decode round-trip measures **49.30 dB** (x64) and **49.94 dB** (ARM64) luma
  PSNR, and `Darpan.exe` Media Foundation decode measures **39.87 dB** (`vulkan-640x360`) and
  **38.87 dB** (`nonref-thin-line-640x360`) alongside Direct3D 11 BT.709 NV12→BGRA conversion,
  Direct2D overlays, and live `darpan-host.exe` ↔ `Darpan.exe` loopback E2E sessions. On-demand
  Connect and Files WebView2 dialogs are destroyed on close so active streaming runs zero Chromium
  processes.
* **macOS host & viewer:** Hardware VideoToolbox H.264 encode and decode with ScreenCaptureKit
  capture and CoreAudio 10 ms Opus, zero-idle lifecycle while nobody is connected, per-density
  (1×/2×) window scale memory, and paused background polling when hidden.
* **Browser client:** Renders WebCodecs `VideoFrame`s zero-copy through WebGL2 with hardware-probed
  4:4:4 chroma, **This window** exact fit, an **In effect** readout, and multi-monitor switching.

<details>
<summary><b>Everyday use</b></summary>

* **Copy and paste** syncs both ways across macOS, Windows, and Linux. From macOS (with ⌘ as Ctrl, the
  default), ⌘ acts on Linux terminals (⌘C copies, ⌘V pastes, ⌘T opens a tab) while ⌃ goes to the shell
  (⌃C interrupts, ⌃R searches). Windows hosts and viewers use `AddClipboardFormatListener` (0 Hz idle)
  and respect Windows clipboard privacy flags (`ExcludeClipboardContentFromMonitorProcessing` and
  clipboard history exclusion).
* **Dictation** apps work in the Darpan window. With Wispr Flow, for example, you talk and the text
  lands at the remote cursor, as if you had typed it.
* **Sound** from any host (macOS, Windows, or Linux) plays on any viewer or browser (10 ms 48 kHz
  stereo Opus, stopping automatically on silence). The speaker button in the toolbar mutes it.
* **Files**: **Files** in the toolbar opens two panes on macOS, Windows, and Linux (your computer and
  the host). Select files or folders and **Send** or **Receive** them, or drag between the panes.
  Files dropped on the window land on the host desktop. Windows hosts project drives onto POSIX paths
  (`/C/...`) so every client browses them without special cases.
* **Multiple computers**: open several hosts at once in separate windows, rename them with custom
  labels and emoji, and keep independent display, quality, sound, and keyboard settings per computer.
* **Sharing a computer**: open **Share this Mac** (macOS), **Share this PC** (Windows / Linux Full
  App), or run the **Host Only** build to toggle sharing, view/copy/rotate the password, toggle start
  at sign-in, and see or disconnect active viewers.
* **After a restart (Linux)**, Darpan can show the Linux login screen so you can log in remotely with
  nobody at the machine. Turn on *Show the login screen* in the Darpan window once.
* **Video**: *Balanced* suits most networks. At *Higher Quality* and *Max*, full colour (4:4:4) is
  used on viewers that decode it in hardware (macOS, Linux, and browsers where WebCodecs confirms
  hardware 4:4:4 support), so coloured text such as code stays crisp. Exact-weight GPU downscaling at
  125–175 % keeps 1 px lines and text carets uniform across positions; unchanged compositor frames
  skip VRAM copies and tiny edits skip redundant settled refreshes.
* **Resolution & monitors**: pick **This window** (100–200 % exact pixel fit, with per-density scale
  memory on macOS), **Native**, or a fixed mode in the display panel, along with an **In effect**
  readout showing what the host is actually sending. On multi-monitor hosts, pick a single monitor or
  **All monitors**.
* **The toolbar** is the small capsule at the upper right of the window. Point at it for full screen,
  display and quality, keyboard, files, stats, and sound. Drag it by its grip to put it anywhere.
* **Shortcuts (macOS viewer)**: ⌘ works as Ctrl on Linux and Windows hosts, and other ⌘ shortcuts go
  through too. Three stay local: ⌃⌥⌘F full screen, ⌃⌥⌘D disconnect, and ⌃⌥⌘⎋ to release the keyboard
  (press it again to capture). System shortcuts (⌘Tab, ⌘Space, Mission Control) stay local unless you
  turn on *Send ⌘Tab, ⌘Space…* in the keyboard panel and allow Darpan under System Settings →
  Privacy & Security → Accessibility.

</details>

<details>
<summary><b>Updates</b></summary>

* **macOS:** checks Ed25519-signed release manifests (`darpan-mac.json` for Full App,
  `darpan-mac-host.json` for Host Only) once a day while open and asks before installing. Turn it off
  with ⚙︎ → *Check for Updates Automatically*.
* **Windows:** checks per-target Ed25519-signed release manifests (`darpan-win-{x64,arm64}.json` for
  Full App, `darpan-host-win-{x64,arm64}.json` for Host Only) and updates silently via the per-user
  Inno Setup installer with no UAC prompt.
* **Linux:** new versions arrive through Software Updater (GPG-signed APT index on GitHub Releases
  covering both `darpan` and `darpan-host`), or with one click in the Darpan window.

</details>

<details>
<summary><b>Requirements and limitations</b></summary>

* **macOS (Full App & Host Only):** macOS 14 or later (Apple Silicon and Intel). Hosting uses
  ScreenCaptureKit and requires **Screen Recording** and **Accessibility** permissions (macOS prompts
  when you turn sharing on). Releases signed with Darpan's stable identity keep saved sign-ins across
  updates; locally re-signed or ad-hoc builds may prompt macOS Keychain once (**Always Allow**).
* **Windows (Full App & Host Only):** Windows 10 (2004 / build 19041) or Windows 11 on x64 and ARM64.
  Host Only requires no WebView2 runtime; Full App uses Windows' built-in Evergreen WebView2 for
  Connect and Files dialogs only. `darpan-host.exe` runs per-user in your interactive desktop session:
  when Windows switches to the lock screen (`Win+L`) or a UAC secure desktop, capture pauses cleanly
  and resumes automatically once unlocked locally.
* **Linux (Full App & Host Only):** Ubuntu 24.04 (or similar Debian-based x64 distro). Hosting uses an
  **X11 session** (choose *Ubuntu on Xorg* on the login screen; Wayland host capture isn't supported
  yet) and PipeWire for sound. With an NVIDIA GPU, video is encoded in hardware; without one, Darpan
  falls back to software x264. The GTK 4 viewer runs on X11 and Wayland.
* **After a restart (Linux)**, someone has to log in on the Linux host before Darpan can show its
  screen, unless *Show the login screen* is on. Turning it on moves the login screen, and everyone's
  sessions, to Xorg, and lets every program running as you see and control the login screen, including
  what other people type there. On a shared computer, leave it off.
* **Staying signed in:** Tailscale signs devices out after 180 days. To avoid that, open the
  [Tailscale admin console](https://login.tailscale.com/admin/machines) and choose
  **Disable key expiry** for your Darpan devices.

</details>

<details>
<summary><b>Command line (Linux)</b></summary>

```text
darpan setup            first-time setup: access password, Tailscale sign-in and HTTPS publish
darpan connect <url>    open the native viewer to a Darpan host (Full App)
darpan status           address, password and connected devices
darpan password         show the password; --set to choose one, --generate for a new random one
darpan disconnect       end all remote sessions
darpan doctor           check the display, GPU/Vulkan encoder, sound, network and service
darpan net              network status: direct connection or relayed
darpan login-screen     after a restart, show the login screen: on or off
darpan viewer-self-test run the offline Linux viewer decode and protocol self-test (Full App)
darpan version          print the installed Darpan version
```

Logs: `journalctl --user -u darpan -u darpan-net -f`

</details>

<details>
<summary><b>Uninstall</b></summary>

**macOS:** drag **Darpan** (or **Darpan Host**) from Applications to the Trash, delete
`~/Library/Application Support/Darpan` (network sign-in), and in Keychain Access delete the
`dev.darpan.Darpan` / `dev.darpan.DarpanHost` items.

**Windows:** uninstall **Darpan** or **Darpan Host** from *Settings → Apps → Installed apps* (this
also removes the `DarpanHost` sign-in startup entry), and delete `%LOCALAPPDATA%\Darpan` if you want
to remove saved Tailscale state and host password files.

**Linux:**
```bash
sudo apt remove darpan          # or: sudo apt remove darpan-host
rm -rf ~/.config/darpan ~/.local/state/darpan ~/.local/share/darpan   # settings, password, network state
```

Then remove the devices in the [Tailscale admin console](https://login.tailscale.com/admin/machines).

</details>

<details>
<summary><b>How it works</b></summary>

* **Capture only what changes.** Hosts stay at 0 % CPU while nobody is connected. macOS uses
  ScreenCaptureKit (skipping `.idle` frames) into hardware VideoToolbox H.264; Windows uses DXGI
  Desktop Duplication (`AcquireNextFrame`, skipping unchanged frames, with GDI/`PrintWindow` fallback)
  into Media Foundation H.264; Linux waits for X11 damage events (filtered to the selected monitor via
  XFixes) into Vulkan Video NVENC (~42 MiB VRAM, with exact-weight 125–175 % GPU downscaling and
  CUDA/x264 fallbacks).
* **No queues.** Each frame needs a credit, and the viewer returns one after decoding. A slow
  network means fewer frames, never a backlog. The pointer is drawn on the viewer, so it never lags.
* **A private network built in.** Every host and desktop app embeds an unprivileged
  [Tailscale](https://tailscale.com) node (WireGuard, peer-to-peer when possible; on Windows a single
  shared `darpan-net.exe` powers both outgoing viewer SOCKS5 and incoming HTTPS `tsnet.ListenTLS`,
  and on macOS `libtailscale` runs both inside the app). Hosts listen only on `127.0.0.1` and publish
  over HTTPS inside your tailnet. Passwords use PBKDF2 + HMAC-SHA256 challenge–response with lockouts.
* **Native decoding and low-overhead rendering.** macOS decodes via VideoToolbox onto
  `AVSampleBufferDisplayLayer`; Windows decodes via Direct3D 11 + Media Foundation with Direct2D
  overlays, event-driven WASAPI audio, and on-demand Fluent dialogs; Linux decodes via GStreamer onto
  GTK 4 `Gdk.MemoryTexture`; browsers decode via WebCodecs onto a zero-copy WebGL2 `VideoFrame`
  texture renderer. Every host serves the same embedded browser client.

The wire protocol is documented in [PROTOCOL.md](PROTOCOL.md).

</details>

## Contributing

Darpan is open source, and contributions are welcome: bug reports, fixes, platform improvements, and
ideas. [CONTRIBUTING.md](CONTRIBUTING.md) explains how to build each platform, run the tests, and send
a pull request. Every host and viewer speaks the same documented [protocol](PROTOCOL.md), so new
clients (such as mobile apps) only need to implement that.

## License

[MIT](LICENSE)
