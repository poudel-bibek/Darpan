#!/usr/bin/env bash
# The flat APT index a release carries next to its .deb packages: Packages and a signed InRelease.
# Accepts one or more .deb packages before <out-dir>, indexing each under its canonical
# <Package>_<Architecture>.deb filename (e.g. darpan_amd64.deb and darpan-host_amd64.deb).
# Usage: apt-index.sh <deb1> [deb2 ...] <out-dir>   (signs with the release key in $GNUPGHOME)
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "Usage: $0 <deb1> [deb2 ...] <out-dir>" >&2
    exit 1
fi

args=("$@")
last_idx=$(($# - 1))
out_dir="${args[$last_idx]}"
debs=()
for ((i = 0; i < last_idx; i++)); do
    debs+=("$(realpath "${args[$i]}")")
done

mkdir -p "$out_dir"
cd "$out_dir"
rm -f InRelease Packages ./*.deb          # only this release's .deb(s) get indexed

copied=()
for deb in "${debs[@]}"; do
    pkg=$(dpkg-deb -f "$deb" Package)
    arch=$(dpkg-deb -f "$deb" Architecture)
    [ -n "$pkg" ] && [ -n "$arch" ] || { echo "invalid .deb metadata: $deb" >&2; exit 1; }
    name="${pkg}_${arch}.deb"
    cp -f "$deb" "$name"
    copied+=("$name")
done

apt-ftparchive packages . > Packages
release=$(mktemp)                       # outside the directory, so the index doesn't list itself
trap 'rm -f "$release"' EXIT
apt-ftparchive -o APT::FTPArchive::Release::Origin=Darpan -o APT::FTPArchive::Release::Label=Darpan \
    -o APT::FTPArchive::Release::Architectures=amd64 release . > "$release"
gpg --batch --yes --clearsign --digest-algo SHA512 -o InRelease "$release"
echo "wrote $(pwd)/{$(IFS=,; echo "${copied[*]}"),Packages,InRelease}"
