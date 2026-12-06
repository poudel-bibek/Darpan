#!/bin/bash
# Builds universal (arm64 + x86_64) macOS app bundles and DMGs with the Command Line Tools and Go:
#   - Full App:  dist/Darpan.app       -> dist/Darpan-macOS-Full.dmg (+ compat copy dist/Darpan.dmg)
#   - Host Only: dist/Darpan Host.app  -> dist/Darpan-macOS-Host.dmg
#
# Usage:
#   bash mac/build.sh [--edition full|host|all] [--skip-tests]
#
# Signing: with the "Darpan" identity from make-signing-identity.sh (hardened runtime), or
# DARPAN_SIGN_ID="Developer ID Application: …"; otherwise ad hoc.
set -euo pipefail

EDITION=all
SKIP_TESTS=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --edition)
            [[ $# -ge 2 ]] || { echo "missing argument for --edition" >&2; exit 2; }
            EDITION="$2"; shift 2 ;;
        --edition=*)
            EDITION="${1#--edition=}"; shift ;;
        --skip-tests)
            SKIP_TESTS=1; shift ;;
        -h|--help)
            echo "Usage: bash mac/build.sh [--edition full|host|all] [--skip-tests]"
            exit 0 ;;
        *)
            echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
case "$EDITION" in
    full|host|all) ;;
    *) echo "invalid --edition '$EDITION' (expected full, host, or all)" >&2; exit 2 ;;
esac

