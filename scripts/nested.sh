#!/usr/bin/env bash
# seedvm one level down: the same run on this machine and in a KVM guest of
# it, as a KubeVirt VM would run it, must be the same run.
#
#   scripts/nested.sh [RUNS]      (RUNS defaults to 0)
#
# Needs what experiment.sh needs, qemu-system-x86_64 with virtio-9p, and a
# KVM here that runs nested guests (/sys/module/kvm_intel/parameters/nested
# reads Y). Nothing is installed and nothing needs root.
#
# The VM runs this machine's kernel (NESTED_KERNEL, default the running one's
# image in /boot) on this machine's CPU (-cpu host, which is what libvirt's
# and KubeVirt's host-passthrough asks QEMU for; NESTED_QEMU_CPU names
# another, such as Skylake-Client-v4,pmu=on), with NESTED_CPUS CPUs
# (default 4) and NESTED_MEMORY MiB (default 4096), and NESTED_APPEND added
# to its kernel command line (kvm.enable_pmu=0, say). Its root is this
# machine's, read-only over 9p, so it has the same programs and this
# repository at the same path, and its root user reads what you can read;
# only out/nested/ is writable from it. Everything lands there, the verdicts
# in out/nested/report.txt.
#
#   1. The doctor's checks pass in the VM.
#   2. A boot with seed 1 that takes a snapshot, on the machine and in the
#      VM: trace, exits, branch count, console and memory must be the same,
#      and the two snapshots byte-identical. The instruction counts, which a
#      CPU may get wrong, are reported.
#   3. Each resumes the other's snapshot, and ends as the straight run did.
#   4. With RUNS above 0, experiment.sh RUNS and snapshots.sh RUNS run in the
#      VM too (PERTURBED=1 each) and must pass. That takes about half an
#      hour: G single-steps all of early boot through two hypervisors.
set -euo pipefail

runs=${1:-0}
cpu=${SEEDVM_CPU:-2}
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
out=$repo/out/nested
rm -rf "$out"
mkdir -p "$out"
# shellcheck source=scripts/lib.sh
source "$repo/scripts/lib.sh"
: >"$report"

release=$(uname -r)
image=${NESTED_KERNEL:-}
if [ -z "$image" ]; then
	for image in "/boot/vmlinuz-$release" /boot/vmlinuz-linux; do
		[ -r "$image" ] && break
	done
fi
if [ ! -r "$image" ]; then
	echo "nested.sh: cannot read this machine's kernel image ($image): name one with NESTED_KERNEL" >&2
	exit 1
fi
if [ "$(cat /sys/module/kvm_intel/parameters/nested 2>/dev/null)" != Y ]; then
	echo "nested.sh: this machine's KVM does not run nested guests (kvm_intel nested=1)" >&2
	exit 1
fi
at=120000000
workload=(--append seedvm.scale=1 --snapshot-at "$at")

say "seedvm nested, $(date -u +%Y-%m-%dT%H:%M:%SZ): $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs), Linux $release"

# The VM's initramfs: a shell and the 9p modules, enough to make this
# machine's root the VM's and run the job in it.
cat >"$out/init" <<'EOF'
#!/usr/bin/bash
export PATH=/usr/bin
mount -t devtmpfs dev /dev
exec </dev/console >/dev/console 2>&1
mount -t proc proc /proc
mount -t sysfs sys /sys
while read -r module; do
	insmod "$module" || echo "nested: cannot load $module"
done </modules
read -r cmdline </proc/cmdline
[[ $cmdline =~ nested\.out=([^ ]+) ]] && out=${BASH_REMATCH[1]}
mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576,cache=loose hostroot /mnt || echo "nested: cannot mount the host's root"
mount -t tmpfs -o size=75% tmpfs /mnt/tmp
mount -t tmpfs tmpfs /mnt/run
mount -t proc proc /mnt/proc
mount -t sysfs sys /mnt/sys
mount -t devtmpfs dev /mnt/dev
mount -t 9p -o trans=virtio,version=9p2000.L,msize=1048576 nestedout "/mnt$out" || echo "nested: cannot mount $out"
# What udev would have made; bash's <(...) needs it.
chroot /mnt /usr/bin/ln -s /proc/self/fd /dev/fd
chroot /mnt /usr/bin/bash "$out/job.sh"
echo $? >"/mnt$out/job.status"
sync
echo o >/proc/sysrq-trigger
sleep 60
EOF
tools=(bash mount kmod mkdir chroot sleep sync)
{
	echo "dir /dev 0755 0 0"
	echo "nod /dev/console 0600 0 0 c 5 1"
	for dir in /proc /sys /mnt /usr /usr/bin /usr/lib; do echo "dir $dir 0755 0 0"; done
	for link in bin sbin; do echo "slink /$link usr/bin 0777 0 0"; done
	for link in lib lib64; do echo "slink /$link usr/lib 0777 0 0"; done
	echo "file /init $out/init 0755 0 0"
	for tool in "${tools[@]}"; do echo "file /usr/bin/$tool $(readlink -f "$(command -v "$tool")") 0755 0 0"; done
	echo "slink /usr/bin/insmod kmod 0777 0 0"
	for tool in "${tools[@]}"; do ldd "$(command -v "$tool")"; done | awk '$3 ~ /^\// { print $3 } $1 ~ /^\/.*ld-linux/ { print $1 }' | sort -u |
		while read -r lib; do echo "file /usr/lib/$(basename "$lib") $(readlink -f "$lib") 0755 0 0"; done
	# The modules 9p over virtio needs, in the order to load them (none
	# when they are built in).
	echo "dir /modules.d 0755 0 0"
	modprobe --show-depends -a 9pnet_virtio 9p | awk '$1 == "insmod" && !seen[$2]++ { print $2 }' |
		while read -r module; do
			echo "file /modules.d/$(basename "$module") $module 0644 0 0"
			echo "/modules.d/$(basename "$module")" >&3
		done 3>"$out/modules"
	echo "file /modules $out/modules 0644 0 0"
} >"$out/initramfs.list"
"$repo/out/gen_init_cpio" "$out/initramfs.list" | gzip -1 >"$out/initramfs.cpio.gz"

