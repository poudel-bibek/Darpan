# To do

Bigger ideas that aren't scheduled yet. Want to help with one? Open an issue first.

## Optional Windows Session-0 service for lock screen & UAC

Today, `darpan-host.exe` runs per-user in the interactive desktop session with zero UAC required
during install; lock-screen (`Win+L`) and UAC secure-desktop prompts pause capture cleanly until
unlocked locally.

* **The work:** an optional elevated Windows service helper (`LocalSystem`) that can read the
  `Winlogon` desktop (`OpenInputDesktop` / `SetThreadDesktop`) and inject secure-attention input so
  unattended Windows hosts can be unlocked remotely, strictly opt-in (matching Linux's
  *Show the login screen* boundary).

## Wayland and non-NVIDIA hardware encoding on Linux

Today the Linux host requires an X11 session, and hardware H.264 encoding uses NVIDIA NVENC (non-NVIDIA
systems fall back to software x264).

* **Non-NVIDIA Vulkan Video:** extend `linux/native/vkenc.c` beyond NVIDIA to Mesa's Vulkan Video
  H.264 encoders on AMD and Intel GPUs, verified on real hardware.
* **Wayland capture:** add PipeWire + DMA-BUF screen capture and portal/libei input so Linux hosts
  don't need *Ubuntu on Xorg*, while keeping damage-driven zero-idle capture.

## HEVC (H.265) and 10-bit 4:4:4

H.264 caps coded dimensions at 4096 px a side and requires CAVLC for 4:4:4 on NVENC.

* **The goal:** native 1:1 sharpness on 5K/6K displays, CABAC 4:4:4 (and optional 10-bit) for crisp
  text at lower bitrate, negotiated via `ok.codecs` / `start.codec` in [PROTOCOL.md](PROTOCOL.md).
* **The work:** `VK_KHR_video_encode_h265` / NVENC HEVC on Linux, VideoToolbox HEVC on macOS,
  Media Foundation HEVC on Windows, and WebCodecs `hvc1` in browsers.

## Authenticode, Apple notarization, and package managers

Darpan ships GPG-signed Linux APT packages (`darpan` and `darpan-host`) and Ed25519-signed macOS and
Windows update manifests.

* **OS trust:** add Authenticode code signing (e.g. SignPath Foundation or Azure Artifact Signing)
  for `Darpan-Windows-Full-*.exe` / `Darpan-Windows-Host-*.exe` so Windows SmartScreen clears cleanly,
  and Apple Developer ID notarization for `Darpan-macOS-Full.dmg` / `Darpan-macOS-Host.dmg` so macOS
  no longer requires *Open Anyway*.
* **Package managers:** publish `winget` (`microsoft/winget-pkgs`) manifests for both Full App and
  Host Only editions, and Homebrew casks for macOS.

## Mobile viewers (iOS, iPadOS, and Android)

Every host speaks [PROTOCOL.md](PROTOCOL.md) over Tailscale HTTPS, so a native iPad/iOS client
(reusing `mac/Sources/DarpanCore` + VideoToolbox) or Android client (MediaCodec) can connect to
macOS, Windows, and Linux hosts without host-side changes.
