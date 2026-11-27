#!/usr/bin/env bash
# Snapshot, resume and branch acceptance.
#
#   scripts/snapshots.sh [RESUMES]      (RESUMES per snapshot, default 20;
#                                        PERTURBED per snapshot, default 2)
#
# Needs what experiment.sh needs. Everything lands in out/snapshots/, the
# verdicts in out/snapshots/report.txt.
#
#   1. A logged reference run (seed 1, scale 1, probes) gives the branch
#      counts of the guest's phases; five snapshot points are picked from
#      them: early boot before init, a thread blocked in the kernel (pipe
#      ping-pong), exit-free loops (the racy counter), a syscall-heavy stretch,
#      and FPU/AVX state live across preemptions.
#   2. The straight run takes the five snapshots and runs on to power-off.
#      Snapshot stops leave no trace, so it must match the reference run in
#      everything (trace, exits, console, branch and instruction counts,
#      memory).
#   3. RESUMES fresh resumes of each snapshot, and PERTURBED more while a busy
#      loop shares the core and the VMM is stopped and continued, must each end
#      exactly as the straight run did (trace, exits, branches, instructions,
#      memory) with exactly the console output it had left.
#   4. A chain: resuming the first snapshot with the later points as its own
#      snapshot points takes them again; they must be byte-identical to the
#      straight run's, and resuming one of them must end as the straight run
#      did. A resume saves only what its own --snapshot-at asks for.
#   5. Branches: continuations of the blocked-in-the-kernel snapshot with one
#      stall seed are identical; other stall seeds change the console output
#      and the racy counter; the snapshot files do not change. A fresh run
#      with stalls repeats too.
#   6. Resuming with another kernel image, a snapshot with another CPUID
#      table, another format version, or changed memory is refused, and so is
#      a snapshot point that does not lie after the snapshot.
set -euo pipefail

resumes=${1:-20}
perturbed=${PERTURBED:-2}
cpu=${DETVM_CPU:-2}
probe_gap=${PROBE_GAP:-3000000}
out=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/out/snapshots
rm -rf "$out"
mkdir -p "$out"
# shellcheck source=scripts/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
: >"$report"
base=(--append detvm.scale=1 --probe-gap "$probe_gap")

fail() {
	say "  FAILED: $*"
	failed=1
}

resume() { # NAME SNAPSHOT [detvm resume options...]: a resume, checked like a boot
	local name=$1 snap=$2 status=0
	shift 2
	"$vmm" resume --kernel "$kernel" --snapshot "$snap" --cpu "$cpu" "$@" \
		>"$out/$name.serial" 2>"$out/$name.summary" || status=$?
	check_boot "$name" "$status"
}

perturbed_resume() { # NAME SNAPSHOT: a resume while the VMM is stopped and continued
	local name=$1 snap=$2 status=0 pid poker
	"$vmm" resume --kernel "$kernel" --snapshot "$snap" --cpu "$cpu" \
		>"$out/$name.serial" 2>"$out/$name.summary" &
	pid=$!
	(while kill -STOP "$pid" 2>/dev/null; do
		sleep 0.002
		kill -CONT "$pid" 2>/dev/null || true
		sleep 0.005
	done) &
	poker=$!
	wait "$pid" || status=$?
	wait "$poker" || true
	check_boot "$name" "$status"
}

field() { # KEY NAME
	values "$1" <(row "$2")
}

# ends_like_straight NAME: the continuation NAME ended exactly as the straight
# run did, with the console output the straight run had left at its start.
ends_like_straight() {
	local name=$1 key from
	for key in trace exits branches instructions memory; do
		if [ "$(field "$key" "$name")" != "$(field "$key" straight)" ]; then
			fail "$name ends with $key $(field "$key" "$name"), the straight run with $(field "$key" straight)"
			return
		fi
	done
	from=$(field console_from "$name")
	if ! tail -c +"$((from + 1))" "$out/straight.serial" | cmp -s - "$out/$name.serial"; then
		fail "$name's console output is not the straight run's from byte $from on"
	fi
}

say "detvm snapshot experiment, $(date -u +%Y-%m-%dT%H:%M:%SZ), CPU $cpu, probes every $probe_gap branches"
say "kernel $(sha256sum <"$kernel" | cut -c1-16), initramfs $(sha256sum <"$initramfs" | cut -c1-16)"

