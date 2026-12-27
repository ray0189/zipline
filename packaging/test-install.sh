#!/usr/bin/env bash
# Tries install-server.sh for real: installs the service, uses it and removes it again.
# Only meant for a CI computer. Usage:
# sudo ZIPLINE_TEST_INSTALL=yes bash test-install.sh <path of zipline-cli>
set -euo pipefail

fail() { echo "FAILED: $*" >&2; exit 1; }
passed() { echo "ok: $*"; }

[ $# -eq 1 ] || fail "usage: sudo test-install.sh <path of zipline-cli>"
[ "${ZIPLINE_TEST_INSTALL:-}" = yes ] ||
    fail "this installs a system service; set ZIPLINE_TEST_INSTALL=yes if you really want that here"
[ ! -e /etc/systemd/system/zipline.service ] || fail "Zipline is already installed here"

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
dir=$(mktemp -d)
shared="/srv/zipline test 100%"
[ ! -e "$shared" ] || fail "$shared exists already"
cp "$1" "$dir/zipline-cli"
cp "$here/install-server.sh" "$here/zipline.service" "$dir/"

finish() {
    local result=$?
    if [ "$result" -ne 0 ]; then
        echo "--- state of the service ---"
        systemctl status zipline --no-pager || true
        journalctl -u zipline -n 50 --no-pager || true
        cat /etc/systemd/system/zipline.service.d/folder.conf /etc/default/zipline 2>/dev/null || true
    fi
    bash "$dir/install-server.sh" --uninstall >/dev/null 2>&1 || true
    rm -rf "$dir" "$shared"
}
trap finish EXIT

install_server() { bash "$dir/install-server.sh" "$@"; }

# copy FROM TO uses the code that the service shows now.
copy() {
    local code
    code=$(awk '$1 == "Code" { print $2 }' /run/zipline/share.txt)
    ZIPLINE_CONFIG=$dir/client ZIPLINE_FROM_PASSWORD=$code ZIPLINE_TO_PASSWORD=$code timeout 60 "$dir/zipline-cli" copy "$1" "$2"
}

wait_ready() {
    for _ in $(seq 1 50); do
        grep -q '^Press Ctrl+C' /run/zipline/share.txt 2>/dev/null && return
        sleep 0.2
    done
    fail "the service is not ready"
}

# Other complaints are expected, because nothing is installed yet.
complaints=$(systemd-analyze verify "$here/zipline.service" 2>&1 || true)
[[ ! $complaints =~ zipline\.service:[0-9] ]] || fail "systemd does not understand the unit: $complaints"
echo "hello" >"$dir/hello.txt"

# A folder of somebody else must lead to instructions and must not be changed.
mkdir -p "$shared" "$dir/fetched"
chmod 700 "$shared"
before=$(stat -c '%U %G %a' "$shared")
if install_server "$shared" --writable; then fail "a closed folder was accepted"; fi
[ "$(stat -c '%U %G %a' "$shared")" = "$before" ] || fail "the rights of the folder were changed"
rmdir "$shared"
passed "a closed folder is reported and stays as it is"

install_server "$shared" --writable --port 47831
first=$(cat /run/zipline/share.txt)
[ "$(stat -c %a /run/zipline)" = 700 ] || fail "other users can see the code"
if journalctl -u zipline --no-pager | grep -F -- "$(awk '$1 == "Code" { print $2 }' /run/zipline/share.txt)" >/dev/null; then
    fail "the code is in the system log"
fi
copy "$dir/hello.txt" zipline://127.0.0.1:47831/
[ "$(stat -c %U "$shared/hello.txt")" = zipline ] || fail "the file does not belong to the user zipline"
passed "installed, and a file was sent"

systemctl restart zipline
wait_ready
[ "$(cat /run/zipline/share.txt)" = "$first" ] || fail "the code changed after a restart"
systemctl kill --signal=KILL zipline
sleep 8
wait_ready
copy zipline://127.0.0.1:47831/hello.txt "$dir/fetched"
cmp "$dir/hello.txt" "$dir/fetched/hello.txt" || fail "the fetched file is different"
passed "the service comes back after a restart and a crash, with the same code"

install_server "$shared" --port 47831
echo "second" >"$dir/second.txt"
if copy "$dir/second.txt" zipline://127.0.0.1:47831/; then fail "a read-only folder accepted a file"; fi
[ ! -e "$shared/second.txt" ] || fail "a file arrived in a read-only folder"
passed "installing again without --writable makes the folder read-only"

systemd-analyze security zipline --no-pager | tail -n 1 || true

install_server --uninstall
[ -f "$shared/hello.txt" ] || fail "uninstalling touched the shared folder"
[ ! -e /usr/local/bin/zipline-cli ] && [ ! -e /etc/default/zipline ] && [ ! -e /var/lib/zipline ] || fail "uninstalling left files behind"
if systemctl is-active --quiet zipline; then fail "the service still runs"; fi
install_server --uninstall
passed "uninstalled, twice, and the shared folder is still there"

# Everything with one command, for a folder that belongs to somebody else.
easy() { ZIPLINE_CLI=$dir/zipline-cli bash "$here/easy-server.sh" "$@" --yes --port 47831 >"$dir/easy.txt" 2>&1; }
person=${SUDO_USER:-root}
mkdir -p "$shared/old"
echo "old" >"$shared/old/file.txt"
chown -R "$person:" "$shared"
chmod -R go-rwx "$shared"
if ! easy "$shared"; then
    grep -v "Code" "$dir/easy.txt" || true
    fail "easy-server.sh did not work"
fi
wait_ready
copy "$dir/second.txt" zipline://127.0.0.1:47831/old
copy zipline://127.0.0.1:47831/old/file.txt "$dir/fetched"
cmp "$shared/old/file.txt" "$dir/fetched/file.txt" || fail "the old file could not be fetched"
[ "$(stat -c %U "$shared/old/file.txt")" = "$person" ] || fail "easy-server.sh changed the owner of a file"
# shellcheck disable=SC2016
runuser -u "$person" -- sh -c 'echo more >>"$1"' sh "$shared/old/second.txt" || fail "$person cannot change a file that arrived"
if easy /home; then fail "easy-server.sh accepted /home"; fi
if easy no-such-share; then fail "easy-server.sh accepted a share that does not exist"; fi
install_server --uninstall
passed "set up with one command"
