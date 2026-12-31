#!/usr/bin/env bash
# seedvm on another machine: a seed there and here must give the same run,
# each machine must resume the other's snapshot, and there the acceptance
# scripts must pass with a handful of runs, as check.sh runs them here.
#
#   scripts/remote.sh HOST [quick]
#
# HOST is an ssh destination (user@address, or a Host from ~/.ssh/config, the
# place for a port or a key; REMOTE_SSH adds ssh options) running Linux on a
# CPU seedvm supports, with bash, jq and python3. Nothing is built or
# installed there: this machine's seedvm, guest kernel, initramfs, root image,
# scripts and examples go to ~/seedvm-remote on HOST, which is removed once
# the results are back in out/remote/ (the verdicts in out/remote/report.txt).
# If kernel.perf_event_paranoid is above 1 there, or /dev/kvm is not writable,
# the job fixes that with sudo -n (the second by joining the kvm group).
#
#   1. The doctor's checks pass there.
#   2. A boot with seed 1 that takes a snapshot, here and there: trace, exits,
#      branch count, console and memory must be the same, and the two
#      snapshots byte-identical. The instruction counts, which a CPU may get
#      wrong, are reported.
#   3. Each resumes the other's snapshot, and ends as the straight run did.
#   4. Unless quick: experiment.sh 4, snapshots.sh 2 and workloads.sh 3 there
#      (PERTURBED=1 each, with the root image built here), which must pass. If
#      one fails, everything the three left comes back too, in
#      out/remote/there/{experiment,snapshots,workloads}: a rare disagreement
#      may not show itself again.
set -euo pipefail

host=${1:?usage: scripts/remote.sh HOST [quick]}
mode=${2:-full}
cpu=${SEEDVM_CPU:-2}
out=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/out/remote
rm -rf "$out"
mkdir -p "$out"
# shellcheck source=scripts/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
: >"$report"
read -ra ssh_opts <<<"${REMOTE_SSH:-}"
on_host() { ssh -o BatchMode=yes "${ssh_opts[@]}" "$host" "$@"; }

rootfs=$repo/out/rootfs.ext4
if [ "$mode" = full ] && [ ! -e "$rootfs" ]; then
	echo "remote.sh: missing $rootfs (rootfs/build.sh), which workloads.sh runs from" >&2
	exit 1
fi
at=120000000
workload=(--append seedvm.scale=1 --snapshot-at "$at")

say "seedvm remote, $(date -u +%Y-%m-%dT%H:%M:%SZ): here $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs), Linux $(uname -r)"

# 2, here.
boot here 1 "${workload[@]}" --snapshots "$out/here-snaps"

# What goes there: the files lib.sh looks for, where it looks for them, the
# root image, this machine's snapshot, and the job.
bundle=$out/bundle
mkdir -p "$bundle/target/release" "$bundle/out"
cp "$vmm" "$bundle/target/release/"
cp "$kernel" "$initramfs" "$bundle/out/"
cp -r "$repo/scripts" "$repo/examples" "$bundle/"
cp -r "$out/here-snaps" "$bundle/"
if [ "$mode" = full ]; then
	cp --sparse=always "$rootfs" "$rootfs.index" "$rootfs.config" "$bundle/out/"
fi
cat >"$bundle/job.sh" <<EOF
set -euo pipefail
if [ ! -w /dev/kvm ]; then
	# The kvm group, not an ACL entry: logind rewrites the ACLs of /dev/kvm as
	# sessions come and go.
	sudo -n usermod -aG kvm "\$(id -un)"
	exec sg kvm -c "bash \$0"
fi
cd ~/seedvm-remote
out=\$PWD/out/remote cpu=$cpu
mkdir -p "\$out"
source scripts/lib.sh
echo "\$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs), Linux \$(uname -r)" >"\$out/machine.txt"
if [ "\$(cat /proc/sys/kernel/perf_event_paranoid)" -gt 1 ]; then
	sudo -n sysctl -qw kernel.perf_event_paranoid=1