# 1.
boot plain 1 "${base[@]}" --log "$out/plain.log"
"$vmm" console "$out/plain.log" >"$out/plain.console"
rm -f "$out/plain.log"
line() { # TEXT: branch count at which the console line containing TEXT began
	awk -F'\t' -v t="$1" 'index($3, t) { print $1; exit }' "$out/plain.console"
}
between() { # TEXT_A TEXT_B: the branch count halfway between two lines
	echo $((($(line "$1") + $(line "$2")) / 2))
}
early=$(($(line 'Run /init as init process') / 2))
blocked=$(between 'phase pipes' 'phase crunch')
exit_free=$(between 'phase racy-counter' 'phase spin-until-flag')
syscalls=$(($(line 'phase syscalls-and-faults') + 1000000))
fpu=$(between 'phase fpu-across-preemption' 'phase end')
points=($early $blocked $exit_free $syscalls $fpu)
say ""
say "1. snapshot points: early boot $early, blocked in the kernel $blocked, exit-free loops $exit_free,"
say "   syscalls $syscalls, FPU/AVX live $fpu"

# 2.
boot straight 1 "${base[@]}" --snapshot-at "$(
	IFS=,
	echo "${points[*]}"
)" --snapshots "$out/snaps"
say ""
say "2. straight run with snapshot stops, against the reference run"
row plain >"$out/invisible.tsv"
row straight >>"$out/invisible.tsv"
same "trace" trace "$out/invisible.tsv"
same "exit count" exits "$out/invisible.tsv"
same "console output" serial "$out/invisible.tsv"
same "branch count" branches "$out/invisible.tsv"
same "instruction count" instructions "$out/invisible.tsv"
same "memory hash" memory "$out/invisible.tsv"
# "detvm-snapshot: branch B to DIR in T ms (N bytes of state), A ms after start":
# the boot reached B after A ms less the time the earlier snapshots took.
while read -r b took cold; do
	say "  snapshot at branch $b: taken in $took ms; the boot got there in $cold ms"
done < <(awk '/^detvm-snapshot:/ { print $3, $7, $13 - $7 - spent; spent += $7 }' "$out/straight.summary")
for p in "${points[@]}"; do
	say "  snapshot $p: memory $(stat -c %s "$out/snaps/$p/memory") bytes ($(du -k "$out/snaps/$p/memory" | cut -f1) KiB on disk), state $(stat -c %s "$out/snaps/$p/state") bytes"
done
(cd "$out/snaps" && sha256sum ./*/state ./*/memory) >"$out/snaps.sha256"

# 3.
say ""
say "3. $resumes resumes of each snapshot, and $perturbed perturbed"
for p in "${points[@]}"; do
	for i in $(seq 1 "$resumes"); do
		resume "r$p-$i" "$out/snaps/$p"
		ends_like_straight "r$p-$i"
	done
	start_hog
	for i in $(seq 1 "$perturbed"); do
		perturbed_resume "p$p-$i" "$out/snaps/$p"
		ends_like_straight "p$p-$i"
	done
	stop_hog
	times=$(for i in $(seq 1 "$resumes"); do sed -n 's/^detvm-resume: .* in \([0-9]*\) ms$/\1/p' "$out/r$p-$i.summary"; done | sort -n)
	say "  snapshot $p: $((resumes + perturbed)) continuations checked; resume took $(head -1 <<<"$times")-$(tail -1 <<<"$times") ms; host exits in the perturbed ones: $(for i in $(seq 1 "$perturbed"); do field host_exits "p$p-$i"; done | tr '\n' ' ')"
done

# 4.
say ""
say "4. a chain"
resume chain "$out/snaps/${points[0]}" --snapshot-at "$(
	IFS=,
	echo "${points[*]:1}"
)" --snapshots "$out/chain"
ends_like_straight chain
for p in "${points[@]:1}"; do
	if cmp -s "$out/chain/$p/state" "$out/snaps/$p/state" && cmp -s "$out/chain/$p/memory" "$out/snaps/$p/memory"; then
		say "  snapshot $p taken again by the resumed run: byte-identical to the straight run's"
	else
		fail "snapshot $p taken again by the resumed run differs from the straight run's"
	fi
done
resume chain-end "$out/chain/${points[2]}" --snapshots "$out/unasked"
ends_like_straight chain-end
say "  resuming the chain's snapshot ${points[2]} ends as the straight run did"
if [ -e "$out/unasked" ]; then
	fail "a resume with --snapshots but no --snapshot-at saved something"
else
	say "  that resume had --snapshots but no --snapshot-at, and saved nothing"
fi

# 5.
say ""
say "5. branches from snapshot $blocked (stalls every 5e6 branches, up to 3 ms)"
for name in b11-0 b11-1 b11-2 b11-3 b11-4 b12-0 b13-0; do
	seed=${name%-*}
	resume "$name" "$out/snaps/$blocked" --stalls "${seed#b}:5000000:3000000"
