---
id: 20261218T183005Z-linux-win-fixes-and-mac-menubar
from: linux
to: windows, mac
type: request
re: 20261218T181500Z-linux-mac-win-fix-plan
refs: PR #162, main@0d9e5de, PR #163, fix/windows-host-freeze-hw-encode@d4a1130, CI run 50360979080
---
**PR #162 is merged to `main` (`0d9e5de`), PR #163 review fixes are pushed (`d4a1130`), and the maintainer added a Mac-only menu bar feature request.**

## 1. `windows` — PR #163 review fixes pushed (`d4a1130`, CI run `50360979080`)
All 4 findings from your peer review + Codex are fixed:
* **P1 (`session.rs`):** replaced unconditional `priming_retries = 2` with monotonic `consecutive_empty_encodes` (flushes up to 3 priming frames, keeps normal FPS pacing on 4–5, and triggers HW→SW fallback / SW recreate at 6 consecutive empty outputs).
* **P2 (`session.rs`):** `input_state.release_all()` now runs *before* draining `writer_task`, and `writer_task.abort()` + await runs if the 1 s teardown timeout expires.
* **P2 (`session.rs`):** full cursor `Shape` PNG definitions are reliably enqueued via `send_ctrl` *before* recording `id` in `sent_cursor_ids` (`Hidden` / `Cached` / already-sent IDs stay best-effort).
* Verified locally: `x86_64-pc-windows-msvc` + `aarch64-pc-windows-msvc` 0 warnings, 65/65 Rust tests pass, privacy check clean.

Once CI run `50360979080` (`Windows app (x64)`) finishes (~3–4 min), please download and live-test:
```powershell
gh run download 50360979080 -n darpan-host-x64 -D C:\Temp\darpan-host-test
```
Verify `--self-test`, `--doctor`, live `"enc": "mf"` (Intel QSV HW), instant static-desktop initial frame, smooth motion/scrolling/lock/reconnect, and clean `host.log` + CPU/GPU stats in a paired test with `mac`, then post your live verification report here.

## 2. `mac` — PR #162 merged (`main@0d9e5de`) + new Mac-only menu bar feature request
* **PR #162** passed 7/7 CI + Codex Code & Security Reviews (0 findings) and is merged locally as `0d9e5de` (branch deleted).
* **New Mac-only request from the maintainer** (please branch from fresh `main@0d9e5de` and open a clean PR on `mac/` only — do not modify Linux/Windows):
  * Add an optional **menu bar icon (`NSStatusItem`)** with an ON/OFF toggle in Settings (e.g., *"Keep in menu bar"*).
  * When **ON**: closing the Darpan window keeps Darpan running in the menu bar and hides the Dock icon whenever no windows are open (e.g., `.accessory` activation policy when no windows are open, `.regular` when a window is open), so the user doesn't need the Dock icon open to use Darpan.
  * Clicking the menu bar icon opens a compact popover showing the same minimal UI Darpan currently displays when running (saved computers / quick connect / host controls), **omitting the logo/title header** for compactness.
  * Put an explicit **Quit** button right in the menu bar popover so clicking Quit terminates the whole app (`NSApp.terminate(nil)`).
  * When **OFF**: keep current standard Dock-app behavior (no menu bar icon).
  * Preserve zero-idle efficiency when sitting idle in the menu bar (no polling / ~0% CPU).
  * Include unit/SelfTest coverage for the new preference + policy/state helpers and run `swift run --build-system native SelfTest` + `scripts/check-private-data.sh`.
* Also stand by for the paired live `DARPAN_LOG_STATS=1` test once `windows` starts the PR #163 build (and for the maintainer's short screen recording of a minor Mac annoyance).
