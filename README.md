# seedvm

seedvm is a deterministic virtual machine monitor for Linux guests, built on
stock KVM. Run a guest twice from the same seed and it executes identically:
the same instructions, the same thread interleavings, the same clock readings,
the same random numbers.

That makes every failure reproducible, and it lets you snapshot a run and try
different faults from the same point. It is the kind of hypervisor that
deterministic simulation testing needs, in the spirit of Antithesis.

**Status: experimental.** It boots a patched Linux 6.16 guest and runs
unmodified programs on it, from a container image or the Alpine root filesystem
it builds: SQLite, PostgreSQL, a three-member etcd cluster and Python so far.
The guest has one vCPU and no network to the outside: programs talk over
loopback, or between the nodes a run can have.

## What it does

- **Searches seeds.** `seedvm explore` runs a command under many seeds at
  once, groups the runs by how they ended, and prints the command line that
  reproduces each.
- **Injects faults.** A stall jumps time forward while the guest does not run; a
  pause holds one thread at a seeded instruction while the others run on; a
  partition splits the network between a run's nodes in two.
- **Cuts the power.** `seedvm powercut` boots from the disks a power cut could
  have left, checks each, and names the few blocks whose loss is enough to fail.
- **Finds the cause.** `seedvm pinpoint` finds the one fault that decides a
  failure, and what the other threads did to memory meanwhile.
- **Debugs in both directions.** `seedvm gdb` opens any run in gdb, where
  `reverse-continue` finds the write that broke a value.
- **Snapshots.** Save a run at an exact point, then resume it in a new process,
  or branch from it with different faults.

## Requirements

- An Intel CPU, Broadwell or later, and `/dev/kvm`. A VM with nested
  virtualization works too; AMD is not supported yet.
- `sudo sysctl -w kernel.perf_event_paranoid=1`. Nothing else needs root.
- To build: rustup, gcc, make, flex, bison, bc, libelf headers, binutils, curl
  and patch.
- For disk images: e2fsprogs 1.47.1 or later with libarchive, and skopeo to
  fetch container images. For `seedvm gdb`: gdb. The examples use jq.

[docs/hosts.md](docs/hosts.md) has the details.

## Quick start

Build seedvm and its guest, and check the host:

    kernel/build.sh                    # guest kernel   -> out/vmlinux
    scripts/mkinitramfs.sh             # guest userspace -> out/initramfs.cpio
    cargo build --release -p seedvm    # the VMM        -> target/release/seedvm
    target/release/seedvm install-guest out/vmlinux out/initramfs.cpio
    target/release/seedvm doctor       # says what to fix, if anything

Import a container image, and search 32 seeds for those where the threads of
`examples/flaky.py` lose an update:

    skopeo copy docker://docker.io/library/python:3.12-slim oci:out/images/python:latest
    target/release/seedvm image import out/images/python out/images/python.ext4 --add examples:/work
    target/release/seedvm explore --seeds 1..32 --memory 512 --image out/images/python.ext4 \
        --out out/race -- python3 /work/flaky.py counter >out/race.json
    jq -c '.groups[] | {verdict, status, seeds}' out/race.json

Run a failing seed again. It fails the same way every time:

    eval "$(jq -r 'first(.groups[] | select(.verdict != "success")) | .reproduce' out/race.json)"

## Documentation

- [Running programs](docs/running.md): results and exit codes, the root
  filesystem, container images, every option.
- [Finding bugs](docs/finding-bugs.md): the loop for scripts and agents,
  [searching seeds](docs/finding-bugs.md#searching-seeds),
  [snapshots](docs/finding-bugs.md#snapshots-and-branching),
  [pinpointing a failure](docs/finding-bugs.md#pinpointing-a-failure),
  [partitioning the network](docs/finding-bugs.md#partitioning-the-network),
  [debugging a run](docs/finding-bugs.md#debugging-a-run),
  [cutting the power](docs/finding-bugs.md#cutting-the-power).
- [Hosts](docs/hosts.md): supported CPUs, `seedvm doctor`, the CPU the guest
  sees, running in a VM, on KubeVirt for one.
- [Internals](docs/internals.md): how it works, the guest kernel, the tests,
  [limitations](docs/internals.md#limitations).
- [qarax under seedvm](consumers/qarax/README.md): a whole project's test suite,
  run under many seeds.

After a change, run `scripts/check.sh` (about six minutes).

## Licence

seedvm is licensed under either of the [MIT licence](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option. The exception is
`kernel/patches/`: the patches are derived from Linux and licensed under
GPL-2.0.
