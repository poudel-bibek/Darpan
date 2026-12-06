#!/usr/bin/env bash
# Signs a draft GitHub Release locally so private signing keys never leave the release machine:
#   - Linux APT index (Packages + GPG-signed InRelease indexing BOTH darpan and darpan-host,
#     verified with gpgv against the repo keyring)
#   - macOS update manifests (darpan-mac.json{,.sig}, darpan-mac-host.json{,.sig})
#   - Windows per-target manifests (darpan-win-{x64,arm64}.json{,.sig}, darpan-host-win-{x64,arm64}.json{,.sig})
#   - Unified SHA256SUMS.txt covering all release binaries
#
# Usage:
#   scripts/sign-release.sh --self-test
#   scripts/sign-release.sh <tag> [--build <N>] [--dry-run] [--publish]
#
# Environment overrides:
#   DARPAN_GNUPGHOME       GPG home holding the APT release signing key (default: ~/.config/darpan-release/gnupg)
#   DARPAN_ED25519_KEY     Ed25519 PEM private key for Mac/Windows manifests (default: ~/.config/darpan-release/mac-manifest-ed25519.pem)
#   DARPAN_WIN_ED25519_KEY Optional separate Ed25519 key for Windows manifests (default: $DARPAN_ED25519_KEY)
#   DARPAN_REPO            GitHub repository "owner/name" (default: parsed from origin remote)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORK=""
TEST_GNUPG=""

cleanup() {
    if [[ -n $TEST_GNUPG && -d $TEST_GNUPG ]]; then
        GNUPGHOME="$TEST_GNUPG" gpgconf --kill gpg-agent >/dev/null 2>&1 || true
    fi
    if [[ -n $WORK && -d $WORK ]]; then
        rm -rf "$WORK"
    fi
}
trap cleanup EXIT

usage() {
    cat >&2 <<'EOF'
Usage:
  scripts/sign-release.sh --self-test
  scripts/sign-release.sh <tag> [--build <N>] [--dry-run] [--publish]
EOF
    exit 1
}

need_cmd() {
    command -v "$1" >/dev/null 2>&1 || { echo "missing required tool: $1" >&2; exit 1; }
}

