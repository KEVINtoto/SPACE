# Transparent socket matching with eBPF

SPACE defaults to the nftables `socket transparent` expression. The optional
eBPF backend uses Aya to load one CO-RE classifier against the Linux host's
kernel BTF. Its Rust code parses packets and manages socket references. A C
shim reads the transparent flag from full, request, and TIME_WAIT sockets
using fields and enum values from the target kernel.

Node-manager attaches the classifier as a device-owned ingress filter on
`tap0` and the sandbox veth. The classifier records a transparent socket
match in the high bit of the packet mark. The nftables divert chain consumes
that bit at priority `-149`, after the source guard and TPROXY rules, and
sends matching packets to local routing table `100` using mark `1`.
Filters survive gateway and node-manager restarts. Slot reset removes the
filters before reuse, and deleting the devices also removes their filters.

The eBPF backend covers unfragmented IPv4 TCP and UDP. TC ingress runs
before IPv4 reassembly and conntrack. Use native socket matching if the
deployment needs fragment reassembly before matching, an skb's already
attached socket, or conntrack's original tuple for certain SNAT replies.
[Native socket expression](https://github.com/torvalds/linux/blob/v6.18/net/netfilter/nft_socket.c#L76-L123)

## Enable the backend

Set `SPACE_KIND_EBPF=true` when running `infra/space/kind/scripts/up.sh`, or
set `ebpf: true` in the local node-manager chart. The chart sets
`SPACE_NODEMGR_EBPF_OBJECT=/opt/space/lib/space-ebpf-divert.bpf.o`. A
standalone node-manager built with the `ebpf` feature accepts the same
environment variable and requires an absolute path.

The host needs kernel BTF, the `bpf_rdonly_cast` kfunc, the TC `clsact` and
`bpf` classifiers, and nftables `tproxy`. Failures to read BTF, load the
classifier, attach it, or install the firewall rules surface during sandbox
network setup. Use the same backend settings on each node eligible to restore
a sandbox from this deployment.

For upgrades or rollbacks between versions of the eBPF worker, deploy the
matching worker image and chart together. Drain sandbox leases before
changing an opted-in node to the native backend. The native rules and
firewall configuration hash remain compatible with earlier releases.

## Run the standalone probe

Use the same BPF object on each Linux host in the matrix. The worker's
`ebpf` Docker stage builds it with a pinned toolchain. For a host build, use
Clang and LLVM tools 21.1.8, bpf-linker 0.11.1 built against LLVM 21, and
libbpf development headers. The BPF crate pins nightly Rust and rust-src.

```sh
work_dir=$(mktemp -d)
fixture=scripts/netgtw/ebpf

CARGO_TARGET_DIR="$work_dir/target" cargo build --locked --manifest-path "$fixture/Cargo.toml"
bash crates/l40_api/node/mgr/server/bpf/build.sh "$work_dir/divert.bpf.o"

sudo unshare --net -- python3 "$fixture/verify.py" \
    --loader "$work_dir/target/debug/space-ebpf-divert" --object "$work_dir/divert.bpf.o"
```

The fixture uses synthetic addresses in disposable network namespaces and
requires kernel BTF, `/dev/net/tun`, `nft`, `ip`, `unshare`, and `nsenter`.
It reports native socket matching availability and exercises transparent TCP
and UDP, TCP request and TIME_WAIT sockets, ordinary and missing sockets,
fragment handling, and detachment.
The fixture detaches its TC filters on exit. The worker's device-owned
filters persist across gateway and node-manager restarts.

For a direct Firecracker boot and TAP echo test, compile the fixture init
program and add `--firecracker`, `--kernel`, and `--guest-init` to the
same command. This requires `/dev/kvm`, a local x86_64 Firecracker binary
and guest kernel, and a C compiler with static libc.

```sh
cc -O2 -Wall -Wextra -Werror -static "$fixture/guest-init.c" -o "$work_dir/guest-init"
```
