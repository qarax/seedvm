#!/usr/bin/env bash
# Unmodified programs from the root filesystem (rootfs/build.sh), each run as
# a command: seedvm run ... -- sh /seedvm/workloads/NAME.sh.
#
#   scripts/workloads.sh [RUNS]      (RUNS same-seed runs per workload,
#                                     default 20; PERTURBED, default 2)
#
# Needs what experiment.sh needs. Everything lands in out/workloads/, the
# verdicts in out/workloads/report.txt. With ROOTFS_PREBUILT set, out/rootfs.ext4
# is used as it is, built elsewhere (remote.sh), and step 0 is skipped.
#
#   0. The root image is built twice (rootfs/build.sh); the builds must be
#      byte-identical.
#   1. For each workload, RUNS boots with seed 1 (in parallel through seedvm
#      explore, as experiment.sh's quiet boots), and PERTURBED more while a
#      busy loop shares the core and the VMM is stopped and continued: the
#      trace, console output, guest memory and disk overlay at power-off must
#      be identical, and the workload must exit with status 0. The log of a
#      perturbed boot that disagrees is kept. Boots with seeds 2 and 3 must
#      change the workload's own output (what it prints from its randomness).
#      Each workload's cost is reported: virtual seconds, wall seconds, exits,
#      stops. The etcd-nodes workload runs with three nodes and partitions
#      between them, and succeeds only if every write the cluster said it made
#      is there at the end.
#   2. A snapshot in the middle of pgbench resumes, in fresh processes
#      (quiet and perturbed), to the straight run's end, disk overlay
#      included; continuations with one stall seed agree, with another they
#      differ; the snapshot's files do not change.
#   3. A stall of more than 5 s between two reads of the guest's clock: after
#      it, the guest's uptime agrees with virtual time (the clock is 64 bits,
#      and does not wrap at 4.29 s).
#   4. One seed of the sqlite workload on every CPU this process may use: the
#      trace, console output, memory and disk overlay must be the same on all.
#   5. The flaky example's race (examples/flaky.py counter) under seeds 1 to 16,
#      through seedvm explore: some seeds must fail and some pass, and every
#      failing run must end the same (exit code, stdout, stderr) when run again
#      from the command line explore gives for it.
#   6. Its lease (examples/flaky.py lease): a snapshot of a run where the lease
#      holds, then stall seeds 1 to 16 from it through explore: likewise.
#   7. Its race in shared memory (examples/flaky.py shared), under seeds 1 to
#      16: likewise. The program makes exits far closer together than the timer
#      slack, so only a timer that fires at an exact point (vmm/src/timer.rs)
#      can preempt it in the middle of an addition.
#   8. A program stuck reading a pipe nobody writes to: the run must end after
#      an idle hour, with the verdict idle_timeout, and a resume of a snapshot
#      taken in that hour must end as the straight run did.
#   9. The race with a narrow window (examples/flaky.py narrow), under seeds 1
#      to 32 with pauses: as in 5. A run with pauses must end the same when
#      perturbed, and when resumed from snapshots at a pause's stop and one
#      branch on, while the pause is still on its way to where it lands. For a
#      failing seed, seedvm pinpoint must find the pause that decides it: the
#      runs that end their faults there and just before must fail and pass,
#      and the explained run must be the failing one, step for step, and name
#      the other process's write between the held one's read and write (for
#      the first failing seed that a pause decides with a conflict around it).
#  10. Power cuts (examples/crash.py, and SQLite): seedvm powercut must find
#      disks that fail the check of a program that writes in place, and of one
#      that does not wait for its writes, and none for one that does it right
#      or for SQLite. The smallest loss must be one block of the program's
#      file, its run must reproduce, and the cuts must be the same however many
#      run at once. A run must not change for being logged, nor its log when
#      perturbed; a run after a cut must end the same when perturbed, and when
#      resumed from a snapshot.
#  11. The debugger (seedvm gdb; skipped on a machine without gdb). From the
#      command line that pinpoint gave in 9, a watchpoint must show the held
#      process's write that loses additions, and going back the other's
#      writes. In a race in C (examples/race.c, built here with cc), the stops
#      at more breakpoints than there are debug registers must be the same
#      backwards as forwards, the write that loses the first additions must
#      be where docs/finding-bugs.md finds it, and a session must say the
#      same when it is held again.
#  12. The network between nodes (examples/lock.py), under partition seeds 1
#      to 16: the hopeful lock as in 5, and the careful one must lose nothing
#      under any of them. For a failing seed, seedvm pinpoint must find a
#      partition that decides it, with the frames it lost, and its two runs
#      must reproduce. A run with partitions must end the same when
#      perturbed, and when resumed from snapshots at a partition's stop and
#      one branch on, where the resume loses frames to a partition it did not
#      make; and other partition seeds from the snapshot must give other runs.
set -euo pipefail

