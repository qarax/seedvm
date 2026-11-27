#!/usr/bin/env bash
# Check that every IDT entry stub in vmlinux reaches error_entry without a
# conditional branch on the way, unless the allowlist says why it may not,
# and that the vector stubs (the early IDT's included) only push and jump to
# their common entry.
#
# While the VMM single-steps the guest, exception and interrupt delivery
# clears the trap flag, so the guest runs unstepped until a hardware
# breakpoint on error_entry (vmm/src/exact.rs, ENTRY_POINTS) stops it. A
# conditional branch retired before that is one the VMM cannot count its way
# through, so it could overshoot an exact stop. Each allowlist line is
# "<stub> <why>"; an entry that matches nothing fails too.
#
#   kernel/check-entry.sh VMLINUX ALLOWLIST
set -euo pipefail

vmlinux=$1
allowlist=$2

syms=$(nm -n "$vmlinux" | awk '$2 ~ /^[Tt]$/ { print $1, $3 }')
allowed=$(awk '!/^#/ && NF { print $1 }' "$allowlist" | sort -u)

# path START END: the conditional branches before the first call or jump,
# and that call or jump's target, as "<count> <target>".
path() {
	objdump -d --no-show-raw-insn --start-address="0x$1" --stop-address="0x$2" "$vmlinux" | awk '
		/^ *[0-9a-f]+:\t/ {
			m = $2
			if ((m ~ /^j/ && m != "jmp") || m ~ /^loop/) { n++ }
			if (m == "call" || m == "jmp") { print n + 0, $NF; exit }
		}'
}

fail=0
checked=0
seen=""
while read -r addr name next; do
	case "$name" in
	asm_exc_* | asm_sysvec_* | asm_common_interrupt | asm_spurious_interrupt) ;;
	*) continue ;;
	esac
	checked=$((checked + 1))
	read -r branches target <<<"$(path "$addr" "$next")"
	if [ "$branches" -eq 0 ] && [ "$target" = "<error_entry>" ]; then
		continue
	fi
	if grep -qxF "$name" <<<"$allowed"; then
		seen="$seen $name"
		continue
	fi
	echo "check-entry: $name retires $branches conditional branch(es) before reaching $target" >&2
	fail=1
done < <(awk '{ a[NR] = $1; n[NR] = $2 } END {
	# Each symbol ends where the next symbol at a higher address starts.
	for (i = 1; i < NR; i++) { for (j = i + 1; j <= NR && a[j] == a[i]; j++) {} if (j <= NR) print a[i], n[i], a[j] }
}' <<<"$syms")

# The vector stubs only push the vector (and a dummy error code) and jump to
# their common entry. Exceptions before trap_init go through the early IDT's
# stubs to early_idt_handler_common, which has a breakpoint of its own.
for spec in irq_entries_start:asm_common_interrupt spurious_entries_start:asm_spurious_interrupt \
	early_idt_handler_array:early_idt_handler_common; do
	array=${spec%%:*}
	common=${spec##*:}
	read -r start end < <(awk -v s="$array" 'found && $1 != start { print start, $1; exit } $2 == s { start = $1; found = 1 }' <<<"$syms")
	bad=$(objdump -d --no-show-raw-insn --start-address="0x$start" --stop-address="0x$end" "$vmlinux" | awk -v common="<$common>" '
		/^ *[0-9a-f]+:\t/ {
			m = $2
			if (m == "push" || m == "int3" || m ~ /^nop/ || m == "endbr64") next
			if (m == "jmp" && $NF == common) next
			print
		}')
	if [ -n "$bad" ]; then
		echo "check-entry: $array has more than pushes and jumps to $common:" >&2
		echo "$bad" >&2
		fail=1
	fi
	checked=$((checked + $(objdump -d --no-show-raw-insn --start-address="0x$start" --stop-address="0x$end" "$vmlinux" | grep -c "jmp.*<$common>")))
done

for name in $allowed; do
	if ! grep -qw "$name" <<<"$seen"; then
		echo "check-entry: allowlist entry $name is not an entry stub that needs it" >&2
		fail=1
	fi
done
if [ "$fail" -ne 0 ]; then
	exit 1
fi
echo "check-entry: $checked IDT entry stubs reach error_entry, or their common entry, branch-free or are allowlisted"
