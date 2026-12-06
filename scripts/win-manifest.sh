#!/usr/bin/env bash
# The Windows app's update manifest for a release: darpan-win.json, and darpan-win.json.sig with an
# Ed25519 signature over its exact bytes (base64). The app verifies it with its built-in public key
# before it parses anything. Upload both next to Darpan-Setup.exe.
# Usage: scripts/win-manifest.sh <Darpan-Setup.exe> <version> <build> <out-dir> [min-windows]
set -euo pipefail
installer=$1 version=$2 build=$3 out=$4 min_windows=${5:-10.0.19041}
[[ -f $installer ]] || { echo "installer not found: $installer" >&2; exit 1; }
key=${DARPAN_MANIFEST_KEY:-$HOME/.config/darpan-release/win-manifest-ed25519.pem}
repo=${DARPAN_REPO:-$(git remote get-url origin | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##')}
[[ $repo =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "can't tell the GitHub repository (set DARPAN_REPO=owner/name)" >&2; exit 1; }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $build =~ ^[0-9]+$ ]] || { echo "version like 1.5.0, build a number" >&2; exit 1; }
[[ $min_windows =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] || { echo "min_windows like 10.0.19041" >&2; exit 1; }
filename=$(basename "$installer")
[[ $filename =~ ^[A-Za-z0-9_.-]+$ ]] || { echo "unexpected installer filename: $filename" >&2; exit 1; }
sha=$(sha256sum "$installer" | cut -d' ' -f1)
mkdir -p "$out"
printf '{"version":"%s","build":"%s","url":"https://github.com/%s/releases/download/v%s/%s","sha256":"%s","min_windows":"%s"}\n' \
    "$version" "$build" "$repo" "$version" "$filename" "$sha" "$min_windows" > "$out/darpan-win.json"
openssl pkeyutl -sign -inkey "$key" -rawin -in "$out/darpan-win.json" | base64 -w0 > "$out/darpan-win.json.sig"
openssl pkeyutl -verify -pubin -inkey <(openssl pkey -in "$key" -pubout) -rawin -in "$out/darpan-win.json" \
    -sigfile <(base64 -d "$out/darpan-win.json.sig") >/dev/null
echo "wrote $out/darpan-win.json and darpan-win.json.sig"
