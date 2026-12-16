# SPDX-License-Identifier: Apache-2.0
"""Exercise the Aya prototype and boot a TAP-connected Firecracker guest."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import select
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time


TRANSPARENT_IP = "198.51.100.10"
PEER_IP = "198.18.0.2"
GUEST_DEST = "203.0.113.10"
ECHO_PORT = 18080
TCP_CLIENT_PORT = 18079
RULES = """\
table ip space_ebpf_test {
    counter tcp_divert {}
    counter udp_divert {}
    counter timewait_seen {}
    counter timewait_divert {}
    counter unexpected_divert {}
    counter udp_reassembled {}
    counter tcp_tproxy {}
    counter udp_tproxy {}
    chain guards {
        type filter hook prerouting priority -175; policy accept;
        iifname "tap0" ip saddr != 192.0.2.2 drop
        iifname "uplink" udp dport 18080 ip length > 1500 counter name udp_reassembled
    }
    chain proxy {
        type filter hook prerouting priority -150; policy accept;
        meta mark & 0x7fffffff == 2 return
        iifname "tap0" meta l4proto tcp tproxy to :15001 counter name tcp_tproxy meta mark set 1 accept
        iifname "tap0" meta l4proto udp tproxy to :15002 counter name udp_tproxy meta mark set 1 accept
    }
    chain divert {
        type filter hook prerouting priority -149; policy accept;
        tcp dport 18080 tcp sequence 0 counter name timewait_seen
        tcp dport 18080 tcp sequence 0 meta mark & 0x80000000 != 0 counter name timewait_divert
        tcp dport { 18081, 18082 } meta mark & 0x80000000 != 0 counter name unexpected_divert
        udp dport { 18081, 18082 } meta mark & 0x80000000 != 0 counter name unexpected_divert
        meta l4proto tcp meta mark & 0x80000000 != 0 counter name tcp_divert meta mark set 1 accept
        meta l4proto udp meta mark & 0x80000000 != 0 counter name udp_divert meta mark set 1 accept
    }
    chain transit {
        type filter hook forward priority 0; policy drop;
    }
}
"""
NATIVE = """\
table ip space_ebpf_native {
    chain divert {
        type filter hook prerouting priority -149; policy accept;
        meta l4proto tcp socket transparent 1 meta mark set 1 accept
        meta l4proto udp socket transparent 1 meta mark set 1 accept
    }
}
"""
CLIENT = """\
import socket, sys
kind, dest, port, expectation, tcp_client_port = sys.argv[1:]
with socket.socket(socket.AF_INET, getattr(socket, kind)) as sock:
    blocked = expectation != 'echo'
    payload = b'divert'
    if expectation == 'fragmented':
        sock.setsockopt(socket.IPPROTO_IP, 10, 0)  # IP_MTU_DISCOVER, IP_PMTUDISC_DONT
        payload = b'd' * 2000
    sock.settimeout(0.6 if blocked else 3)
    stream = kind == 'SOCK_STREAM'
    if stream and not blocked:
        sock.bind(('', int(tcp_client_port)))
    try:
        sock.connect((dest, int(port)))
        if stream and blocked:
            raise SystemExit('unexpected TCP handshake')
        sock.sendall(payload)
        actual = sock.recv(6, socket.MSG_WAITALL)
    except OSError:
        if blocked:
            sys.exit(0)
        raise
    if blocked or actual != payload:
        raise SystemExit(f'unexpected delivery: {actual!r}, wanted {expectation}')
    if stream and sock.recv(1):
        raise SystemExit('expected server to close first')
