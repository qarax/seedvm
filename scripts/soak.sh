#!/usr/bin/env bash
# Counter soak: long same-seed boots, each well over 2e11 guest instructions,
# quiet and perturbed (as in experiment.sh part C), compared run by run.
#
#   scripts/soak.sh [QUIET] [PERTURBED] [SCALE] [seedvm run options...]
#
# Defaults: 10 quiet boots, 5 perturbed, seedvm.scale=270 (about 2.1e11
# instructions a boot). Every boot writes a per-exit log; a log is kept only
# when its boot disagrees with the first one, and then `seedvm diff` runs on
# it. Results land in out/soak/, the verdicts in out/soak/report.txt.
set -euo pipefail

quiet=${1:-10}
perturbed=${2:-5}
scale=${3:-270}
shift $(($# < 3 ? $# : 3))
extra=("$@")
cpu=${SEEDVM_CPU:-2}
out=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/out/soak
rm -rf "$out"
mkdir -p "$out"
# shellcheck source=scripts/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
: >"$report"
opts=(--append "seedvm.scale=$scale" "${extra[@]}")

say "seedvm counter soak, $(date -u +%Y-%m-%dT%H:%M:%SZ), CPU $cpu, scale $scale, options ${opts[*]}"
say "kernel $(sha256sum <"$kernel" | cut -c1-16), initramfs $(sha256sum <"$initramfs" | cut -c1-16)"
table=$out/runs.tsv
first_trace=""

# record NAME: add the boot to the table, print it, and keep its log only
# when it disagrees with the first boot.
record() {
	local name=$1 trace
	row "$name" >>"$table"
	trace=$(values trace <(row "$name"))
	say "  $name $(sed 's/^seedvm: //' "$out/$name.summary")"
	if [ -z "$first_trace" ]; then
		first_trace=$trace
		first_log=$out/$name.log
	elif [ "$trace" = "$first_trace" ]; then
		rm -f "$out/$name.log"
	else
		say "  $name DIVERGES from the first boot:"
		"$vmm" diff "$first_log" "$out/$name.log" | tee -a "$report" || true
	fi
}

for i in $(seq 1 "$quiet"); do
	boot "q$i" 1 "${opts[@]}" --log "$out/q$i.log"
	record "q$i"
done
start_hog
for i in $(seq 1 "$perturbed"); do
	perturbed_boot "p$i" 1 "${opts[@]}" --log "$out/p$i.log"
	record "p$i"
done
stop_hog

say ""
say "$quiet quiet and $perturbed perturbed boots, seed 1"
same "serial output (sha256)" serial "$table"
same "trace hash" trace "$table"
same "exit count" exits "$table"
same "branch count" branches "$table"
spread "instruction count" instructions "$table"
spread "memory hash" memory "$table"
spread "host-caused exits" host_exits "$table"
spread "wall time (ms)" wall.total_ms "$table"
if [ "$failed" -eq 0 ]; then
	rm -f "$first_log"
	say "VERDICT: counters agree"
else
	say "VERDICT: DISAGREEMENT (see above)"
fi
exit "$failed"
