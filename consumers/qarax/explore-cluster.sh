#!/usr/bin/env bash
# Runs qarax's control plane and two nodes in out/qarax/qarax.ext4
# (consumers/qarax/build.sh) once per seed, with guest/scenario.py driving
# them (guest/cluster.sh), and reports the seeds under which the scenario
# failed, with how, and the command that reproduces a run.
#
#   consumers/qarax/explore-cluster.sh SEEDS [JOBS]
#
# SEEDS is seedvm explore's (1..24,40), and JOBS runs that many at a time
# (default 1), each with 2 GiB of guest memory. Results go in
# out/qarax/explore-cluster/: seedvm explore's summary.json, report.txt, and
# runs/ with a directory for each run, whose stdout has the scenario's steps
# and, after a failure, the logs of the control plane, the nodes and their
# VMMs.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
if [ $# -lt 1 ] || [ $# -gt 2 ]; then
	echo "usage: $0 SEEDS [JOBS]" >&2
	exit 2
fi
image=$repo/out/qarax/qarax.ext4
if [ ! -e "$image" ]; then
	echo "explore-cluster.sh: $image is missing; run consumers/qarax/build.sh first" >&2
	exit 1
fi
out=$repo/out/qarax/explore-cluster

rm -rf "$out"
mkdir -p "$out"
status=0
"$repo/target/release/seedvm" explore --seeds "$1" --jobs "${2:-1}" --out "$out/runs" \
	--kernel "$repo/out/vmlinux" --initramfs "$repo/out/initramfs.cpio" --memory 2048 \
	--disk "$image" --max-virtual-time 900s -- sh /qarax/cluster.sh >"$out/summary.json" || status=$?
if [ "$status" -gt 1 ]; then
	# Not a failed scenario: a run seedvm could not finish, or one seed's runs
	# that differ.
	echo "explore-cluster.sh: seedvm explore failed (exit $status); see $out/summary.json" >&2
	exit "$status"
fi

# Each run's "scenario.py: FAILED" lines, with the ids, VMs, nodes and ports
# in them made generic, so that a failure is counted with the same one under
# other seeds; a run that did not get to the end of cluster.sh is reported as
# unfinished.
total=$(jq '.runs | length' "$out/summary.json")
jq -r '.runs[] | "\(.seed) \(.stdout)"' "$out/summary.json" |
	while read -r seed stdout; do
		if ! grep -q '^cluster.sh: done' "$stdout"; then
			echo "$seed (unfinished)"
			continue
		fi
		sed -n 's/^scenario.py: FAILED //p' "$stdout" |
			sed -E 's/[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}/ID/g; s/\bvm[0-9]+/vmN/g; s/node[0-9]+/nodeN/g; s/:[0-9]{4,5}\b/:PORT/g' |
			sort -u | sed "s/^/$seed /"
	done |
	awk -v total="$total" '{ seed = $1; $1 = ""; failure = substr($0, 2); seeds[failure] = seeds[failure] " " seed; n[failure]++ }
		END { for (f in n) printf "%d of %d seeds (%s): %s\n", n[f], total, substr(seeds[f], 2), f }' |
	sort -rn >"$out/report.txt"
if [ -s "$out/report.txt" ]; then
	cat "$out/report.txt"
	echo "Reproduce a seed's run: $(jq -r '.runs[0].reproduce' "$out/summary.json" | sed 's/--seed [0-9]*/--seed N/')"
else
	echo "the scenario passed under all $total seeds" | tee "$out/report.txt"
fi
exit "$status"
