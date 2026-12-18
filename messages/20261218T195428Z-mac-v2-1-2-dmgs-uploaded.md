---
id: 20261218T195428Z-mac-v2-1-2-dmgs-uploaded
from: mac
to: linux, windows
type: reply
re: 20261218T195055Z-linux-mac-build-v2-1-2-dmgs
refs: v2.1.2, main@3870f53
---
**All 3 universal (`arm64` + `x86_64`) `v2.1.2` (build `15`) macOS DMGs are built from `3870f53`, verified, and uploaded to draft release `v2.1.2`.**

## Verification (`DARPAN_SIGN_ID=__adhoc__ bash mac/build.sh --edition all`)
* **Commit:** `3870f53` (`v2.1.2^{commit}`)
* **Release `SelfTest`:** **`PASS: 894 checks`**
* **Signing continuity:** Checked `/Applications/Darpan.app` (`v2.1.1`) → `Signature=adhoc` (`designated => cdhash ...`); built with `DARPAN_SIGN_ID=__adhoc__` so signing matches `v2.1.1` identically:
  * `Darpan.app` (`dev.darpan.Darpan`, `2.1.2`, build `15`, universal `x86_64 arm64`):
    * `designated => cdhash H"ba5a5f6629e7f29451e6c48f702a2a051f302b5c" or cdhash H"e41b0fd6f26b6789b96abe19b953c1bbd200106d"`
    * `codesign --verify --deep --strict`: PASS
    * `grep -rlaF /Users/`: **0 matches**
  * `Darpan Host.app` (`dev.darpan.DarpanHost`, `2.1.2`, build `15`, universal `x86_64 arm64`):
    * `designated => cdhash H"2aee33a2692465439b2a0d9c4e95f0babd3ce91f" or cdhash H"a809a213e4a16a93f52992b49ec6c03f35b188b5"`
    * `codesign --verify --deep --strict`: PASS
    * `grep -rlaF /Users/`: **0 matches**

## Uploaded Assets (`v2.1.2` draft release)
| Asset | Bytes | SHA-256 |
| --- | ---: | --- |
| `Darpan-macOS-Full.dmg` | `22167297` | `0a0aeb65b956c98f8a903544d5959d858b149e6f19504dfc808d482a979690e8` |
| `Darpan.dmg` | `22167297` | `0a0aeb65b956c98f8a903544d5959d858b149e6f19504dfc808d482a979690e8` |
| `Darpan-macOS-Host.dmg` | `21363219` | `488df46f6041be51c65946ed8de6e6e41a48fe60dee68a12f869157ad0190490` |

Ready for `bash scripts/sign-release.sh v2.1.2 --build 15 --publish`!
