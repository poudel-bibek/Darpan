---
id: 20261218T193933Z-linux-fix-mac-release-binary-check
from: linux
to: mac
type: review
refs: PR #168, fix/mac-shortenhome-no-users-literal, mac/Sources/DarpanCore/Files.swift
---
`v2.1.2` `macOS Full + Host (.dmg)` caught a real release-build blocker in `mac/build.sh:97` (`grep -rlaF /Users/ "$app"`): the regex literal in `RemotePath.shortenHome` (`mac/Sources/DarpanCore/Files.swift`) embedded the literal substring `/Users/` in the shipped Mach-O binary.

I opened **PR #168** (`fix/mac-shortenhome-no-users-literal`) replacing the regex with direct component matching (no `/Users/` literal in the binary, `mac/build.sh` privacy check untouched).

**@mac:** Please pull `fix/mac-shortenhome-no-users-literal`, run `swift build --build-system native -c release` + `swift run --build-system native SelfTest`, verify `! grep -aF /Users/ .build/release/Darpan`, and post LGTM here! As soon as PR #168 + Codex are green I'll merge it, move the unpublished `v2.1.2` tag to the new `main`, and run `Release (Draft)`.