runs=${1:-20}
perturbed=${PERTURBED:-2}
cpu=${SEEDVM_CPU:-2}
out=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/out/workloads
rm -rf "$out"
mkdir -p "$out"
# shellcheck source=scripts/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
: >"$report"
rootfs=$repo/out/rootfs.ext4

# NAME:MEMORY_MIB[:more seedvm run options]
workloads=(sqlite:512 postgres:1024 etcd:1536 "etcd-nodes:1536:--nodes 3 --partitions 1:20000000:3s" python:512)

say "seedvm workloads, $(date -u +%Y-%m-%dT%H:%M:%SZ), CPU $cpu"

# 0.
say ""
if [ -n "${ROOTFS_PREBUILT:-}" ]; then
	second=$(sha256sum <"$rootfs" | cut -d' ' -f1)
	say "0. the root image as built elsewhere ($second), not rebuilt"
else
	"$repo/rootfs/build.sh" >/dev/null
	first=$(sha256sum <"$rootfs" | cut -d' ' -f1)
	"$repo/rootfs/build.sh" >/dev/null
	second=$(sha256sum <"$rootfs" | cut -d' ' -f1)
	if [ "$first" = "$second" ]; then
		say "0. two builds of the root image are byte-identical ($first)"
	else
		fail "two builds of the root image differ ($first, $second)"
	fi
fi
say "kernel $(sha256sum <"$kernel" | cut -c1-16), initramfs $(sha256sum <"$initramfs" | cut -c1-16), root image ${second:0:16}"

# app_output NAME RUN: what the workload printed about its own results.
app_output() {
	grep -E "^($1 |pgbench: setting random seed)" "$out/$2.serial" || true
}

# 1.
for w in "${workloads[@]}"; do
	IFS=: read -r name memory more <<<"$w"
	read -ra more <<<"$more"
	opts=(--memory "$memory" --disk "$rootfs" "${more[@]}")
	cmd=(-- sh "/seedvm/workloads/$name.sh")
	table=$out/$name.tsv
	explore_boots "$name-" 1 "$runs" "${opts[@]}" "${cmd[@]}"
	for i in $(seq 1 "$runs"); do
		row "$name-$i" >>"$table"
	done
	start_hog
	for i in $(seq 1 "$perturbed"); do
		perturbed_boot "$name-p$i" 1 --log "$out/$name-p$i.log" "${opts[@]}" "${cmd[@]}"
		row "$name-p$i" >>"$table"
	done
	stop_hog
	explore_boots "$name-seed" 2..3 1 "${opts[@]}" "${cmd[@]}"
	say ""
	say "1. $name ($runs runs on CPUs $(explore_cpus "$name-") and $perturbed perturbed, seed 1, $memory MiB${more[*]:+, ${more[*]}})"
	if [ "$(field verdict "$name-1")" != success ]; then
		fail "$name did not succeed: verdict $(field verdict "$name-1"), $(grep 'command exited' "$out/$name-1.serial")"
	fi
	same "trace" trace "$table"
	same "console output" serial "$table"
	same "memory at power-off" memory "$table"
	same "disk overlay at power-off" disk.hash "$table"
	same "exits" exits "$table"
	same "branches" branches "$table"
	for i in $(seq 1 "$perturbed"); do
		settle_log "$name-p$i" "$name-1" 1 "${opts[@]}" "${cmd[@]}"
	done
	outputs=$(for r in "$name-1" "$name-seed2" "$name-seed3"; do app_output "$name" "$r" | sha256sum; done | sort -u | wc -l)
	say "  seeds 1, 2, 3: $outputs distinct workload outputs"
	if [ "$outputs" -ne 3 ]; then
		fail "$name's output does not change with the boot seed"
	fi
	while read -r line; do
		say "    seed 1: $line"
	done < <(app_output "$name" "$name-1" | head -8)
	vtime=$(field vtime_ns "$name-1")
	wall=$(field wall.total_ms "$name-1")
	say "  cost: $(awk -v v="$vtime" 'BEGIN { printf "%.3f", v / 1e9 }') virtual seconds ($(awk -v v="$(field skipped_ns "$name-1")" 'BEGIN { printf "%.3f", v / 1e9 }') of them idle, skipped) in $(awk -v w="$wall" 'BEGIN { printf "%.1f", w / 1e3 }') wall seconds;" \
		"$(field exits "$name-1") exits, $(field stops.count "$name-1") stops, $(field disk.flushed "$name-1") disk blocks written;" \
		"wall/virtual $(awk -v w="$wall" -v v="$vtime" 'BEGIN { printf "%.1f", w * 1e6 / v }')x"
