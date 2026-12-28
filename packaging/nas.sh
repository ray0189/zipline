#!/bin/sh
# Shares folders of a NAS with other computers that have Zipline, without installing anything.
# Everything stays in the folder of this script: the program, the code and the log.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
log=$here/zipline.txt
pidfile=$here/zipline.pid

usage() {
    cat <<'TEXT'
  sh nas.sh start <folder>... [--writable] [--port N]
  sh nas.sh stop
  sh nas.sh status      show whether it runs, with address and code

  --writable   others may add, change and delete files (default: they can only read)
TEXT
}

running() {
    [ -f "$pidfile" ] || return 1
    pid=$(cat "$pidfile")
    # After a restart of the NAS, the number may belong to another program.
    kill -0 "$pid" 2>/dev/null && tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null | grep -F "$here/zipline-cli" >/dev/null
}

stop() {
    if running; then
        kill "$pid"
        tries=0
        while kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 10 ]; do
            sleep 1
            tries=$((tries + 1))
        done
    fi
    rm -f "$pidfile"
}

case ${1:-} in
    start)
        shift
        [ $# -gt 0 ] || { usage; exit 1; }
        stop
        # Only the owner may read the code.
        umask 077
        chmod 755 "$here/zipline-cli"
        : >"$log"
        chmod 600 "$log"
        # New files get the usual permissions, so that other programs of the NAS can read them.
        (umask 022; ZIPLINE_CONFIG=$here/config exec nohup "$here/zipline-cli" share "$@" --keep-code >"$log" 2>&1 </dev/null) &
        echo $! >"$pidfile"
        tries=0
        # Right after the start, it is still this script for a moment. So only the end of the process counts.
        while [ "$tries" -lt 10 ] && kill -0 "$(cat "$pidfile")" 2>/dev/null && ! grep "^Code" "$log" >/dev/null; do
            sleep 1
            tries=$((tries + 1))
        done
        cat "$log"
        running || { echo "Zipline did not start." >&2; rm -f "$pidfile"; exit 1; }
        ;;
    stop) stop; echo "Zipline is stopped." ;;
    status)
        if running; then cat "$log"; else echo "Zipline is not running."; exit 1; fi
        ;;
    *) usage; exit 1 ;;
esac
