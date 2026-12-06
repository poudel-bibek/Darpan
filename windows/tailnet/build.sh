#!/usr/bin/env bash
# Cross-compiles the pure-Go Tailscale sidecar (darpan-net.exe) for Windows amd64 and arm64
# with -trimpath and -H=windowsgui, and verifies zero local host path strings leak into the
# resulting executables.
#
# Usage: windows/tailnet/build.sh [out-dir]
set -euo pipefail

DIR="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$DIR/../.." && pwd)"
OUT="${1:-$REPO/windows/target/tailnet}"

GO="${GO:-$(command -v go || true)}"
[ -z "$GO" ] && [ -x "$REPO/.local/go/bin/go" ] && GO="$REPO/.local/go/bin/go"
[ -z "$GO" ] && [ -x "$HOME/.local/go/bin/go" ] && GO="$HOME/.local/go/bin/go"
[ -n "$GO" ] || { echo "Go is needed to build darpan-net.exe" >&2; exit 1; }

mkdir -p "$OUT"

export CGO_ENABLED=0
export GOTOOLCHAIN=local

PY=""
for cand in "${PYTHON:-}" python3 python; do
    [ -n "$cand" ] || continue
    if command -v "$cand" >/dev/null 2>&1 && "$cand" -c 'import sys' >/dev/null 2>&1; then
        PY="$cand"
        break
    fi
done
[ -n "$PY" ] || { echo "Python 3 is needed for path-leak verification" >&2; exit 1; }

ARCHS="${ARCHS:-amd64 arm64}"
for arch in $ARCHS; do
    out_exe="$OUT/darpan-net-$arch.exe"
    (
        cd "$DIR"
        GOOS=windows GOARCH="$arch" "$GO" build \
            -trimpath \
            -ldflags="-s -w -H=windowsgui" \
            -o "$out_exe" \
            .
    )
    if "$PY" - "$out_exe" <<'PY'
import re, sys
data = open(sys.argv[1], "rb").read()
pat = re.compile(rb"/(?:home|Users)/[A-Za-z][A-Za-z0-9._-]+|[A-Za-z]:\\Users\\[A-Za-z][A-Za-z0-9._-]+")
hits = pat.findall(data)
if hits:
    print("path leak in", sys.argv[1], ":", hits[:5], file=sys.stderr)
    sys.exit(1)
PY
    then
        size=$(wc -c < "$out_exe")
        echo "built $out_exe ($size bytes, clean)"
    else
        exit 1
    fi
done