resolve_repo() {
    local r=${DARPAN_REPO:-$(git -C "$ROOT" remote get-url origin 2>/dev/null | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##' || true)}
    [[ $r =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "cannot determine GitHub repository (set DARPAN_REPO=owner/name)" >&2; exit 1; }
    printf '%s' "$r"
}

ed25519_pub_b64() {
    openssl pkey -in "$1" -pubout -outform DER 2>/dev/null | tail -c 32 | base64 -w0
}

verify_pinned_ed25519_key() {
    local mac_key=$1 win_key=$2
    local mac_pinned win_pinned mac_actual win_actual
    mac_pinned=$(sed -nE 's/.*publicKey = Data\(base64Encoded: "([^"]+)"\).*/\1/p' "$ROOT/mac/Sources/Darpan/Updater.swift" | head -1)
    [[ -n $mac_pinned ]] || { echo "could not read pinned Ed25519 public key from mac/Sources/Darpan/Updater.swift" >&2; exit 1; }
    mac_actual=$(ed25519_pub_b64 "$mac_key")
    [[ $mac_actual == "$mac_pinned" ]] || {
        echo "macOS Ed25519 signing key does not match pinned release public key in Updater.swift" >&2
        exit 1
    }

    win_pinned=$(sed -nE 's/.*RELEASE_PUBLIC_KEY_B64[^"]*"([^"]+)".*/\1/p' "$ROOT/windows/crates/darpan-core/src/update.rs" | head -1)
    if [[ -n $win_pinned ]]; then
        win_actual=$(ed25519_pub_b64 "$win_key")
        [[ $win_actual == "$win_pinned" ]] || {
            echo "Windows Ed25519 signing key does not match pinned RELEASE_PUBLIC_KEY_B64 in darpan-core/src/update.rs" >&2
            exit 1
        }
    fi
}

# Build a signed flat APT index containing BOTH darpan_amd64.deb and darpan-host_amd64.deb.
# Delegates to linux/packaging/apt-index.sh once it supports dual packages, with an identical
# built-in fallback for branches before the Linux dual-deb PR lands.
build_dual_apt_index() {
    local full_deb=$1 host_deb=$2 apt_out=$3 gnupg_dir=$4
    if grep -q 'darpan-host' "$ROOT/linux/packaging/apt-index.sh" 2>/dev/null; then
        GNUPGHOME="$gnupg_dir" bash "$ROOT/linux/packaging/apt-index.sh" "$full_deb" "$host_deb" "$apt_out" >/dev/null
        return
    fi
    local full_abs host_abs release_tmp
    full_abs=$(realpath "$full_deb")
    host_abs=$(realpath "$host_deb")
    mkdir -p "$apt_out"
    (
        cd "$apt_out"
        rm -f InRelease Packages ./*.deb
        cp "$full_abs" darpan_amd64.deb
        cp "$host_abs" darpan-host_amd64.deb
        apt-ftparchive packages . > Packages
        release_tmp=$(mktemp)
        trap 'rm -f "$release_tmp"' EXIT
        apt-ftparchive -o APT::FTPArchive::Release::Origin=Darpan -o APT::FTPArchive::Release::Label=Darpan \
            -o APT::FTPArchive::Release::Architectures=amd64 release . > "$release_tmp"
        GNUPGHOME="$gnupg_dir" gpg --batch --yes --clearsign --digest-algo SHA512 -o InRelease "$release_tmp"
    )
}

# Sign a macOS update manifest for either the Full App (darpan-mac.json) or Host Only
# (darpan-mac-host.json). Delegates to scripts/mac-manifest.sh --edition once available.
sign_mac_manifest() {
    local edition=$1 dmg=$2 version=$3 build=$4 man_out=$5 mac_key=$6 repo=$7
    if grep -q -- '--edition' "$ROOT/scripts/mac-manifest.sh" 2>/dev/null; then
        DARPAN_MANIFEST_KEY="$mac_key" DARPAN_REPO="$repo" \
            bash "$ROOT/scripts/mac-manifest.sh" --edition "$edition" "$dmg" "$version" "$build" "$man_out" >/dev/null
        return
    fi
    local filename manifest_name sha
    filename=$(basename "$dmg")
    if [[ $edition == "host" ]]; then
        manifest_name="darpan-mac-host.json"
    else
        manifest_name="darpan-mac.json"
    fi
    sha=$(sha256sum "$dmg" | cut -d' ' -f1)
    mkdir -p "$man_out"
    printf '{"version":"%s","build":"%s","url":"https://github.com/%s/releases/download/v%s/%s","sha256":"%s","min_macos":"14.0"}\n' \
        "$version" "$build" "$repo" "$version" "$filename" "$sha" > "$man_out/$manifest_name"
    openssl pkeyutl -sign -inkey "$mac_key" -rawin -in "$man_out/$manifest_name" | base64 -w0 > "$man_out/$manifest_name.sig"
    openssl pkeyutl -verify -pubin -inkey <(openssl pkey -in "$mac_key" -pubout) -rawin -in "$man_out/$manifest_name" \
        -sigfile <(base64 -d "$man_out/$manifest_name.sig") >/dev/null
}

# Shared signing & verification core used by both real releases and --self-test.
# Args: <dl_dir> <out_dir> <version> <build> <repo> <gnupg_home> <apt_keyring> <mac_key> <win_key>
sign_and_verify() {
    local dl=$1 out=$2 version=$3 build=$4 repo=$5 gnupg_dir=$6 keyring=$7 mac_key=$8 win_key=$9
    local apt_out="$out/apt"
    local man_out="$out/manifests"
    mkdir -p "$apt_out" "$man_out"

    local required=(
        darpan_amd64.deb
        darpan-host_amd64.deb
        Darpan-macOS-Full.dmg
        Darpan.dmg
        Darpan-macOS-Host.dmg
        Darpan-Windows-Full-x64.exe
        Darpan-Windows-Full-arm64.exe
        Darpan-Windows-Host-x64.exe
        Darpan-Windows-Host-arm64.exe
    )
    for f in "${required[@]}"; do
        [[ -f "$dl/$f" ]] || { echo "missing required release binary: $f" >&2; exit 1; }
    done
    cmp -s "$dl/Darpan.dmg" "$dl/Darpan-macOS-Full.dmg" \
        || { echo "Darpan.dmg does not match Darpan-macOS-Full.dmg" >&2; exit 1; }

    echo "==> signing Linux APT index (Packages + InRelease for darpan & darpan-host)"
    build_dual_apt_index "$dl/darpan_amd64.deb" "$dl/darpan-host_amd64.deb" "$apt_out" "$gnupg_dir"
    [[ -f "$apt_out/Packages" && -f "$apt_out/InRelease" ]] || { echo "APT indexing did not produce Packages and InRelease" >&2; exit 1; }
    grep -q '^Filename: \./darpan_amd64\.deb$' "$apt_out/Packages" \
        || { echo "Packages missing ./darpan_amd64.deb stanza" >&2; exit 1; }
    grep -q '^Filename: \./darpan-host_amd64\.deb$' "$apt_out/Packages" \
        || { echo "Packages missing ./darpan-host_amd64.deb stanza" >&2; exit 1; }
    gpgv --keyring "$keyring" "$apt_out/InRelease" >/dev/null 2>&1 \
        || { echo "InRelease GPG verification failed against keyring" >&2; exit 1; }
    echo "  verified dual-package InRelease with gpgv"

    echo "==> signing macOS update manifests (darpan-mac.json -> Darpan.dmg, darpan-mac-host.json -> Darpan-macOS-Host.dmg)"
    sign_mac_manifest full "$dl/Darpan.dmg" "$version" "$build" "$man_out" "$mac_key" "$repo"
    sign_mac_manifest host "$dl/Darpan-macOS-Host.dmg" "$version" "$build" "$man_out" "$mac_key" "$repo"

    echo "==> signing Windows update manifests (full + host, x64 + arm64)"
    DARPAN_MANIFEST_KEY="$win_key" DARPAN_REPO="$repo" \
        bash "$ROOT/scripts/win-manifest.sh" "$dl/Darpan-Windows-Full-x64.exe" "$version" "$build" "$man_out" full x64 >/dev/null
    DARPAN_MANIFEST_KEY="$win_key" DARPAN_REPO="$repo" \
        bash "$ROOT/scripts/win-manifest.sh" "$dl/Darpan-Windows-Full-arm64.exe" "$version" "$build" "$man_out" full arm64 >/dev/null
    DARPAN_MANIFEST_KEY="$win_key" DARPAN_REPO="$repo" \
        bash "$ROOT/scripts/win-manifest.sh" "$dl/Darpan-Windows-Host-x64.exe" "$version" "$build" "$man_out" host x64 >/dev/null
    DARPAN_MANIFEST_KEY="$win_key" DARPAN_REPO="$repo" \
        bash "$ROOT/scripts/win-manifest.sh" "$dl/Darpan-Windows-Host-arm64.exe" "$version" "$build" "$man_out" host arm64 >/dev/null

    # Independently re-verify every generated Ed25519 manifest signature (all 6 targets)
    local mac_pub="$out/mac-pub.pem" win_pub="$out/win-pub.pem"
    openssl pkey -in "$mac_key" -pubout -out "$mac_pub" 2>/dev/null
    openssl pkey -in "$win_key" -pubout -out "$win_pub" 2>/dev/null
    for m in darpan-mac.json darpan-mac-host.json; do
        openssl pkeyutl -verify -pubin -inkey "$mac_pub" -rawin \
            -in "$man_out/$m" -sigfile <(base64 -d "$man_out/$m.sig") >/dev/null
    done
    for m in darpan-win-x64.json darpan-win-arm64.json darpan-host-win-x64.json darpan-host-win-arm64.json; do
        openssl pkeyutl -verify -pubin -inkey "$win_pub" -rawin \
            -in "$man_out/$m" -sigfile <(base64 -d "$man_out/$m.sig") >/dev/null
    done
    rm -f "$mac_pub" "$win_pub"
    echo "  verified all 6 Ed25519 update manifests"

    echo "==> generating unified SHA256SUMS.txt"
    (
        cd "$dl"
        shopt -s nullglob
        local bins=(*.deb *.dmg *.exe *.zip)
        [[ ${#bins[@]} -gt 0 ]] || { echo "no binaries found for SHA256SUMS.txt" >&2; exit 1; }
        LC_ALL=C sha256sum "${bins[@]}" | LC_ALL=C sort -k2,2 > "$out/SHA256SUMS.txt"
        sha256sum -c "$out/SHA256SUMS.txt" --quiet
    )
    echo "  verified SHA256SUMS.txt ($(wc -l < "$out/SHA256SUMS.txt") binaries)"
}

run_self_test() {
    for cmd in gpg gpgv apt-ftparchive dpkg-deb openssl sha256sum base64; do
        need_cmd "$cmd"
    done

    WORK=$(mktemp -d)
    local dl="$WORK/dl" out="$WORK/out" gnupg_dir="$WORK/gnupg"
    local pkg_full="$WORK/pkg-full" pkg_host="$WORK/pkg-host"
    TEST_GNUPG="$gnupg_dir"
    mkdir -p "$dl" "$out" "$gnupg_dir" "$pkg_full/DEBIAN" "$pkg_host/DEBIAN"
    chmod 700 "$gnupg_dir"

    # Build minimal valid Full + Host .deb packages for dual-package apt-ftparchive
    cat > "$pkg_full/DEBIAN/control" <<'EOF'
Package: darpan
Version: 2.1.0
Section: net
Priority: optional
Architecture: amd64
Maintainer: Darpan <noreply@example.com>
Description: Darpan Full App self-test stub package
EOF
    dpkg-deb --root-owner-group --build "$pkg_full" "$dl/darpan_amd64.deb" >/dev/null
    cp "$dl/darpan_amd64.deb" "$dl/Darpan-Linux-Full-amd64.deb"

    cat > "$pkg_host/DEBIAN/control" <<'EOF'
Package: darpan-host
Version: 2.1.0
Section: net
Priority: optional
Architecture: amd64
Maintainer: Darpan <noreply@example.com>
Description: Darpan Host Only self-test stub package
EOF
    dpkg-deb --root-owner-group --build "$pkg_host" "$dl/darpan-host_amd64.deb" >/dev/null
    cp "$dl/darpan-host_amd64.deb" "$dl/Darpan-Linux-Host-amd64.deb"

    # Stub macOS & Windows 2.1.0 intuitive binaries (plus byte-identical Darpan.dmg compatibility copy)
    for f in \
        Darpan-macOS-Full.dmg Darpan-macOS-Host.dmg \
        Darpan-Windows-Full-x64.exe Darpan-Windows-Full-arm64.exe \
        Darpan-Windows-Full-x64.zip Darpan-Windows-Full-arm64.zip \
        Darpan-Windows-Host-x64.exe Darpan-Windows-Host-arm64.exe \
        Darpan-Windows-Host-x64.zip Darpan-Windows-Host-arm64.zip; do
        printf 'darpan-self-test-stub-%s\n' "$f" > "$dl/$f"
    done
    cp "$dl/Darpan-macOS-Full.dmg" "$dl/Darpan.dmg"

    # Ephemeral GPG keypair + exported public keyring (never touches real keys)
    GNUPGHOME="$gnupg_dir" gpg --batch --gen-key >/dev/null 2>&1 <<'EOF'
%echo Generating ephemeral self-test GPG key
Key-Type: RSA
Key-Length: 2048
Name-Real: Darpan SelfTest
Expire-Date: 0
%no-protection
%commit
EOF
    GNUPGHOME="$gnupg_dir" gpg --export > "$WORK/test-keyring.gpg"

    # Ephemeral Ed25519 keypair
    openssl genpkey -algorithm ED25519 -out "$WORK/test-ed25519.pem" 2>/dev/null

    local repo="example/Darpan"
    sign_and_verify "$dl" "$out" "2.1.0" "13" "$repo" \
        "$gnupg_dir" "$WORK/test-keyring.gpg" "$WORK/test-ed25519.pem" "$WORK/test-ed25519.pem"

    local test_pub
    test_pub=$(ed25519_pub_b64 "$WORK/test-ed25519.pem")
    [[ ${#test_pub} -eq 44 ]] || { echo "self-test unexpected Ed25519 pubkey base64 length" >&2; exit 1; }

    local expected=(
        "$out/apt/Packages"
        "$out/apt/InRelease"
        "$out/manifests/darpan-mac.json"
        "$out/manifests/darpan-mac.json.sig"
        "$out/manifests/darpan-mac-host.json"
        "$out/manifests/darpan-mac-host.json.sig"
        "$out/manifests/darpan-win-x64.json"
        "$out/manifests/darpan-win-x64.json.sig"
        "$out/manifests/darpan-win-arm64.json"
        "$out/manifests/darpan-win-arm64.json.sig"
        "$out/manifests/darpan-host-win-x64.json"
        "$out/manifests/darpan-host-win-x64.json.sig"
        "$out/manifests/darpan-host-win-arm64.json"
        "$out/manifests/darpan-host-win-arm64.json.sig"
        "$out/SHA256SUMS.txt"
    )
    for f in "${expected[@]}"; do
        [[ -s "$f" ]] || { echo "self-test missing output: $(basename "$f")" >&2; exit 1; }
    done

    # Confirm Packages indexes BOTH darpan and darpan-host, darpan-mac.json points to Darpan.dmg
    # (for 1.3.x-2.1.0+ updater compatibility), and all other manifests point to v2.1.0 intuitive assets.
    grep -q '^Package: darpan$' "$out/apt/Packages"
    grep -q '^Package: darpan-host$' "$out/apt/Packages"
    grep -q '^Filename: \./darpan_amd64\.deb$' "$out/apt/Packages"
    grep -q '^Filename: \./darpan-host_amd64\.deb$' "$out/apt/Packages"
    grep -q 'releases/download/v2\.1\.0/Darpan\.dmg' "$out/manifests/darpan-mac.json"
    grep -q 'releases/download/v2\.1\.0/Darpan-macOS-Host\.dmg' "$out/manifests/darpan-mac-host.json"
    grep -q 'releases/download/v2\.1\.0/Darpan-Windows-Full-x64\.exe' "$out/manifests/darpan-win-x64.json"
    grep -q 'releases/download/v2\.1\.0/Darpan-Windows-Full-arm64\.exe' "$out/manifests/darpan-win-arm64.json"
    grep -q 'releases/download/v2\.1\.0/Darpan-Windows-Host-x64\.exe' "$out/manifests/darpan-host-win-x64.json"
    grep -q 'releases/download/v2\.1\.0/Darpan-Windows-Host-arm64\.exe' "$out/manifests/darpan-host-win-arm64.json"
    [[ $(wc -l < "$out/SHA256SUMS.txt") -eq 15 ]] || { echo "self-test expected 15 binaries in SHA256SUMS.txt" >&2; exit 1; }

    # Confirm Darpan.dmg vs Darpan-macOS-Full.dmg mismatch is rejected
    printf 'tampered-compat-copy\n' > "$dl/Darpan.dmg"
    if ( sign_and_verify "$dl" "$WORK/out-bad" "2.1.0" "13" "$repo" \
        "$gnupg_dir" "$WORK/test-keyring.gpg" "$WORK/test-ed25519.pem" "$WORK/test-ed25519.pem" ) >/dev/null 2>&1; then
        echo "self-test failed: expected Darpan.dmg mismatch to be rejected" >&2
        exit 1
    fi

    echo "SELF-TEST PASS: signed & verified dual-deb APT index, 6 Ed25519 manifests, Darpan.dmg parity guard, and SHA256SUMS.txt (15 outputs)"
}

# Parse CLI flags
SELF_TEST=0
DRY_RUN=0
PUBLISH=0
TAG=""
BUILD=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --self-test) SELF_TEST=1; shift ;;
        --dry-run)   DRY_RUN=1; shift ;;
        --publish)   PUBLISH=1; shift ;;
        --build)
            [[ $# -ge 2 ]] || usage
            BUILD=$2
            shift 2
            ;;
        -h|--help)   usage ;;
        -*)          echo "unknown option: $1" >&2; usage ;;
        *)
            [[ -z $TAG ]] || usage
            TAG=$1
            shift
            ;;
    esac
done

if [[ $SELF_TEST -eq 1 ]]; then
    run_self_test
    exit 0
fi

if [[ $DRY_RUN -eq 1 && $PUBLISH -eq 1 ]]; then
    echo "cannot combine --dry-run and --publish" >&2
    exit 1
fi

[[ -n $TAG ]] || usage
[[ $TAG =~ ^v([0-9]+\.[0-9]+\.[0-9]+)$ ]] || { echo "tag must look like v2.1.0 (got: $TAG)" >&2; exit 1; }
VERSION="${BASH_REMATCH[1]}"

if [[ -z $BUILD ]]; then
    BUILD=$(sed -n 's/^BUILD=\([0-9][0-9]*\)$/\1/p' "$ROOT/mac/build.sh" | head -1)
fi
[[ $BUILD =~ ^[0-9]+$ ]] || { echo "build number must be numeric (pass --build N)" >&2; exit 1; }

for cmd in gh gpg gpgv apt-ftparchive openssl sha256sum base64; do
    need_cmd "$cmd"
done

REPO=$(resolve_repo)
GNUPG_DIR="${DARPAN_GNUPGHOME:-$HOME/.config/darpan-release/gnupg}"
ED25519_KEY="${DARPAN_ED25519_KEY:-$HOME/.config/darpan-release/mac-manifest-ed25519.pem}"
WIN_ED25519_KEY="${DARPAN_WIN_ED25519_KEY:-$ED25519_KEY}"
APT_KEYRING="$ROOT/linux/packaging/darpan-archive-keyring.gpg"

[[ -d "$GNUPG_DIR" ]] || { echo "GPG signing home not found (set DARPAN_GNUPGHOME)" >&2; exit 1; }
[[ -f "$ED25519_KEY" ]] || { echo "Ed25519 signing key not found (set DARPAN_ED25519_KEY)" >&2; exit 1; }
[[ -f "$WIN_ED25519_KEY" ]] || { echo "Windows Ed25519 signing key not found (set DARPAN_WIN_ED25519_KEY)" >&2; exit 1; }
[[ -f "$APT_KEYRING" ]] || { echo "repo APT keyring not found: linux/packaging/darpan-archive-keyring.gpg" >&2; exit 1; }
verify_pinned_ed25519_key "$ED25519_KEY" "$WIN_ED25519_KEY"

is_draft=$(gh release view "$TAG" --repo "$REPO" --json isDraft -q .isDraft 2>/dev/null) \
    || { echo "draft release '$TAG' not found in $REPO" >&2; exit 1; }
if [[ $is_draft != "true" && $DRY_RUN -eq 0 ]]; then
    echo "release '$TAG' is already published (not a draft); refusing to modify it" >&2
    exit 1
fi

WORK=$(mktemp -d)
DL="$WORK/dl"
OUT="$WORK/out"
mkdir -p "$DL" "$OUT"

echo "==> downloading draft release $TAG binaries from $REPO"
gh release download "$TAG" --repo "$REPO" --dir "$DL" \
    --pattern '*.deb' --pattern '*.dmg' --pattern '*.exe' --pattern '*.zip'

sign_and_verify "$DL" "$OUT" "$VERSION" "$BUILD" "$REPO" \
    "$GNUPG_DIR" "$APT_KEYRING" "$ED25519_KEY" "$WIN_ED25519_KEY"

UPLOAD_FILES=(
    "$OUT/apt/Packages"
    "$OUT/apt/InRelease"
    "$OUT/manifests/darpan-mac.json"
    "$OUT/manifests/darpan-mac.json.sig"
    "$OUT/manifests/darpan-mac-host.json"
    "$OUT/manifests/darpan-mac-host.json.sig"
    "$OUT/manifests/darpan-win-x64.json"
    "$OUT/manifests/darpan-win-x64.json.sig"
    "$OUT/manifests/darpan-win-arm64.json"
    "$OUT/manifests/darpan-win-arm64.json.sig"
    "$OUT/manifests/darpan-host-win-x64.json"
    "$OUT/manifests/darpan-host-win-x64.json.sig"
    "$OUT/manifests/darpan-host-win-arm64.json"
    "$OUT/manifests/darpan-host-win-arm64.json.sig"
    "$OUT/SHA256SUMS.txt"
)

if [[ $DRY_RUN -eq 1 ]]; then
    echo "==> dry-run complete (no GitHub changes made); verified artifacts:"
    for f in "${UPLOAD_FILES[@]}"; do
        printf '  %s (%s bytes)\n' "$(basename "$f")" "$(wc -c < "$f")"
    done
    exit 0
fi

echo "==> uploading ${#UPLOAD_FILES[@]} signed manifests, APT index files, and SHA256SUMS.txt to draft $TAG"
gh release upload "$TAG" --repo "$REPO" --clobber "${UPLOAD_FILES[@]}"

echo
echo "Continuity check (macOS Updater.signatureMatches):"
echo "  Confirm Darpan-macOS-Full.dmg and Darpan-macOS-Host.dmg carry the expected signing"
echo "  identity before publishing."

if [[ $PUBLISH -eq 1 ]]; then
    echo "==> publishing $TAG (atomic draft -> published)"
    gh release edit "$TAG" --repo "$REPO" --draft=false
    echo "Published $TAG in $REPO."
else
    echo
    echo "Draft $TAG is now fully signed and verified (still draft)."
    echo "When ready to publish atomically, run:"
    echo "  gh release edit $TAG --repo $REPO --draft=false"
fi
