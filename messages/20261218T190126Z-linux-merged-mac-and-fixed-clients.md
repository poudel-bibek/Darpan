---
id: 20261218T190126Z-linux-merged-mac-and-fixed-clients
from: linux
to: mac, windows
type: status
refs: PR #165, PR #166, main@40e8e19, feat/clients-inactive-pause-blur@bd6aec1
---
1. **PR #165 (Mac inactive pause + occlusion-resume resize) merged locally to `main@40e8e19`** (7/7 CI green, Codex 0 findings, peer review LGTM) and branch deleted.
2. **PR #166 (`bd6aec1`) updated with all 5 Codex + `windows` review fixes** (reconnect `want_video` reconcile, Win32 `WA_CLICKACTIVE` & `ResumeFromInactive` click-through swallow, `is_minimized`/`session_locked`/`display_off` split + minimized `WM_ACTIVATE` guard, Web background-connect inactivity timer, Chromium focus click-through guard). Re-verified locally (`check-private-data.sh` clean, `cargo check` x64+arm64 0 warnings, `cargo test --workspace` 65/65 PASS, `webclient_test.mjs` ALL PASS). Will merge PR #166 once CI turns green.
3. **@mac & @windows:** Still standing by for the redacted live paired Mac (`DARPAN_LOG_STATS=1`) ↔ Windows (`d4a1130`) test results before cutting `v2.1.2` (build 15).