fi
"\$vmm" doctor --kernel "\$kernel" --initramfs "\$initramfs" >"\$out/doctor.txt"
boot there 1 ${workload[*]} --snapshots "\$out/there-snaps"
resume there-from-here "\$PWD/here-snaps/$at"
if [ $mode = full ]; then
	status=0
	PERTURBED=1 scripts/experiment.sh 4 >"\$out/experiment.log" 2>&1 || status=1
	PERTURBED=1 scripts/snapshots.sh 2 >"\$out/snapshots.log" 2>&1 || status=1
	ROOTFS_PREBUILT=1 PERTURBED=1 scripts/workloads.sh 3 >"\$out/workloads.log" 2>&1 || status=1
	for script in experiment snapshots workloads; do
		cp "out/\$script/report.txt" "\$out/\$script-report.txt" || true
	done
	if [ \$status -ne 0 ]; then
		mv out/experiment out/snapshots out/workloads "\$out/"
	fi
	exit \$status
fi
EOF
tar -C "$bundle" --sparse -czf "$out/bundle.tar.gz" .
say "bundle: $(du -h "$out/bundle.tar.gz" | cut -f1)"

on_host 'rm -rf ~/seedvm-remote && mkdir ~/seedvm-remote && tar -C ~/seedvm-remote -xzf -' <"$out/bundle.tar.gz"
status=0
on_host 'bash ~/seedvm-remote/job.sh' >"$out/job.log" 2>&1 || status=$?
mkdir -p "$out/there"
on_host 'tar -C ~/seedvm-remote/out/remote --sparse -czf - .' | tar -C "$out/there" -xzf -
on_host 'rm -rf ~/seedvm-remote'
for f in "$out/there"/there*; do
	ln -s "$f" "$out/"
done

say ""
say "1. the doctor there ($(cat "$out/there/machine.txt" 2>/dev/null || echo "machine unknown"))"
if [ -s "$out/there/doctor.txt" ]; then
	sed 's/^/  /' "$out/there/doctor.txt" | tee -a "$report"
fi
if [ ! -e "$out/there/there-from-here.json" ]; then
	fail "the job there stopped early (exit $status): see $out/job.log"
	say ""
	say "VERDICT: seedvm does NOT run there as it does here"
	exit 1
fi

# 3, here.
resume here-from-there "$out/there/there-snaps/$at"

say ""
say "2. seed 1 here and there"
row here >"$out/both.tsv"
row there >>"$out/both.tsv"
same "trace" trace "$out/both.tsv"
same "exit count" exits "$out/both.tsv"
same "console output" serial "$out/both.tsv"
same "branch count" branches "$out/both.tsv"
same "memory hash" memory "$out/both.tsv"
spread "instruction count" instructions "$out/both.tsv"
for part in state memory; do
	if cmp -s "$out/here-snaps/$at/$part" "$out/there/there-snaps/$at/$part"; then
		say "  the snapshots at branch $at: $part byte-identical"
	else
		fail "the snapshots at branch $at differ in $part"
	fi
done
say "  microseconds per exact stop: $(values stops.us_per_stop "$out/both.tsv" | tr '\n' ' ')"

say ""
say "3. each resumes the other's snapshot"
ends_like there-from-here here
ends_like here-from-there here
if [ "$failed" -eq 0 ]; then
	say "  both end as the straight run did (trace, exits, branches, memory, console)"
fi

if [ "$mode" = full ]; then
	say ""
	say "4. the acceptance scripts there"
	for script in experiment snapshots workloads; do
		say "  $script: $(grep -h '^VERDICT' "$out/there/$script-report.txt" 2>/dev/null || echo "no verdict: see $out/there/$script.log")"
	done
	if [ "$status" -ne 0 ]; then
		fail "an acceptance script failed there: see $out/there/*.log, and what the scripts left in $out/there/*/"
	fi
fi

say ""
if [ "$failed" -eq 0 ]; then
	say "VERDICT: a run there is the run here"
else
	say "VERDICT: seedvm does NOT run there as it does here"
	exit 1
fi
