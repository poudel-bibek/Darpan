<p align="center"><img src="logo.svg" width="104" alt=""></p>

<h1 align="center">Darpan</h1>

<p align="center"><b>Stop paying for remote desktop.</b><br>
Darpan 2.0 is a high-performance, lightweight cross-platform remote desktop: connect to your Linux
or Windows computer from a native Mac app, a native Windows app, or any browser. It feels local and
stays private.</p>

<p align="center"><b>Free and open source · No account with us · No subscription</b></p>

<p align="center"><a href="https://poudel-bibek.github.io/Darpan/">Website</a> · <a href="https://poudel-bibek.github.io/Darpan/changelog.html">Changelog</a></p>

<p align="center">
<a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-2ea44f" alt="MIT license"></a>
<img src="https://img.shields.io/badge/host-Linux%20%7C%20Windows-555" alt="Host: Linux, Windows">
<img src="https://img.shields.io/badge/client-macOS%20%7C%20Windows%20%7C%20browser-555" alt="Client: macOS, Windows, browser">
</p>

<p align="center"><img src="docs/demo.svg" width="880" alt="Connecting from the Darpan Mac app, starting a training run on the Linux desktop, and switching to full screen"></p>

## Get started

<table>
<tr>
<td width="50%" align="center" valign="top"><picture><source media="(prefers-reduced-motion: reduce)" srcset="docs/onboarding-linux-still.webp"><img src="docs/onboarding-linux.webp" width="420" alt="The Darpan window on Linux: Welcome to Darpan, finishing the sign-in in the browser, one click to allow secure addresses, and the password to connect with"></picture><br><sub>On the Linux computer</sub></td>
<td width="50%" align="center" valign="top"><picture><source media="(prefers-reduced-motion: reduce)" srcset="docs/onboarding-mac-still.webp"><img src="docs/onboarding-mac.webp" width="420" alt="Darpan on the Mac: the disk image, Welcome to Darpan, your computers, the password, and the tip that shows the toolbar"></picture><br><sub>On the Mac</sub></td>
</tr>
</table>

