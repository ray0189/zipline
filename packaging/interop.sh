#!/usr/bin/env bash
# The Linux half of interop.ps1. smoke.sh uses parts of it too.
# Usage: interop.sh <command> [arguments], see the end of the file.
set -euo pipefail

fail() { echo "error: $*" >&2; exit 1; }

# prepare CLI: copies the program to a new folder on the Linux disk and prints that folder.
prepare() {
    local dir
    dir=$(mktemp -d /var/tmp/zipline-interop.XXXXXX)
    mkdir "$dir/share" "$dir/fetched" "$dir/config"
    cp "$1" "$dir/zipline-cli"
    chmod 755 "$dir/zipline-cli"
    echo "$dir"
}

# tree DIR MB: makes a new folder with 600 small files, empty files, an empty folder, names in
# several alphabets, a script and one big file of MB megabytes.
tree() {
    local dir=$1 mb=$2 i folder
    mkdir "$dir"
    for i in $(seq 1 600); do
        folder=$dir/small/$((i % 7))/$((i % 5))
        mkdir -p "$folder"
        head -c $((i * 53)) /dev/urandom >"$folder/file $i.bin"
    done
    mkdir "$dir/empty folder" "$dir/empty files"
    for i in $(seq 1 20); do : >"$dir/empty files/$i"; done
    mkdir -p "$dir/Müllerstraße/日本語/Привет"
    echo "umlauts" >"$dir/Müllerstraße/Übergrößenträger.txt"
    echo "kanji" >"$dir/Müllerstraße/日本語/ファイル.txt"
    echo "emoji" >"$dir/Müllerstraße/日本語/Привет/🚀 rocket.txt"
    printf '#!/bin/sh\necho hello\n' >"$dir/run.sh"
    chmod 755 "$dir/run.sh"
    echo "not a program" >"$dir/plain.txt"
    chmod 644 "$dir/plain.txt"
    head -c "${mb}M" /dev/urandom >"$dir/big.bin"
}

# manifest DIR: prints one line for each file (SHA-256 and path) and for each folder.
manifest() {
    cd "$1"
    {
        find . -type f -print0 | xargs -0 -r sha256sum --text
        find . -mindepth 1 -type d -printf 'folder  %p\n'
    } | LC_ALL=C sort
}

# serve DIR PORT CODE: shares DIR/share until "stop DIR" is called.
serve() {
    cd "$1"
    echo $$ >server.pid
    export ZIPLINE_CONFIG=$1/config ZIPLINE_CODE=$3
    exec "$1/zipline-cli" share "$1/share" --writable --port "$2"
}

# stop DIR: ends the server that "serve DIR" started.
stop() {
    if [ -f "$1/server.pid" ]; then
        kill "$(cat "$1/server.pid")" 2>/dev/null || true
        rm "$1/server.pid"
    fi
}

# copy DIR CODE FROM TO: runs a copy. The code belongs to whichever side is remote.
copy() {
    export ZIPLINE_CONFIG=$1/config ZIPLINE_FROM_PASSWORD=$2 ZIPLINE_TO_PASSWORD=$2
    exec "$1/zipline-cli" copy "$3" "$4"
}

# windows_address: prints the address of Windows as this Linux sees it, the default gateway.
windows_address() {
    local hex
    # The kernel prints the four bytes in reverse order.
    hex=$(awk '$2 == "00000000" && $3 != "00000000" { print $3; exit }' /proc/net/route)
    [ -n "$hex" ] || return 0
    printf '%d.%d.%d.%d\n' "0x${hex:6:2}" "0x${hex:4:2}" "0x${hex:2:2}" "0x${hex:0:2}"
}

# reaches ADDRESS PORT: succeeds if something accepts connections there.
reaches() {
    # shellcheck disable=SC2016 # The inner bash fills in the arguments.
    timeout 5 bash -c ': >"/dev/tcp/$1/$2"' _ "$1" "$2" 2>/dev/null
}

# cleanup DIR: removes a folder that "prepare" made.
cleanup() {
    stop "$1"
    case $1 in
        /var/tmp/zipline-interop.*) rm -rf "$1" ;;
        *) fail "$1 was not made by this script" ;;
    esac
}

case ${1:-} in
    prepare | tree | manifest | serve | stop | copy | windows_address | reaches | cleanup) "$@" ;;
    *) fail "unknown command: ${1:-none}" ;;
esac
