#!/usr/bin/env bash
# Per-target Windows update manifest & Ed25519 signature over its exact bytes (base64).
# The Windows app verifies the signature with its built-in public key before parsing JSON.
#
# Output filenames:
#   edition=full -> darpan-win-<arch>.json        + darpan-win-<arch>.json.sig
#   edition=host -> darpan-host-win-<arch>.json   + darpan-host-win-<arch>.json.sig
#
# Usage:
#   scripts/win-manifest.sh <installer> <version> <build> <out-dir> [edition] [arch] [min-windows]
# Examples:
#   scripts/win-manifest.sh dist/Darpan-Windows-Full-x64.exe 2.1.0 13 dist
#   scripts/win-manifest.sh dist/Darpan-Windows-Host-arm64.exe 2.1.0 13 dist host arm64
set -euo pipefail
if [[ $# -lt 4 || $# -gt 7 ]]; then
    echo "usage: $0 <installer> <version> <build> <out-dir> [edition:full|host] [arch:x64|arm64] [min-windows]" >&2
    exit 1
fi
installer=$1 version=$2 build=$3 out=$4
arg5=${5:-} arg6=${6:-} arg7=${7:-}

[[ -f $installer ]] || { echo "installer not found: $installer" >&2; exit 1; }
filename=$(basename "$installer")
[[ $filename =~ ^[A-Za-z0-9_.-]+$ ]] || { echo "unexpected installer filename: $filename" >&2; exit 1; }

edition=""
arch=""
min_windows="10.0.19041"
if [[ -n $arg5 ]]; then
    if [[ $arg5 == "full" || $arg5 == "host" ]]; then
        edition=$arg5
        arch=$arg6
        [[ -n $arg7 ]] && min_windows=$arg7
    elif [[ $arg5 =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ && -z $arg6 && -z $arg7 ]]; then
        min_windows=$arg5
    else
        echo "edition must be 'full' or 'host' (got: $arg5)" >&2
        exit 1
    fi
fi

# Infer edition/arch from standard asset filename when omitted (supports intuitive v2.1+ and legacy v2.0 names)
if [[ -z $edition ]]; then
    if [[ $filename == Darpan-Windows-Host-* || $filename == Darpan-Host-* ]]; then
        edition="host"
    elif [[ $filename == Darpan-Windows-Full-* || $filename == Darpan-Setup-* || $filename == Darpan-win-* ]]; then
        edition="full"
    else
        echo "can't infer edition from '$filename' (pass full or host)" >&2
        exit 1
    fi
fi
if [[ -z $arch ]]; then
    case "$filename" in
        *-arm64.*) arch="arm64" ;;
        *-x64.*)   arch="x64" ;;
        *) echo "can't infer arch from '$filename' (pass x64 or arm64)" >&2; exit 1 ;;
    esac
fi

[[ $edition == "full" || $edition == "host" ]] || { echo "edition must be 'full' or 'host'" >&2; exit 1; }
[[ $arch == "x64" || $arch == "arm64" ]] || { echo "arch must be 'x64' or 'arm64'" >&2; exit 1; }
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $build =~ ^[0-9]+$ ]] || { echo "version like 2.1.0, build a number" >&2; exit 1; }
[[ $min_windows =~ ^[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] || { echo "min_windows like 10.0.19041" >&2; exit 1; }

# Cross-check that filename matches edition and arch (prevents mis-publishing cross-edition/arch manifests)
if [[ $edition == "host" ]]; then
    expected_re="^Darpan-(Windows-Host|Host-(Setup|win))-${arch}\\.(exe|zip)$"
    manifest_name="darpan-host-win-${arch}.json"
else
    expected_re="^Darpan-(Windows-Full|Setup|win)-${arch}\\.(exe|zip)$"
    manifest_name="darpan-win-${arch}.json"
fi
if [[ ! $filename =~ $expected_re ]]; then
    echo "asset '$filename' does not match edition=$edition arch=$arch (expected $expected_re)" >&2
    exit 1
fi

key=${DARPAN_MANIFEST_KEY:-$HOME/.config/darpan-release/win-manifest-ed25519.pem}
if [[ ! -f $key && -z ${DARPAN_MANIFEST_KEY:-} && -f $HOME/.config/darpan-release/mac-manifest-ed25519.pem ]]; then
    key=$HOME/.config/darpan-release/mac-manifest-ed25519.pem
fi
[[ -f $key ]] || { echo "signing key not found: $key (set DARPAN_MANIFEST_KEY)" >&2; exit 1; }

repo=${DARPAN_REPO:-$(git remote get-url origin | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##')}
[[ $repo =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "can't tell the GitHub repository (set DARPAN_REPO=owner/name)" >&2; exit 1; }

sha=$(sha256sum "$installer" | cut -d' ' -f1)
mkdir -p "$out"
printf '{"version":"%s","build":"%s","url":"https://github.com/%s/releases/download/v%s/%s","sha256":"%s","min_windows":"%s"}\n' \
    "$version" "$build" "$repo" "$version" "$filename" "$sha" "$min_windows" > "$out/$manifest_name"
openssl pkeyutl -sign -inkey "$key" -rawin -in "$out/$manifest_name" | base64 -w0 > "$out/$manifest_name.sig"
openssl pkeyutl -verify -pubin -inkey <(openssl pkey -in "$key" -pubout) -rawin -in "$out/$manifest_name" \
    -sigfile <(base64 -d "$out/$manifest_name.sig") >/dev/null
echo "wrote $out/$manifest_name and $manifest_name.sig"