# 2, on the machine.
boot host 1 "${workload[@]}" --snapshots "$out/host-snaps"

# What the VM runs, with this script's helpers.
cat >"$out/job.sh" <<EOF
set -euo pipefail
out=$out cpu=$cpu
source $repo/scripts/lib.sh
modprobe kvm_intel
"\$vmm" doctor --kernel "\$kernel" --initramfs "\$initramfs" >"\$out/doctor.txt"
boot vm 1 ${workload[*]} --snapshots "\$out/vm-snaps"
resume vm-from-host "\$out/host-snaps/$at"
if [ $runs -gt 0 ]; then
	# The scripts write under the repository, which is read-only here: run
	# them from a copy in memory.
	mkdir -p /tmp/seedvm/target/release /tmp/seedvm/out
	cp -r $repo/scripts /tmp/seedvm/
	cp "\$vmm" /tmp/seedvm/target/release/
	cp "\$kernel" "\$initramfs" /tmp/seedvm/out/
	status=0
	for script in experiment snapshots; do
		PERTURBED=1 /tmp/seedvm/scripts/\$script.sh $runs >"\$out/\$script.log" 2>&1 || status=1
		cp /tmp/seedvm/out/\$script/report.txt "\$out/\$script-report.txt"
	done
	exit \$status
fi
EOF
qemu-system-x86_64 -machine q35,accel=kvm -cpu "${NESTED_QEMU_CPU:-host}" -smp "${NESTED_CPUS:-4}" -m "${NESTED_MEMORY:-4096}" \
	-kernel "$image" -initrd "$out/initramfs.cpio.gz" -append "console=ttyS0 panic=-1 quiet nested.out=$out ${NESTED_APPEND:-}" \
	-fsdev local,id=root,path=/,security_model=none,readonly=on -device virtio-9p-pci,fsdev=root,mount_tag=hostroot \
	-fsdev local,id=out,path="$out",security_model=none -device virtio-9p-pci,fsdev=out,mount_tag=nestedout \
	-nic none -display none -monitor none -no-reboot -serial "file:$out/vm.console"

say ""
say "1. the doctor in the VM"
if [ -s "$out/doctor.txt" ]; then
	sed 's/^/  /' "$out/doctor.txt" | tee -a "$report"
fi
if [ "$(cat "$out/job.status" 2>/dev/null)" != 0 ]; then
	fail "the VM's job did not succeed (status $(cat "$out/job.status" 2>/dev/null || echo unknown)): see $out/vm.console"
	say ""
	say "VERDICT: seedvm does NOT run in a VM here as it does on the machine"
	exit 1
fi

# 3, on the machine.
resume host-from-vm "$out/vm-snaps/$at"

say ""
say "2. seed 1 on the machine (host) and in the VM (vm)"
row host >"$out/both.tsv"
row vm >>"$out/both.tsv"
same "trace" trace "$out/both.tsv"
same "exit count" exits "$out/both.tsv"
same "console output" serial "$out/both.tsv"
same "branch count" branches "$out/both.tsv"
same "memory hash" memory "$out/both.tsv"
spread "instruction count" instructions "$out/both.tsv"
for part in state memory; do
	if cmp -s "$out/host-snaps/$at/$part" "$out/vm-snaps/$at/$part"; then
		say "  the snapshots at branch $at: $part byte-identical"
	else
		fail "the snapshots at branch $at differ in $part"
	fi
done
say "  microseconds per exact stop: $(values stops.us_per_stop "$out/both.tsv" | tr '\n' ' ')"
say "  wall time (ms): $(values wall.total_ms "$out/both.tsv" | tr '\n' ' ')"

say ""
say "3. each resumes the other's snapshot"
ends_like vm-from-host host
ends_like host-from-vm host
if [ "$failed" -eq 0 ]; then
	say "  both end as the straight run did (trace, exits, branches, memory, console)"
fi

if [ "$runs" -gt 0 ]; then
	say ""
	say "4. experiment.sh $runs and snapshots.sh $runs in the VM"
	for script in experiment snapshots; do
		say "  $script: $(grep '^VERDICT' "$out/$script-report.txt")"
	done
fi

say ""
if [ "$failed" -eq 0 ]; then
	say "VERDICT: a run in a VM on this machine is the run on the machine"
else
	say "VERDICT: seedvm does NOT run in a VM here as it does on the machine"
	exit 1
fi