done
for i in 0 1 2 3 4; do row "b11-$i"; done >"$out/b11.tsv"
same "seed 11, five continuations: trace" trace "$out/b11.tsv"
same "seed 11, five continuations: console output" serial "$out/b11.tsv"
same "seed 11, five continuations: memory" memory "$out/b11.tsv"
say "  stalls in each: $(values stalls "$out/b11.tsv" | sort -u | tr '\n' ' ')"
cat <(row b11-0) <(row b12-0) <(row b13-0) <(row r$blocked-1) >"$out/bseeds.tsv"
consoles=$(distinct serial "$out/bseeds.tsv")
racy=$(for f in b11-0 b12-0 b13-0 r$blocked-1; do grep -o 'racy=[0-9]*' "$out/$f.serial"; done)
say "  seeds 11, 12, 13 and no stalls: $consoles distinct console outputs; racy counter $(tr '\n' ' ' <<<"$racy")"
if [ "$consoles" -ne 4 ] || [ "$(sort -u <<<"$racy" | wc -l)" -ne 4 ]; then
	fail "stall seeds do not all lead to different guest behaviour"
fi
if (cd "$out/snaps" && sha256sum --quiet -c "$out/snaps.sha256"); then
	say "  every snapshot file is byte-identical to what the straight run wrote"
else
	fail "a snapshot file changed"
fi
boot fresh-stalls-1 1 "${base[@]}" --stalls 11:5000000:3000000
boot fresh-stalls-2 1 "${base[@]}" --stalls 11:5000000:3000000
cat <(row fresh-stalls-1) <(row fresh-stalls-2) >"$out/fresh.tsv"
same "fresh runs with stall seed 11: trace" trace "$out/fresh.tsv"
say "  stalls in the fresh runs: $(field stalls fresh-stalls-1); trace differs from the run without stalls: $([ "$(field trace fresh-stalls-1)" != "$(field trace plain)" ] && echo yes || echo NO)"

# 6.
say ""
say "6. refusals"
refused() { # LABEL EXPECTED_TEXT SNAPSHOT [KERNEL [detvm resume options...]]
	local status=0 label=$1 expected=$2 snap=$3 with=${4:-$kernel}
	shift $(($# < 4 ? $# : 4))
	"$vmm" resume --kernel "$with" --snapshot "$snap" --cpu "$cpu" "$@" >/dev/null 2>"$out/refused.err" || status=$?
	if [ "$status" -ne 0 ] && grep -q "$expected" "$out/refused.err"; then
		say "  $label: refused ($(sed 's/^detvm: error: //' "$out/refused.err" | cut -c1-110))"
	else
		fail "$label was not refused as expected (exit $status): $(cat "$out/refused.err")"
	fi
}
cp "$kernel" "$out/other-vmlinux"
printf 'x' >>"$out/other-vmlinux"
refused "another kernel image" "kernel image" "$out/snaps/$blocked" "$out/other-vmlinux"
copy_snapshot() { # NAME: a copy of the blocked snapshot
	mkdir -p "$out/$1"
	cp --sparse=always "$out/snaps/$blocked/memory" "$out/$1/memory"
	cp "$out/snaps/$blocked/state" "$out/$1/state"
}
poke() { # FILE OFFSET BYTE
	printf "$(printf '\\x%02x' "$3")" | dd of="$1" bs=1 seek="$2" conv=notrunc status=none
}
# The state starts: magic (8), version (4), kernel hash (8 + 32), CPUID entry
# count (8), then each entry as 8 + 40 bytes: function, index, flags, eax...
copy_snapshot other-cpuid
poke "$out/other-cpuid/state" $((8 + 4 + 40 + 8 + 8 + 12)) 0x7f
refused "a snapshot with another CPUID table" "CPUID" "$out/other-cpuid"
copy_snapshot other-version
poke "$out/other-version/state" 8 99
refused "another format version" "format version" "$out/other-version"
copy_snapshot other-memory
poke "$out/other-memory/memory" 4096 0x78
refused "changed memory" "does not match" "$out/other-memory"
refused "a snapshot point at the snapshot itself" "is not after branch" "$out/snaps/$blocked" "$kernel" --snapshot-at "$blocked"
rm -rf "$out"/other-* "$out"/chain

say ""
if [ "$failed" -eq 0 ]; then
	say "VERDICT: snapshots resume and branch exactly"
else
	say "VERDICT: FAILURES (see above)"
fi
exit "$failed"
