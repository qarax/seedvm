#!/usr/bin/env bash
# Build the guest init and its helpers and pack them into out/initramfs.cpio with the kernel's
# gen_init_cpio (out/gen_init_cpio, made by kernel/build.sh), which writes
# device nodes without root. Every timestamp is 0, so the archive is a
# function of the binaries only.
#
#   scripts/mkinitramfs.sh
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"
cargo build --release -p guest-init --target x86_64-unknown-linux-musl
init=$repo/out/init
hazard=$repo/out/hazard
node=$repo/out/node
strip -o "$init" "$repo/target/x86_64-unknown-linux-musl/release/guest-init"
strip -o "$hazard" "$repo/target/x86_64-unknown-linux-musl/release/hazard"
strip -o "$node" "$repo/target/x86_64-unknown-linux-musl/release/node"

list=$repo/out/initramfs.list
cat >"$list" <<EOF
dir /dev 0755 0 0
nod /dev/console 0600 0 0 c 5 1
nod /dev/null 0666 0 0 c 1 3
nod /dev/zero 0666 0 0 c 1 5
nod /dev/urandom 0444 0 0 c 1 9
dir /proc 0755 0 0
dir /newroot 0755 0 0
file /init $init 0755 0 0
file /hazard $hazard 0755 0 0
file /node $node 0755 0 0
EOF
"$repo/out/gen_init_cpio" -t 0 "$list" >"$repo/out/initramfs.cpio"
echo "mkinitramfs.sh: out/initramfs.cpio ($(stat -c %s "$repo/out/initramfs.cpio") bytes)"
