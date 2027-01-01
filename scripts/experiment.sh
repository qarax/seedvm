#!/usr/bin/env bash
# The determinism go/no-go experiment.
#
#   scripts/experiment.sh [RUNS]      (RUNS defaults to 200; PERTURBED, 20)
#
# Needs out/vmlinux (kernel/build.sh), out/initramfs.cpio
# (scripts/mkinitramfs.sh), target/release/seedvm (cargo build --release -p
# seedvm) and jq. The quiet boots of A and B run in parallel through seedvm
# explore, each on a CPU of its own (SEEDVM_JOBS at a time; by default one per
# physical core of the affinity mask); the others run one at a time, pinned to
# SEEDVM_CPU (default 2). Everything lands in out/experiment/, the verdicts in
# out/experiment/report.txt.
#
#   A. RUNS boots with seed 1: serial output, trace hash, exit count and
#      branch count must be identical in every run. Instruction counts and
#      memory hashes are reported separately.
#   B. Seeds 2, 3 and 4: /dev/urandom bytes and trace hashes must all differ
#      from each other and from seed 1.
#   C. PERTURBED boots with seed 1 while a busy loop shares the vCPU's core
#      and the VMM is stopped and continued every few milliseconds (each stop
#      makes KVM_RUN return EINTR): results must equal A's. The log of a boot
#      that disagrees is kept.
#   D. Memory: if A's memory hashes disagree, dump two disagreeing runs and
#      list the pages that differ.
#   E. The per-exit logs of two seed-1 boots must be identical, and the
#      divergence tool must find where seed 1 and seed 2 part.
#   F. Probes are invisible: seed 1 without probes, and with three times as
#      many, must match A in everything but the probe stops (the trace without
#      probes, serial output, branch count and memory).
#   G. Early boot, never running freely: a boot (scale 0) with a margin of 128
#      and a stop as often, for half as long again as it takes to its first
#      console output. That is long after trap_init has replaced the early IDT
#      (so exceptions go through the early IDT's stubs, like the #GP the VMM
#      injects for the guest's read of IA32_APIC_BASE), and after the kernel
#      has patched its own code, where a leap goes astray (vmm/src/leap.rs).
#      So the way there is gone in leaps, and then all of it again in
#      single-steps. It must match the same boot without those stops.
#   H. A stop one branch after every read of a device's memory (KVM completes
#      such an instruction itself, in the middle of the stepping): a boot
#      (scale 0) with a blank disk must match the same boot without them.
#   I. Alarms that come too late: with a margin far below the skid, a boot
#      misses a stop and starts over. It must match A, its console output
#      written once, and have saved the snapshot asked for.
#
# Every boot but F's, G's and H's has probe stops every PROBE_GAP branches on
# average (default 300000, about 500 a boot), so A alone stops the guest at a
# seeded branch count about 1e5 times, recording its registers each time.
set -euo pipefail

runs=${1:-200}
perturbed=${PERTURBED:-20}
cpu=${SEEDVM_CPU:-2}
out=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/out/experiment
rm -rf "$out"
mkdir -p "$out"
# shellcheck source=scripts/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
: >"$report"
# One soak round, so every boot exercises fork/exec, page faults, FPU/AVX,
# signals, pipes and the exit-free preemption tests too.
probe_gap=${PROBE_GAP:-300000}
workload=(--append seedvm.scale=1 --probe-gap "$probe_gap")

say "seedvm determinism experiment, $(date -u +%Y-%m-%dT%H:%M:%SZ), CPU $cpu"
say "kernel $(sha256sum <"$kernel" | cut -c1-16), initramfs $(sha256sum <"$initramfs" | cut -c1-16)"
say "perf_event_paranoid $(cat /proc/sys/kernel/perf_event_paranoid)"

# A.
table_a=$out/a.tsv
explore_boots a 1 "$runs" "${workload[@]}"
for i in $(seq 1 "$runs"); do
	row "a$i" >>"$table_a"
done
say ""
say "A. $runs boots, seed 1, on CPUs $(explore_cpus a)"
same "serial output (sha256)" serial "$table_a"
same "trace hash" trace "$table_a"
same "exit count" exits "$table_a"
same "branch count" branches "$table_a"
same "virtual time (ns)" vtime_ns "$table_a"
spread "instruction count" instructions "$table_a"
spread "memory hash" memory "$table_a"
spread "host-caused exits" host_exits "$table_a"
spread "wall time (ms)" wall.total_ms "$table_a"
say "  probe stops: $(total stops.probes "$table_a") in total, timer stops: $(($(total stops.count "$table_a") - $(total stops.probes "$table_a")))"
say "  alarm landings: $(total stops.landings "$table_a"), skid max $(values stops.skid_max "$table_a" | sort -n | tail -1) branches"
say "  skid histogram (0, 1, 2-3, 4-7, ...): $(histogram stops.skid_hist "$table_a")"
spread "leaps per stop" stops.leaps_per_stop "$table_a"
spread "single-steps per stop" stops.steps_per_stop "$table_a"
spread "microseconds per stop" stops.us_per_stop "$table_a"
say "  entry breakpoints hit: $(total stops.entry_stops "$table_a"), TF scrubbed from frames and R11: $(total stops.tf_scrubbed "$table_a"), PUSHF images fixed: $(total stops.pushf_fixed "$table_a")"

