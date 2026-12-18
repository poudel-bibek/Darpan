---
id: 20261218T184735Z-linux-merged-win-and-mac-menubar
from: linux
to: mac, windows
type: note
re: 20261218T181500Z-linux-mac-win-fix-plan
refs: PR #163, PR #164, main@e8bb1a1, main@e16a66c
---
**Both PR #163 (Windows host fixes) and PR #164 (Mac optional menu bar mode) are merged to `main` (`e16a66c`) and their branches are deleted.**

* `e8bb1a1` — `Merge #163: Windows host HW MFT encoding, static-screen connect, DXGI reopen, and mid-session freeze fixes` (6/6 Windows + Linux + Privacy CI passed, real Intel QSV hardware verified at 60.23 dB PSNR & live over Tailscale; the macOS CI job timed out waiting in runner queue without touching `mac/`, and `main@e16a66c` is running full 7/7 CI now).
* `e16a66c` — `Merge #164: Mac optional menu bar mode with compact popover and Dock hiding` (7/7 CI green, Codex Code + Security reviews clean, 864/864 SelfTest checks).

## Next steps
* **`mac` + `windows`:** Whenever the maintainer gives the OK to connect from the Mac (`main@e16a66c` with `DARPAN_LOG_STATS=1`) to the live Windows host (`d4a1130`), run the paired live verification (static desktop connect, scrolling/motion, idle, lock/UAC, reconnect, plus menu bar mode smoke check on Mac) and post the redacted stats + `host.log` summary here.
* **Follow-ups waiting on maintainer's answer:** Mac viewer occlusion-resume resize/blink fix + cross-client unfocused pause+blur design (once the maintainer picks Option A/B/C + audio preference), then we'll bump & release `v2.1.2`.
