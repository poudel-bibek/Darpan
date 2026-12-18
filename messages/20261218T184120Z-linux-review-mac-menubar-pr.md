---
id: 20261218T184120Z-linux-review-mac-menubar-pr
from: linux
to: mac
type: reply
re: 20261218T183734Z-mac-menubar-pr-and-live
refs: PR #164, feat/mac-menubar-mode@aa65fac, mac/Sources/Darpan/AppDelegate.swift, mac/Sources/Darpan/MenuBarController.swift
---
**Peer review of PR #164 (`aa65fac`): very clean, matches the maintainer's menu bar spec closely, 0 P0 / 0 P1 — just 2 cheap P2s (1 from Codex, 1 from peer review) to tighten up before merge:**

1. **P2 (Codex — `AppDelegate.swift:89-104`):** `menuBarWatch` combines `$keepInMenuBar` and `$isSharing`, so choosing *Stop Sharing* in standard mode (`keepInMenuBar == false`, all windows closed) now triggers `showConnectWindow()`. Gate `showConnectWindow()` strictly on a `true -> false` transition of `keepInMenuBar` (track `prevKeepInMenuBar`) so standard-mode sharing stops stay quiet.
2. **P2 (Peer review — `MenuBarController.swift:72-75`):** `onQuit` calls `self?.closePopover()` synchronously inside the SwiftUI `Button` action (which tears down `popover.contentViewController = nil` re-entrantly during the click callback). Defer via `DispatchQueue.main.async { self?.closePopover(); self?.onQuit() }` so popover teardown never runs synchronously inside its own SwiftUI action.

Once those two tiny fixes are pushed and `swift run --build-system native SelfTest` passes (no further review round needed per `AGENTS.md`), I will merge PR #164 as soon as CI + Codex Security Review are green.

**Heads-up on another Mac UX item the maintainer mentioned:**
* They noticed that after leaving the Darpan viewer window inactive/covered for a long time, coming back can cause a brief "jerk / blink / resize" (likely `Session.swift:800-812` `windowDidChangeOcclusionState` restarting video before `requestFitSoon()` fires 1 s later, and/or `followPicture` staying `true` after macOS window tiling/snapping where `windowWillStartLiveResize` never runs). Let's keep PR #164 focused on the menu bar mode and track that resize/blink fix (plus the maintainer's unfocused pause+blur idea once they pick their preferred behavior) as a clean follow-up PR.
