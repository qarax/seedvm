# Helpers shared by the test scripts. Source it after setting $out (the
# results directory) and $cpu.

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
vmm=$repo/target/release/seedvm
kernel=$repo/out/vmlinux
initramfs=$repo/out/initramfs.cpio

for f in "$vmm" "$kernel" "$initramfs"; do
	if [ ! -e "$f" ]; then
		echo "$(basename "$0"): missing $f" >&2
		exit 1
	fi
done
# The scripts read each run's result (--result) with jq.
if ! command -v jq >/dev/null; then
	echo "$(basename "$0"): needs jq" >&2
	exit 1
fi

report=$out/report.txt
failed=0
say() { echo "$@" | tee -a "$report"; }

run_vmm() { # NAME SEED [seedvm run options...]
	local name=$1 seed=$2
	shift 2
	"$vmm" run --kernel "$kernel" --initramfs "$initramfs" --seed "$seed" --cpu "$cpu" --end-hashes \
		--console "$out/$name.serial" --stderr "$out/$name.stderr" --result "$out/$name.json" "$@" >"$out/$name.stdout" 2>"$out/$name.err"
}

check_boot() { # NAME STATUS
	if [ "$2" -ne 0 ] || [ "$(jq -r .verdict "$out/$1.json" 2>/dev/null)" != success ]; then
		echo "$(basename "$0"): boot $1 failed (exit $2):" >&2
		cat "$out/$1.err" "$out/$1.json" >&2
		exit 1
	fi
}

boot() { # NAME SEED [seedvm run options...]
	local status=0
	run_vmm "$@" || status=$?
	check_boot "$1" "$status"
}

