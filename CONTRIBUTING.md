# Contributing to Darpan

Thanks for helping. Darpan is a remote desktop that feels local, stays private, and costs nothing
while nobody is connected. Bug reports, fixes, platform improvements, and ideas are all welcome.

## Reporting a bug

Open an [issue](../../issues) with:

* what you did, what you expected, and what happened instead;
* your versions: Darpan (`darpan version` on Linux, *About Darpan* on macOS, `Darpan.exe --doctor` /
  `darpan-host.exe --doctor` on Windows), your OS, and the browser if using the web client;
* for problems on a Linux host, the host's log: `journalctl --user -u darpan -u darpan-net -n 200`.

Leave out passwords, addresses, and anything else private.

**Security problems:** please don't open an issue. Use
[Report a vulnerability](../../security/advisories/new), so it can be fixed before it's public.

## How the code is laid out

```text
mac/                macOS Full App & Host Only (Swift + bundled libtailscale):
                      Sources/DarpanCore     shared protocol, auth, input, audio, files, updater
                      Sources/DarpanHost     ScreenCaptureKit/VideoToolbox/CoreAudio/CGEvent host
                      Sources/Darpan         Full App (viewer + Share this Mac)
                      Sources/DarpanHostApp  lightweight menu-bar Host-Only app (Darpan Host.app)
                      Sources/SelfTest       protocol, VideoToolbox, Opus, and host/client E2E tests
                      tailscale/             libtailscale Go bridge (viewer dial + host ListenTLS)
windows/            Windows Full App & Host Only (Rust + Go):
                      crates/darpan-core     shared protocol, auth, input, audio jitter, files, updater
                      crates/darpan-win      native Win32/D3D11/MF/Direct2D/WASAPI viewer (Darpan.exe)
                      crates/darpan-host     native DXGI/MF/WASAPI/tray host daemon (darpan-host.exe)
                      tailnet/               pure-Go Tailscale sidecar (SOCKS5 + HTTPS ListenTLS)
                      ui/                    on-demand Windows 11 Fluent Mica Connect/Share & Files UI
                      packaging/             parameterized Inno Setup dual installer (Full & Host Only)
linux/              Linux Full App & Host Only (Python + C):
                      darpan/                host daemon, GTK 4 status/Connect/viewer (viewer*.py), CLI
                      native/                X11 capture and NVENC encoder (C, Vulkan Video + CUDA fallback)
                      web/                   browser client (plain JS, WebCodecs + WebGL2), served by all hosts
                      packaging/             dual .deb build (darpan + darpan-host), systemd, GPG APT index
                      tools/                 host, viewer, browser, APT, capture-exit, and PSNR tests
tools/              cross-platform mock protocol host (fake_host.py) for client tests
PROTOCOL.md         wire protocol: the contract every host and viewer implements
docs/               website; GitHub builds it on every push to main (Jekyll, nothing to run)
                      _releases/             release notes, one short file per version
scripts/            privacy check, website check, Ed25519 manifest scripts, and local release signing (sign-release.sh)
.github/workflows/  CI (ci.yml) and draft-first 3-OS × 2-mode release builds (release.yml)
```

## Building and testing

* **macOS Full App & Host Only:** see [mac/README.md](mac/README.md).
  `bash mac/build.sh --edition all` builds universal `Darpan-macOS-Full.dmg` and
  `Darpan-macOS-Host.dmg`; tests run with `swift run SelfTest` in `mac/`.
* **Windows Full App & Host Only:**
  * Core & host unit tests (Linux, macOS, Windows): `cargo test --manifest-path windows/Cargo.toml --workspace --locked`
  * Cross-target check from Linux: `cargo check --manifest-path windows/Cargo.toml --workspace --all-targets --target x86_64-pc-windows-msvc` (and `aarch64-pc-windows-msvc`)
  * Tailscale sidecar: `go test -race ./...` in `windows/tailnet/` (cross-build with `windows/tailnet/build.sh`)
  * Fluent Connect / Share & Files UI (headless Chromium): `node windows/ui/ui_test.mjs`
  * Full Windows builds, `--self-test`, and split installers + portable zips: `pwsh windows/build.ps1 -Edition all` on Windows (also verified on `windows-latest` and `windows-11-arm` in `.github/workflows/ci.yml`).
* **Linux Full App & Host Only:** see [linux/README.md](linux/README.md).
  `bash linux/packaging/build-deb.sh --edition all` builds both `Darpan-Linux-Full-amd64.deb`
  (`darpan`) and `Darpan-Linux-Host-amd64.deb` (`darpan-host`). Tests:
  `python3 linux/tools/test_host.py`, `python3 linux/tools/viewer_test.py`,
  `node linux/tools/webclient_test.mjs`, `python3 linux/tools/apt_test.py`,
  `python3 linux/tools/capture_exit_test.py`, and `python3 linux/tools/quality_test.py`. They start
  their own private Xvfb display and never touch your real desktop.
* **Cross-platform mock host & release signing:** `python3 tools/fake_host.py --self-check` and
  `bash scripts/sign-release.sh --self-test` (offline, ephemeral keys).
* **Browser client:** `linux/web/`, covered by `node linux/tools/webclient_test.mjs`.

## Release notes

Each version has one file, `docs/_releases/<version>.md`. Copy the newest one and change it. The
changelog, the version number, and the list of recent releases on the website all come from these files,
and CI fails if the app's version has none.

Write for someone who uses Darpan: what they can do now, or what no longer goes wrong. Leave out class
names, protocols, and test results. End a point with `*Mac*`, `*Windows*`, `*Linux*`, or `*Browser*` if it
concerns only that one.

The mountains on the website are drawn from open elevation data
([Terrain Tiles](https://registry.opendata.aws/terrain-tiles/), from SRTM and other public sources).

## Pull requests

* One change per pull request, with a test when it fixes a bug or adds behavior.
* Keep it simple and surgical. [AGENTS.md](AGENTS.md) has the four rules we work by, and they apply
  to people too.
* Changing what goes over the wire? Update [PROTOCOL.md](PROTOCOL.md) in the same pull request.
* Efficiency is a feature: nothing may run while nobody is connected, and a claim about speed or cost
  needs a measurement.
* Run `scripts/check-private-data.sh` before you commit. It catches e-mail addresses, IP addresses,
  home paths, and tailnet names. List your own private terms in `.private-denylist`, which is never
  committed.
* Every pull request gets an automated review and a maintainer's review.

## License

By contributing, you agree that your contribution is licensed under the [MIT License](LICENSE).
