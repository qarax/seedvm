#!/usr/bin/env bash
# The quick check, for every change: the unit tests, then each acceptance
# script with a handful of runs in place of its default hundreds. It takes a
# few minutes.
#
#   scripts/check.sh
#
# It builds the VMM and the initramfs; the kernel must be built
# (kernel/build.sh). Before a release, and after a change to the VMM's run
# loop, the guest kernel or the snapshot format, also run experiment.sh,
# snapshots.sh and workloads.sh at their defaults and soak.sh: a rare
# disagreement needs the full counts to show.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

cargo build --release -p seedvm
cargo test --release -p seedvm
scripts/mkinitramfs.sh
PERTURBED=1 scripts/experiment.sh 4
PERTURBED=1 scripts/snapshots.sh 2
PERTURBED=1 scripts/workloads.sh 3