# perturbed_boot NAME SEED [seedvm run options...]: a boot while the VMM is
# stopped and continued every ~7 ms (each stop makes KVM_RUN return EINTR).
# Start the busy loop that shares the core with start_hog first.
perturbed_boot() {
	local name=$1 seed=$2 status=0 pid poker
	shift 2
	# Started directly, not through run_vmm, so $! is the VMM itself.
	"$vmm" run --kernel "$kernel" --initramfs "$initramfs" --seed "$seed" --cpu "$cpu" --end-hashes \
		--console "$out/$name.serial" --stderr "$out/$name.stderr" --result "$out/$name.json" "$@" >"$out/$name.stdout" 2>"$out/$name.err" &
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

# settle_log NAME REFERENCE SEED [seedvm run options...]: what to do with the
# log ($out/NAME.log) of a boot that should have ended as REFERENCE did, both
# with this seed and these options. If it did, the log is deleted. If not, it is
# the only record of what went wrong, and stays: REFERENCE is made again with a
# log, and the report says where the two part.
settle_log() {
	local name=$1 ref=$2 seed=$3
	shift 3
	if [ "$(field trace "$name")" = "$(field trace "$ref")" ]; then
		rm "$out/$name.log"
		return
	fi
	boot "$name-ref" "$seed" --log "$out/$name-ref.log" "$@"
	say "  $name DIVERGES from $ref (logs kept: $name.log, and $name-ref.log of $ref made again):"
	"$vmm" diff "$out/$name-ref.log" "$out/$name.log" 2>&1 | tee -a "$report" || true
}

start_hog() {
	taskset -c "$cpu" bash -c 'while :; do :; done' &
	hog=$!
	# A failed boot exits the script: take the busy loop with it.
	trap 'kill "$hog" 2>/dev/null || true' EXIT
}

stop_hog() {
	kill "$hog"
	wait "$hog" 2>/dev/null || true
	trap - EXIT
}

fail() {
	say "  FAILED: $*"
	failed=1
}

# run_explore NAME [seedvm explore options...]: seedvm explore with the guest
# kernel and --out $out/NAME, SEEDVM_JOBS at a time if set; its document goes
# to $out/NAME.json, its stderr to $out/NAME.err and its exit code to
# $explored.
run_explore() {
	local name=$1 jobs=()
	shift
	if [ -n "${SEEDVM_JOBS:-}" ]; then
		jobs=(--jobs "$SEEDVM_JOBS")
	fi
	explored=0
	"$vmm" explore --kernel "$kernel" "${jobs[@]}" --out "$out/$name" "$@" >"$out/$name.json" 2>"$out/$name.err" ||
		explored=$?
}

# explore_boots PREFIX SEEDS REPEAT [seedvm run options...]: quiet boots in
# parallel through seedvm explore (each on a CPU of its own from this
# process's affinity mask), checked like boot's. A boot is named PREFIX and
# its seed, or with REPEAT above 1 its repeat, and gets the files a boot has:
# $out/NAME.json, .serial, .stdout and .stderr.
explore_boots() {
	local prefix=$1 seeds=$2 repeat=$3
	shift 3
	run_explore "$prefix" --initramfs "$initramfs" --seeds "$seeds" --repeat "$repeat" --end-hashes "$@"
	if [ "$explored" -ne 0 ]; then
		echo "$(basename "$0"): boots $prefix* failed (explore exit $explored):" >&2
		cat "$out/$prefix.err" >&2
		jq -c '.groups' "$out/$prefix.json" >&2 || true
		exit 1
	fi
	local name result console stdout stderr
	while IFS=$'\t' read -r name result console stdout stderr; do
		# Relative, so they still lead there when remote.sh brings $out back.
		ln -sr "$result" "$out/$name.json"
		ln -sr "$console" "$out/$name.serial"
		ln -sr "$stdout" "$out/$name.stdout"
		ln -sr "$stderr" "$out/$name.stderr"
	done < <(jq -r --arg p "$prefix" --argjson r "$repeat" \
		'.runs[] | [$p + (if $r > 1 then .repeat else .seed end | tostring), .result, .console, .stdout, .stderr] | @tsv' \
		"$out/$prefix.json")
}

# reproduces NAME: each run of exploration NAME that did not succeed ends the
# same when run again from its command line: exit code, stdout and stderr.
reproduces() {
	local doc=$out/$1.json i n=0 cmd status
	for i in $(jq -r '.runs | to_entries[] | select(.value.verdict != "success") | .key' "$doc"); do
		cmd=$(jq -r ".runs[$i].reproduce" "$doc")
		status=0
		(cd "$(jq -r .explore.cwd "$doc")" && eval "$cmd") >"$out/$1.again.stdout" 2>"$out/$1.again.stderr" || status=$?
		if [ "$status" != "$(jq -r ".runs[$i].exit_code" "$doc")" ] ||
			! cmp -s "$out/$1.again.stdout" "$(jq -r ".runs[$i].stdout" "$doc")" ||
			! cmp -s "$out/$1.again.stderr" "$(jq -r ".runs[$i].stderr" "$doc")"; then
			fail "$(jq -r ".runs[$i].name" "$doc") of $1 does not reproduce: exit $status, output in $out/$1.again.*"
		fi
		n=$((n + 1))
	done
	say "  each of the $n failing runs ends the same run again from its command line (exit code, stdout, stderr)"
}

# explore_cpus NAME: the CPUs exploration NAME ran on.
explore_cpus() {
	jq -r '.explore.cpus | map(tostring) | join(",")' "$out/$1.json"
}

# allowed_cpus: the CPUs this process may run on, one a line.
allowed_cpus() {
	local part
	for part in $(grep Cpus_allowed_list /proc/self/status | cut -f2 | tr ',' ' '); do
		seq "${part%-*}" "${part#*-}"
	done
}

resume_vmm() { # NAME SNAPSHOT [seedvm resume options...]
	local name=$1 snap=$2
	shift 2
	"$vmm" resume --kernel "$kernel" --snapshot "$snap" --cpu "$cpu" --end-hashes \
		--console "$out/$name.serial" --stderr "$out/$name.stderr" --result "$out/$name.json" "$@" >"$out/$name.stdout" 2>"$out/$name.err"
}

resume() { # NAME SNAPSHOT [seedvm resume options...]: a resume, checked like a boot
	local status=0
	resume_vmm "$@" || status=$?
	check_boot "$1" "$status"
}

perturbed_resume() { # NAME SNAPSHOT [seedvm resume options...]: a resume while the VMM is stopped and continued
	local name=$1 snap=$2 status=0 pid poker
	shift 2
	"$vmm" resume --kernel "$kernel" --snapshot "$snap" --cpu "$cpu" --end-hashes \
		--console "$out/$name.serial" --stderr "$out/$name.stderr" --result "$out/$name.json" "$@" >"$out/$name.stdout" 2>"$out/$name.err" &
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

# ends_like NAME REFERENCE: the continuation NAME ended exactly as the run
# REFERENCE did, with the console output REFERENCE had left at its start. The
# instruction count is no part of it: a CPU may miscount it (counters.rs).
ends_like() {
	local name=$1 ref=$2 key from
	for key in trace exits branches memory disk.hash; do
		if [ "$(field "$key" "$name")" != "$(field "$key" "$ref")" ]; then
			fail "$name ends with $key $(field "$key" "$name"), $ref with $(field "$key" "$ref")"
			return
		fi
	done
	from=$(field console.from "$name")
	if ! tail -c +"$((from + 1))" "$out/$ref.serial" | cmp -s - "$out/$name.serial"; then
		fail "$name's console output is not $ref's from byte $from on"
	fi
}

row() { # NAME: the boot as a row of key=value fields, its result's (NAME.json) with dotted keys
	printf 'name=%s\tserial=%s\t%s\n' "$1" "$(sha256sum <"$out/$1.serial" | cut -d' ' -f1)" \
		"$(jq -r '[paths(scalars) as $p | "\($p | map(tostring) | join("."))=\(getpath($p) | tostring | gsub("[\t\n]"; " "))"] | join("\t")' "$out/$1.json")"
}

values() { # KEY TABLE: every value KEY takes, one per row
	awk -F'\t' -v key="$1" '{ for (i = 1; i <= NF; i++) { n = index($i, "="); if (substr($i, 1, n - 1) == key) print substr($i, n + 1) } }' "$2"
}

distinct() { # KEY TABLE
	values "$1" "$2" | sort -u | wc -l
}

same() { # LABEL KEY TABLE: one value in every row, or a failure
	local n
	n=$(distinct "$2" "$3")
	if [ "$n" -eq 1 ]; then
		say "  $1: identical in all $(wc -l <"$3") runs ($(values "$2" "$3" | head -1))"
	else
		say "  $1: $n DIFFERENT values"
		failed=1
	fi
}

spread() { # LABEL KEY TABLE: how many values, and their range
	local n
	n=$(distinct "$2" "$3")
	say "  $1: $n distinct value(s), min $(values "$2" "$3" | sort -n | head -1), max $(values "$2" "$3" | sort -n | tail -1)"
}

total() { # KEY TABLE: the sum of KEY over the rows
	values "$1" "$2" | awk '{ s += $1 } END { print s + 0 }'
}

histogram() { # KEY TABLE: element-wise sum of comma-separated histograms
	values "$1" "$2" | awk -F, '{ for (i = 1; i <= NF; i++) s[i] += $i; n = NF } END { for (i = 1; i <= n; i++) printf "%s%d", (i > 1 ? "," : ""), s[i]; print "" }'
}