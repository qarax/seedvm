#!/usr/bin/env bash
# Fetch, verify, patch, configure and build the seedvm guest kernel, then check
# that vmlinux, and the vDSO embedded in it, contain no RDTSC or RDTSCP outside
# kernel/rdtsc-allowlist and kernel/rdtsc-allowlist-vdso, and that every IDT
# entry stub reaches the VMM's entry breakpoint (kernel/check-entry.sh).
#
#   kernel/build.sh
#
# Output: out/vmlinux and out/gen_init_cpio. The kernel tree and the build
# directory live under out/kernel/ (gitignored).
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(dirname "$here")
version=6.16.9
# sha256 of linux-$version.tar.xz; a download is also checked against
# kernel.org's published sha256sums.asc.
sha256=7ac8c8a3cf05476375deaaa85dfcee095a826ffe557b437f43774fc3b64ce58d
cdn=https://cdn.kernel.org/pub/linux/kernel/v6.x

work=$repo/out/kernel
tarball=$work/linux-$version.tar.xz
src=$work/linux-$version
build=$work/build
applied=$work/applied-patches

mkdir -p "$work"
# Only a download needs the network: the tarball kept is checked against the
# pinned hash on every run.
if [ ! -f "$tarball" ]; then
	curl -fsSL -o "$work/sha256sums.asc" "$cdn/sha256sums.asc"
	published=$(awk -v f="linux-$version.tar.xz" '$2 == f { print $1 }' "$work/sha256sums.asc")
	if [ "$published" != "$sha256" ]; then
		echo "build.sh: kernel.org publishes sha256 '$published' for linux-$version.tar.xz, expected $sha256" >&2
		exit 1
	fi
	curl -fsSL -o "$tarball.part" "$cdn/linux-$version.tar.xz"
	echo "$sha256  $tarball.part" | sha256sum --quiet -c -
	mv "$tarball.part" "$tarball"
fi
echo "$sha256  $tarball" | sha256sum --quiet -c -

if [ ! -d "$src" ]; then
	tar -C "$work" -xf "$tarball"
	rm -rf "$applied"
	mkdir -p "$applied"
fi

# Bring the tree from the patch set applied last time to the current one:
# reverse the old patches, apply the new ones. Reversing (rather than
# re-extracting) gives every file a patch touched a fresh mtime, so the
# incremental build recompiles exactly what changed. $applied holds exactly
# the patches the tree has, at every point the script can stop: each patch
# is tried first (--dry-run), so a failing one changes nothing, and the
# record follows each patch as it goes on or comes off.
if ! diff -r "$applied" "$here/patches" >/dev/null; then
	mkdir -p "$applied"
	for p in $(ls -r "$applied"/*.patch 2>/dev/null); do
		patch -d "$src" -p1 -R --batch --quiet --dry-run <"$p" >/dev/null
		patch -d "$src" -p1 -R --batch --quiet <"$p"
		rm "$p"
	done
	for p in "$here"/patches/*.patch; do
		patch -d "$src" -p1 --forward --batch --quiet --dry-run <"$p" >/dev/null
		patch -d "$src" -p1 --forward --batch --quiet <"$p"
		cp "$p" "$applied/"
	done
fi

# Reproducible: the guest prints these in its banner.
export KBUILD_BUILD_USER=seedvm KBUILD_BUILD_HOST=seedvm KBUILD_BUILD_VERSION=1
export KBUILD_BUILD_TIMESTAMP="Thu Sep 25 00:00:00 UTC 2025"
# As many jobs as a Cargo build would use, or one per core.
jobs=${CARGO_BUILD_JOBS:-$(nproc)}
make -C "$src" O="$build" ARCH=x86_64 KCONFIG_ALLCONFIG="$here/seedvm.config" allnoconfig >/dev/null

# Every option the fragment sets must be in .config as written, and every
# option it disables must not be set (absent is fine: its dependencies are off).
bad=0
while IFS= read -r line; do
	case "$line" in
	CONFIG_*=*)
		if ! grep -qxF "$line" "$build/.config"; then
			echo "build.sh: .config lacks '$line'" >&2
			bad=1
		fi
		;;
	"# CONFIG_"*" is not set")
		opt=${line#\# }
		opt=${opt%% *}
		if grep -q "^$opt=" "$build/.config"; then
			echo "build.sh: .config sets $opt, which the fragment disables" >&2
			bad=1
		fi
		;;
	esac
done <"$here/seedvm.config"
if [ "$bad" -ne 0 ]; then
	exit 1
fi

make -C "$src" O="$build" ARCH=x86_64 -j"$jobs" vmlinux

"$here/check-rdtsc.sh" "$build/vmlinux" "$here/rdtsc-allowlist"
"$here/check-rdtsc.sh" "$build/arch/x86/entry/vdso/vdso64.so.dbg" "$here/rdtsc-allowlist-vdso"
"$here/check-entry.sh" "$build/vmlinux" "$here/entry-allowlist"

cp "$build/vmlinux" "$repo/out/vmlinux"
cp "$build/usr/gen_init_cpio" "$repo/out/gen_init_cpio"
echo "build.sh: out/vmlinux ready"
