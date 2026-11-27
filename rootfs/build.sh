#!/usr/bin/env bash
# Builds the guest's root filesystem, out/rootfs.ext4, without root and
# reproducibly: two builds are byte-identical.
#
#   rootfs/build.sh
#
# Every input is pinned: Alpine's minirootfs and packages by sha256 in
# rootfs/lock (fetched only from Alpine's official mirror, into
# out/rootfs/cache), and our files in rootfs/files. The packages are
# unpacked over the minirootfs without running their scripts (the users they
# would create are in rootfs/files/etc). The tree becomes a tar with sorted
# names, owner root and one timestamp, and mke2fs builds the ext4 image from
# that tar with a fixed UUID, hash seed and creation time. Last, seedvm
# indexes the image (out/rootfs.ext4.index), so the VMM must be built first.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
seedvm=$here/../target/release/seedvm
if [ ! -x "$seedvm" ]; then
	echo "build.sh: $seedvm is missing; build it first (cargo build --release -p seedvm), it indexes the image" >&2
	exit 1
fi
out=$here/../out/rootfs
cache=$out/cache
stage=$out/stage
# 2026-01-01 00:00:00 UTC: what the guest's clock shows at virtual time zero.
epoch=1767225600
# "seedvm" in hex, then a fixed tail.
uuid=73656564-766d-4072-8f6f-746673000001
size=2G
mkdir -p "$cache"

files=()
while read -r url sha; do
	[ "$url" = "#" ] && continue
	f=$cache/${url##*/}
	if [ ! -e "$f" ]; then
		curl -fsSL -o "$f.part" "$url"
		mv "$f.part" "$f"
	fi
	if ! echo "$sha  $f" | sha256sum -c --quiet --status; then
		echo "build.sh: $f does not have the sha256 rootfs/lock pins ($sha)" >&2
		exit 1
	fi
	files+=("$f")
done <"$here/lock"

rm -rf "$stage"
mkdir -p "$stage"
tar -xpzf "${files[0]}" -C "$stage"
for apk in "${files[@]:1}"; do
	tar -xpzf "$apk" -C "$stage" --warning=no-unknown-keyword \
		--exclude=.PKGINFO --exclude='.SIGN.*' --exclude='.pre-*' --exclude='.post-*' --exclude=.trigger
done
# The user postgresql-common's install script would create (Alpine fixes its
# IDs at 70).
echo 'postgres:x:70:70:PostgreSQL user:/var/lib/postgresql:/bin/sh' >>"$stage/etc/passwd"
echo 'postgres:x:70:postgres' >>"$stage/etc/group"
echo 'postgres:!::0:::::' >>"$stage/etc/shadow"
cp -r --no-preserve=ownership,timestamps "$here/files/." "$stage/"

tar --sort=name --format=gnu --numeric-owner --owner=0 --group=0 --mtime=@"$epoch" \
	-cf "$out/root.tar" -C "$stage" .
rm -f "$out/rootfs.ext4.part"
SOURCE_DATE_EPOCH=$epoch E2FSPROGS_FAKE_TIME=$epoch mke2fs -q -F -t ext4 -L seedvm-root -U "$uuid" \
	-E hash_seed="$uuid",root_owner=0:0 -d "$out/root.tar" "$out/rootfs.ext4.part" "$size"
mv "$out/rootfs.ext4.part" "$here/../out/rootfs.ext4"
"$seedvm" index "$here/../out/rootfs.ext4"
echo "build.sh: out/rootfs.ext4 ($(sha256sum <"$here/../out/rootfs.ext4" | cut -c1-16))"
