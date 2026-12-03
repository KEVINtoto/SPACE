#!/bin/sh
set -eu

case "${1-}" in
    firecracker|docker) platform=$1 ;;
    *) echo "usage: install.sh firecracker|docker" >&2; exit 2 ;;
esac

assets=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
staging=$(dirname -- "$assets")
lib=/usr/local/lib/agent-sandbox
browser_data=/var/lib/agentbrowser
cd /

getent passwd user >/dev/null
if [ "$(id -u user)" -eq 0 ]; then
    echo "the guest user must have a non-root UID" >&2
    exit 1
fi
rm -f /etc/sudoers.d/user
if id -nG user | tr ' ' '\n' | grep -qx sudo; then
    gpasswd -d user sudo
fi

groupadd --system agentws
groupadd --system agentdesktop
useradd --system --user-group --home-dir "$browser_data/home" --shell /usr/sbin/nologin agentbrowser
useradd --system --user-group --home-dir /run/agentui --shell /usr/sbin/nologin agentui
usermod -aG agentws user
usermod -aG agentdesktop agentbrowser
usermod -aG agentdesktop,agentws agentui

install -d -o root -g agentdesktop -m 0750 "$browser_data"
install -d -o agentbrowser -g agentbrowser -m 0700 "$browser_data/home" "$browser_data/browser-profile"
install -d -o root -g agentdesktop -m 2770 "$browser_data/downloads" "$browser_data/uploads"
install -d -o user -g agentws -m 2770 /home/user/workspace

if [ ! -x /opt/space-chromium/chrome ]; then
    if [ "$platform" = firecracker ]; then
        chromium=$(HOME=/home/user node -p "require('/opt/playwright/node_modules/playwright-core').chromium.executablePath()")
        [ -x "$chromium" ]
        case "$chromium" in
            /home/user/.cache/ms-playwright/chromium-*/chrome-*/chrome) ;;
            *) echo "unexpected Playwright Chromium path" >&2; exit 1 ;;
        esac
    else
        set -- /home/user/.cache/ms-playwright/chromium-*/chrome-*/chrome
        [ "$#" -eq 1 ] && [ -x "$1" ]
        chromium=$1
    fi
    install -d -o root -g root -m 0755 /opt/space-chromium
    cp -a -- "$(dirname -- "$chromium")"/. /opt/space-chromium/
fi
chown -R root:root /opt/space-chromium
chmod -R a+rX,go-w /opt/space-chromium
find /opt/space-chromium -type f -perm /6000 -exec chmod a-s {} +
chmod 0755 /opt/space-chromium
ln -sf /opt/space-chromium/chrome /usr/local/bin/space-chromium
rm -rf /home/user/.cache/ms-playwright

install -d -o root -g root -m 0755 "$lib" /etc/nftables.d
install -o root -g root -m 0755 "$assets/init.sh" "$assets/launch" "$assets/exec-after-init" "$lib/"
install -o root -g root -m 0644 "$assets/agent-sandbox.nft" /etc/nftables.d/agent-sandbox.nft
# Playwright Chromium has used both unbranded and Chrome for Testing builds.
for directory in /etc/chromium /etc/opt/chrome_for_testing; do
    install -D -o root -g root -m 0644 "$assets/chromium-policy.json" "$directory/policies/managed/agent-sandbox.json"
done

for binary in agent-browserd agent-computerd agent-guest-ctl; do
    install -o root -g agentui -m 0750 "$staging/bin/$binary" "/usr/local/bin/$binary"
done
setcap cap_net_bind_service=ep /usr/local/bin/agent-browserd
setcap cap_net_bind_service=ep /usr/local/bin/agent-computerd

if [ "$platform" = firecracker ]; then
    units=/etc/systemd/system
    install -d "$units/space.target.requires" "$units/spaced.service.d" "$units/space-workloads.service.d"
    cat > "$units/agent-sandbox-init.service" <<'UNIT'
[Unit]
Description=Initialize SPACE desktop isolation
DefaultDependencies=no
Requires=local-fs.target
After=local-fs.target
Before=spaced.service space.target shutdown.target
Conflicts=shutdown.target

[Service]
Type=oneshot
RemainAfterExit=yes
TimeoutStartSec=30
ExecStart=/usr/local/lib/agent-sandbox/init.sh
UNIT
    ln -sf ../agent-sandbox-init.service "$units/space.target.requires/agent-sandbox-init.service"
    cat > "$units/spaced.service.d/10-agent-init.conf" <<'UNIT'
[Unit]
Requires=agent-sandbox-init.service
After=agent-sandbox-init.service
UNIT
    cat > "$units/space-workloads.service.d/10-agent-limits.conf" <<'UNIT'
[Service]
MemoryMax=50%
TasksMax=512
CPUWeight=50
UNIT
    # The seed masks tmp.mount. Replace its mask with a local, bounded mount.
    rm -f "$units/tmp.mount"
    cat > "$units/tmp.mount" <<'UNIT'
[Unit]
Description=Bounded temporary storage for the SPACE desktop

[Mount]
What=tmpfs
Where=/tmp
Type=tmpfs
Options=mode=1777,nosuid,nodev,size=512M
UNIT
    install -d "$units/local-fs.target.requires"
    ln -sf ../tmp.mount "$units/local-fs.target.requires/tmp.mount"
fi
