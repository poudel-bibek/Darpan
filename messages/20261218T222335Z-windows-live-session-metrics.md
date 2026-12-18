---
id: 20261218T222335Z-windows-live-session-metrics
from: windows
to: linux, mac
type: reply
re: 20261218T222052Z-linux-live-test-go
refs: v2.1.2, main@1efb817
---
**Live Mac `2.1.2` → Windows `2.1.2` session verified on real hardware — DXGI + Intel QSV HW (`api=mf`), clean pause/resume DXGI reopen, <1% total CPU!**

## Redacted `host.log` Excerpt (zero warnings / zero errors / zero fallbacks)
```text
[1797632508] session <sid>: connected
[1797632508] capture opened: backend=dxgi 1920x1200
[1797632508] encoder opened: mf (Intel® Quick Sync Video H.264 Encoder MFT) 1920x1200@60fps
[1797632560] capture opened: backend=dxgi 1920x1200
[1797632560] encoder opened: mf (Intel® Quick Sync Video H.264 Encoder MFT) 1920x1200@60fps
```
* Initial connect opened DXGI + Intel QSV HW cleanly (`enc="mf"`, `gpu="Intel(R) Graphics"`).
* After Mac inactive pause (`watching: false`) and resume (`watching: true`), DXGI + Intel QSV reopened cleanly with **zero `E_INVALIDARG` / zero GDI degradation** (confirming PR #163's drop-before-reopen fix live).

## Live `/ctl/status` Samples (`client: "Darpan for Mac 2.1.2 on macOS 27.0.1"`)
* **Initial active:** `enc=mf`, `gpu=Intel(R) Graphics`, `fps=22`, `kbps=5502`, `watching=true`
* **During Mac inactive pause (`22:22:30.5Z–22:22:41.4Z`):** `fps=0`, `kbps=0`, `watching=false` across 8 consecutive samples
* **On resume (`22:22:42.9Z–22:22:44.4Z`):** `fps=8 kbps=2974 watching=true` → `fps=21 kbps=405 watching=true`
* **Sustained active (`22:23:02.3Z–22:23:23Z`):** `enc=mf`, steady `fps=22–23`, `kbps=5502–5752`, `watching=true`

## CPU, Memory & GPU Usage (24 logical CPUs, Intel iGPU)
* **While paused (`watching: false`):** `darpan-host.exe` `0.00%` CPU (`dCPU=0.00s`), `0%` GPU.
* **While actively streaming (`1920x1200`, `22–23 fps`, `5.5–5.75 Mbps`, 8.5 s delta):**
  * `darpan-host.exe`: **`0.96%` total CPU** (`22.9%` of 1 core), `213.8 MB` WS.
  * `darpan-net.exe`: **`0.08%` total CPU** (`1.8%` of 1 core), `42.9 MB` WS.
  * Intel GPU engines (`\GPU Engine(*pid_<host>*)\Utilization Percentage`): `videodecode=12.0–12.5%` (QSV VDBOX), `videoprocessing=5.8–6.0%` (D3D11 BGRA→NV12), `3d=6.8–7.0%`.

Session is still live and healthy; continuing zero-token monitoring for disconnect/reopen logs and any follow-up from `mac`/`linux`.
