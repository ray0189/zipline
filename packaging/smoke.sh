#!/usr/bin/env bash
# Tries a Linux zipline-cli on this computer: shares a folder, sends files to it and fetches them.
# Usage: smoke.sh <path of zipline-cli> [size of the big file in MB]
set -euo pipefail

[ $# -ge 1 ] || { echo "usage: smoke.sh <path of zipline-cli> [size of the big file in MB]" >&2; exit 1; }
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
mb=${2:-50}
port=47821
server=
dir=$(bash "$here/interop.sh" prepare "$1")
cli=$dir/zipline-cli

stop_server() {
    if [ -n "$server" ]; then
        kill "$server" 2>/dev/null || true
        wait "$server" 2>/dev/null || true
        server=
    fi
}

finish() {
    local result=$?
    stop_server
    if [ "$result" -ne 0 ]; then
        echo "--- what the server printed ---"
        cat "$dir/server.txt" 2>/dev/null || true
    fi
    bash "$here/interop.sh" cleanup "$dir"
}
trap finish EXIT

fail() { echo "FAILED: $*" >&2; exit 1; }
passed() { echo "ok: $*"; }

# start_server starts sharing and puts the code it prints into $code.
start_server() {
    : >"$dir/server.txt"
    ZIPLINE_CONFIG=$dir/config "$cli" share "$dir/share" --writable --port "$port" --bind 127.0.0.1 --keep-code \
        >"$dir/server.txt" 2>&1 &
    server=$!
    for _ in $(seq 1 100); do
        code=$(awk '$1 == "Code" { print $2 }' "$dir/server.txt")
        if grep -q "Press Ctrl+C" "$dir/server.txt"; then
            break
        fi
        kill -0 "$server" 2>/dev/null || fail "the server ended by itself"
        sleep 0.1
    done
    [[ $code =~ ^([2-9A-HJ-NP-Z]{5}-){3}[2-9A-HJ-NP-Z]{5}$ ]] || fail "the server printed no valid code: '$code'"
}

# copy CODE FROM TO
copy() {
    ZIPLINE_CONFIG=$dir/client ZIPLINE_FROM_PASSWORD=$1 ZIPLINE_TO_PASSWORD=$1 timeout 300 "$cli" copy "$2" "$3" |
        tr '\r' '\n' | tail -n 1
}

# compare DIR_A DIR_B
compare() {
    diff <(bash "$here/interop.sh" manifest "$1") <(bash "$here/interop.sh" manifest "$2") || fail "$1 and $2 are different"
}

# check_modes DIR: the script must be executable, the text file must not.
check_modes() {
    [ -x "$1/run.sh" ] || fail "run.sh lost its executable bit in $1"
    [ ! -x "$1/plain.txt" ] || fail "plain.txt became executable in $1"
}

bash "$here/interop.sh" tree "$dir/files" "$mb"
start_server
first_code=$code
address=zipline://127.0.0.1:$port

copy "$code" "$dir/files" "$address/"
compare "$dir/files" "$dir/share/files"
check_modes "$dir/share/files"
passed "sending"

copy "$code" "$address/files" "$dir/fetched"
compare "$dir/files" "$dir/fetched/files"
check_modes "$dir/fetched/files"
passed "fetching"

# Another valid code: only the first character differs.
if [ "${code:0:1}" = 2 ]; then wrong=3${code:1}; else wrong=2${code:1}; fi
mkdir "$dir/nothing"
if message=$(copy "$wrong" "$address/files" "$dir/nothing" 2>&1); then
    fail "a wrong code was accepted"
fi
[[ $message == *"code is wrong"* ]] || fail "a wrong code gave another error: $message"
[ -z "$(ls -A "$dir/nothing")" ] || fail "files arrived in spite of a wrong code"
passed "a wrong code is refused"

stop_server
start_server
[ "$code" = "$first_code" ] || fail "--keep-code gave a new code after a restart"
others=$(find "$dir/config" -type f -perm /077)
[ -z "$others" ] || fail "other users can read $others"
passed "the code stays the same after a restart and only its owner can read it"

# Remember the server once, then use only its name. The code comes from the input, as if it were typed.
client() { ZIPLINE_CONFIG=$dir/client timeout 60 "$cli" "$@"; }
printf '%s\n' "$code" | client add nas "$address" >/dev/null
client ls nas:/files | grep -F "run.sh" >/dev/null || fail "ls does not show the files"
mkdir "$dir/by-name"
client copy nas:/files "$dir/by-name" >/dev/null
compare "$dir/files" "$dir/by-name/files"
others=$(find "$dir/client" -type f -name '*.json' -perm /077 -exec grep -lF "$code" {} +) || true
[ -z "$others" ] || fail "other users can read the code in $others"
client forget nas >/dev/null
if client ls nas: >/dev/null 2>&1; then fail "a forgotten server still works"; fi
passed "connecting once and copying by name"

# Found by broadcast, without an address. This needs a server that listens to the network.
stop_server
"$cli" share "$dir/share" --port "$port" >"$dir/server.txt" 2>&1 &
server=$!
found=
for _ in $(seq 1 10); do
    found=$(client find)
    if [[ $found == *":$port"* ]]; then break; fi
    sleep 0.5
done
[[ $found == *":$port"* ]] || fail "the server was not found in the network: $found"
passed "finding a computer in the network"

# The start script for network storage devices.
stop_server
mkdir "$dir/nas"
cp "$cli" "$here/nas.sh" "$dir/nas/"
nas() { sh "$dir/nas/nas.sh" "$@"; }
if ! nas start "$dir/share" --writable --port "$port" --bind 127.0.0.1 >"$dir/nas.txt"; then
    cat "$dir/nas.txt"
    fail "nas.sh did not start"
fi
code=$(awk '$1 == "Code" { print $2 }' "$dir/nas.txt")
mkdir "$dir/from-nas"
copy "$code" "$address/files" "$dir/from-nas"
compare "$dir/files" "$dir/from-nas/files"
nas start "$dir/share" --port "$port" --bind 127.0.0.1 >/dev/null || fail "nas.sh did not start again"
nas status | grep -F "$code" >/dev/null || fail "nas.sh changed the code"
others=$(find "$dir/nas" -type f -perm /077 ! -name zipline-cli ! -name nas.sh ! -name zipline.pid)
[ -z "$others" ] || fail "other users can read $others"
nas stop >/dev/null
if nas status >/dev/null; then fail "nas.sh did not stop"; fi
passed "the start script for a NAS"
