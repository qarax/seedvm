# Helpers shared by experiment.sh and soak.sh. Source it after setting
# $out (the results directory), $cpu, and optionally $append.

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
vmm=$repo/target/release/detvm
kernel=$repo/out/vmlinux
initramfs=$repo/out/initramfs.cpio

for f in "$vmm" "$kernel" "$initramfs"; do
	if [ ! -e "$f" ]; then
		echo "$(basename "$0"): missing $f" >&2
		exit 1
	fi
done

report=$out/report.txt
failed=0
say() { echo "$@" | tee -a "$report"; }

run_vmm() { # NAME SEED [detvm run options...]
	local name=$1 seed=$2
	shift 2
	"$vmm" run --kernel "$kernel" --initramfs "$initramfs" --seed "$seed" --cpu "$cpu" "$@" \
		>"$out/$name.serial" 2>"$out/$name.summary"
}

check_boot() { # NAME STATUS
	if [ "$2" -ne 0 ] || ! grep -q '^detvm: exits=' "$out/$1.summary"; then
		echo "$(basename "$0"): boot $1 failed (exit $2):" >&2
		cat "$out/$1.summary" >&2
		exit 1
	fi
}

boot() { # NAME SEED [detvm run options...]
	local status=0
	run_vmm "$@" || status=$?
	check_boot "$1" "$status"
}

# perturbed_boot NAME SEED [detvm run options...]: a boot while the VMM is
# stopped and continued every ~7 ms (each stop makes KVM_RUN return EINTR).
# Start the busy loop that shares the core with start_hog first.
perturbed_boot() {
	local name=$1 seed=$2 status=0 pid poker
	shift 2
	# Started directly, not through run_vmm, so $! is the VMM itself.
	"$vmm" run --kernel "$kernel" --initramfs "$initramfs" --seed "$seed" --cpu "$cpu" "$@" \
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

start_hog() {
	taskset -c "$cpu" bash -c 'while :; do :; done' &
	hog=$!
}

stop_hog() {
	kill "$hog"
	wait "$hog" 2>/dev/null || true
}

row() { # NAME: the boot as a row of key=value fields
	printf 'name=%s\tserial=%s\t%s\n' "$1" "$(sha256sum <"$out/$1.serial" | cut -d' ' -f1)" \
		"$(sed -n 's/^detvm: exits=/exits=/p' "$out/$1.summary" | tr ' ' '\t')"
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
