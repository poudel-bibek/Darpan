#!/usr/bin/env bash
# Generates and Ed25519-signs a macOS release update manifest:
#   - Full App  (--edition full): darpan-mac.json + darpan-mac.json.sig
#       Accepts Darpan.dmg or Darpan-macOS-Full.dmg.
#   - Host Only (--edition host): darpan-mac-host.json + darpan-mac-host.json.sig
#       Accepts Darpan-macOS-Host.dmg.
#
# Usage:
#   scripts/mac-manifest.sh [--edition full|host] <dmg-path> <version> <build> <out-dir>
set -euo pipefail

edition=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --edition)
            [[ $# -ge 2 ]] || { echo "missing value for --edition" >&2; exit 2; }
            edition="$2"; shift 2 ;;
        --edition=*)
            edition="${1#--edition=}"; shift ;;
        --)
            shift; break ;;
        -*)
            echo "unknown option: $1" >&2; exit 2 ;;
        *)
            break ;;
    esac
done

[[ $# -eq 4 ]] || { echo "usage: scripts/mac-manifest.sh [--edition full|host] <dmg> <version> <build> <out-dir>" >&2; exit 2; }
dmg=$1 version=$2 build=$3 out=$4
[[ -f "$dmg" ]] || { echo "DMG not found: $dmg" >&2; exit 1; }

asset=$(basename "$dmg")
if [[ -z "$edition" ]]; then
    case "$asset" in
        Darpan-macOS-Host.dmg) edition="host" ;;
        Darpan-macOS-Full.dmg|Darpan.dmg) edition="full" ;;
        *) echo "cannot infer edition from DMG name '$asset' (expected Darpan.dmg, Darpan-macOS-Full.dmg, or Darpan-macOS-Host.dmg)" >&2; exit 1 ;;
    esac
fi

case "$edition" in
    full)
        case "$asset" in
            Darpan.dmg|Darpan-macOS-Full.dmg) ;;
            *) echo "--edition full requires Darpan.dmg or Darpan-macOS-Full.dmg (got '$asset')" >&2; exit 1 ;;
        esac
        manifest_name="darpan-mac.json"
        ;;
    host)
        [[ "$asset" == "Darpan-macOS-Host.dmg" ]] || { echo "--edition host requires Darpan-macOS-Host.dmg (got '$asset')" >&2; exit 1; }
        manifest_name="darpan-mac-host.json"
        ;;
    *)
        echo "invalid --edition '$edition' (expected full or host)" >&2; exit 2 ;;
esac

key=${DARPAN_MANIFEST_KEY:-$HOME/.config/darpan-release/mac-manifest-ed25519.pem}
repo=${DARPAN_REPO:-$(git remote get-url origin | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##')}
[[ $repo =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "can't tell the GitHub repository (set DARPAN_REPO=owner/name)" >&2; exit 1; }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $build =~ ^[0-9]+$ ]] || { echo "version like 2.1.0, build a number" >&2; exit 1; }

if command -v sha256sum >/dev/null 2>&1; then
    sha=$(sha256sum "$dmg" | awk '{print $1}')
else
    sha=$(shasum -a 256 "$dmg" | awk '{print $1}')
fi

mkdir -p "$out"
manifest_path="$out/$manifest_name"
sig_path="$out/$manifest_name.sig"

printf '{"version":"%s","build":"%s","url":"https://github.com/%s/releases/download/v%s/%s","sha256":"%s","min_macos":"14.0"}\n' \
    "$version" "$build" "$repo" "$version" "$asset" "$sha" > "$manifest_path"
openssl pkeyutl -sign -inkey "$key" -rawin -in "$manifest_path" | base64 | tr -d '\r\n' > "$sig_path"
openssl pkeyutl -verify -pubin -inkey <(openssl pkey -in "$key" -pubout) -rawin -in "$manifest_path" \
    -sigfile <(openssl base64 -d -A -in "$sig_path") >/dev/null
echo "wrote $manifest_path and $sig_path"