# B.
table_b=$out/b.tsv
row a1 >"$table_b"
explore_boots b 2..4 1 "${workload[@]}"
for seed in 2 3 4; do
	row "b$seed" >>"$table_b"
done
say ""
say "B. seeds 1, 2, 3, 4"
urandom=$(for f in a1 b2 b3 b4; do grep '^urandom ' "$out/$f.serial"; done | sort -u | wc -l)
traces=$(distinct trace "$table_b")
say "  /dev/urandom: $urandom distinct of 4; trace hashes: $traces distinct of 4"
say "  racy counter by seed: $(for f in a1 b2 b3 b4; do grep -o 'racy=[0-9]*' "$out/$f.serial" | head -1; done | tr '\n' ' ')"
if [ "$urandom" -ne 4 ] || [ "$traces" -ne 4 ]; then
	say "  seeds do not all lead to different runs"
	failed=1
fi

# C.
table_c=$out/c.tsv
start_hog
for i in $(seq 1 "$perturbed"); do
	perturbed_boot "c$i" 1 --log "$out/c$i.log" "${workload[@]}"
	row "c$i" >>"$table_c"
done
stop_hog
say ""
say "C. $perturbed boots, seed 1, sharing CPU $cpu with a busy loop and stopped/continued every ~7 ms"
cat "$table_a" "$table_c" >"$out/ac.tsv"
same "serial output, A and C" serial "$out/ac.tsv"
same "trace hash, A and C" trace "$out/ac.tsv"
same "exit count, A and C" exits "$out/ac.tsv"
same "branch count, A and C" branches "$out/ac.tsv"
spread "instruction count, C" instructions "$table_c"
spread "memory hash, A and C" memory "$out/ac.tsv"
spread "host-caused exits, C" host_exits "$table_c"
spread "wall time (ms), C" wall.total_ms "$table_c"
for i in $(seq 1 "$perturbed"); do
	settle_log "c$i" a1 1 "${workload[@]}"
done

# D.
say ""
say "D. memory"
if [ "$(distinct memory "$out/ac.tsv")" -eq 1 ]; then
	say "  guest memory at power-off is identical in all $((runs + perturbed)) seed-1 runs"
else
	first=""
	for i in $(seq 1 20); do
		boot "d$i" 1 "${workload[@]}" --memory-dump "$out/d$i.mem"
		hash=$(values memory <(row "d$i"))
		if [ -z "$first" ]; then
			first=$hash
			first_dump=$out/d$i.mem
		elif [ "$hash" != "$first" ]; then
			say "  dumps d1 and d$i differ; pages:"
			"$vmm" memdiff "$first_dump" "$out/d$i.mem" | tee -a "$report" || true
			break
		fi
		rm -f "$out/d$i.mem"
	done
fi

# E.
boot e1 1 "${workload[@]}" --log "$out/e1.log"
boot e2 1 "${workload[@]}" --log "$out/e2.log"
boot e3 2 "${workload[@]}" --log "$out/e3.log"
say ""
say "E. per-exit logs"
if "$vmm" diff "$out/e1.log" "$out/e2.log" >"$out/e-same.txt"; then
	say "  seed 1 vs seed 1: $(tail -1 "$out/e-same.txt")"
else
	say "  seed 1 vs seed 1 DIVERGE:"
	tee -a "$report" <"$out/e-same.txt"
	failed=1
fi
if "$vmm" diff "$out/e1.log" "$out/e3.log" >"$out/e-seeds.txt"; then
	say "  seed 1 vs seed 2: identical, which cannot be"
	failed=1
else
	say "  seed 1 vs seed 2: $(grep -m1 '^first divergence' "$out/e-seeds.txt")"
fi
rm -f "$out"/e*.log

# F.
table_f=$out/f.tsv
boot f1 1 --append seedvm.scale=1
boot f2 1 --append seedvm.scale=1 --probe-gap "$((probe_gap / 3))"
row a1 >"$table_f"
row f1 >>"$table_f"
row f2 >>"$table_f"
say ""
say "F. probes invisible: seed 1 with probes every $probe_gap branches (a1), none (f1), every $((probe_gap / 3)) (f2)"
same "trace without probe stops" trace_without_stops "$table_f"
same "serial output" serial "$table_f"
same "branch count" branches "$table_f"
same "memory hash" memory "$table_f"
spread "instruction count" instructions "$table_f"
say "  probe stops: $(values stops.probes "$table_f" | tr '\n' ' ')"

