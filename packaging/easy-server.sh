#!/usr/bin/env bash
# Turns this Linux computer into a Zipline server with one command. Run it as your normal user:
#
#   bash <(curl -fsSL https://raw.githubusercontent.com/ray0189/zipline/main/packaging/easy-server.sh) Storage
#
# The last word is the name of a Windows share (Samba) of this computer, or the path of a folder.
# --read-only lets other computers only read. --yes asks no question. --port N uses another port.
set -euo pipefail

repo=ray0189/zipline
work=

say() { printf '\n%s\n' "$*"; }
fail() { printf '\nStopped: %s\n' "$*" >&2; exit 1; }
root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }
cleanup() { if [ -n "$work" ]; then rm -rf "$work"; fi; }

find_folder() {
    case $1 in
        /*) folder=$1 ;;
        *)
            command -v testparm >/dev/null || fail "no Windows shares were found here; give the path of the folder instead, such as /srv/files"
            folder=$(testparm -s --section-name="$1" --parameter-name=path 2>/dev/null) || folder=
            [ -n "$folder" ] || fail "there is no Windows share called '$1'; give the path of the folder instead"
            ;;
    esac
    root test -d "$folder" || fail "the folder '$folder' does not exist"
    folder=$(root realpath -- "$folder")
    # Changing rights here could lock people out of the computer or break programs.
    case $folder in
        / | /home | "/home/$person" | /root | /root/* | /mnt | /media | /srv | /opt | /tmp | /tmp/* | /var | /var/lib | /var/tmp | /var/tmp/* | \
            /bin | /bin/* | /sbin | /sbin/* | /lib | /lib/* | /lib64 | /lib64/* | /usr | /usr/* | /etc | /etc/* | /boot | /boot/* | \
            /dev | /dev/* | /proc | /proc/* | /sys | /sys/* | /run | /run/*)
            fail "'$folder' holds more than shared files; choose a folder inside of it"
            ;;
    esac
}

# Puts the program and the installer into $work.
get_program() {
    work=$(mktemp -d)
    if [ -n "${ZIPLINE_CLI:-}" ]; then
        # For tests: use this program instead of the published one.
        local here
        here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
        cp "$ZIPLINE_CLI" "$work/zipline-cli"
        cp "$here/install-server.sh" "$here/zipline.service" "$work/"
        return
    fi
    local arch tag
    arch=$(uname -m)
    case $arch in x86_64 | aarch64) ;; *) fail "Zipline does not run on this type of processor ($arch)" ;; esac
    tag=$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" | sed -n 's/^ *"tag_name": *"\([^"]*\)".*/\1/p') || tag=
    [ -n "$tag" ] || fail "no published version of Zipline was found; see https://github.com/$repo/releases"
    say "Downloading Zipline $tag"
    curl -fsSL "https://github.com/$repo/releases/download/$tag/zipline-cli-$tag-linux-$arch.tar.gz" | tar xz -C "$work" --strip-components=1
}

main() {
    local name="" yes=no writable=yes port=47800 options=()
    person=${SUDO_USER:-$(id -un)}
    while [ $# -gt 0 ]; do
        case $1 in
            --read-only) writable=no ;;
            --yes) yes=yes ;;
            --port)
                [ $# -ge 2 ] || fail "--port needs a number"
                port=$2
                shift
                ;;
            -*) fail "unknown option $1" ;;
            *)
                [ -z "$name" ] || fail "only one folder can be shared; put quotes around a name with spaces"
                name=$1
                ;;
        esac
        shift
    done
    [ -n "$name" ] || fail "say what to share: the name of a Windows share such as Storage, or a path such as /srv/files"
    [ -d /run/systemd/system ] || fail "this system does not use systemd; use nas.sh instead"
    trap cleanup EXIT
    find_folder "$name"

    say "Zipline will share $folder"
    if [ "$writable" = yes ]; then
        echo "Other computers that have the code can add, change and delete files in it."
    else
        echo "Other computers that have the code can read it, but not change anything."
    fi
    echo "Existing files keep their owner. The service gets additional access to this folder."
    if [ "$yes" = no ]; then
        local answer=
        read -r -p "Continue? [y/N] " answer </dev/tty
        case $answer in y | Y | yes | Yes) ;; *) fail "nothing was changed" ;; esac
    fi

    get_program
    if ! command -v setfacl >/dev/null; then
        command -v apt-get >/dev/null || fail "please install the package 'acl' first, then run this again"
        root apt-get install -y acl
    fi
    if ! id zipline >/dev/null 2>&1; then
        root useradd --system --user-group --no-create-home --home-dir /var/lib/zipline \
            --shell "$(command -v nologin || echo /usr/sbin/nologin)" zipline
    fi

    say "Giving the service access to $folder. With many files this takes a while."
    local rights=u:zipline:rX,d:u:zipline:rX
    if [ "$writable" = yes ]; then
        # The second pair keeps what arrives through Zipline editable for the person who set this up.
        rights=u:zipline:rwX,d:u:zipline:rwX,u:$person:rwX,d:u:$person:rwX
        options=(--writable)
    fi
    root setfacl -R -P -m "$rights" "$folder" || fail "the access rights could not be set; the disk may not support them"
    root bash "$work/install-server.sh" "$folder" --port "$port" "${options[@]}"
}

main "$@"
