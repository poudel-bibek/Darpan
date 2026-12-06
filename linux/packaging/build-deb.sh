#!/usr/bin/env bash
# Builds Darpan Linux .deb package(s) into <repo>/dist/:
#   --edition full : darpan_<ver>_amd64.deb, darpan_amd64.deb, Darpan-Linux-Full-amd64.deb
#   --edition host : darpan-host_<ver>_amd64.deb, darpan-host_amd64.deb, Darpan-Linux-Host-amd64.deb
#   --edition all  : both editions (default)
set -euo pipefail

EDITION="all"
while [[ $# -gt 0 ]]; do
    case "$1" in
        --edition)
            [[ $# -ge 2 ]] || { echo "missing value for --edition (expected: full|host|all)" >&2; exit 1; }
            EDITION="$2"
            shift 2
            ;;
        --edition=*)
            EDITION="${1#*=}"
            shift
            ;;
        -h|--help)
            echo "Usage: $0 [--edition full|host|all]" >&2
            exit 0
            ;;
        *)
            echo "unknown option: $1 (expected --edition full|host|all)" >&2
            exit 1
            ;;
    esac
done
case "$EDITION" in
    full|host|all) ;;
    *) echo "invalid --edition '$EDITION' (expected: full, host, or all)" >&2; exit 1 ;;
esac

cd "$(dirname "$0")/.."
SRC=$PWD
VERSION=$(python3 -c 'import sys; sys.path.insert(0, "."); from darpan import config; print(config.VERSION)')
TSVER=1.102.4
mkdir -p ../dist
DIST=$(cd ../dist && pwd)

