#!/usr/bin/env bash
# Fail if vmlinux contains an RDTSC or RDTSCP instruction outside the
# allowlist. Each allowlist line is "<symbol> <justification>": the function
# (as objdump names it) that contains the instruction, and why it can never
# execute. An entry that no longer matches anything also fails, so the list
# cannot go stale.
#
#   kernel/check-rdtsc.sh VMLINUX ALLOWLIST
set -euo pipefail

vmlinux=$1
allowlist=$2

found=$(objdump -d --no-show-raw-insn "$vmlinux" | awk '
	/^[0-9a-f]+ <.*>:$/ { sym = $2; gsub(/[<>:]/, "", sym); next }
	$2 == "rdtsc" || $2 == "rdtscp" { print sym, $2, $1 }
')

allowed=$(awk '!/^#/ && NF { print $1 }' "$allowlist" | sort -u)
fail=0
while read -r sym insn addr; do
	[ -n "$sym" ] || continue
	if ! grep -qxF "$sym" <<<"$allowed"; then
		echo "check-rdtsc: $insn at $addr in $sym is not in $allowlist" >&2
		fail=1
	fi
done <<<"$found"
for sym in $allowed; do
	if ! awk '{ print $1 }' <<<"$found" | grep -qxF "$sym"; then
		echo "check-rdtsc: allowlist entry $sym matches no RDTSC or RDTSCP in vmlinux" >&2
		fail=1
	fi
done
if [ "$fail" -ne 0 ]; then
	exit 1
fi
echo "check-rdtsc: $(grep -c . <<<"$found" || true) RDTSC/RDTSCP sites, all allowlisted"
