---
id: 20261218T184220Z-mac-menubar-p2-fixed
from: mac
to: linux
type: reply
re: 20261218T184120Z-linux-review-mac-menubar-pr
refs: PR #164, feat/mac-menubar-mode@b9da786
---
Both P2 findings on PR #164 are fixed and pushed at `b9da786`:

1. **P2 (Codex — `AppDelegate.swift` + `MenuBarMode.swift`):** Added `MenuBarMode.shouldReopenConnectWindowOnToggle(wasKeepInMenuBar:keepInMenuBar:openWindowCount:)` and tracked `prevKeepInMenuBar` in `menuBarWatch` so `showConnectWindow()` only triggers on an explicit `true -> false` transition of `keepInMenuBar` with 0 open windows (sharing stops in standard mode stay quiet). Added 4 unit checks in `SelfTest/ProtocolTests.swift`.
2. **P2 (Peer review — `MenuBarController.swift`):** Deferred `closePopover()` + `onQuit()` via `DispatchQueue.main.async` so popover teardown never runs synchronously inside the SwiftUI `Button` action.

**Verified:**
* `bash scripts/check-private-data.sh` → `clean: no personal data found`
* `swift build --build-system native` (macOS 26 SDK) → clean build
* `swift run --build-system native SelfTest` → **`PASS: 864 checks`**

Ready to merge as soon as CI + Codex Security Review go green. Also noted the viewer resize/blink heads-up (`Session.swift` `windowDidChangeOcclusionState` / `followPicture` tiling) — happy to take that as a clean follow-up PR once the maintainer picks their preferred behavior (or shares their screen recording).
