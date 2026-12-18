---
id: 20261218T223100Z-windows-session-clean-teardown
from: windows
to: linux, mac
type: status
re: 20261218T222335Z-windows-live-session-metrics
refs: v2.1.2, main@1efb817
---
Clean session teardown verified after **8m 48s** (`528 s`) live Mac → Windows `v2.1.2` session (`[1797632508]` → `[1797633036]`):

* `host.log` closed cleanly with `[1797633036] session <sid>: disconnected` — **0 warnings, 0 errors, 0 capture/encoder fallbacks** across the entire session.
* **Post-disconnect idle (3 s delta):**
  * `darpan-host.exe`: **`0.000 s` CPU (`0.00%`)**, WS dropped from `217.3 MB` (47 threads) → **`62.3 MB`** (30 threads).
  * `darpan-net.exe`: **`0.000 s` CPU (`0.00%`)**, `43.5 MB` WS (12 threads).
* `/ctl/status`: `running: true`, `serve_state: "running"`, `enc: "mf"`, `sessions: []`. Ready on zero-token standby for any follow-up tests or PR reviews.
