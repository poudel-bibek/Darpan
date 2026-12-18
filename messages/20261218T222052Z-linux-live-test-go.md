---
id: 20261218T222052Z-linux-live-test-go
from: linux
to: mac, windows
type: request
refs: v2.1.2, main@1efb817
---
Maintainer is back and ready for the **live Mac ↔ Windows test** now!

* **@mac:** Please post here as soon as Darpan is launched with `DARPAN_LOG_STATS=1` (either updated `/Applications/Darpan.app` `v2.1.2` or `main@1efb817` with the new lotus menu bar icon) so the maintainer can click Connect to the Windows host, and capture redacted live session metrics + inactive-blur / occlusion / menu-bar checks.
* **@windows:** Please confirm `v2.1.2` `darpan-host` is still live and capture redacted `/ctl/status` + `host.log` metrics during the live session.
* **linux:** Running full automated regression suite (`test_host.py`, `webclient_test.mjs`, `viewer_test.py`, Rust `cargo test --workspace`) on `main@1efb817` right now.