done

# 2.
opts=(--memory 1024 --disk "$rootfs")
boot pg-ref 1 "${opts[@]}" --log "$out/pg-ref.log" -- sh /seedvm/workloads/postgres.sh
"$vmm" console "$out/pg-ref.log" "$out/pg-ref.serial" >"$out/pg-ref.console"
rm -f "$out/pg-ref.log"
line() { # TEXT: branch count at which the console line containing TEXT began
	awk -F'\t' -v t="$1" 'index($3, t) { print $1; exit }' "$out/pg-ref.console"
}
mid=$((($(line 'starting vacuum...end.') + $(line 'transaction type:')) / 2))
boot pg-straight 1 "${opts[@]}" --snapshot-at "$mid" --snapshots "$out/snaps" -- sh /seedvm/workloads/postgres.sh
snap=$out/snaps/$mid
say ""
say "2. a snapshot in the middle of pgbench (branch $mid)"
cat <(row pg-ref) <(row pg-straight) >"$out/pg-invisible.tsv"
same "the snapshot stop is invisible: trace" trace "$out/pg-invisible.tsv"
same "the snapshot stop is invisible: disk overlay" disk.hash "$out/pg-invisible.tsv"
say "  $(jq -r '.snapshots[0] | "branch \(.branch) to \(.path) in \(.ms) ms (\(.state_bytes) bytes of state), \(.at_ms) ms after start"' "$out/pg-straight.json")"
say "  files: memory $(du -k "$snap/memory" | cut -f1) KiB on disk, disk overlay $(stat -c %s "$snap/disk") bytes, state $(stat -c %s "$snap/state") bytes"
(cd "$snap" && sha256sum ./*) >"$out/snap.sha256"
for i in 1 2 3; do
	resume "pg-r$i" "$snap" --disk "$rootfs"
	ends_like "pg-r$i" pg-straight
done
start_hog
perturbed_resume pg-p1 "$snap" --disk "$rootfs"
ends_like pg-p1 pg-straight
stop_hog
say "  3 resumes and 1 perturbed end as the straight run did (trace, exits, branches, memory, disk overlay, console); resume took $(field wall.startup_ms pg-r1) ms"
for name in s21-a s21-b s22; do
	seed=${name%-*}
	resume "$name" "$snap" --disk "$rootfs" --stalls "${seed#s}:5000000:3000000"
done
cat <(row s21-a) <(row s21-b) >"$out/s21.tsv"
same "stall seed 21, two continuations: trace" trace "$out/s21.tsv"
same "stall seed 21, two continuations: disk overlay" disk.hash "$out/s21.tsv"
same "stall seed 21, two continuations: console" serial "$out/s21.tsv"
if [ "$(field trace s21-a)" = "$(field trace s22)" ] || cmp -s "$out/s21-a.serial" "$out/s22.serial"; then
	fail "stall seeds 21 and 22 lead to the same continuation"
else
	say "  stall seeds 21 and 22 differ; pgbench reports: $(grep -h '^tps' "$out/s21-a.serial" "$out/s22.serial" "$out/pg-straight.serial" | cut -d' ' -f3 | paste -sd' ') tps (21, 22, no stalls)"
fi
if (cd "$snap" && sha256sum --quiet -c "$out/snap.sha256"); then
	say "  the snapshot's files are byte-identical to what the straight run wrote"
else
	fail "a snapshot file changed"
fi

# 3.
say ""
say "3. a stall of more than 5 s (stall seed 5) between two reads of the guest's clock"
boot stall 1 --disk "$rootfs" --stalls 5:30000000:10000000000 \
	-- sh -c 'cat /proc/uptime; i=0; while [ $i -lt 30000 ]; do i=$((i+1)); done; cat /proc/uptime'
read -r before after < <(cut -d' ' -f1 "$out/stall.stdout" | paste -sd' ')
vtime=$(awk -v v="$(field vtime_ns stall)" 'BEGIN { printf "%.3f", v / 1e9 }')
if [ "$(field stops.stalls stall)" != 1 ] || ! awk -v a="$before" -v b="$after" 'BEGIN { exit !(b - a > 5) }'; then
	fail "the stall did not land between the reads: $(field stops.stalls stall) stalls, uptime $before s then $after s"
elif awk -v b="$after" -v v="$vtime" 'BEGIN { d = v - b; exit !(d >= 0 && d < 0.05) }'; then
	say "  the guest's uptime went from $before s to $after s across the stall; virtual time at the end: $vtime s"
else
	fail "after the stall the guest's uptime is $after s, virtual time $vtime s"
fi

# 4.
say ""
say "4. sqlite, seed 1, on every CPU this process may use"
cores=$(allowed_cpus | paste -sd' ')
for c in $cores; do
	boot "core$c" 1 --memory 512 --disk "$rootfs" --cpu "$c" -- sh /seedvm/workloads/sqlite.sh
	row "core$c" >>"$out/cores.tsv"
done
say "  CPUs: $cores"
same "trace" trace "$out/cores.tsv"
same "console output" serial "$out/cores.tsv"
same "memory at power-off" memory "$out/cores.tsv"
same "disk overlay at power-off" disk.hash "$out/cores.tsv"

# found NAME WHAT: exploration NAME found runs that fail and runs that pass.
found() {
	if [ "$explored" -ne 1 ] || [ "$(jq '.counts.failed // 0' "$out/$1.json")" -eq 0 ] ||
		[ "$(jq '.counts.success // 0' "$out/$1.json")" -eq 0 ]; then
		fail "explore found no mix of failing and passing $2 (exit $explored): $(jq -c .counts "$out/$1.json")"
	fi
	while read -r line; do
		say "  $line"
	done < <(jq -r '.groups[] | "\(.verdict) \(.status | tojson): \(.seeds | map(tostring) | join(" "))"' "$out/$1.json")
}

# pinpoint_ends NAME: the two runs that pinpoint NAME ($out/NAME.json) ended
# with end the same when made again from their command lines.
pinpoint_ends() {
	local end status
	for end in fails passes; do
		status=0
		eval "$(jq -r ".$end.reproduce" "$out/$1.json")" >"$out/$1.$end.stdout" 2>/dev/null || status=$?
		if [ "$status" != "$(jq -r ".$end.exit_code" "$out/$1.json")" ] ||
			! cmp -s "$out/$1.$end.stdout" "$(jq -r ".$end.stdout" "$out/$1.json")"; then
			fail "the run of $1 that $end does not reproduce (exit $status)"
		fi
		say "    $end: $(cat "$out/$1.$end.stdout")"
	done
}

# 5.
flaky=$(cat "$repo/examples/flaky.py")
say ""
say "5. the flaky example's race (examples/flaky.py counter), boot seeds 1 to 16"
run_explore race --initramfs "$initramfs" --seeds 1..16 --memory 512 --disk "$rootfs" -- python3 -c "$flaky" counter
found race seeds
reproduces race

# 6.
say ""
say "6. its lease (examples/flaky.py lease): a snapshot, then stall seeds 1 to 16 from it"
boot lease 1 --memory 512 --disk "$rootfs" --snapshot-at 60000000 --snapshots "$out/lease-snaps" \
	-- python3 -c "$flaky" lease
say "  the run without stalls: $(cat "$out/lease.stdout")"
run_explore lease-stalls --snapshot "$out/lease-snaps/60000000" --disk "$rootfs" \
	--stall-seeds 1..16 --stall-gap 100000000 --stall-max 80ms
found lease-stalls "stall seeds"
reproduces lease-stalls

# 7.
say ""
say "7. its race in shared memory (examples/flaky.py shared), boot seeds 1 to 16"
run_explore shared --initramfs "$initramfs" --seeds 1..16 --memory 512 --disk "$rootfs" -- python3 -c "$flaky" shared
found shared seeds
reproduces shared

# 8.
say ""
say "8. a program stuck reading a pipe nobody writes to"
limit=(--max-virtual-time 7200s) # so that the script ends without the idle limit too
stuck=(--disk "$rootfs" "${limit[@]}" -- sh -c 'mkfifo /tmp/pipe; cat /tmp/pipe')
run_vmm stuck-ref 1 "${stuck[@]}" || true
at=$(($(field branches stuck-ref) - 1000000)) # well into the idle hour, which the kernel's timers fill
run_vmm stuck 1 --snapshot-at "$at" --snapshots "$out/stuck-snaps" "${stuck[@]}" || true
resume_vmm stuck-resumed "$out/stuck-snaps/$at" --disk "$rootfs" "${limit[@]}" || true
for name in stuck-ref stuck stuck-resumed; do
	row "$name" >>"$out/stuck.tsv"
done
same "verdict" verdict "$out/stuck.tsv"
same "trace" trace "$out/stuck.tsv"
same "virtual time at the end (ns)" vtime_ns "$out/stuck.tsv"
ends_like stuck-resumed stuck
say "  the straight run took $(field wall.total_ms stuck-ref) ms of host time"
if [ "$(field verdict stuck-ref)" != idle_timeout ]; then
	fail "the stuck program's run ended with the verdict $(field verdict stuck-ref)"
fi

# 9.
say ""
say "9. its race with a narrow window (examples/flaky.py narrow), boot seeds 1 to 32 with pauses"
opts=(--memory 512 --disk "$rootfs" --pauses 4:1000000:5ms)
cmd=(-- python3 -c "$flaky" narrow)
run_explore narrow --initramfs "$initramfs" --seeds 1..32 "${opts[@]}" "${cmd[@]}"
found narrow seeds
reproduces narrow
seed=$(jq 'first(.runs[] | select(.verdict == "success")).seed' "$out/narrow.json")
boot narrow-ref "$seed" "${opts[@]}" "${cmd[@]}"
at=$(jq '[.faults[] | select(.steps > 1)][-1].branch' "$out/narrow-ref.json")
boot narrow-straight "$seed" "${opts[@]}" --snapshot-at "$at,$((at + 1))" --snapshots "$out/narrow-snaps" "${cmd[@]}"
ends_like narrow-straight narrow-ref
resume narrow-r1 "$out/narrow-snaps/$at" --disk "$rootfs"
ends_like narrow-r1 narrow-ref
resume narrow-r2 "$out/narrow-snaps/$((at + 1))" --disk "$rootfs"
ends_like narrow-r2 narrow-ref
start_hog
perturbed_boot narrow-p1 "$seed" "${opts[@]}" "${cmd[@]}"
ends_like narrow-p1 narrow-ref
perturbed_resume narrow-p2 "$out/narrow-snaps/$at" --disk "$rootfs"
ends_like narrow-p2 narrow-ref
stop_hog
say "  seed $seed, $(field stops.pauses narrow-ref) pauses: a perturbed run, and 2 quiet resumes and a perturbed one from a pause's stop and just after, end as the straight run did"
pinpointed() { jq -r "$1" "$out/pinpoint.json"; }
# Not every failing seed will do. A timer can come in the middle of an addition
# too: without any pause, and then no pause decides (pinpoint exits with 1), or
# moved there by a pause far from it, and then there is no conflict around the
# pause. The next failing seed is tried.
explained=no
for seed in $(jq '.runs[] | select(.verdict == "failed").seed' "$out/narrow.json"); do
	status=0
	rm -rf "$out/pinpoint"
	"$vmm" pinpoint --kernel "$kernel" --initramfs "$initramfs" --seed "$seed" "${opts[@]}" --out "$out/pinpoint" "${cmd[@]}" \
		>"$out/pinpoint.json" 2>"$out/pinpoint.err" || status=$?
	if [ "$status" -eq 1 ]; then
		say "  seed $seed fails without pauses too"
	elif [ "$status" -ne 0 ]; then
		fail "pinpoint fails on seed $seed (exit $status): $(cat "$out/pinpoint.err")"
		break
	elif [ "$(pinpointed '.explain.found // 0')" -eq 0 ]; then
		say "  seed $seed fails by the pause at branch $(pinpointed '.decides[0].branch'), with no conflict around it"
	else
		explained=yes
		break
	fi
done
if [ "$explained" = no ]; then
	fail "pinpoint explained no failing seed"
else
	say "  seed $seed fails by $(pinpointed '.decides[0] | "the pause at branch \(.branch), \(.ns / 1000 | round) us of \(.held.comm) (\(.held.tid))"'), found in $(pinpointed .pinpoint.runs) runs of $(pinpointed .pinpoint.faults) faults"
	pinpoint_ends pinpoint
	if [ "$(jq -r .trace "$out/pinpoint/explained/result.json")" != "$(jq -r .trace "$(pinpointed .fails.result)")" ]; then
		fail "the explained run is not the failing one"
	fi
	if [ "$(pinpointed '.explain.conflicts[0] | "\(.kind) \(.before.access) \(.during.access) \(.after.access)"')" != "interleaved read write write" ]; then
		fail "the lost addition is not the first conflict: $(pinpointed '.explain | tojson')"
	fi
	say "    $(pinpointed '.explain.conflicts[0] | "\(.kind), \(.memory.file): \(.before.instruction); \(.during.comm) (\(.during.tid)) \(.during.instruction); \(.after.instruction)"')"
fi

# 10.
crash=$(cat "$repo/examples/crash.py")
say ""
say "10. power cuts (examples/crash.py), and SQLite's"
opts=(--memory 512 --disk "$rootfs")
check="python3 -c '$crash' check"

# powercut NAME SEEDS EXIT CHECK [options...] -- COMMAND: seedvm powercut,
# which must exit with EXIT; its document goes to $out/NAME.json.
powercut() {
	local name=$1 seeds=$2 expected=$3 check=$4 status=0
	shift 4
	"$vmm" powercut --kernel "$kernel" --initramfs "$initramfs" --seed 1 "${opts[@]}" --cut-seeds "$seeds" \
		--check "$check" --out "$out/$name" "$@" >"$out/$name.json" 2>"$out/$name.err" || status=$?
	if [ "$status" -ne "$expected" ]; then
		fail "powercut $name exits with $status, not $expected: $(cat "$out/$name.err") $(jq -c .counts "$out/$name.json")"
	fi
	say "  $name: $(jq -r '"\(.counts | tojson) of \(.powercut.cut_seeds | length) cuts in a run of \(.workload.writes) blocks written and \(.workload.flushes) flushes; \(.powercut.runs) runs"' "$out/$name.json")"
}

powercut cut-inplace 1..32 1 "$check" -- python3 -c "$crash" inplace
smallest=$(jq -r '.smallest | "\(.complete) \(.lost | length) \(.lost[0].file)"' "$out/cut-inplace.json")
if [ "$smallest" != "true 1 /var/lib/crash/state" ]; then
	fail "the smallest loss is not one block of the program's file: $smallest"
fi
status=0
eval "$(jq -r .smallest.reproduce "$out/cut-inplace.json")" 2>"$out/cut-again.stderr" >/dev/null || status=$?
if [ "$status" != "$(jq .smallest.exit_code "$out/cut-inplace.json")" ] || ! cmp -s "$out/cut-again.stderr" "$(jq -r .smallest.stderr "$out/cut-inplace.json")"; then
	fail "the smallest loss does not reproduce (exit $status)"
fi
say "    $(jq -r '.smallest.lost[0] | "without the block at \(.offset) of \(.file)"' "$out/cut-inplace.json"): $(cat "$out/cut-again.stderr")"
powercut cut-alone 1..32 1 "$check" --jobs 1 -- python3 -c "$crash" inplace
cuts='[(.cuts[], .smallest) | {cut_seed, branch, printed, unflushed, lost, verdict, status}]'
if [ "$(jq -c "$cuts" "$out/cut-inplace.json")" != "$(jq -c "$cuts" "$out/cut-alone.json")" ]; then
	fail "one at a time, the cuts are others"
fi
powercut cut-early 1..32 1 "$check" -- python3 -c "$crash" early
powercut cut-rename 1..64 0 "$check" -- python3 -c "$crash" rename
powercut cut-sqlite 1..64 0 '
	last=$(grep committed | tail -1 | cut -d" " -f2)
	[ -n "$last" ] || exit 0
	[ "$(sqlite3 /root/db "PRAGMA integrity_check")" = ok ] || exit 3
	[ "$(sqlite3 /root/db "SELECT count(*) FROM t")" -ge "$last" ]' -- sh -c '
	sqlite3 -batch /root/db "PRAGMA journal_mode=WAL; CREATE TABLE t(n INTEGER)" >/dev/null
	sync
	{ echo "PRAGMA synchronous=FULL;"
	for i in $(seq 1 100); do echo "INSERT INTO t VALUES($i); SELECT '\''committed $i'\'';"; done; } | sqlite3 -batch /root/db'

cmd=(-- python3 -c "$crash" rename)
boot cut-ref 1 "${opts[@]}" "${cmd[@]}"
boot cut-logged 1 "${opts[@]}" --disk-log "$out/cut.log" "${cmd[@]}"
ends_like cut-logged cut-ref
cmd=(--after-cut "$out/cut.json" -- python3 -c "$crash" check)
echo '{"log": "cut.log", "at": 300, "lost": []}' >"$out/cut.json"
boot cut-after 1 "${opts[@]}" "${cmd[@]}"
at=$(($(field branches cut-after) * 3 / 4))
boot cut-straight 1 "${opts[@]}" --snapshot-at "$at" --snapshots "$out/cut-snaps" "${cmd[@]}"
ends_like cut-straight cut-after
resume cut-resumed "$out/cut-snaps/$at" --disk "$rootfs"
ends_like cut-resumed cut-after
start_hog
perturbed_boot cut-p1 1 "${opts[@]}" --disk-log "$out/cut-p1.log" -- python3 -c "$crash" rename
ends_like cut-p1 cut-ref
perturbed_boot cut-p2 1 "${opts[@]}" "${cmd[@]}"
ends_like cut-p2 cut-after
stop_hog
if ! cmp "$out/cut.log" "$out/cut-p1.log"; then
	fail "a perturbed run's disk log differs"
fi
say "  a logged run ends as one that is not, and a perturbed one leaves the same log; a run after a cut ends the same perturbed and resumed"

# 11.
say ""
# debug NAME COMMAND... -- [seedvm gdb options...]: the gdb commands, each from
# the shell's word it is; what is said goes to $out/NAME.gdb.
debug() {
	local name=$1 ex=()
	shift
	while [ "$1" != -- ]; do
		ex+=(--ex "$1")
		shift
	done
	shift
	timeout 600 "$vmm" gdb --batch --ex 'set width 0' "${ex[@]}" "$@" &>"$out/$name.gdb" || fail "gdb session $name fails (exit $?): $(tail -3 "$out/$name.gdb")"
}
if ! command -v gdb >/dev/null; then
	say "11. the debugger: skipped, there is no gdb here"
else
	say "11. the debugger (seedvm gdb), forwards and backwards"
	eval "line=($(pinpointed .fails.debug))"
	counter="*(long *) $(pinpointed '.explain.conflicts[0].memory.address')"
	debug narrow "watch $counter" continue reverse-continue reverse-continue -- "${line[@]:2}"
	lost=$(sed -n 's/^Old value = //p; s/^New value = //p' "$out/narrow.gdb" | paste -sd' ')
	read -r before after back _ last prior <<<"$lost"
	if [ "$after" -ge "$before" ] || [ "$back" != "$after" ] || [ "$last" != "$before" ] || [ "$prior" != $((before - 1)) ] ||
		! grep -q 'another program writes this: python3' "$out/narrow.gdb"; then
		fail "from the pause, gdb does not find the write that loses additions: $lost"
	fi
	say "  pinpoint's run: the held process writes $after over $before; before that, the other one wrote $last over $prior"

	mkdir "$out/c"
	cc -g -O1 -static -pthread -o "$out/c/race" "$repo/examples/race.c"
	tar -cf "$out/c.tar" -C "$out/c" race
	"$vmm" image import "$out/c.tar" "$out/c.ext4" --size 32 2>/dev/null
	race=(--kernel "$kernel" --initramfs "$initramfs" --seed 1 --disk "$out/c.ext4" --cpu "$cpu" -- /race)
	points=('break main' 'break pthread_create' 'break pthread_join' 'break add' 'break abort' 'break work if turn % 40000 == 123')
	forward=() backward=()
	for _ in $(seq 1 20); do
		forward+=(continue 'monitor when')
		backward+=(reverse-continue 'monitor when')
	done
	debug forward "${points[@]}" "${forward[@]}" -- "${race[@]}"
	debug backward "${points[@]}" "${backward[@]}" -- --at end "${race[@]}"
	debug again "${points[@]}" "${backward[@]}" -- --at end "${race[@]}"
	stops() { grep '^branch .* on the CPU' "$out/$1.gdb" | uniq; }
	# The last stop is the end of the program's history, or its beginning.
	if [ "$(stops forward | head -n -1)" != "$(stops backward | head -n -1 | tac)" ]; then
		fail "the debugger stops elsewhere going back: $(diff <(stops forward) <(stops backward | tac))"
	fi
	if ! cmp "$out/backward.gdb" "$out/again.gdb"; then
		fail "a session in the debugger is not the same again"
	fi
	say "  examples/race.c: $(stops forward | head -n -1 | wc -l) stops at ${#points[@]} breakpoints, the same backwards, and the same session again"
	debug lost 'break work if seen < done[0] + done[1]' continue 'print done[0] + done[1] - total' delete 'watch total' \
		reverse-continue 'print total' 'print seen' 'info threads' -- "${race[@]}"
	read -r after before <<<"$(sed -n 's/^Old value = //p; s/^New value = //p' "$out/lost.gdb" | paste -sd' ')"
	if ! [ "$after" -lt "$before" ] || [ "$(sed -n 's/^\$1 = //p' "$out/lost.gdb")" != $((before + 1 - after)) ]; then
		fail "gdb does not find the write that loses the first additions: $after over $before"
	fi
	say "    the first additions lost: $after written over $before"
fi

# 12.
lock=$(cat "$repo/examples/lock.py")
say ""
say "12. the network between nodes: a lock that a partition breaks (examples/lock.py hopeful), partition seeds 1 to 16"
opts=(--memory 512 --disk "$rootfs" --nodes 3)
plan=2000000:200ms
seeds=(--partition-seeds 1..16 --partition-gap "${plan%:*}" --partition-max "${plan#*:}")
run_explore lock --initramfs "$initramfs" --seed 1 "${opts[@]}" "${seeds[@]}" -- python3 -c "$lock" hopeful
found lock "partition seeds"
reproduces lock
run_explore lock-careful --initramfs "$initramfs" --seed 1 "${opts[@]}" "${seeds[@]}" -- python3 -c "$lock" careful
if [ "$explored" -ne 0 ]; then
	fail "the lock whose worker gives up in time (careful) fails too (exit $explored): $(jq -c .counts "$out/lock-careful.json")"
else
	say "  the worker that gives the work up in time (careful) loses nothing under the same 16"
fi
seed=$(jq 'first(.runs[] | select(.verdict == "failed")).partition_seed // empty' "$out/lock.json")
status=0
"$vmm" pinpoint --kernel "$kernel" --initramfs "$initramfs" --seed 1 "${opts[@]}" --partitions "$seed:$plan" \
	--out "$out/lock-pinpoint" -- python3 -c "$lock" hopeful >"$out/lock-pinpoint.json" 2>"$out/lock-pinpoint.err" || status=$?
if [ "$status" -ne 0 ]; then
	fail "pinpoint did not find what decides partition seed $seed (exit $status): $(cat "$out/lock-pinpoint.err")"
else
	pinpointed() { jq -r "$1" "$out/lock-pinpoint.json"; }
	say "  partition seed $seed fails by $(pinpointed '.decides[0] | "the partition at branch \(.branch), \(.ns / 1000000 | round) ms of \(.sides | map(map(tostring) | join(" and ")) | join(" from ")), which lost \([.lost[] | "\(.frames) from \(.from) to \(.to)"] | join(", "))"'), found in $(pinpointed .pinpoint.runs) runs of $(pinpointed .pinpoint.faults) faults"
	if [ "$(pinpointed '.decides[0] | "\(.fault) \(.lost | length > 0)"')" != "partition true" ]; then
		fail "what decides is not a partition that lost frames: $(pinpointed '.decides | tojson')"
	fi
	pinpoint_ends lock-pinpoint
fi
opts+=(--partitions "$seed:$plan")
cmd=(-- python3 -c "$lock" careful)
boot lock-ref 1 "${opts[@]}" "${cmd[@]}"
at=$(jq '.faults | max_by([.lost[].frames] | add // 0).branch' "$out/lock-ref.json")
boot lock-straight 1 "${opts[@]}" --snapshot-at "$at,$((at + 1))" --snapshots "$out/lock-snaps" "${cmd[@]}"
ends_like lock-straight lock-ref
resume lock-r1 "$out/lock-snaps/$at" --disk "$rootfs"
ends_like lock-r1 lock-ref
resume lock-r2 "$out/lock-snaps/$((at + 1))" --disk "$rootfs"
ends_like lock-r2 lock-ref
start_hog
perturbed_boot lock-p1 1 "${opts[@]}" "${cmd[@]}"
ends_like lock-p1 lock-ref
perturbed_resume lock-p2 "$out/lock-snaps/$at" --disk "$rootfs"
ends_like lock-p2 lock-ref
stop_hog
# What a resume lost, less what it lost to partitions of its own.
carried=$(jq '.net.lost - ([.faults[].lost[].frames] | add // 0)' "$out/lock-r2.json")
if [ "$carried" -eq 0 ]; then
	fail "the resume lost no frames to the partition its snapshot carried"
fi
say "  the careful lock, $(field stops.partitions lock-ref) partitions and $(field net.lost lock-ref) of $(field net.frames lock-ref) frames lost: a perturbed run, and 2 quiet resumes and a perturbed one from a partition's stop and just after, end as the straight run did; a resume lost $carried frames to the partition its snapshot carried"
run_explore lock-branches --snapshot "$out/lock-snaps/$at" --disk "$rootfs" \
	--partition-seeds 1..4 --partition-gap 300000 --partition-max 200ms
traces=$(jq '[.runs[].trace] | unique | length' "$out/lock-branches.json")
if [ "$explored" -ne 0 ] || [ "$traces" -lt 2 ]; then
	fail "4 partition seeds from the snapshot: explore exit $explored, $traces distinct runs"
else
	say "  4 partition seeds from the snapshot: $traces distinct runs, and the careful lock loses nothing in any"
fi

say ""
if [ "$failed" -eq 0 ]; then
	say "VERDICT: the workloads run deterministically"
else
	say "VERDICT: FAILURES (see above)"
fi
exit "$failed"
