#!/usr/bin/env bash
# Builds out/qarax/qarax.ext4: the root image (out/rootfs/root.tar, from
# rootfs/build.sh) with qarax's tests, and the tools they run, over it.
#
#   consumers/qarax/build.sh QARAX
#
# QARAX is a qarax checkout. Its tests are built there (cargo test --no-run,
# with sqlx's offline query data) for x86_64-unknown-linux-musl, which its
# .cargo/config.toml sets: static binaries, which run on the Alpine guest as
# they are. They go in /qarax/tests, with guest.sh. They find files by the
# paths they were built at (CARGO_MANIFEST_DIR, CARGO_BIN_EXE_*), so the image
# also has the checkout's files, and the programs cargo built, at those paths.
# The tools are the packages consumers/qarax/lock pins.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
if [ $# -ne 1 ]; then
	echo "usage: $0 QARAX" >&2
	exit 2
fi
qarax=$(cd "$1" && pwd)
# The guest mounts empty file systems on /tmp and /run, over whatever the image
# has there.
hidden() { case $1/ in /tmp/* | /run/*) return 0 ;; esac; return 1; }
if hidden "$qarax"; then
	echo "build.sh: $qarax is under /tmp or /run, which the guest mounts afresh: its tests would not find its files; use a checkout elsewhere" >&2
	exit 1
fi
seedvm=$repo/target/release/seedvm
root=$repo/out/rootfs/root.tar
for f in "$seedvm" "$root"; do
	if [ ! -e "$f" ]; then
		echo "build.sh: $f is missing; build the VMM (cargo build --release -p seedvm), then rootfs/build.sh" >&2
		exit 1
	fi
done
out=$repo/out/qarax
stage=$out/stage
cache=$repo/out/rootfs/cache
mkdir -p "$out" "$cache"
. "$repo/rootfs/lock.sh"
fetch_lock "$here/lock"

rm -rf "$stage"
mkdir -p "$stage/qarax/tests" "$stage$qarax"
for apk in "${files[@]}"; do
	unpack_apk "$apk" "$stage"
done
install -m 755 "$here/guest.sh" "$stage/qarax/guest.sh"
# The checkout's files as they are now: tracked, and untracked but not ignored.
git -C "$qarax" ls-files -z --cached --others --exclude-standard |
	tar -C "$qarax" --null -T - -cf - | tar -C "$stage$qarax" -xf -

(cd "$qarax" && SQLX_OFFLINE=true cargo test --workspace --no-run --locked --message-format=json-render-diagnostics) >"$out/cargo.jsonl"
# Each test binary goes in /qarax/tests as CRATE.NAME-HASH, each other program
# at its own path; both without debug information, which would make the image
# several times the size.
jq -r 'select(.reason == "compiler-artifact" and .executable != null)
	| [(if .profile.test then "test" else "program" end), (.manifest_path | split("/") | .[-2]), .executable]
	| @tsv' "$out/cargo.jsonl" |
	while IFS=$'\t' read -r kind crate exe; do
		case $kind in
		test) dest=$stage/qarax/tests/$crate.${exe##*/} ;;
		program)
			if hidden "$exe"; then
				echo "build.sh: $exe is under /tmp or /run, which the guest mounts afresh; build to a target directory elsewhere" >&2
				exit 1
			fi
			dest=$stage$exe
			;;
		esac
		mkdir -p "$(dirname "$dest")"
		strip --strip-debug -o "$dest" "$exe"
	done

# Room for PostgreSQL and the tests' files.
"$seedvm" image import "$root" "$out/qarax.ext4" --size 4096 --add "$stage:/"
echo "build.sh: out/qarax/qarax.ext4, $(ls "$stage/qarax/tests" | wc -l) test binaries"