REPO=${DARPAN_REPO:-$(git -C .. remote get-url origin | sed -E 's#^(git@github\.com:|https://github\.com/)##; s#\.git$##')}
[[ $REPO =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || { echo "can't tell the GitHub repository (set DARPAN_REPO=owner/name)" >&2; exit 1; }

echo "== native capture/encoder"
make -s -C native

echo "== Tailscale $TSVER (official static build, checksum-verified)"
TGZ=packaging/cache/tailscale_${TSVER}_amd64.tgz
mkdir -p packaging/cache
[ -f "$TGZ" ] || curl -fsSL -o "$TGZ" "https://pkgs.tailscale.com/stable/tailscale_${TSVER}_amd64.tgz"
SUM=$(curl -fsSL "https://pkgs.tailscale.com/stable/tailscale_${TSVER}_amd64.tgz.sha256" || true)
if [ -n "$SUM" ]; then echo "$SUM  $TGZ" | sha256sum -c --quiet -; else echo "  (offline: using cached tarball)"; fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
tar -xzf "$TGZ" -C "$STAGE"
TAILSCALED="$STAGE/tailscale_${TSVER}_amd64/tailscaled"

build_edition() {
    local ed=$1
    local pkg control desktop release_name
    if [ "$ed" = "full" ]; then
        pkg="darpan"
        control="packaging/debian/control.in"
        desktop="packaging/dev.darpan.Darpan.desktop"
        release_name="Darpan-Linux-Full-amd64.deb"
    else
        pkg="darpan-host"
        control="packaging/debian/control-host.in"
        desktop="packaging/dev.darpan.Darpan-host.desktop"
        release_name="Darpan-Linux-Host-amd64.deb"
    fi

    local R="$STAGE/root-$ed"
    rm -rf "$R"
    install -d -m 0755 "$R/DEBIAN" "$R/opt/darpan/darpan" "$R/opt/darpan/native" "$R/opt/darpan/web" \
        "$R/opt/darpan/tailscale" "$R/usr/bin" "$R/usr/lib/systemd/user" "$R/usr/share/applications" \
        "$R/usr/share/icons/hicolor/scalable/apps" "$R/usr/share/doc/$pkg" "$R/etc/apt/sources.list.d" \
        "$R/etc/apt/keyrings" "$R/usr/share/gdm/greeter/autostart" "$R/usr/share/polkit-1/actions"

    for py in darpan/*.py; do
        base=$(basename "$py")
        if [ "$ed" = "host" ] && [[ $base == viewer*.py ]]; then
            continue
        fi
        install -m 0644 "$py" "$R/opt/darpan/darpan/$base"
    done

    install -m 0755 native/darpan-capture "$R/opt/darpan/native/"
    install -m 0644 web/index.html web/app.js web/audio-worklet.js web/style.css web/favicon.svg web/manifest.webmanifest "$R/opt/darpan/web/"
    # only the daemon: the host and viewer drive it through LocalAPI, so the 33 MB CLI isn't needed
    install -m 0755 "$TAILSCALED" "$R/opt/darpan/tailscale/"
    install -m 0755 packaging/darpan "$R/usr/bin/darpan"
    install -m 0755 packaging/darpan-migrate "$R/opt/darpan/migrate"
    install -m 0755 packaging/login-screen-setup packaging/login-screen-access packaging/update "$R/opt/darpan/"
    install -m 0644 packaging/darpan-login-screen.desktop "$R/usr/share/gdm/greeter/autostart/"
    install -m 0644 packaging/dev.darpan.login-screen.policy packaging/dev.darpan.update.policy "$R/usr/share/polkit-1/actions/"
    install -m 0644 packaging/systemd/*.service packaging/systemd/*.socket packaging/systemd/*.target "$R/usr/lib/systemd/user/"
    install -m 0644 "$desktop" "$R/usr/share/applications/dev.darpan.Darpan.desktop"
    install -m 0644 ../logo.svg "$R/usr/share/icons/hicolor/scalable/apps/darpan.svg"
    install -m 0644 packaging/debian/copyright "$R/usr/share/doc/$pkg/copyright"
    install -m 0644 ../PROTOCOL.md "$R/usr/share/doc/$pkg/"
    [ -f ../README.md ] && install -m 0644 ../README.md "$R/usr/share/doc/$pkg/README.md"
    install -m 0755 packaging/debian/postinst packaging/debian/prerm packaging/debian/postrm "$R/DEBIAN/"

    # Source and keyring are both byte-identical conffiles across darpan and darpan-host:
    # switching packages transfers conffile ownership cleanly; "purge" removes both.
    install -m 0644 packaging/darpan-archive-keyring.gpg "$R/etc/apt/keyrings/"
    printf 'Types: deb\nURIs: https://github.com/%s/releases/latest/download/\nSuites: ./\nSigned-By: /etc/apt/keyrings/darpan-archive-keyring.gpg\n' \
        "$REPO" > "$R/etc/apt/sources.list.d/darpan.sources"
    printf '/etc/apt/sources.list.d/darpan.sources\n/etc/apt/keyrings/darpan-archive-keyring.gpg\n' > "$R/DEBIAN/conffiles"

    local SIZE
    SIZE=$(du -sk --exclude=DEBIAN "$R" | cut -f1)
    sed -e "s/@VERSION@/$VERSION/" -e "s/@SIZE@/$SIZE/" "$control" > "$R/DEBIAN/control"
    find "$R/opt/darpan/darpan" -name __pycache__ -prune -exec rm -rf {} +
    ( cd "$R" && find . -type f ! -path './DEBIAN/*' -printf '%P\0' | xargs -0 md5sum ) > "$R/DEBIAN/md5sums"
    chmod 0644 "$R/DEBIAN/control" "$R/DEBIAN/md5sums" "$R/DEBIAN/conffiles" "$R/etc/apt/sources.list.d/darpan.sources"

    local out_ver="$DIST/${pkg}_${VERSION}_amd64.deb"
    local out_apt="$DIST/${pkg}_amd64.deb"
    local out_rel="$DIST/${release_name}"
    echo "== packaging $pkg ($ed)"
    dpkg-deb --root-owner-group -Zxz --build "$R" "$out_ver" >/dev/null
    cp -f "$out_ver" "$out_apt"
    cp -f "$out_ver" "$out_rel"
    echo "built $out_ver ($(du -h "$out_ver" | cut -f1)) -> $(basename "$out_apt"), $(basename "$out_rel")"
}

if [ "$EDITION" = "full" ] || [ "$EDITION" = "all" ]; then
    build_edition full
fi
if [ "$EDITION" = "host" ] || [ "$EDITION" = "all" ]; then
    build_edition host
fi