You sign in with the Google, Apple, GitHub or Microsoft account you already have, through
[Tailscale](https://tailscale.com)'s free private network, which is built in. There's no Darpan account,
no port forwarding and nothing to change on your router.

1. **On a Linux host**, the computer you connect to: download
   [darpan_amd64.deb](../../releases/latest/download/darpan_amd64.deb) and double-click it to install
   (or run `sudo apt install ~/Downloads/darpan_amd64.deb`). Open **Darpan** and click **Get started**.
   It shows you a password.
2. <a name="mac-app"></a>**On a Mac**, the computer you connect from: download
   [Darpan.dmg](../../releases/latest/download/Darpan.dmg), drag Darpan to Applications and open it.
   The first time, macOS can't check Darpan, because it isn't notarized by Apple: click **Done**, then
   **Open Anyway** under System Settings → Privacy & Security.
3. **On Windows** (x64 & ARM64 — installers and portable archives on [Releases](../../releases)), choose
   the edition that fits the PC:
   * **Full App (Connect & Share)** — `Darpan-Setup-x64.exe` / `Darpan-Setup-arm64.exe` (or portable
     `Darpan-win-{x64,arm64}.zip`): native Rust Win32 / Direct3D 11 / Media Foundation / Direct2D /
     WASAPI viewer, built-in **"Share this PC"** host panel, and on-demand Windows 11 Fluent Mica
     Connect and Files dialogs (destroyed immediately on close so active streaming has zero Chromium
     overhead). Per-user Inno Setup installer with no UAC prompt and Full App, Viewer Only, or Host
     Only component choices.
   * **Host Only (Share this PC)** — `Darpan-Host-Setup-x64.exe` / `Darpan-Host-Setup-arm64.exe` (or
     portable `Darpan-Host-win-{x64,arm64}.zip`): lightweight unidirectional tray daemon
     (`darpan-host.exe` + `darpan-net.exe` over built-in Tailscale HTTPS, zero WebView2 dependency) so
     Mac, Windows, and browser clients can connect to your Windows PC right away. Upgrades seamlessly
     in-place to the Full App if you want to connect out later.
4. **Connect:** sign in with the same account, click your Linux or Windows computer, and enter its
   password.

**In a browser instead:** on any other computer, install [Tailscale](https://tailscale.com/download),
sign in with the same account, and open the address shown in Darpan on your Linux or Windows host.

<sub>Linux: Ubuntu 24.04 or similar, in an X11 session. Mac: macOS 14 or later (Apple Silicon & Intel).
Windows: Windows 10 2004 / Windows 11 (x64 & ARM64). Browsers: Chrome, Safari, Edge or Firefox. All
builds: [Releases](../../releases).</sub>

## Why Darpan

### Fast, light and private

<table>
<tr>
<td width="33%" valign="top">
<p><img src="docs/feature-local.svg" width="100%" alt="Typing on the Mac shows up on the Linux computer at once"></p>
<p><b>Feels local</b><br>~20–30 ms screen to screen, with exact-weight GPU scaling at 125–175 % for crisp 1 px lines.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-light.svg" width="100%" alt="Darpan's CPU use drops to zero when disconnected, while the GPU keeps training"></p>
<p><b>Lightweight</b><br>Linux: 0 % CPU when idle, ~40 MB GPU memory, and 6 % CPU during full-screen video.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-private.svg" width="100%" alt="Another device trying to reach the Linux computer is refused"></p>
<p><b>Private</b><br>Only your devices get in, end-to-end encrypted, no open ports.</p>
</td>
</tr>
</table>

### Works like your desktop

<table>
<tr>
<td width="33%" valign="top">
<p><img src="docs/feature-sound.svg" width="100%" alt="A video plays on the Linux computer and its sound comes out locally"></p>
<p><b>Sound</b><br>Whatever plays on the remote computer plays on your device, silent at 0 % idle.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-clipboard.svg" width="100%" alt="Copying in a Linux terminal and pasting locally, then back"></p>
<p><b>Copy and paste</b><br>Copy and paste work both ways, including ⌘C and ⌘V in Linux terminals.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-dictation.svg" width="100%" alt="Dictating on the Mac: the words land at the Linux cursor"></p>
<p><b>Dictation</b><br>Talk, and the words land at the remote cursor.</p>
</td>
</tr>
</table>

### Everything in reach

<table>
<tr>
<td width="33%" valign="top">
<p><img src="docs/feature-files.svg" width="100%" alt="The Files window: sending and receiving files between computers"></p>
<p><b>Files</b><br>Send and receive files or folders, or drop them on the window.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-computers.svg" width="100%" alt="Picking a Linux computer from the list"></p>
<p><b>Your computers &amp; displays</b><br>Open multiple remote windows at once, fit “This window” at 100–200 %, and pick any monitor.</p>
</td>
<td width="33%" valign="top">
<p><img src="docs/feature-browser.svg" width="100%" alt="On another computer, the Linux desktop in a web browser"></p>
<p><b>Also in a browser</b><br>Away from the desktop app? Open it in Chrome, Safari, Edge or Firefox.</p>
</td>
</tr>
</table>

Plus full screen, exact-window resolutions, multi-monitor selection, and a toolbar that tucks away.

## Performance

Measured on a Linux PC with an RTX 4090 at 2560×1440, viewed from a MacBook over Wi-Fi. CPU is a
share of one core.

| | Linux computer | Mac app |
|---|---|---|
| Nobody connected | 0 % CPU, 0 MB GPU memory | — |
| Everyday use | 3 % CPU | 8–10 % CPU |
| Full-screen video with sound | 6 % CPU | 32 % CPU |
| Memory while connected | ~40 MB GPU memory (Vulkan Video) | 50–90 MB (as Activity Monitor shows it) |

* **Linux host:** A frame reaches the Mac's screen about 27 ms after capture over Wi-Fi (5 ms
  capture and encode on Linux, ~4 ms hardware decode on Mac). Exact-weight GPU downscaling at
  125–175 % cuts scaled 2560×1440 → 1920×1080 Vulkan capture and upload to **2.38 ms** (**31 %
  faster** than XRender, **~42 MiB VRAM**) while holding 1 px thin-line brightness spread to
  **Δ ≤ 0.008**. On multi-monitor hosts, activity on unviewed monitors emits **0 frames**, and
  per-monitor cropping keeps wide setups within NVENC's 4096 px limit.
* **Windows viewer & host:** Verified automatically on real GitHub Actions Windows x64
  (`windows-latest`) and Windows 11 ARM64 (`windows-11-arm`) runners — real Media Foundation H.264
  decode measures **39.87 dB** (`vulkan-640x360`) and **38.87 dB** (`nonref-thin-line-640x360`) luma
  PSNR alongside Direct3D 11 BT.709 NV12→BGRA conversion, Direct2D overlays, and loopback E2E
  sessions. On-demand Connect and Files WebView2 controllers are destroyed on close so active
  streaming keeps zero Chromium processes running.
* **Mac app & browser:** The Mac app eliminates screen-switch and monitor-move auto-resize glitches
  with per-density (1×/2×) scale memory and pauses background polling when hidden. The browser client
  renders WebCodecs `VideoFrame`s zero-copy through WebGL2 with hardware-probed 4:4:4 chroma,
  **This window** exact fit, an **In effect** readout, and multi-monitor switching.

<details>
<summary><b>Everyday use</b></summary>

* **Copy and paste** syncs both ways. On Mac (with ⌘ as Ctrl, the default), ⌘ acts on Linux terminals
  (⌘C copies, ⌘V pastes, ⌘T opens a tab) and ⌃ goes to the shell (⌃C interrupts, ⌃R searches).
  Windows hosts and viewers use `AddClipboardFormatListener` (0 Hz idle) and respect Windows
  clipboard privacy flags (`ExcludeClipboardContentFromMonitorProcessing` / clipboard history).
* **Dictation** apps work in the Darpan window. With Wispr Flow, for example, you talk and the text
  lands at the remote cursor, as if you had typed it.
* **Sound** from the Linux or Windows host plays on your Mac, Windows PC, or in the browser (10 ms
  48 kHz stereo Opus, stopping automatically on silence). The speaker button in the toolbar mutes it.
* **Files**: **Files** in the toolbar opens two panes on Mac and Windows (your computer and the
  remote host). Select files or folders and **Send** or **Receive** them, or drag between the panes.
  Files dropped on the window land on the remote desktop. Windows hosts project drives onto POSIX
  paths (`/C/...`) so Mac, Windows, and browser clients browse them without special cases.
* **Multiple computers**: open several Linux or Windows computers at once in separate windows, rename
  them with custom labels and emoji, and keep independent display, quality, sound and keyboard
  settings per computer.
* **After a restart (Linux)**, Darpan can show the Linux login screen, so you log in remotely with
  nobody at the Linux computer. Turn on *Show the login screen* in the Darpan window, once.
* **Sharing a Windows PC**: in the Windows Full App, open the **Share this PC** tab (or run
  **Darpan Host** in the system tray) to toggle sharing, view/copy/rotate the password, toggle
  *Start at sign-in*, and see or disconnect active viewers.
* **Video**: *Balanced* suits most networks. At *Higher Quality* and *Max*, full colour (4:4:4) is
  used on clients that decode it in hardware (Mac app, and browsers where WebCodecs confirms hardware
  4:4:4 support), so coloured text such as code stays crisp. Exact-weight GPU downscaling at 125–175 %
  keeps 1 px lines and text carets uniform across positions; unchanged compositor frames skip VRAM
  copies and tiny edits skip redundant settled refreshes. Turn on *Use more of the Linux computer's
  GPU* for sharper fast scrolling.
* **Resolution & monitors**: pick **This window** (100–200 % exact pixel fit, with per-density scale
  memory on Mac), **Native**, or a fixed mode in the display panel, along with an **In effect**
  readout showing what the host is actually sending. On multi-monitor hosts, pick a single monitor or
  **All monitors** — activity on unviewed monitors costs zero capture/encode work, and cropping keeps
  wide dual-monitor setups within NVENC's 4096 px limit.
* **The toolbar** is the small capsule at the upper right of the window. Point at it for full screen,
  display and quality, keyboard, files, stats and sound. Drag it by its grip to put it anywhere.
* **Shortcuts**: on Mac, ⌘ works as Ctrl on Linux and other ⌘ shortcuts go through too. Three stay on
  the Mac: ⌃⌥⌘F full screen, ⌃⌥⌘D disconnect, and ⌃⌥⌘⎋ to release the keyboard (press it again to
  capture). System shortcuts (⌘Tab, ⌘Space, Mission Control) stay on the Mac unless you turn on
  *Send ⌘Tab, ⌘Space…* in the keyboard panel and allow Darpan under System Settings → Privacy &
  Security → Accessibility.

</details>

<details>
<summary><b>Updates</b></summary>

* **Linux:** new versions arrive through Software Updater (GPG-signed APT index on GitHub Releases),
  or with one click in the Darpan window.
* **Mac:** Darpan checks an Ed25519-signed release manifest (`darpan-mac.json`) once a day while open
  and asks before installing. Turn it off with ⚙︎ → *Check for Updates Automatically*.
* **Windows:** checks per-target Ed25519-signed release manifests (`darpan-win-{x64,arm64}.json` for
  Full App, `darpan-host-win-{x64,arm64}.json` for Host Only) and updates silently via the per-user
  Inno Setup installer with no UAC prompt.

</details>

<details>
<summary><b>Requirements and limitations</b></summary>

* **Linux host:** Ubuntu 24.04 (or similar) in an **X11 session**; on the login screen, choose
  *Ubuntu on Xorg*. Wayland isn't supported yet. Sound uses PipeWire, the default since Ubuntu 22.10.
  With an NVIDIA GPU, video is encoded in hardware; without one, Darpan falls back to software
  encoding, which uses several CPU cores while you're connected.
* **Mac app:** macOS 14 or later (Apple Silicon and Intel). Releases signed with Darpan's stable
  identity keep their saved sign-in across updates; locally re-signed or ad-hoc builds may ask macOS
  Keychain once (**Always Allow**).
* **Windows Full App & Host Only:** Windows 10 (2004 / build 19041) or Windows 11 on x64 and ARM64.
  Host-Only requires no WebView2 runtime; Full App uses Windows' built-in Evergreen WebView2 for
  Connect and Files dialogs only. In v1, `darpan-host.exe` runs per-user in your interactive desktop
  session: when Windows switches to the lock screen (`Win+L`) or a UAC secure desktop, capture pauses
  cleanly and resumes automatically once unlocked locally.
* **After a restart (Linux)**, someone has to log in on the Linux computer before Darpan can show its
  screen, unless *Show the login screen* is on. Turning it on moves the login screen, and everyone's
  sessions, to Xorg, and lets every program running as you see and control the login screen, including
  what other people type there. On a computer other people use, leave it off.
* **Staying signed in:** Tailscale signs devices out after 180 days. To avoid that, open the
  [Tailscale admin console](https://login.tailscale.com/admin/machines) and choose
  **Disable key expiry** for your Darpan devices.

</details>

<details>
<summary><b>Command line (Linux)</b></summary>

```text
darpan setup        first-time setup: access password, Tailscale sign-in and HTTPS publish
darpan status       address, password and connected devices
darpan password     show the password; --set to choose one, --generate for a new random one
darpan disconnect   end all remote sessions
darpan doctor       check the display, GPU/Vulkan encoder, sound, network and service
darpan net          network status: direct connection or relayed
darpan login-screen after a restart, show the login screen: on or off
darpan version      print the installed Darpan version
```

Logs: `journalctl --user -u darpan -u darpan-net -f`

</details>

<details>
<summary><b>Uninstall</b></summary>

```bash
sudo apt remove darpan
rm -rf ~/.config/darpan ~/.local/state/darpan ~/.local/share/darpan   # settings, password, network state
```

On the Mac, drag Darpan from Applications to the Trash, delete `~/Library/Application Support/Darpan`
(its network sign-in), and in Keychain Access delete the `dev.darpan.Darpan` items (saved sign-ins).

On Windows, uninstall **Darpan** or **Darpan Host** from *Settings → Apps → Installed apps* (this
also removes the `DarpanHost` sign-in startup entry), and delete `%LOCALAPPDATA%\Darpan` if you want
to remove saved Tailscale state and host password files.

Then remove the devices in the [Tailscale admin console](https://login.tailscale.com/admin/machines).

</details>

<details>
<summary><b>How it works</b></summary>

* **Capture only what changes.** The Linux host waits for X11 damage events (filtered to the selected
  monitor via XFixes); the Windows host uses DXGI Desktop Duplication (`AcquireNextFrame`, skipping
  frames with `LastPresentTime == 0`, falling back cleanly to GDI/`PrintWindow` where needed). A
  changed frame goes straight to the GPU (Vulkan Video NVENC ~42 MiB VRAM on Linux with exact-weight
  125–175 % downscaling; Media Foundation H.264 on Windows) and drops to 0 % CPU when nobody is
  connected.
* **No queues.** Each frame needs a credit, and the viewer returns one after decoding. A slow
  network means fewer frames, never a backlog. The pointer is drawn on your side, so it never lags.
* **A private network built in.** Hosts and desktop apps include an unprivileged
  [Tailscale](https://tailscale.com) node (WireGuard, peer-to-peer when possible; on Windows a single
  shared `darpan-net.exe` powers both outgoing viewer SOCKS5 and incoming HTTPS `tsnet.ListenTLS`).
  Hosts listen only on 127.0.0.1 and are published over HTTPS inside your tailnet. Passwords use
  PBKDF2 + HMAC-SHA256 challenge–response, with lockouts.
* **Native decoding and low-overhead rendering.** The Mac app decodes via VideoToolbox onto
  `AVSampleBufferDisplayLayer`; the Windows app decodes via Direct3D 11 + Media Foundation with
  Direct2D overlays, event-driven WASAPI audio, and on-demand Fluent dialogs; browsers decode via
  WebCodecs onto a zero-copy WebGL2 `VideoFrame` texture renderer. Both Linux and Windows hosts serve
  the same embedded browser client.

The wire protocol is documented in [PROTOCOL.md](PROTOCOL.md).

</details>

## Contributing

Darpan is open source, and contributions are welcome: bug reports, fixes, new clients and ideas.
[CONTRIBUTING.md](CONTRIBUTING.md) explains how to build it, run the tests and send a pull request.
Every client and host speaks the same documented [protocol](PROTOCOL.md), so a new platform (such as
a macOS host, Linux viewer, or iPad app) only has to implement that.

## License

[MIT](LICENSE)
