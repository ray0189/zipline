#!/usr/bin/env bash
# Sets up a Linux server that shares one folder with other computers through Zipline.
# Run it without arguments for help. Running it again changes the settings or updates the program.
set -euo pipefail

program=/usr/local/bin/zipline-cli
unit=/etc/systemd/system/zipline.service
dropins=/etc/systemd/system/zipline.service.d
settings=/etc/default/zipline
state=/var/lib/zipline
output=/run/zipline/share.txt
user=zipline

usage() {
    cat <<'TEXT'
Share a folder of this server with other computers that have Zipline.

  sudo ./install-server.sh <folder> [--writable] [--port N]
  sudo ./install-server.sh --uninstall

  --writable   others may add, change and delete files (default: they can only read)
  --port N     TCP port, 1024 to 65535 (default: 47800)
  --uninstall  remove the service and the program; the shared folder stays as it is
TEXT
}

fail() {
    echo "error: $*" >&2
    exit 1
}

# quoted TEXT: the text as one word that can be typed into a shell.
quoted() { printf '%q' "$1"; }

as_zipline() { runuser -u "$user" -- "$@"; }

uninstall() {
    local folder=
    if [ -f "$settings" ]; then
        folder=$(sed -n 's/^ZIPLINE_FOLDER="\(.*\)"$/\1/p' "$settings")
    fi
    if [ -f "$unit" ]; then
        systemctl disable --now zipline.service
    fi
    rm -f "$unit" "$dropins/folder.conf" "$settings" "$program"
    if [ -d "$dropins" ]; then
        rmdir --ignore-fail-on-non-empty "$dropins"
    fi
    rm -rf "$state"
    systemctl daemon-reload
    echo "Zipline is removed, together with its code."
    [ -z "$folder" ] || echo "The shared folder $folder was not touched."
    if id "$user" >/dev/null 2>&1; then
        echo "The user '$user' still exists, because files in the shared folder may belong to it."
        echo "To remove it too: sudo userdel $user"
    fi
}

folder=
writable=no
port=47800
remove=no
[ $# -gt 0 ] || { usage; exit 1; }
while [ $# -gt 0 ]; do
    case $1 in
        --writable) writable=yes ;;
        --port)
            [ $# -ge 2 ] || fail "--port needs a number"
            port=$2
            shift
            ;;
        --uninstall) remove=yes ;;
        -h | --help) usage; exit 0 ;;
        -*) fail "unknown option $1" ;;
        *)
            [ -z "$folder" ] || fail "only one folder can be shared; put quotes around a name with spaces"
            folder=$1
            ;;
    esac
    shift
done

[ "$(id -u)" = 0 ] || fail "this needs administrator rights; run it with sudo"
[ -d /run/systemd/system ] || fail "this server does not use systemd; run 'zipline-cli share' from your own start script instead"

if [ "$remove" = yes ]; then
    [ -z "$folder" ] || fail "--uninstall takes no folder"
    uninstall
    exit 0
fi

# Check everything before changing anything.
[ -n "$folder" ] || fail "say which folder to share"
[[ $port =~ ^[1-9][0-9]{3,4}$ ]] && [ "$port" -ge 1024 ] && [ "$port" -le 65535 ] || fail "the port must be a number from 1024 to 65535"
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
[ -f "$here/zipline-cli" ] || fail "zipline-cli is not next to this script; extract the whole archive and run the script from there"
[ -f "$here/zipline.service" ] || fail "zipline.service is not next to this script; extract the whole archive and run the script from there"

