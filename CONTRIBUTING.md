# Contributing to Darpan

Thanks for helping. Darpan is a remote desktop that feels local, stays private and costs nothing
while nobody is connected. Bug reports, fixes, new clients and ideas are all welcome.

## Reporting a bug

Open an [issue](../../issues) with:

* what you did, what you expected, and what happened instead;
* your versions: Darpan (`darpan version` on Linux, *About Darpan* on Mac, `Darpan.exe --doctor` /
  `darpan-host.exe --doctor` on Windows), your OS, and the browser if using the web client;
* for problems on a Linux host, the host's log: `journalctl --user -u darpan -u darpan-net -n 200`.

Leave out passwords, addresses and anything else private.

**Security problems:** please don't open an issue. Use
[Report a vulnerability](../../security/advisories/new), so it can be fixed before it's public.

## How the code is laid out

```text
linux/darpan/       Linux host: Python daemon (stdlib; PyGObject for status window & x264 fallback)
linux/native/       Linux capture and NVENC encoder (C, Vulkan Video + CUDA fallback)
linux/web/          browser client (plain JS, WebCodecs + WebGL2), served by Linux & Windows hosts
linux/packaging/    Debian .deb build, systemd units, and GPG APT index scripts
linux/tools/        host, browser, APT, capture-exit and PSNR quality tests
mac/                macOS app (Swift + bundled libtailscale + SelfTest)
windows/            Windows Full App & Host Only:
                      crates/darpan-core  shared protocol, auth, input, audio jitter, files, updater
                      crates/darpan-win   native Win32/D3D11/MF/Direct2D/WASAPI viewer (Darpan.exe)
                      crates/darpan-host  native DXGI/MF/WASAPI/tray host daemon (darpan-host.exe)
                      tailnet/            pure-Go Tailscale sidecar (SOCKS5 + HTTPS ListenTLS)
                      ui/                 on-demand Windows 11 Fluent Mica Connect/Share & Files UI
                      packaging/          parameterized Inno Setup dual installer (Full & Host Only)
tools/              cross-platform mock protocol host (fake_host.py) for client tests
PROTOCOL.md         wire protocol: the contract every host and client implements
docs/               GitHub Pages site (index.html, changelog.html, site.css) and SVG/WebP generators
scripts/            privacy check, Ed25519 manifest scripts, and local release signing (sign-release.sh)
.github/workflows/  CI (ci.yml) and draft-first multi-platform release builds (release.yml)
```

## Building and testing

* **Linux host:** see [linux/README.md](linux/README.md). `linux/packaging/build-deb.sh` builds the
  `.deb`. Tests: `python3 linux/tools/test_host.py`, `node linux/tools/webclient_test.mjs`,
  `python3 linux/tools/apt_test.py`, `python3 linux/tools/capture_exit_test.py`, and
  `python3 linux/tools/quality_test.py`. They start their own private Xvfb display and never touch
  your real desktop.
* **Mac app:** see [mac/README.md](mac/README.md). `mac/build.sh` builds universal `Darpan.app` and
  `Darpan.dmg`; tests run with `swift run SelfTest` in `mac/`.
* **Windows Full App & Host Only:**
  * Core & host unit tests (Linux, macOS, Windows): `cargo test --manifest-path windows/Cargo.toml --workspace`
  * Cross-target check from Linux: `cargo check --manifest-path windows/Cargo.toml --workspace --target x86_64-pc-windows-msvc` (and `aarch64-pc-windows-msvc`)
  * Tailscale sidecar: `go test -race ./...` in `windows/tailnet/` (cross-build with `windows/tailnet/build.sh`)
  * Fluent Connect / Share & Files UI (headless Chromium): `node windows/ui/ui_test.mjs`
  * Cross-platform mock host: `python3 tools/fake_host.py --self-check`
  * Full Windows builds, `--self-test`, and split Full/Host installers + portable zips: `pwsh windows/build.ps1 -Edition all` on Windows (also verified on `windows-latest` and `windows-11-arm` in `.github/workflows/ci.yml`).
* **Release signing self-test (offline, ephemeral keys):** `bash scripts/sign-release.sh --self-test`.
* **Browser client:** `linux/web/`, covered by `node linux/tools/webclient_test.mjs`.

## Pull requests

* One change per pull request, with a test when it fixes a bug or adds behavior.
* Keep it simple and surgical. [AGENTS.md](AGENTS.md) has the four rules we work by, and they apply
  to people too.
* Changing what goes over the wire? Update [PROTOCOL.md](PROTOCOL.md) in the same pull request.
* Efficiency is a feature: nothing may run while nobody is connected, and a claim about speed or cost
  needs a measurement.
* Run `scripts/check-private-data.sh` before you commit. It catches e-mail addresses, IP addresses,
  home paths and tailnet names. List your own private terms in `.private-denylist`, which is never
  committed.
* Every pull request gets an automated review and a maintainer's review.

## License

By contributing, you agree that your contribution is licensed under the [MIT License](LICENSE).