"""

TIMEWAIT_ACK = """\
import socket, struct, sys
source, destination, sport, dport = sys.argv[1:]
tcp = struct.pack('!HHIIHHHH', int(sport), int(dport), 0, 0, 0x5010, 0, 0, 0)
pseudo = socket.inet_aton(source) + socket.inet_aton(destination)
pseudo += struct.pack('!BBH', 0, socket.IPPROTO_TCP, len(tcp))
words = pseudo + tcp
checksum = sum(struct.unpack('!' + 'H' * (len(words) // 2), words))
while checksum > 0xffff:
    checksum = (checksum & 0xffff) + (checksum >> 16)
tcp = tcp[:16] + struct.pack('!H', checksum ^ 0xffff) + tcp[18:]
with socket.socket(socket.AF_INET, socket.SOCK_RAW, socket.IPPROTO_TCP) as sock:
    sock.bind((source, 0))
    sock.sendto(tcp, (destination, 0))
"""


def command(*args, input_text=None, check=True, timeout=10):
    return subprocess.run(
        args, input=input_text, capture_output=True, text=True, check=check, timeout=timeout
    )


@contextmanager
def child(*args, **kwargs):
    with subprocess.Popen(args, **kwargs) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def client(peer, kind, port, expectation):
    command(
        "nsenter", "--target", str(peer), "--net", "--", sys.executable,
        "-c", CLIENT, kind.name, TRANSPARENT_IP, str(port), expectation, str(TCP_CLIENT_PORT),
    )


def listener(kind, ip, port, transparent=True):
    sock = socket.socket(socket.AF_INET, kind)
    try:
        option = socket.IP_TRANSPARENT if transparent else 15  # IP_FREEBIND
        sock.setsockopt(socket.IPPROTO_IP, option, 1)
        sock.settimeout(10)
        sock.bind((ip, port))
        if kind == socket.SOCK_STREAM:
            sock.listen(8)
        return sock
    except BaseException:
        sock.close()
        raise


def tcp_echo(listener, size):
    conn, _ = listener.accept()
    with conn:
        conn.settimeout(3)
        data = conn.recv(size, socket.MSG_WAITALL)
        if len(data) != size:
            raise RuntimeError(f"short TCP payload: {data!r}")
        conn.sendall(data)


def udp_echo(listener, reply):
    data, address = listener.recvfrom(64)
    reply.sendto(data, address)


def setup_links(peer):
    peer_namespace = Path(f"/proc/{peer}/ns/net")
    deadline = time.monotonic() + 3
    while os.path.samefile("/proc/self/ns/net", peer_namespace):
        if time.monotonic() >= deadline:
            raise RuntimeError("peer did not enter its own network namespace")
        time.sleep(0.01)

    command("ip", "link", "set", "lo", "up")
    command("ip", "link", "add", "uplink", "type", "veth", "peer", "name", "client0")
    command("ip", "link", "set", "client0", "netns", str(peer))
    command("ip", "addr", "add", "198.18.0.1/30", "dev", "uplink")
    command("ip", "link", "set", "uplink", "up")
    net = ("nsenter", "--target", str(peer), "--net", "--")
    command(*net, "ip", "addr", "add", f"{PEER_IP}/30", "dev", "client0")
    command(*net, "ip", "link", "set", "client0", "up")
    command(*net, "ip", "route", "add", f"{TRANSPARENT_IP}/32", "via", "198.18.0.1")
    command("ip", "tuntap", "add", "dev", "tap0", "mode", "tap")
    command("ip", "addr", "add", "192.0.2.1/24", "dev", "tap0")
    command("ip", "link", "set", "tap0", "up")
    command("ip", "-4", "rule", "add", "fwmark", "1", "lookup", "100")
    command("ip", "-4", "route", "add", "local", "default", "dev", "lo", "table", "100")


def write_initramfs(output, program):
    # newc, with a console node so PID 1 has usable stdio before devtmpfs.
    for ino, (name, mode, payload, major, minor) in enumerate((
        ("dev", stat.S_IFDIR | 0o755, b"", 0, 0),
        ("dev/console", stat.S_IFCHR | 0o600, b"", 5, 1),
        ("init", stat.S_IFREG | 0o755, program, 0, 0),
        ("TRAILER!!!", 0, b"", 0, 0),
    ), 1):
        name_bytes = name.encode() + b"\0"
        fields = (ino, mode, 0, 0, 1, 0, len(payload), 0, 0, major, minor, len(name_bytes), 0)
        output.write(b"070701" + "".join(f"{value:08x}" for value in fields).encode())
        output.write(name_bytes)
        output.write(b"\0" * (-output.tell() % 4))
        output.write(payload)
        output.write(b"\0" * (-output.tell() % 4))


def boot(args, workers):
    with tempfile.TemporaryDirectory(prefix="space-ebpf-firecracker-") as tmp, ExitStack() as stack:
        directory = Path(tmp)
        initrd = directory / "initramfs.cpio"
        with initrd.open("wb") as archive:
            write_initramfs(archive, args.guest_init.read_bytes())
        config = directory / "firecracker.json"
        config.write_text(json.dumps({
            "boot-source": {
                "kernel_image_path": str(args.kernel.resolve()),
                "initrd_path": str(initrd),
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off rdinit=/init",
            },
            "drives": [],
            "machine-config": {"vcpu_count": 1, "mem_size_mib": 128},
            "network-interfaces": [{
                "iface_id": "eth0", "host_dev_name": "tap0", "guest_mac": "02:00:00:00:00:02",
            }],
        }))
        tcp = stack.enter_context(listener(socket.SOCK_STREAM, "0.0.0.0", 15001))
        udp = stack.enter_context(listener(socket.SOCK_DGRAM, "0.0.0.0", 15002))
        udp_reply = stack.enter_context(listener(socket.SOCK_DGRAM, GUEST_DEST, ECHO_PORT))
        tcp_result = workers.submit(tcp_echo, tcp, len(b"firecracker\0"))
        udp_result = workers.submit(udp_echo, udp, udp_reply)
        result = command(str(args.firecracker.resolve()), "--no-api", "--config-file", str(config),
                         check=False, timeout=20)
        log = result.stdout + result.stderr
        if result.returncode or "SPACE_FIRECRACKER_TCP_UDP_OK" not in log:
            raise RuntimeError(f"Firecracker boot/echo failed ({result.returncode}):\n{log}")
        tcp_result.result()
        udp_result.result()
        print("Firecracker guest booted, echoed TCP/UDP over TAP, and rebooted", flush=True)


def counters(nft):
    data = json.loads(command(nft, "-j", "list", "table", "ip", "space_ebpf_test").stdout)
    return {entry["counter"]["name"]: entry["counter"]["packets"]
            for entry in data["nftables"] if "counter" in entry}


def verify_timewait(peer, nft):
    local = f"{struct.unpack('=I', socket.inet_aton(TRANSPARENT_IP))[0]:08X}:{ECHO_PORT:04X}"
    remote = f"{struct.unpack('=I', socket.inet_aton(PEER_IP))[0]:08X}:{TCP_CLIENT_PORT:04X}"
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        if any(line.split()[1:4] == [local, remote, "06"]
               for line in Path("/proc/net/tcp").read_text().splitlines()[1:]):
            break
        time.sleep(0.02)
    else:
        raise RuntimeError("the server did not enter TIME_WAIT")

    command(
        "nsenter", "--target", str(peer), "--net", "--", sys.executable,
        "-c", TIMEWAIT_ACK, PEER_IP, TRANSPARENT_IP, str(TCP_CLIENT_PORT), str(ECHO_PORT),
    )
    deadline = time.monotonic() + 3
    while True:
        observed = counters(nft)
        if observed["timewait_seen"] == observed["timewait_divert"] == 1:
            break
        if time.monotonic() >= deadline:
            raise RuntimeError(f"the TIME_WAIT socket did not divert the TCP packet: {observed}")
        time.sleep(0.02)
    print("Aya diverted a packet for the transparent TIME_WAIT socket", flush=True)


def run(args):
    if os.geteuid() != 0:
        raise RuntimeError("run with sudo unshare --net --")
    if os.path.samefile("/proc/1/ns/net", "/proc/self/ns/net"):
        raise RuntimeError("refusing to run outside a disposable network namespace")

    with child("unshare", "--net", "--", "sleep", "120") as peer:
        setup_links(peer.pid)
        # The final handshake ACK must match a request socket in this namespace.
        syncookies = Path("/proc/sys/net/ipv4/tcp_syncookies")
        if syncookies.exists():
            syncookies.write_text("0\n")
        baseline = command(args.nft, "--check", "-f", "-", input_text=NATIVE, check=False)
        if baseline.returncode and "No such file or directory" not in baseline.stderr:
            raise RuntimeError(f"native nft socket check failed:\n{baseline.stderr}")
        print("native nft_socket " + ("unavailable (ENOENT)" if baseline.returncode else "available"),
              flush=True)
        command(args.nft, "-f", "-", input_text=RULES)

        with ExitStack() as stack:
            tcp = stack.enter_context(listener(socket.SOCK_STREAM, TRANSPARENT_IP, ECHO_PORT))
            udp = stack.enter_context(listener(socket.SOCK_DGRAM, TRANSPARENT_IP, ECHO_PORT))
            for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                stack.enter_context(listener(kind, TRANSPARENT_IP, ECHO_PORT + 1, transparent=False))
                client(peer.pid, kind, ECHO_PORT, "blocked")

            with child(args.loader, args.object, "uplink", "tap0", stdin=subprocess.PIPE,
                       stdout=subprocess.PIPE, text=True) as loader, ThreadPoolExecutor(2) as workers:
                readable, _, _ = select.select([loader.stdout], [], [], 10)
                if not readable or loader.stdout.readline().strip() != "ready":
                    raise RuntimeError("Aya loader did not attach the TC ingress filter")

                tcp_result = workers.submit(tcp_echo, tcp, len(b"divert"))
                udp_result = workers.submit(udp_echo, udp, udp)
                client(peer.pid, socket.SOCK_STREAM, ECHO_PORT, "echo")
                client(peer.pid, socket.SOCK_DGRAM, ECHO_PORT, "echo")
                tcp_result.result()
                udp_result.result()
                positive = counters(args.nft)
                if positive["tcp_divert"] < 3 or positive["udp_divert"] < 1:
                    raise RuntimeError(f"expected positive divert counters: {positive}")
                for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                    client(peer.pid, kind, ECHO_PORT + 1, "blocked")
                    client(peer.pid, kind, ECHO_PORT + 2, "blocked")
                if counters(args.nft)["unexpected_divert"]:
                    raise RuntimeError("ordinary or missing socket was marked for local delivery")
                print(f"Aya transparent TCP/UDP pass and negative controls blocked: {positive}",
                      flush=True)
                tcp.close()
                verify_timewait(peer.pid, args.nft)

                client(peer.pid, socket.SOCK_DGRAM, ECHO_PORT, "fragmented")
                fragmented = counters(args.nft)
                udp_ready, _, _ = select.select([udp], [], [], 0)
                if (fragmented["udp_reassembled"] != 1 or udp_ready or
                        fragmented["udp_divert"] != positive["udp_divert"]):
                    raise RuntimeError(f"unexpected fragment handling: {fragmented}")
                print("fragmented UDP reached nft after reassembly with no TC divert mark",
                      flush=True)

                if args.firecracker is not None:
                    boot(args, workers)
                    final = counters(args.nft)
                    if final["tcp_tproxy"] < 1 or final["udp_tproxy"] < 1:
                        raise RuntimeError(f"guest traffic missed the nft TPROXY path: {final}")
                    print(f"nft counters after boot: {final}", flush=True)

                loader.stdin.close()
                if loader.wait(timeout=3):
                    raise RuntimeError("Aya loader did not exit after EOF")
            for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                client(peer.pid, kind, ECHO_PORT, "blocked")
            print("closing the Aya links removed the divert behavior", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--nft", default="nft")
    parser.add_argument("--loader", type=Path, required=True)
    parser.add_argument("--object", type=Path, required=True)
    parser.add_argument("--firecracker", type=Path)
    parser.add_argument("--kernel", type=Path)
    parser.add_argument("--guest-init", type=Path)
    args = parser.parse_args()
    vm_args = (args.firecracker, args.kernel, args.guest_init)
    if any(vm_args) and not all(vm_args):
        parser.error("--firecracker, --kernel, and --guest-init must be supplied together")
    try:
        run(args)
    except subprocess.CalledProcessError as error:
        raise SystemExit(f"{error}\n{error.stderr}") from error
