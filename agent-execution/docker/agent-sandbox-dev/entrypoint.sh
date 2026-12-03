#!/bin/bash
set -euo pipefail

guest=/usr/local/lib/agent-sandbox
runtime=/run/agent-sandbox-supervisor

# Never expose a desktop when the guest rules or authority setup failed.
"$guest/init.sh"
install -d -o root -g root -m 0700 "$runtime"

supervise() {
    local service=$1 account=$2 home child=
    home=$(getent passwd "$account" | cut -d: -f6)
    test -n "$home"

    stop_service() {
        if [[ -n $child ]]; then
            kill -TERM -- "-$child" 2>/dev/null || kill -TERM "$child" 2>/dev/null || true
        fi
        exit 0
    }
    trap stop_service TERM INT

    while :; do
        HOME="$home" USER="$account" LOGNAME="$account" \
            setsid setpriv --reuid "$account" --regid "$account" --init-groups \
                "$guest/launch" "$service" &
        child=$!
        printf '%s\n' "$child" > "$runtime/$service.pid.tmp"
        mv -f "$runtime/$service.pid.tmp" "$runtime/$service.pid"
        wait "$child" || true

        # Also stop descendants if the service leader exited first.
        kill -TERM -- "-$child" 2>/dev/null || true
        rm -f "$runtime/$service.pid"
        child=
        sleep 0.25
    done
}

supervisors=()
stop_all() {
    if (("${#supervisors[@]}" > 0)); then
        kill -TERM "${supervisors[@]}" 2>/dev/null || true
        wait "${supervisors[@]}" 2>/dev/null || true
    fi
}
trap stop_all EXIT
trap 'exit 0' TERM INT

for service in xvfb wm browser browserd computerd; do
    case "$service" in
        xvfb|wm|browser) account=agentbrowser ;;
        *) account=agentui ;;
    esac
    supervise "$service" "$account" &
    supervisors+=("$!")
done

wait -n "${supervisors[@]}"
echo "A desktop service supervisor stopped" >&2
exit 1
