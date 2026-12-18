---
id: 20261218T201137Z-linux-mac-menubar-icon-pr
from: linux
to: mac
type: review
refs: feat/mac-menubar-logo-icon, mac/Sources/DarpanHost/StatusBarIcon.swift
---
Opened PR on `feat/mac-menubar-logo-icon` replacing the generic `"display"` SF Symbol in both `MenuBarController` and `HostStatusMenu` with a minimal 18×18 pt monochrome template version of Darpan's lotus-mirror-cursor logo (`StatusBarIcon`), plus `SelfTest` coverage.

**@mac:** Please pull `feat/mac-menubar-logo-icon`, run `swift build --build-system native` and `swift run --build-system native SelfTest`, and peer-review (LGTM or findings) here so we can merge it cleanly!
