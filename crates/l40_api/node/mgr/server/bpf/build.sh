#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 ]]; then
    echo "usage: bash build.sh OUTPUT" >&2
    exit 2
fi

output=$(realpath -m -- "$1")
source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
build_dir=$(mktemp -d)
trap 'rm -rf -- "$build_dir"' EXIT
cd -- "$source_dir"

if [[ "$(rustc -vV | sed -n 's/^LLVM version: //p')" != 21.1.8 ||
      "$(clang-21 -dumpversion)" != 21.1.8 ||
      "$(bpf-linker --version)" != "bpf-linker 0.11.1" ]]; then
    echo "socket divert requires Rust and Clang with LLVM 21.1.8 and bpf-linker 0.11.1" >&2
    exit 1
fi

clang-21 -target bpfel -O2 -g -Wall -Wextra -Werror -emit-llvm \
    -I"/usr/include/$(cc -dumpmachine)" -c core.c -o "$build_dir/core.bc"
# Keep the kernel extern declaration and its arguments visible to the linker.
CARGO_TARGET_DIR="$build_dir/target" \
    CARGO_TARGET_BPFEL_UNKNOWN_NONE_RUSTFLAGS="-C target-cpu=v1 -C link-arg=--btf -C link-arg=--export=bpf_rdonly_cast -C link-arg=$build_dir/core.bc" \
    cargo build --locked --release --target bpfel-unknown-none -Z build-std=core

object="$build_dir/target/bpfel-unknown-none/release/space-ebpf-divert"
llvm-objdump-21 -hdr "$object" > "$build_dir/object.txt"
if ! grep -Fq '.BTF.ext' "$build_dir/object.txt" ||
   ! grep -Fq 'CO-RE <target_type_id>' "$build_dir/object.txt" ||
   ! grep -Fq 'CO-RE <enumval_value>' "$build_dir/object.txt" ||
   ! grep -Fq 'CO-RE <byte_off>' "$build_dir/object.txt"; then
    echo "socket divert object is missing required CO-RE relocations" >&2
    exit 1
fi
install -m 0644 -- "$object" "$output"
sha256sum -- "$output"
