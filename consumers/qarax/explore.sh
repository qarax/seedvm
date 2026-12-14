#!/usr/bin/env bash
# Runs qarax's tests in out/qarax/qarax.ext4 (consumers/qarax/build.sh) once
# per seed, but those consumers/qarax/skip lists, and reports which tests
# failed under which seeds, with the command that reproduces a run.
#
#   consumers/qarax/explore.sh SEEDS [JOBS]
#
# SEEDS is seedvm explore's (1..24,40), and JOBS runs that many at a time
# (default 1), each with 2 GiB of guest memory. A run is about 100 s of
# virtual time and two minutes on a laptop. The tests run four at a time in
# each binary, so the seed decides how they interleave. Results go in
# out/qarax/explore/: seedvm explore's summary.json, report.txt, and runs/
# with a directory for each run.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
if [ $# -lt 1 ] || [ $# -gt 2 ]; then
	echo "usage: $0 SEEDS [JOBS]" >&2
	exit 2
fi
image=$repo/out/qarax/qarax.ext4
if [ ! -e "$image" ]; then
	echo "explore.sh: $image is missing; run consumers/qarax/build.sh first" >&2
	exit 1
fi
out=$repo/out/qarax/explore
args=(--test-threads=4)
while read -r name _; do
	case $name in "" | "#"*) continue ;; esac
	args+=(--skip "$name")
done <"$here/skip"

rm -rf "$out"
mkdir -p "$out"
status=0
"$repo/target/release/seedvm" explore --seeds "$1" --jobs "${2:-1}" --out "$out/runs" \
	--kernel "$repo/out/vmlinux" --initramfs "$repo/out/initramfs.cpio" --memory 2048 \
	--disk "$image" --max-virtual-time 1200s -- sh /qarax/tests.sh "${args[@]}" >"$out/summary.json" || status=$?
if [ "$status" -gt 1 ]; then
	# Not a failing test: a run seedvm could not finish, or one seed's runs
	# that differ.
	echo "explore.sh: seedvm explore failed (exit $status); see $out/summary.json" >&2
	exit "$status"
fi

# "test NAME ... FAILED" lines, by test; a run that did not get to the end of
# tests.sh is reported as unfinished.
total=$(jq '.runs | length' "$out/summary.json")
jq -r '.runs[] | "\(.seed) \(.stdout)"' "$out/summary.json" |
	while read -r seed stdout; do
		grep -q '^tests.sh: done' "$stdout" || echo "(unfinished) $seed"
		sed -n "s/^test \(.*\) \.\.\. FAILED$/\1 $seed/p" "$stdout"
	done | sort -k1,1 -k2,2n |
	awk -v total="$total" '{ seeds[$1] = seeds[$1] " " $2; n[$1]++ }
		END { for (t in n) printf "%s failed under %d of %d seeds:%s\n", t, n[t], total, seeds[t] }' |
	sort >"$out/report.txt"
if [ -s "$out/report.txt" ]; then
	cat "$out/report.txt"
	echo "Reproduce a seed's run: $(jq -r '.runs[0].reproduce' "$out/summary.json" | sed 's/--seed [0-9]*/--seed N/')"
else
	echo "every test passed under all $total seeds" | tee "$out/report.txt"
fi
exit "$status"