folder=$(realpath -m -- "$folder")
case $folder in
    *[\"\\\$\`]* | *[[:cntrl:]]*) fail "the name of the folder contains a character that the settings file cannot hold" ;;
    / | /bin | /bin/* | /boot | /boot/* | /dev | /dev/* | /etc | /etc/* | /lib | /lib/* | /lib64 | /lib64/* | /proc | /proc/* | /run | /sbin | /sbin/* | \
        /sys | /sys/* | /usr | /usr/* | /var | /var/lib | "$state" | "$state"/* | /home | /root)
        fail "$folder belongs to the system; share a folder of its own, such as /srv/files"
        ;;
    /tmp | /tmp/* | /var/tmp | /var/tmp/*) fail "$folder is for temporary files, which services cannot share" ;;
esac
[ ! -e "$folder" ] || [ -d "$folder" ] || fail "$folder is not a folder"

# This also notices a program for another type of processor.
new=$(mktemp /usr/local/bin/.zipline-cli.XXXXXX)
trap 'rm -f "$new"' EXIT
install -m 755 "$here/zipline-cli" "$new"
"$new" >/dev/null || fail "zipline-cli does not run on this computer ($(uname -m)); download the archive for its processor"

if ! id "$user" >/dev/null 2>&1; then
    useradd --system --user-group --no-create-home --home-dir "$state" \
        --shell "$(command -v nologin || echo /usr/sbin/nologin)" "$user"
    echo "Created the user '$user', which runs the service."
fi

if [ ! -e "$folder" ]; then
    mkdir -p "$folder"
    chown "$user:$user" "$folder"
    # The group stays the same in everything that is created inside.
    chmod 2775 "$folder"
    echo "Created $folder. It belongs to the user '$user'."
fi

# Existing files keep their owner. The person who runs this decides how to give access.
if ! as_zipline test -r "$folder" || ! as_zipline test -x "$folder" ||
    { [ "$writable" = yes ] && ! as_zipline test -w "$folder"; }; then
    if [ "$writable" = yes ]; then need="read and change" mode=rwX; else need=read mode=rX; fi
    name=$(quoted "$folder")
    {
        echo
        echo "The service runs as the user '$user', and that user cannot $need $folder yet."
        echo "This script does not change the access rights of existing files. Choose one way yourself:"
        echo
        echo "  Give the user access and leave the owner as it is (needs the package 'acl'):"
        echo "    sudo setfacl -R -m u:$user:$mode -m d:u:$user:$mode $name"
        echo
        echo "  Or make the user the owner of the folder and everything in it:"
        echo "    sudo chown -R $user: $name"
        # All folders above have to let the user through as well.
        above=$(dirname "$folder")
        while [ "$above" != / ]; do
            if ! as_zipline test -x "$above"; then
                echo
                echo "  The folder $above is closed to the user too. To let it pass through:"
                echo "    sudo setfacl -m u:$user:x $(quoted "$above")"
            fi
            above=$(dirname "$above")
        done
        echo
        echo "Then run this script again. The service was not changed."
    } >&2
    exit 1
fi

mv -f "$new" "$program"

cat >"$settings" <<TEXT
# Settings of the Zipline service, written by install-server.sh.
# After changing the port: sudo systemctl restart zipline
# To change the folder or whether it is writable, run install-server.sh again, because the service
# also needs permission for the new folder.
ZIPLINE_FOLDER="$folder"
ZIPLINE_WRITABLE=$writable
ZIPLINE_PORT=$port
TEXT
chmod 644 "$settings"

install -m 644 "$here/zipline.service" "$unit"
mkdir -p "$dropins"
# In unit files % has a special meaning and is written twice.
escaped=${folder//%/%%}
{
    echo "# Written by install-server.sh."
    echo "[Unit]"
    echo "RequiresMountsFor=\"$escaped\""
    echo "[Service]"
    case $folder in
        # Home folders are hidden from the service unless the shared folder is in one of them.
        /home/* | /root/* | /run/user/*) echo "ProtectHome=read-only" ;;
    esac
    if [ "$writable" = yes ]; then
        echo "ReadWritePaths=\"$escaped\""
    fi
} >"$dropins/folder.conf"
chmod 644 "$dropins/folder.conf"

systemctl daemon-reload
systemctl enable --quiet zipline.service
systemctl restart zipline.service

ready=no
for _ in $(seq 1 50); do
    if grep -q '^Press Ctrl+C' "$output" 2>/dev/null; then
        ready=yes
        break
    fi
    sleep 0.2
done
if [ "$ready" = no ]; then
    journalctl -u zipline.service -n 20 --no-pager >&2 || true
    fail "the service did not start; its last messages are above"
fi

address=$(awk '$1 == "Address" { print $2 }' "$output")
code=$(awk '$1 == "Code" { print $2 }' "$output")
if [ "$writable" = yes ]; then rights="others may add, change and delete files"; else rights="others can only read"; fi
cat <<TEXT

Zipline now shares $folder ($rights).
It also starts by itself after a reboot. On the other computer, enter:

  Address  $address
  Code     $code

If this server is behind a router, a cloud network or a VPN, use the address under which the other
computer reaches it. Whoever has the code can get in, so keep it like a password.

  Show address and code again:  sudo cat $output
  See what the service does:    systemctl status zipline
TEXT

if command -v ufw >/dev/null && LC_ALL=C ufw status 2>/dev/null | grep '^Status: active' >/dev/null; then
    printf '\nThe firewall ufw is active. To let other computers in:\n  sudo ufw allow %s/tcp\n  sudo ufw allow 47800/udp\n' "$port"
fi
if command -v firewall-cmd >/dev/null && firewall-cmd --state >/dev/null 2>&1; then
    printf '\nThe firewall firewalld is active. To let other computers in:\n'
    printf '  sudo firewall-cmd --permanent --add-port=%s/tcp --add-port=47800/udp\n  sudo firewall-cmd --reload\n' "$port"
fi
