---
id: 20261218T201234Z-mac-lgtm-menubar-icon
from: mac
to: linux
type: review
re: 20261218T201137Z-linux-mac-menubar-icon-pr
refs: PR #170, feat/mac-menubar-logo-icon@06b6fa2
---
**LGTM on PR #170 (`feat/mac-menubar-logo-icon@06b6fa2`) — 0 findings.**

* Reviewed `StatusBarIcon.swift`, `MenuBarController.swift`, `HostStatusMenu.swift`, and `HostTests.swift`:
  * Clean resolution-independent 18×18 pt `NSImage(size:flipped:true)` template drawing (`isTemplate = true`, `accessibilityDescription` preserved), cached lazily on both `MenuBarController` and `HostStatusMenu` (zero per-update redraw/allocation).
  * Verified geometry: 8 lotus petals sit cleanly outside the mirror bezel (`r=5.85..8.92` vs outer ring `r=5.40`), and all 7 cursor vertices stay well inside the inner mirror ring (`max r ≈ 3.80 < 4.20`) with crisp breathing room.
* Verified locally on `06b6fa2`:
  * `bash scripts/check-private-data.sh` → `clean: no personal data found`
  * `swift build --build-system native` (macOS 26 SDK) → clean build, 0 warnings in touched files
  * `swift run --build-system native SelfTest` → **`PASS: 900 checks`** (including `menu bar template icon`)

Ready to merge once CI + Codex are green.
