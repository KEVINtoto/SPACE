#!/bin/sh
set -eu

init_dir=/run/agent-init
authority=/run/agentbrowser/Xauthority
install -d -o root -g root -m 0755 "$init_dir"
rm -f "$init_dir/ready"
install -d -o agentui -g agentui -m 0700 /run/agentui /run/agentui/req /run/agentui/resp
install -d -o root -g agentdesktop -m 0750 /run/agentbrowser
install -d -o root -g root -m 1777 /tmp/.X11-unix

cookie_file=$(mktemp /run/agentbrowser/.Xauthority.XXXXXX)
rules=$(mktemp "$init_dir/.firewall.XXXXXX")
trap 'rm -f "$cookie_file" "$rules"' EXIT
trap 'exit 1' HUP INT TERM

cookie=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
test "${#cookie}" -eq 32
# Pass the cookie on stdin so other guest UIDs cannot read it from argv.
printf 'add :99 MIT-MAGIC-COOKIE-1 %s\n' "$cookie" | xauth -q -f "$cookie_file"
unset cookie
test -s "$cookie_file"
chown agentbrowser:agentui "$cookie_file"
chmod 0640 "$cookie_file"
mv -f "$cookie_file" "$authority"

port_floor=/proc/sys/net/ipv4/ip_unprivileged_port_start
if [ "$(cat "$port_floor")" -lt 1024 ]; then
    echo 1024 > "$port_floor" || {
        echo "set net.ipv4.ip_unprivileged_port_start=1024 before starting the desktop" >&2
        exit 1
    }
fi
test "$(cat "$port_floor")" -ge 1024
# Replace only the desktop table, in a single nft transaction.
if nft list table inet space_agent_sandbox >/dev/null 2>&1; then
    printf 'delete table inet space_agent_sandbox\n' > "$rules"
fi
cat /etc/nftables.d/agent-sandbox.nft >> "$rules"
nft -f "$rules"

install -o root -g root -m 0644 /dev/null "$init_dir/.ready"
mv -f "$init_dir/.ready" "$init_dir/ready"