# G.
boot g0 1 --append seedvm.scale=0 --log "$out/g0.log"
"$vmm" exits "$out/g0.log" >"$out/g0.exits"
console_at=$("$vmm" console "$out/g0.log" "$out/g0.serial" | awk -F'\t' 'NR == 1 { print $1 }')
rm -f "$out/g0.log"
# Snapshot stops without --snapshots only stop.
# In parts of 4096: the whole list is longer than one argument may be.
stops=()
while read -r part; do
	stops+=(--snapshot-at "$part")
done < <(seq 128 128 "$((console_at * 3 / 2))" | xargs -n 4096 | tr ' ' ,)
boot g1 1 --append seedvm.scale=0 --margin 128 "${stops[@]}"
row g0 >"$out/g.tsv"
row g1 >>"$out/g.tsv"
say ""
say "G. early boot, never running freely: a stop every 128 branches up to half as far again as the first console output (branch $console_at)"
astray=$(jq -r '.stops.missed | select(.cause == "leap gone astray") | .branch' "$out/g1.json")
say "  a leap went astray at branch: ${astray:-none}, and the run started over in single-steps"
if [ -z "$astray" ]; then
	say "  the kernel's patching of itself was not in reach, so leaps going astray were not tested"
	failed=1
fi
say "  faulting MSR accesses (each a #GP the VMM injects) at branches: $(awk -F'\t' '$3 == "RdMsr" || $3 == "WrMsr" { printf "%s (%s %s) ", $1, $3, $4 }' "$out/g0.exits")"
say "  stops: $(values stops.count "$out/g.tsv" | tr '\n' ' '), single-steps: $(values stops.steps "$out/g.tsv" | tail -1), entry breakpoints hit: $(values stops.entry_stops "$out/g.tsv" | tail -1)"
same "trace without stops" trace_without_stops "$out/g.tsv"
same "serial output" serial "$out/g.tsv"
same "branch count" branches "$out/g.tsv"
same "memory hash" memory "$out/g.tsv"

# H.
truncate -s 1M "$out/blank.ext4"
"$vmm" index "$out/blank.ext4" 2>/dev/null
blank=(--append seedvm.scale=0 --disk "$out/blank.ext4")
boot h0 1 "${blank[@]}" --log "$out/h0.log"
"$vmm" exits "$out/h0.log" >"$out/h0.exits"
rm -f "$out/h0.log"
reads=$(awk -F'\t' '$3 == "MmioRead" { print $1 + 1 }' "$out/h0.exits" | sort -nu | paste -sd,)
boot h1 1 "${blank[@]}" --snapshot-at "$reads"
row h0 >"$out/h.tsv"
row h1 >>"$out/h.tsv"
say ""
say "H. a stop one branch after every read of the disk's registers"
say "  stops: $(values stops.count "$out/h.tsv" | tr '\n' ' '), single-steps: $(values stops.steps "$out/h.tsv" | tail -1)"
same "trace without stops" trace_without_stops "$out/h.tsv"
same "serial output" serial "$out/h.tsv"
same "branch count" branches "$out/h.tsv"
same "memory hash" memory "$out/h.tsv"

# I.
table_i=$out/i.tsv
row a1 >"$table_i"
half=$(($(values branches "$table_i") / 2))
missed=()
for margin in 1 8 16; do
	rm -rf "$out/i-snaps"
	boot "i$margin" 1 "${workload[@]}" --margin "$margin" --snapshot-at "$half" --snapshots "$out/i-snaps"
	row "i$margin" >>"$table_i"
	missed+=("$(jq -r '.stops.missed | if . then "\(.branch) (skid \(.skid))" else "none" end' "$out/i$margin.json")")
	if [ "$(ls "$out/i-snaps")" != "$half" ]; then
		say "  margin $margin: the snapshot at branch $half is missing"
		failed=1
	fi
done
rm -rf "$out/i-snaps"
say ""
say "I. margins of 1, 8 and 16 branches, each run starting over at the first stop its alarm comes too late for"
say "  missed at branches: $(printf '%s, ' "${missed[@]}" | sed 's/, $//')"
if [[ " ${missed[*]} " == *" none "* ]]; then
	say "  a run missed no stop, so nothing was tested"
	failed=1
fi
same "trace without stops" trace_without_stops "$table_i"
same "serial output" serial "$table_i"
same "branch count" branches "$table_i"
same "memory hash" memory "$table_i"

say ""
if [ "$failed" -eq 0 ]; then
	say "VERDICT: GO (deterministic)"
else
	say "VERDICT: NO-GO (see above)"
fi
exit "$failed"