MAC="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$MAC")"
DIST="$ROOT/dist"
WEB_SRC="$ROOT/linux/web"
VERSION=$(sed -n 's/.*static let string = "\(.*\)"/\1/p' "$MAC/Sources/DarpanCore/Auth.swift")   # DarpanVersion
BUILD=13
# The GitHub repository ("owner/name") whose releases the app updates from.
REPO=${DARPAN_REPO:-$(git -C "$ROOT" remote get-url origin | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##')}
[[ $REPO =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "can't tell the GitHub repository (set DARPAN_REPO=owner/name)" >&2; exit 1; }
[[ -f "$WEB_SRC/index.html" ]] || { echo "embedded web client missing at $WEB_SRC/index.html" >&2; exit 1; }

cd "$MAC"
# Command Line Tools 27: SwiftPM's new default build system can't start ("Unknown error parsing
# property list", even for an empty package), and the macOS 27 SDK makes SwiftUI's @State a macro
# whose plugin they don't ship. Until a release fixes that: the native build system, against the
# newest macOS 26 SDK when there is one.
SWIFT=(--build-system native)
SDK26=$(ls -d /Library/Developer/CommandLineTools/SDKs/MacOSX26.*.sdk 2>/dev/null | sort -V | tail -1 || true)
[[ -n $SDK26 ]] && export SDKROOT=$SDK26

echo "==> libtailscale"
bash "$MAC/tailscale/build-libtailscale.sh"

if [[ $SKIP_TESTS -eq 0 ]]; then
    echo "==> self-tests"
    swift run -c release "${SWIFT[@]}" SelfTest
fi

mkdir -p "$DIST"

# No build machine paths in the binary: #file strings and debug info name paths relative to the
# repository, and the symbol table (with its object file paths) is stripped.
MAP=(-Xswiftc -file-prefix-map -Xswiftc "$ROOT/=" -Xcc "-ffile-prefix-map=$ROOT/=")

build_icon() {
    local dest="$1"
    local iconset
    iconset="$(mktemp -d)/AppIcon.iconset"
    mkdir -p "$iconset"
    for s in 16 32 128 256 512; do
        sips -z $s $s "$MAC/assets/logo-1024.png" --out "$iconset/icon_${s}x${s}.png" >/dev/null
        sips -z $((s * 2)) $((s * 2)) "$MAC/assets/logo-1024.png" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
    done
    iconutil -c icns "$iconset" -o "$dest"
    rm -rf "$(dirname "$iconset")"
}

sign_and_check() {
    local app="$1"
    echo "==> signing $app"
    local sign_id=${DARPAN_SIGN_ID:-Darpan}
    if security find-identity -p codesigning | grep -qF "\"$sign_id\""; then
        local ts=--timestamp=none
        [ -n "${DARPAN_SIGN_ID:-}" ] && ts=--timestamp
        codesign --force --deep --options runtime "$ts" -s "$sign_id" "$app"
    else
        echo "no \"$sign_id\" code-signing certificate; signing ad hoc"
        codesign --force --deep -s - "$app"
    fi
    codesign -d -r- "$app" 2>&1 | sed -n 's/^designated => /designated requirement: /p'
    codesign --verify --deep --strict "$app"
    if grep -rlaF /Users/ "$app"; then
        strings "$app/Contents/MacOS/"* 2>/dev/null | grep -F /Users/ | head -n 5 >&2 || true
        echo "the app contains a home path: $app" >&2
        exit 1
    fi
}

RELEASE_BUILT=0
ARM64_BIN_DIR=""
X86_64_BIN_DIR=""

ensure_release_binaries() {
    [[ $RELEASE_BUILT -eq 1 ]] && return 0
    # Build all products once per arch (omitting --product) and remove any cached native-build
    # release.yaml before each arch so a prior SelfTest or single-product build cannot leave a
    # stale build description in SwiftPM's --build-system native.
    for arch in arm64 x86_64; do
        rm -f "$MAC/.build/release.yaml"
        swift build -c release "${SWIFT[@]}" --arch "$arch" "${MAP[@]}"
        local bin_dir
        bin_dir="$(swift build -c release "${SWIFT[@]}" --arch "$arch" --show-bin-path "${MAP[@]}")"
        if [[ "$arch" == "arm64" ]]; then
            ARM64_BIN_DIR="$bin_dir"
        else
            X86_64_BIN_DIR="$bin_dir"
        fi
    done
    RELEASE_BUILT=1
}

build_universal_binary() {
    local product="$1"
    local output="$2"
    ensure_release_binaries
    local bins=("$ARM64_BIN_DIR/$product" "$X86_64_BIN_DIR/$product")
    for bin in "${bins[@]}"; do
        [[ -x "$bin" ]] || { echo "missing release binary: $bin" >&2; exit 1; }
    done
    lipo -create "${bins[@]}" -output "$output"
    lipo -info "$output"
    strip -S -x "$output"
}

embed_web_assets() {
    local res_dir="$1"
    rm -rf "$res_dir/web"
    mkdir -p "$res_dir/web"
    cp "$WEB_SRC"/* "$res_dir/web/"
    [[ -f "$res_dir/web/index.html" ]] || { echo "failed to embed web assets into $res_dir/web" >&2; exit 1; }
}

package_full() {
    local app="$DIST/Darpan.app"
    echo "==> release build: Darpan (Full App)"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    build_universal_binary "Darpan" "$app/Contents/MacOS/Darpan"

    cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleExecutable</key><string>Darpan</string>
    <key>CFBundleIdentifier</key><string>dev.darpan.Darpan</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>Darpan</string>
    <key>CFBundleDisplayName</key><string>Darpan</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$BUILD</string>
    <key>DarpanRepository</key><string>$REPO</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
    <key>NSScreenCaptureUsageDescription</key><string>Darpan needs Screen Recording access to share this Mac’s screen with your other devices.</string>
    <key>NSHumanReadableCopyright</key><string>Darpan — fast, private remote desktop over Tailscale</string>
</dict>
</plist>
EOF
    plutil -lint "$app/Contents/Info.plist" >/dev/null
    cp "$MAC/.build/libtailscale/LICENSE" "$app/Contents/Resources/libtailscale-LICENSE.txt"
    embed_web_assets "$app/Contents/Resources"
    build_icon "$app/Contents/Resources/AppIcon.icns"
    sign_and_check "$app"

    local dmg="$DIST/Darpan-macOS-Full.dmg"
    echo "==> $dmg"
    local stage
    stage="$(mktemp -d)"
    cp -R "$app" "$stage/"
    ln -s /Applications "$stage/Applications"
    cp "$MAC/assets/dmg/How to open Darpan.png" "$stage/"
    cp "$MAC/assets/dmg/DS_Store" "$stage/.DS_Store"
    hdiutil create -volname "Darpan" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null
    rm -rf "$stage"

    # Byte-identical compatibility copy for shipped v1.3.x–v2.0.0 Mac auto-updaters.
    cp "$dmg" "$DIST/Darpan.dmg"
    echo "$dmg"
    shasum -a 256 "$dmg" "$DIST/Darpan.dmg"
}

package_host() {
    local app="$DIST/Darpan Host.app"
    echo "==> release build: Darpan Host (Host Only)"
    rm -rf "$app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    build_universal_binary "DarpanHostApp" "$app/Contents/MacOS/DarpanHostApp"

    cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleExecutable</key><string>DarpanHostApp</string>
    <key>CFBundleIdentifier</key><string>dev.darpan.DarpanHost</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>Darpan Host</string>
    <key>CFBundleDisplayName</key><string>Darpan Host</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$BUILD</string>
    <key>DarpanRepository</key><string>$REPO</string>
    <key>CFBundleIconFile</key><string>AppIcon</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
    <key>LSUIElement</key><true/>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
    <key>NSSupportsAutomaticTermination</key><false/>
    <key>NSSupportsSuddenTermination</key><false/>
    <key>NSScreenCaptureUsageDescription</key><string>Darpan Host needs Screen Recording access to share this Mac’s screen with your other devices.</string>
    <key>NSHumanReadableCopyright</key><string>Darpan Host — share this Mac over Tailscale</string>
</dict>
</plist>
EOF
    plutil -lint "$app/Contents/Info.plist" >/dev/null
    cp "$MAC/.build/libtailscale/LICENSE" "$app/Contents/Resources/libtailscale-LICENSE.txt"
    embed_web_assets "$app/Contents/Resources"
    build_icon "$app/Contents/Resources/AppIcon.icns"
    sign_and_check "$app"

    local dmg="$DIST/Darpan-macOS-Host.dmg"
    echo "==> $dmg"
    local stage
    stage="$(mktemp -d)"
    cp -R "$app" "$stage/"
    ln -s /Applications "$stage/Applications"
    cp "$MAC/assets/dmg/How to open Darpan.png" "$stage/"
    hdiutil create -volname "Darpan Host" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null
    rm -rf "$stage"

    echo "$dmg"
    shasum -a 256 "$dmg"
}

case "$EDITION" in
    full)
        package_full ;;
    host)
        package_host ;;
    all)
        package_full
        package_host ;;
esac
