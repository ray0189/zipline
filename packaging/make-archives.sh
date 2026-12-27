#!/usr/bin/env bash
# Packs the programs that the CI workflow built into the archives of a release.
# Usage: make-archives.sh <tag> <folder with the artifacts> <new output folder>
set -euo pipefail

fail() { echo "error: $*" >&2; exit 1; }

[ $# -eq 3 ] || fail "usage: make-archives.sh <tag> <folder with the artifacts> <new output folder>"
tag=$1
programs=$(cd "$2" && pwd)
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(dirname "$here")

[[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || fail "the tag $tag does not look like v1.2.3"
version=${tag#v}
in_cargo=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
[ "$version" = "$in_cargo" ] || fail "the tag says $version, but Cargo.toml says $in_cargo"

mkdir "$3"
out=$(cd "$3" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# tarball NAME FILE... puts the files into a folder NAME inside NAME.tar.gz.
tarball() {
    local name=$1
    shift
    mkdir "$work/$name"
    cp "$@" "$work/$name/"
    # Artifacts lose the executable bit on their way through GitHub.
    find "$work/$name" -type f -exec chmod 644 {} +
    find "$work/$name" -type f \( -name zipline -o -name zipline-cli -o -name '*.sh' \) -exec chmod 755 {} +
    tar -C "$work" --owner=0 --group=0 --numeric-owner --sort=name -czf "$out/$name.tar.gz" "$name"
}

server=("$here/install-server.sh" "$here/nas.sh" "$here/zipline.service" "$root/README.md" "$root/LICENSE")

tarball "zipline-$version-linux-x86_64" \
    "$programs/linux-desktop-x86_64/zipline" "$programs/linux-cli-x86_64/zipline-cli" "${server[@]}"
for arch in x86_64 aarch64; do
    tarball "zipline-cli-$version-linux-$arch" "$programs/linux-cli-$arch/zipline-cli" "${server[@]}"
done

windows=zipline-$version-windows-x86_64
mkdir "$work/$windows"
cp "$programs/windows-x86_64/zipline.exe" "$programs/windows-x86_64/zipline-cli.exe" "$root/README.md" "$root/LICENSE" "$work/$windows/"
(cd "$work" && zip -qr "$out/$windows.zip" "$windows")

cd "$out"
sha256sum -- * >"$work/SHA256SUMS"
mv "$work/SHA256SUMS" .
cat SHA256SUMS
