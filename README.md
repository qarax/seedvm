# seedvm

seedvm is a deterministic virtual machine monitor for Linux guests, built on
stock KVM. Run a guest twice from the same seed and it executes identically:
the same instructions, the same thread interleavings, the same clock readings,
the same random numbers.

That makes every failure reproducible, and it lets you snapshot a run and try
different faults from the same point. It is the kind of hypervisor that
deterministic simulation testing needs, in the spirit of Antithesis.

**Status: experimental.** It boots a patched Linux 6.16 guest with a disk and
an Alpine Linux root filesystem, and runs unmodified programs on it
deterministically: SQLite, PostgreSQL with pgbench, a three-member etcd
cluster, and Python. There is no network device yet (programs talk over
loopback).

## What it does

- **Deterministic runs.** Same seed, same run, whatever else the host is doing.
- **Exact stops.** The guest can be stopped at an exact point in its
  execution, so timer interrupts preempt it at the same instruction every run.
- **Snapshots.** Save a run at an exact point and resume it later in a new
  process. The resumed run ends exactly as the original did.
- **Branching.** Resume one snapshot many times with different fault seeds to
  explore different futures from the same state.
- **A disk.** A virtio block device over a read-only base image. What the
  guest writes goes to an overlay that belongs to the run and travels with its
  snapshots; seedvm tracks which written blocks the guest has flushed.
- **Real software.** A reproducible Alpine root filesystem with PostgreSQL,
  SQLite, etcd and Python, built without root.
- **Faults.** A stall, where time jumps forward while the guest does not run
  (what a paused VM looks like from inside), and a pause, where one thread
  stops at a chosen instruction and every other one runs on (what a race
  needs).
- **Power cuts.** `seedvm powercut` runs a program once, then boots from the
  disks that a power cut could have left at any moment of it, dozens a second,
  and checks each. When a check fails, it names the few blocks, by file, whose
  loss is enough.
- **Causes.** Of a failing run's faults, `seedvm pinpoint` finds the one that
  decides that it fails, and shows what the other threads did meanwhile to the
  memory the held thread was using.
- **Debugging, in both directions.** `seedvm gdb` opens any run in gdb, where
  `reverse-continue` finds the write that broke a value or the last time a
  thread came to a line, as often as it is asked, on the same run.

## Requirements

- A Linux host with `/dev/kvm` and an Intel CPU with a Skylake core or a later
  one: Core from Skylake to Panther Lake (Kaby Lake, Coffee Lake, Comet Lake,
  Ice Lake, Tiger Lake, Rocket Lake, and the hybrid Alder Lake, Raptor Lake,
  Meteor Lake, Lunar Lake and Arrow Lake between), and Xeon from Skylake-SP to
  Granite Rapids. seedvm counts each kind of core's retired conditional
  branches by the event Intel's event lists give it; on a hybrid CPU, the
  kind `--cpu` names, performance or efficient core (a run on one kind is not
  the same run on the other). Two have been tested, an i7-8750H and a Xeon
  Platinum 8488C (Sapphire Rapids): a seed gives the same run on both, and a
  snapshot taken on one resumes on the other. `scripts/check.sh` is the test
  for another, and `scripts/remote.sh` compares it with this one. AMD is not
  supported yet. Its
  KVM must offer every feature
  of the guest's CPU (see [The guest's CPU](#the-guests-cpu)). The host may be
  a virtual machine on such a CPU, a KubeVirt VM for one (see
  [In a virtual machine](#in-a-virtual-machine)).
- Permission to count guest kernel events (or CAP_PERFMON):

      sudo sysctl -w kernel.perf_event_paranoid=1

  and to read that count from user space with RDPMC, which Linux allows by
  default (`/sys/bus/event_source/devices/cpu/rdpmc` must not be 0).

- Rust via rustup (the toolchain and musl target are pinned in
  `rust-toolchain.toml`).
- For the guest kernel build: gcc, make, flex, bison, bc, libelf headers,
  binutils, curl and patch.
- For the root filesystem and for imported container images: e2fsprogs 1.47.1
  or later (its `mke2fs` must be able to read a tarball, which needs
  libarchive); `rootfs/build.sh` also needs curl and GNU tar, and fetching a
  container image needs skopeo.
- For `seedvm gdb`: gdb (tested with 18.1).

Nothing else needs root. `seedvm doctor` checks the host (see
[Checking a host](#checking-a-host)).

## Quick start

    kernel/build.sh                    # guest kernel   -> out/vmlinux
    scripts/mkinitramfs.sh             # guest userspace -> out/initramfs.cpio
    cargo build --release -p seedvm     # the VMM        -> target/release/seedvm
    target/release/seedvm install-guest out/vmlinux out/initramfs.cpio
    target/release/seedvm doctor       # checks the host and the installed guest

The first kernel build downloads the Linux source (about 150 MB), verifies its
checksum, applies the patches in `kernel/patches/` and compiles a minimal
kernel. `install-guest` copies the guest kernel and init into seedvm's data
directory, `~/.local/share/seedvm` (`$SEEDVM_HOME` or
`$XDG_DATA_HOME/seedvm` when set), where `run` and `resume` find them when
`--kernel` and `--initramfs` are not given.

Boot the guest; with no command, its init runs a built-in experiment
(`seedvm.scale=N` adds N rounds of soak work):

    target/release/seedvm run --seed 1 --append seedvm.scale=1

The guest's console (the kernel's messages, the init's and the command's
output, in order) goes to `--console FILE` when asked for. The run's
result, a JSON document, goes to `--result FILE`; seedvm prints nothing of
its own unless it fails (then an error on stderr), so in a run with a
command, seedvm's stdout and stderr are the command's:

    target/release/seedvm run --seed 1 --append seedvm.scale=1 --result out/run.json
    jq '{verdict, trace, branches}' out/run.json

Run it again and `trace` is the same. Change `--seed` and it differs.
(`--result /dev/stderr` puts the result on the terminal.)

- `trace` is a hash of everything the guest did: every exit, with registers,
  branch count and virtual time.
- `branches` is how much work the guest did, which is also its clock.
- With `--end-hashes`, `memory` is a hash of guest RAM at power-off (of the
  pages that are not all zero, and where they are), and `disk` a hash of
  everything the guest wrote to its disk.

The rest of the result is host-side statistics, which never affect the guest:
`stops` (how many exact stops, how far the alarm skidded, single-steps per
stop), `timer` (where timer interrupts fired: at a guest exit, at an exact
stop, when the guest idled, at a stall; and how late they came) and `wall`,
where the wall time went: `startup_ms`, of which `image_index_ms` reading
the disk image's index and, on a resume, `snapshot_load_ms` checking the
snapshot's memory and `overlay_load_ms` loading its disk overlay;
`guest_ms` running freely; `stops_ms` in exact stops; `exits_ms` handling
the guest's exits, broken down by device in `wall.exits`; `end_ms` hashing
at the end.

## Results and verdicts

Every run ends with a verdict, which is also seedvm's exit code:

| Verdict | Exit code | Meaning |
|---|---|---|
| `success` | 0 | The command exited with status 0 (without a command: the built-in experiment ran). |
| `failed` | 1 | The command exited with another status or was killed by a signal (`status` says which), or the guest powered off before the command ended. |
| `error` | 2 | seedvm failed: a usage error, a missing file, a refused snapshot, or a broken determinism check (such as a missed stop). The run proves nothing about the guest. |
| `timeout` | 3 | Virtual time reached `--max-virtual-time`. |
| `stuck_idle` | 4 | The guest went idle with nothing that could ever wake it (no timer armed, or interrupts disabled). |
| `kernel_panic` | 5 | The guest kernel panicked or crashed. |
| `idle_timeout` | 6 | No program in the guest ran for `--max-idle-time`, an hour of virtual time by default: most often a deadlock. |

A deadlock among the guest's programs ends as `idle_timeout`, not
`stuck_idle`: the kernel's own timers go on waking the guest. An idle hour
passes in less than a second of host time. A program that wakes up now and
then to look (a server's background thread, a retry loop) counts as running,
so a hang around one needs `--max-virtual-time`; one that means to sleep for
more than an hour needs a longer `--max-idle-time`.

`--result FILE` writes the run's result as one JSON document. It holds `verdict` and `exit_code`; `status` (`exited` or
`signaled`, `null` if the command never reported); `run` (`seed`,
`timer_slack_ns`, `command` with `argv`, `env` and `workdir`,
`max_virtual_time_ns`, `max_idle_time_ns`, the `kernel`, `initramfs` and
`disk` it used, `resumed_from` for a resume, and the `after_cut` it started
from); `trace`, `trace_without_stops`, `exits`,
`branches`, `instructions`, `vtime_ns` and `skipped_ns`; `memory` and
`disk` (with `--end-hashes`); `console` (where its output went, and its
size), and `stdout` and `stderr` (where the command's went, and their sizes;
`from` is how much of each the run had written before a resume began);
`snapshots` (what this invocation saved: each one's `path`, the `branch` it
was taken at, `ms` it took, `state_bytes` and `at_ms` after start); `faults`
(those this invocation injected: each one's `fault`, `stall` or `pause`, the
`branch` and virtual time it came at, and how many `ns` it lasts; for a pause
the `steps` from there to the instruction it landed on, and the thread it
`held`, `null` if it found none); `explain` (with `--explain`, see
[Pinpointing a failure](#pinpointing-a-failure)); and the statistics above. When seedvm fails once it has read its options, `--result`
gets `{"verdict":"error","exit_code":2,"error":"..."}`; a usage error is
only reported on stderr.

## Running real software

Build the root filesystem (Alpine Linux 3.24 with PostgreSQL, SQLite, etcd
and Python; about 50 MB of downloads, cached under `out/rootfs/`):

    rootfs/build.sh                    # root filesystem -> out/rootfs.ext4 and its index

Every download is pinned by sha256 in `rootfs/lock` and comes from Alpine's
official mirror, and two builds give byte-identical images. To change the
package set, edit `rootfs/packages` and regenerate the lock with
`python3 rootfs/resolve.py`.

A disk image needs an index next to it, `IMAGE.index`: a hash of each 64 KiB
of the image, written by `seedvm index IMAGE` or by `seedvm image import`
(which `rootfs/build.sh` uses to make its image, so build the VMM first). A run reads only the index at start and checks each
part of the image the first time the guest reads it, so a big image costs
nothing up front; if the image changed after it was indexed, the run stops
with an error at the first changed part it reads. Snapshots know an image by
the hash of its index.

Run a command from it. Everything after `--` is the command: the init mounts
the image as the root filesystem, runs the command there with the
environment (`--env`) and working directory (`--workdir`) the run gives,
reports how it ended, and powers off:

    target/release/seedvm run --seed 1 --memory 1024 --disk out/rootfs.ext4 \
        -- sh /seedvm/workloads/postgres.sh

The image's workloads (`rootfs/files/seedvm/workloads/`) are `sqlite`,
`postgres` (pgbench), `etcd` (a three-member cluster) and `python`. The
command reaches the guest through the VMM, not the kernel command line, so
any arguments work; it is part of the run, and a snapshot carries it. The
result gains `disk.flushed` and `disk.unflushed`, the blocks the guest
wrote and did or did not flush.

The command's standard output and standard error are seedvm's own (or the
files `--stdout` and `--stderr` name), byte for byte and kept apart, so a run
composes like any other command:

    target/release/seedvm run --seed 1 --disk out/rootfs.ext4 -- sh -c 'seq 1 5' | wc -l

Its standard input is empty (/dev/null), but for a run after a power cut (see
[Cutting the power](#cutting-the-power)). The command's output also appears
in the console, in order with everything else, and a program that cannot be
started says so on the command's standard error (with status 127 or 126, as
in a shell).

## Images from containers

seedvm runs container images: import one into a root image, then run it.
seedvm does not pull from registries; skopeo does, into a directory or an
archive:

    skopeo copy docker://docker.io/library/python:3.12-slim oci:out/images/python:latest
    target/release/seedvm image import out/images/python out/images/python.ext4

SOURCE may be an OCI image layout (as above), an OCI archive (skopeo's
`oci-archive:`), a docker archive (`docker save`, skopeo's
`docker-archive:`), or a plain tar of a root filesystem (`rootfs/build.sh`
makes its image this way). Of a multi-platform image, the linux/amd64 one is
taken. The layers are checked against the image's digests and applied in
order, whiteouts included, without root, and the same image always gives the
same root image, byte for byte, whichever of the formats it came in. The root
image is 2 GiB, or twice its contents when that is more (it is sparse), unless
`--size MIB` says otherwise. Next to it are `IMAGE.index` and `IMAGE.config`,
the container's configuration (entrypoint, command, environment, working
directory, user) and an `id` that names the image's layers and that
configuration.

To put your own files in, such as a checkout of the program under test or a
configuration file, add them at import, each as one more layer over the
image's:

    target/release/seedvm image import out/images/python out/images/work.ext4 \
        --add examples:/work --add config.yaml:/etc/app/config.yaml
    target/release/seedvm run --seed 1 --image out/images/work.ext4 -- python3 /work/flaky.py counter

`--add HOST:GUEST` puts a host directory's contents into the directory GUEST,
or a host file at the path GUEST (not over a directory), each over the ones
before it. The files are owned by root and keep their permission bits,
symlinks are copied as they are, and the directories GUEST needs that the
image lacks are made, mode 0755. Every time is the guest clock's start, so the
same files give the same image, byte for byte, and the image's `id` names
them. After a change, import again; it takes seconds. IMAGE may not be inside
a directory it adds.

Run it with `--image` in place of `--disk`. Without a command, the image's
own (its entrypoint and command) runs, with its environment (and, as docker
gives them, a PATH when it sets none and HOME, the user's home directory), its
working directory and its user:

    target/release/seedvm run --seed 1 --image out/images/python.ext4
    target/release/seedvm run --seed 1 --image out/images/python.ext4 -- python3 -c 'print(1 + 1)'

A command after `--` replaces both the image's entrypoint and command (unlike
`docker run`, which keeps the entrypoint), and `--env` and `--workdir`
override the image's. A run has no network, so the image must hold
everything the command needs. Layers compressed with zstd are not read yet.

## Checking a host

    target/release/seedvm doctor

checks that this host can run seedvm: `/dev/kvm` and the KVM features seedvm
uses (every feature of the guest's CPU among them), the CPU model and the core a run goes on (`--cpu` for a run, else the
one seedvm starts on), that this process may count the guest's branches
(`kernel.perf_event_paranoid` at 1 or less, or CAP_PERFMON) and read the count
from user space (RDPMC), the guest kernel and initramfs a run would use
(installed, or `--kernel` and `--initramfs`; the kernel must carry the
current patches), and free memory (under a cgroup limit, the group's) for a
guest of `--memory MIB`. Each line is `ok` or `FAIL`, and a failure names the
command or setting that fixes it. `--result FILE` writes the same as JSON:

    {"ok": false, "checks": [{"name": "counter", "ok": false,
      "detail": "perf_event_open(...); kernel.perf_event_paranoid is 2, ...",
      "fix": "sudo sysctl -w kernel.perf_event_paranoid=1, or ..."}, ...]}

The exit code is 0 when every check passes and 2 otherwise. `run` and
`resume` make the same checks before they start (a resume all but the
initramfs and memory ones, which its snapshot settles) and stop at the first
failure with the same words, as an error. In a virtual machine, the `cpu`
check says so, and what fixes a failure there is the VM's definition.

## The guest's CPU

The guest sees a CPU of seedvm's own, the same on every host: an Intel CPU
with the i7-8750H's family, model and stepping (6, 0x9e, 10) and its caches
and TLBs, with the x86-64-v3 features (AVX2, BMI1 and BMI2, FMA, MOVBE and
the rest) and those Intel Core processors add from Skylake on (ADX, SMAP,
CLFLUSHOPT, XSAVES and others); `vmm/src/cpuid.rs` lists every one. It has
39 physical address bits, no AVX-512, TSX, MPX or speculation controls, and
nothing that would show the guest host time, host randomness or the host's
counters (no TSC, RDRAND or PMU).

Programs act on what CPUID says: the kernel patches itself by it, and glibc
picks its string functions and sizes its copies by it. Each choice changes
how many branches a program takes, and virtual time counts branches, so with
the host's CPUID a seed's run would depend on the host's CPU model, its
microcode and any hypervisor in between. With seedvm's it does not: in a VM
on the i7-8750H that shows seedvm another CPU (QEMU's Skylake-Client-v4
model, see [In a virtual machine](#in-a-virtual-machine)), a seed gives the
run it gives on the machine, and their snapshots are byte-identical.

A host whose KVM cannot offer one of these features is refused, and the
doctor's `kvm` check names each one it lacks. Whether two different physical
CPUs give the same run has not been tried yet. The guest's instructions still
run on the host's CPU, so results the architecture leaves undefined (some
flags after some instructions) are the host's.

## In a virtual machine

seedvm runs in a KVM guest as it does on the machine under it. Nested
virtualization gives the guest `/dev/kvm`, and the guest's virtual PMU counts
the inner guest's branches exactly as the machine's does. A seed gives the
same run in both (the same trace, console, memory and disk), and a snapshot
taken in one resumes in the other. `scripts/nested.sh` checks that on a
machine: it boots the machine's own kernel as a VM and compares.

The simplest is to give the VM its host's CPU:

| Where | Setting |
|---|---|
| QEMU | `-cpu host` |
| libvirt | `<cpu mode='host-passthrough'/>` |
| KubeVirt | `spec.domain.cpu.model: host-passthrough` |

A named model comes without a PMU or VT-x, and may lack features of the
guest's CPU (see [The guest's CPU](#the-guests-cpu)). seedvm picks its branch
event by the CPU model the VM shows, so a named model must also be of the
host's generation (a Skylake model on a Skylake host): on another, the event
counts something else. QEMU can add what is missing: on the tested machine, `-cpu Skylake-Client-v4,pmu=on,+vmx,+ss,+zero-fcs-fds,+clflushopt,+pdpe1gb`
works. KubeVirt's default (`host-model`) is a named model, KubeVirt has no
setting that adds a PMU, and it takes the PMU from a realtime VM
(`spec.domain.cpu.realtime`). The host needs a CPU seedvm supports and a
KVM that runs nested guests (`/sys/module/kvm_intel/parameters/nested` reads
`Y`) with its PMU support on (`kvm.enable_pmu`, the default). In the VM
seedvm needs what it needs on a machine, and `seedvm doctor` names what is
missing, the VM's setting included.

What was tested is a QEMU guest on the i7-8750H with Linux 7.3 at both
levels, which is what a KubeVirt VM is, once with `-cpu host` and once with
the named model above (`NESTED_QEMU_CPU` in `scripts/nested.sh`); KubeVirt
itself was not. The guest's CPU is seedvm's whatever CPU the VM has, so both
gave the machine's run. seedvm cannot see a counter the host took away from
the VM (on a machine it can, and stops). Runs that disagree show it:
`explore --repeat 2` lists them as `nondeterministic`.

A run costs more in a VM. Every return from the guest to seedvm passes
through the hypervisor below, and on a CPU without VMCS shadowing (the
tested one) so does every field of guest state KVM reads. Measured on the
i7-8750H, the built-in experiment (`seedvm.scale=1`: 44,485 exits and 59
exact stops in 0.6 virtual seconds):

| | On the machine | In a VM on it |
|---|---|---|
| A guest exit | about 6 µs | about 45 µs |
| An exact stop (1,100 single-steps) | 7 ms | 53 ms |
| The whole run | 1.3 s | 6.8 s |

So what costs time in a VM is exits and, above all, stops: a guest that
computes for long stretches without exits stops at most of its timer
deadlines (see [Limitations](#limitations)), and `--timer-slack` trades how
late a timer may fire for how many of them stop it.

Runs do not slow each other: `explore` gives each a CPU of its own, and four
at once on a 4-CPU VM took the time of one. The Python example under
[For scripts and agents](#for-scripts-and-agents), in a 512 MiB guest:

| | On the machine | In a 4-CPU VM on it |
|---|---|---|
| One run | 0.31 s | 1.3 s |
| Four seeds, one at a time | 1.25 s | 5.1 s |
| Four seeds, four at once | 0.35 s | 1.4 s |
| Memory a run held at its peak | 62 MiB | 62 MiB |

So a VM for seedvm wants one CPU for each run at once, and dedicated ones
(`spec.domain.cpu.dedicatedCpuPlacement` on KubeVirt) if runs should take the
same time each time; their results do not depend on it. A run holds only the
memory its guest touches, but `explore` counts on the whole of `--memory`
and 256 MiB more for each run at once, within the memory limit of the
container it is in, and starts fewer runs at once if that does not fit. A
guest given no more memory than it needs lets more run at once.

## Options

| Option | Meaning |
|---|---|
| `-- COMMAND [ARGS...]` | Run this command in the root image (needs `--disk`). Without one, the init runs its built-in experiment. |
| `--env KEY=VALUE` | Set an environment variable for the command (repeatable). The command starts with `PATH` (the usual directories), `HOME=/root` and `LANG=C.UTF-8`. |
| `--workdir DIR` | The command's working directory (default `/`). |
| `--seed N` | Boot seed. Feeds the guest's random number generator, and draws which timers fire at an exact point, and where (see [How it works](#how-it-works)). |
| `--max-virtual-time DURATION` | End the run when virtual time reaches this, with the verdict `timeout` (on run or resume). |
| `--max-idle-time DURATION` | End the run when no program in the guest has run for this much virtual time, with the verdict `idle_timeout` (on run or resume; default `3600s`). |
| `--result FILE` | Write the run's result as JSON. |
| `--console FILE` | Write the guest's console (kernel, init and command output, in order) to FILE; without it the console is not kept. |
| `--stdout FILE`, `--stderr FILE` | Write the command's standard output or error to FILE instead of seedvm's own. |
| `--kernel VMLINUX`, `--initramfs CPIO` | The guest kernel and init (default: the installed ones, see Quick start). |
| `--append ARGS` | Extra kernel command line. The built-in experiment reads `seedvm.scale=N`. |
| `--memory MIB` | Guest RAM (default 256, at most 3072). |
| `--disk IMAGE` | A disk with this base image, which is never written and needs an index (`seedvm index IMAGE`). A resume must be given the snapshot's. |
| `--image IMAGE` | An imported image (`seedvm image import`) as the disk, with its configuration: without a command, the image's own runs. |
| `--cpu N` | Host core to pin the guest to (default: the one seedvm starts on, which its affinity mask allows; results are the same on every core). |
| `--timer-slack DURATION` | How late a timer interrupt may come, in virtual time (default 1 ms, at most 1 s). 0 makes every timer deadline an exact stop. Part of the run: a resume continues with its snapshot's. |
| `--snapshot-at B,...` | Stop at these branch counts (on run or resume: a snapshot carries none); given more than once, at all of them. |
| `--snapshots DIR` | Save a snapshot at each of those stops, in `DIR/<branch count>`. |
| `--stalls SEED:GAP:MAX` | Inject stalls about every `GAP` branches, each up to `MAX` (a DURATION) of virtual time, chosen by `SEED`. |
| `--pauses SEED:GAP:MAX` | Likewise pauses: each holds the thread that is running then, for up to `MAX` (at most 4.29 s), while the others run. |
| `--faults-until BRANCH` | No fault comes after this branch count. Up to there the run is the one it is without this option. |
| `--explain BRANCH` | Report what the other threads did to the held one's memory during the pause at this branch count (see [Pinpointing a failure](#pinpointing-a-failure)). |
| `--disk-log FILE` | Log every block the guest writes, every flush, and what the command prints, in order (on run only). The guest cannot tell. |
| `--after-cut CUT` | Start from the disk a power cut left (on run only): CUT is a JSON file as `seedvm powercut` writes them. |
| `--probe-gap N` | Stop about every `N` branches and record the registers. Injects nothing; used to test exact stops. |
| `--log FILE` | Write a record of every exit. |
| `--memory-dump FILE` | Write guest RAM at power-off. |
| `--end-hashes` | Hash guest RAM and the disk overlay at power-off (`memory` and `disk.hash` in the result). Costs a pass over guest RAM, so it is off unless asked for; the test scripts ask. |

A DURATION is a number of nanoseconds, or a number followed by `ns`, `us`,
`ms` or `s` (`10s`, `500ms`).

## Snapshots and branching

Take a snapshot partway through a run:

    target/release/seedvm run --kernel out/vmlinux --initramfs out/initramfs.cpio \
        --seed 1 --append seedvm.scale=1 \
        --snapshot-at 120000000 --snapshots out/snaps

Resume it. This ends with the same result as the run above:

    target/release/seedvm resume --kernel out/vmlinux --snapshot out/snaps/120000000

Branch from it with different faults. The same stall seed always gives the same
continuation; another seed gives another one:

    target/release/seedvm resume --kernel out/vmlinux --snapshot out/snaps/120000000 \
        --stalls 7:5000000:3000000
    target/release/seedvm resume --kernel out/vmlinux --snapshot out/snaps/120000000 \
        --stalls 8:5000000:3000000

A snapshot is a directory holding guest memory (a sparse file), the disk
overlay if the run has a disk, and a small state file. Resuming never modifies
it, and a run with a disk is resumed with `--disk` and the same base image. A
snapshot only resumes with the kernel image and disk image it was taken with;
anything else is refused with a message saying what differs. The guest's CPU
is the same on every host (see [The guest's CPU](#the-guests-cpu)), so a
machine and a VM on it resume each other's snapshots, whatever CPU the VM
has. It
carries the run's timer slack, so a resume cannot change it. A resume checks
the memory file against its hash before the guest runs, reading only the pages
the file stores, on several cores, and then maps it, so guest RAM is read in
only as the guest touches it. With the snapshot's files in the host's page
cache, a snapshot of 1 GiB of RAM and a disk starts in under 100 ms; read from
disk, it takes as long as reading the pages it stores.

## Searching seeds

`seedvm explore` runs one command under many seeds at once and says what each
run did:

    target/release/seedvm explore --seeds 1..32 --memory 512 --disk out/rootfs.ext4 \
        --out out/explore -- sh -c 'r=$(od -An -N1 -tu1 /dev/urandom); exit $((r % 2))' >out/explore.json

Each run is a `seedvm run` process of its own, pinned to a CPU of its own. The
options are `run`'s, but for `--seed`, `--cpu` and where the output goes,
which explore sets for each run. SEEDS is a list of numbers and ranges
(`1..32,40`), and `--repeat N` runs each seed N times. From a snapshot,
explore branches on stall seeds instead, each run a resume:

    target/release/seedvm explore --snapshot out/snaps/120000000 --kernel out/vmlinux \
        --stall-seeds 1..64 --stall-gap 5000000 --stall-max 3ms --out out/branches >out/branches.json

(`--stall-seeds` with a `--seed` does the same from a boot, and
`--pause-seeds`, `--pause-gap` and `--pause-max` do it with pauses.) A
snapshot is
only read: explore saves no snapshots and no memory dumps (`--snapshot-at`,
`--snapshots` and `--memory-dump` are refused), so no run reads a snapshot
that another is writing; reproduce a run with `seedvm run` to get those.

What explore prints on stdout is one JSON document:

- `explore`: what ran: the mode, what varies, the seeds, `repeat`, the `jobs`
  and the `cpus` they ran on, `out`, `cwd` and the command line.
- `counts`: runs per verdict.
- `groups`: the runs by outcome (verdict and status), failures first, each with
  its seeds and `reproduce`, the `seedvm run` (or `resume`) command line that
  reproduces the run of its first seed.
- `runs`: for each run its `name`, `seed` (or `stall_seed`, `pause_seed`) and `repeat`; the
  `cpu`, `verdict`, `exit_code`, `status`, `trace`, `vtime_ns` and `wall_ms`;
  the `error` of a run that failed to run; `reproduce`; and the files under
  `out` with its `result` (the JSON `run --result` writes), the command's
  `stdout` and `stderr`, the `console`, and seedvm's own stderr
  (`seedvm_stderr`).
- `nondeterministic`: the seeds whose repeats left different traces. It is
  empty unless seedvm is broken.

Command lines are relative to `cwd`. The exit code is 0 when every run
succeeded, 1 when some did not, and 2 for an error: explore's own, a run's
`error` verdict, or nondeterminism.

Runs go on the CPUs explore may use (its affinity mask, which `taskset` sets):
one per physical core first, then the cores' second hyperthreads. Without
`--jobs` there are as many at once as physical cores. Hyperthreads change only
how fast a run goes, not what it counts: seeds run twice each on two siblings
at once, and once on another core alone, left one trace, one memory hash and
one disk hash per seed. Each run at once needs its guest's memory and about
256 MiB more. Each run's own check sees only itself, so explore checks once
that all of them fit in free memory together: without `--jobs` it runs fewer
at once if they do not, and an explicit `--jobs` that does not fit is refused,
saying how many would.

## Pinpointing a failure

Some races have a window of a few instructions, and no boot seed is likely to
switch threads inside it. Pauses find them: `examples/flaky.py narrow` passes
under each of the seeds 1 to 96, and with pauses it fails under 6 of the first
32:

    flaky=$(cat examples/flaky.py)
    target/release/seedvm explore --seeds 1..32 --memory 512 --disk out/rootfs.ext4 \
        --pauses 1:1000000:5ms --out out/narrow -- python3 -c "$flaky" narrow >out/narrow.json

A failing run has many pauses (this one about a hundred), and nearly all of
them do not matter. `seedvm pinpoint` takes the options of a run that fails
(or, with `--snapshot`, of a resume), finds the one that does, and says why:

    seed=$(jq 'first(.runs[] | select(.verdict == "failed")).seed' out/narrow.json)
    target/release/seedvm pinpoint --seed $seed --memory 512 --disk out/rootfs.ext4 \
        --pauses 1:1000000:5ms --out out/pinpoint -- python3 -c "$flaky" narrow >out/pinpoint.json

It ends the run's faults ever closer around the one that decides. Without the
faults after a point a run is still the same run up to there, so it ends with
two runs that are identical until one fault comes, of which one fails and the
other does not. That takes about as many rounds as the number of faults has
binary digits, or fewer, since each tries as many points at once as there are
`--jobs`. If the fault is a pause, one more run single-steps the guest from
shortly before it until shortly after, which the guest cannot tell, and
compares what the programs did to memory. What it prints is one JSON document:

- `decides`: the fault, as in a run's `faults` (two, if a stall and a pause
  come at one branch count).
- `explain`: the `conflicts` between the held thread and the others, the
  likeliest first, at most ten of those `found`. Each has a `kind`, the
  `memory` it is over, and the accesses, each with its instruction and where
  in which file it is: the held thread's last one `before` the pause, the
  other's `during` it (with its `pid`, `tid` and `comm`, and how many `times`
  the others did so), and the held thread's first one `after` it.
- `fails` and `passes`: the two runs, with their files and the command line
  that makes each again. `seedvm diff` of their logs shows where they part.
  `fails` also has `debug`, the command line that opens the run in the
  debugger, at the held thread's first instruction after the pause (see
  [Debugging a run](#debugging-a-run)).

| `kind` | What happened |
|---|---|
| `interleaved` | The held thread used the memory before and after, and what the others did in between fits neither before both nor after both: a lost update, a check that no longer holds. |
| `stale` | It read the memory before, and another changed it. |
| `reordered` | It came to the memory only after another had been there, and one of the two wrote. |

A conflict is `atomic` when one of its accesses is (a LOCK prefix, or XCHG);
those come last, since most are locks doing their work. For the race above,
the only conflict is the lost addition: the held process read the counter, the
other one wrote it, and the held one wrote it. `complete` is false if the
pause was longer than the 3 million instructions that are stepped during it
(some 30 seconds of host time). Only what programs do themselves is seen, not
what the kernel reads and writes for them. A place in a program is a file and
an offset in it, which `addr2line` and `objdump` understand (for a file whose
segments are not where their addresses say, after adding the difference
`readelf -l` shows).

The exit code is 0 when a fault decides, 1 when the run fails without any
(then `decides` is `null`: the boot seed alone gives the failure), and 2 for
an error, such as a run that succeeds. `run` and `resume` explain a pause of
their own with `--explain BRANCH`.

## Debugging a run

`seedvm gdb` takes the options of a run, or with `--snapshot` those of a
resume, and opens it in gdb. The run has happened already, as far as gdb can
tell: it can be gone through forwards and backwards, and it is always the same
one. `examples/race.c` has two threads that add to one `total` without a lock,
and count in `done` what they added:

    cc -g -O1 -static -pthread -o out/race examples/race.c
    tar -cf out/race.tar -C out race
    target/release/seedvm image import out/race.tar out/race.ext4 --size 32
    target/release/seedvm gdb --seed 1 --disk out/race.ext4 -- /race

Where does the first addition get lost? At the first turn that reads a smaller
total than there were additions, one is gone, so go there, and then back to the
last write to the total:

    (gdb) break work if seen < done[0] + done[1]
    (gdb) continue
    Thread 2 "race" hit Breakpoint 1, work (seen=76095, turn=turn@entry=76095) at examples/race.c:21
    (gdb) delete
    (gdb) watch total
    (gdb) reverse-continue
    Thread 2 "race" hit Hardware watchpoint 2: total
    Old value = 76095
    New value = 90893
    30			total = work(seen, turn);
    (gdb) reverse-continue
    [Switching to thread 3 (Thread 22.24)]
    Thread 3 "race" hit Hardware watchpoint 2: total
    Old value = 90893
    New value = 90892

(Going back, the old value is the one after the write.) Thread 2 writes 76095
over 90893: it had read the total, was preempted in `work`, and thread 3 added
14799 meanwhile. All of it takes gdb a few seconds, the boot included.

It shows one program of the run, the first that init started unless `--pid`
names another, from its first instruction to its last. `--at BRANCH` begins at a
branch count, such as a fault's, and `--at end` at the program's last
instruction, where `reverse-continue` and `reverse-step` go back from a crash.
`--ex COMMAND` runs a gdb command and `--batch` leaves after the last, for
scripts. gdb needs nothing from the host but the source code: it reads the
program and its libraries, with their symbols, from the guest's disk. In gdb:

- Breakpoints, watchpoints, steps, `finish` and the rest work in both
  directions, across all the program's threads. seedvm checks a breakpoint's
  condition itself, which costs little even if it is seldom true; gdb checks a
  watchpoint's, a few milliseconds each time the value changes.
- A watchpoint covers up to 64 bytes and sees every write that changes them,
  also the kernel's (a `read` into a buffer) and, in shared memory, that of
  another program, which it names, if that one has the memory at the same
  address, as after a fork. A change made through another address shows only
  with the next write.
- `monitor when` says where in the run it is, by branch count and virtual time,
  and `monitor ps` lists the programs that started and ended, with their pids.
- What the command prints appears as the run comes by it.

Nothing can be changed, neither memory nor registers, and so no function of the
program's can be called (`print f(x)`). `rwatch` and `awatch` are not supported.
The floating-point and vector registers are known only for the thread that is on
the CPU. A file the guest wrote may not have reached its disk yet, where gdb
looks for it. `seedvm gdbserver` is the server alone, for another front end:
`target remote | seedvm gdbserver ...`.

## Cutting the power

A disk says that a block is written before it is: until the guest flushes it,
the block may be in the disk's cache only, and a power cut takes any of those
blocks and leaves the others. A program that forgets a flush, or counts on two
blocks being written together, passes every test in which nothing pulls the
plug. `examples/crash.py inplace` writes a file of three blocks over and over,
and fsyncs it each time before it says that it is saved:

    crash=$(cat examples/crash.py)
    target/release/seedvm powercut --seed 1 --memory 512 --disk out/rootfs.ext4 \
        --cut-seeds 1..32 --check "python3 -c '$crash' check" --out out/cuts \
        -- python3 -c "$crash" inplace >out/cuts.json
    jq -c '.counts, .smallest.lost' out/cuts.json

The program runs once. Each cut seed is then a moment in that run and a choice
of which blocks, of those not flushed yet, the disk had not written: a third of
the moments are just after the program printed something, a third just before a
flush, when the most can be lost, and the rest anywhere. For each, the guest
boots from what the disk held, with its clock a moment after the cut, mounts it
(which replays the file system's journal), and runs the `--check`, a script
for the image's `sh`. The check's standard input is what the program had
printed by the cut, so it can hold the program to what it said: here, that
the file is whole, and no older than the last state said to be saved. A check
that ends with status 0 passes; anything else is a failure, and so is one that
takes more than `--check-time` (60s of virtual time), or a disk that does not
mount.

One disk in six fails here, and the smallest loss that is enough is one block:

    {"record":125,...,"block":40458,"file":"/var/lib/crash/state","offset":0}

that is, the first block of the file kept its old state while the other two got
the new one: the power went during the fsync, and nothing says that a write of
three blocks is all or nothing. (`crash.py rename` does it right, and passes.)
The document on stdout has:

- `workload`: the program's run, with how many `writes` (blocks) and
  `flushes` it made.
- `cuts`: every cut, with its `cut_seed`, the `branch` and virtual time it
  came at, how many bytes the program had `printed`, how many blocks were
  `unflushed` and how many of those are `lost`, how the check ended, its
  files, and the command line that makes it again.
- `smallest`: the first cut that fails, with as little lost as still fails the
  check the same way. `lost` lists those blocks, each with where it is on the
  disk and which file it is of (`null` for the file system's own blocks, and
  for direct I/O, which does not go through the page cache). An empty list says
  that nothing the disk had been given needs to be lost: the program did not
  even write it by then, or left its files so in between. `complete` is false
  if the search was given up after 256 checks.

The exit code is 0 when every check passes, 1 when one fails, and 2 for an
error, such as a check that fails on the disk of the whole run, without a cut.
The program's run takes any of `run`'s options, and faults among them; the
checks take the same but for its faults and its `--max-virtual-time`, which is
a way to cut short a server that does not end. A run after a cut is a run like
any other: `--log`, `--snapshot-at` and the rest work on it, and with
`--disk-log` it can be cut in its turn, in the middle of the recovery.

A few programs of the root image, each committing records in a loop and
printing each one's number once it is committed: SQLite with
`synchronous=FULL`, PostgreSQL and etcd lose nothing in 48 cuts or more, and
SQLite with `synchronous=NORMAL`, PostgreSQL with `fsync=off` and etcd with
`--unsafe-no-fsync` lose records they had committed, as they say they may.

## A project's test suite: qarax

`consumers/` holds harnesses that run another project's tests under seedvm,
so that a test that fails only now and then fails under particular seeds, and
under those every time. The first is for qarax, a control plane in Rust on
PostgreSQL that runs VMs on its nodes with Cloud Hypervisor:

    consumers/qarax/build.sh ../qarax             # its tests and its programs, built there, over the root image -> out/qarax/qarax.ext4
    consumers/qarax/explore.sh 1..24 3            # the whole suite once per seed, three runs at a time
    consumers/qarax/explore-cluster.sh 1..100 3   # a control plane and two nodes, once per seed

`build.sh` builds the checkout's tests, `qarax-server` and `qarax-node` as
static musl binaries and puts them over the root image with the tools they run
(`consumers/qarax/packages`, pinned in its lock by
`python3 -I rootfs/resolve.py consumers/qarax`), the files in
`consumers/qarax/guest/`, and the checkout's own files, at the checkout's
path: the tests find files by the paths they were built at. So the checkout
cannot be under /tmp or /run, which the guest mounts afresh. In the guest,
`tests.sh` starts PostgreSQL and runs each test binary, four tests at a time,
so the seed decides how they interleave. `explore.sh` reports each test that
failed and the seeds it failed under, and how to rerun one. It skips the tests
`consumers/qarax/skip` lists, each for something the guest does not have.

`cluster.sh` starts the control plane and two nodes, on 127.0.0.1 and
127.0.0.2, and runs `scenario.py`, which registers the nodes through the API
and takes four VMs at once through their lives: created, started, paused and
resumed, snapshotted, stopped and started again, two of them migrated to the
other node, and deleted. It checks each step against both the API and the VMM
on the node, and at the end that nothing is left: no VM, VMM, socket or
snapshot. The nodes run `fake-cloud-hypervisor` in place of Cloud Hypervisor,
which needs KVM, and the guest has none: a Python program that serves the
same API on the same socket, with the VM states, events, snapshot files and
migration stream qarax-node uses, and no guest. `explore-cluster.sh` reports
each way the scenario failed, with the seeds it failed that way under.

## For scripts and agents

Nothing seedvm reports needs a person to read it: a run's verdict is its exit
code, its result is one JSON document (`--result`), the command's output is
seedvm's own stdout and stderr, and explore's document says what every run
did and how to run each again. Here is the loop, end to end, with a
deliberately flaky program, `examples/flaky.py`: two threads that race on a
counter, which only some seeds' schedules break, and a lease that only a long
pause (a stall) breaks. (Its third mode, `shared`, is a race that shows only
when the kernel preempts a program in mid-computation, and its fourth,
`narrow`, one that needs a pause fault: see
[Pinpointing a failure](#pinpointing-a-failure).)

Check the host, and import an image (once):

    target/release/seedvm doctor --result out/doctor.json
    skopeo copy docker://docker.io/library/python:3.12-slim oci:out/images/python:latest
    target/release/seedvm image import out/images/python out/images/python.ext4

Run the program once, with a JSON result. The command carries the program, so
the image needs no rebuild:

    flaky=$(cat examples/flaky.py)
    target/release/seedvm run --seed 1 --memory 512 --image out/images/python.ext4 \
        --result out/run.json -- python3 -c "$flaky" counter
    jq -c '{verdict, status, trace, vtime_ns}' out/run.json

Search boot seeds for the race:

    target/release/seedvm explore --seeds 1..32 --memory 512 --image out/images/python.ext4 \
        --out out/race -- python3 -c "$flaky" counter >out/race.json
    jq -c '.counts, (.groups[] | {verdict, status, seeds})' out/race.json

Run a failing seed again. Its command line is in the document, and it ends the
same way, with the same output:

    eval "$(jq -r 'first(.groups[] | select(.verdict != "success")) | .reproduce' out/race.json)"

Snapshot a run of the lease partway, then search stall seeds from the
snapshot, each run a resume of it rather than a boot:

    target/release/seedvm run --seed 1 --memory 512 --image out/images/python.ext4 \
        --snapshot-at 60000000 --snapshots out/snaps -- python3 -c "$flaky" lease
    target/release/seedvm explore --snapshot out/snaps/60000000 --image out/images/python.ext4 \
        --stall-seeds 1..32 --stall-gap 100000000 --stall-max 80ms --out out/lease >out/lease.json
    jq -c '.counts' out/lease.json
    eval "$(jq -r 'first(.groups[] | select(.verdict != "success")) | .reproduce' out/lease.json)"

`scripts/workloads.sh` runs the same loop on the root filesystem's Python and
checks that explore finds failing and passing seeds and that every failing run
ends the same when run again from its command line.

## When two runs differ

Record both runs with `--log`, then:

    target/release/seedvm diff A.log B.log        # the first exit where they differ
    target/release/seedvm console A.log A.out     # console lines with their branch counts (A.out: what the run printed)
    target/release/seedvm exits A.log             # every exit
    target/release/seedvm memdiff A.mem B.mem     # pages that differ (from --memory-dump)

## How it works

- **One thread, one vCPU.** The VMM and every device model run on the vCPU
  thread, so nothing races the guest. Concurrency inside the guest comes from
  its own scheduler.
- **Time is work done.** A host performance counter counts the guest's retired
  conditional branches. Virtual time is that count times a constant, plus idle
  time, which is skipped instantly.
- **Nothing happens at a host-chosen moment.** Guest-visible events fire only
  at exits the guest itself causes, or at an exact branch count. To stop at an
  exact count, the counter interrupts the guest slightly early and the VMM
  single-steps the rest of the way (`vmm/src/exact.rs`).
- **Timers may fire a little late.** Once a timer's deadline has passed, it
  fires at the next exit the guest causes; only if the guest runs on without
  one for the timer slack does the VMM stop it exactly there. Exits come at
  the same points of the guest's execution in every run, so this is as
  deterministic as stopping at the deadline, and much cheaper: most deadlines
  then cost no stop at all. Code between two exits closer together than the
  slack would never be preempted that way, and its races never found, so one
  timer in eight, drawn from the seed, fires at an exact point within the slack
  instead, whatever exits come first (`vmm/src/timer.rs`). An idle guest still
  skips exactly to the deadline.
- **A pause holds one thread.** The VMM stops the guest at a seeded branch
  count and raises an interrupt, and the guest kernel puts the thread it
  interrupted to sleep on its way back to user space, where a thread holds
  none of the kernel's locks (`vmm/src/pause.rs`). A branch count alone always
  stops right after a conditional branch, and the load and the store of an
  addition may have none between them, so a pause goes on from there for a
  seeded number of instructions, up to 63. Which thread it held, and in which
  file, the VMM reads from the kernel's own structures in guest memory
  (`vmm/src/introspect.rs`), so the guest does nothing for it.
- **The debugger goes back by going on.** One pass over the run keeps a
  snapshot in memory every 20 million branches (further apart in a long run). To go back is to go on from the
  last one before and stop sooner, and what happened last before now is found by
  going through the stretch before (`vmm/src/replay.rs`). The guest runs freely
  on the way, stopped by the CPU's debug registers, which it cannot see.
- **No host clock or host randomness.** The guest kernel is patched so it never
  reads the CPU's timestamp counter; when a program reads it (the Go runtime
  does), the kernel answers with virtual time. The CPU's random-number
  instructions are hidden. Entropy comes from the seed.
- **No in-kernel device emulation.** The interrupt controller, timer, console,
  clock and disk live in the VMM, which keeps all state in one place for
  snapshots. A disk request completes inside the exit that submits it.
- **Unknown means stop.** An I/O port, MSR or exit the VMM has not been taught
  about ends the run with an error naming it.
- **The guest's CPU is seedvm's.** Its CPUID is a constant, not the host's
  (see [The guest's CPU](#the-guests-cpu)): programs act on it, and the
  host's would tie a run to the host's CPU model and microcode and to any
  hypervisor above seedvm.

## Guest kernel

Linux 6.16.9 with a minimal single-CPU configuration (`kernel/seedvm.config`,
which also says why each option is there) and eleven patches:

| Patch | What it does |
|---|---|
| 0001 | The kernel's timestamp-counter reads return a guest-local counter. |
| 0002 | User-space timestamp-counter reads trap into the kernel. |
| 0003 | Adds a clock (64 bits, read in one exit), a timer and power-off that talk to the VMM. |
| 0004 | Any debug exception panics, so a single-stepping bug cannot pass silently. |
| 0005 | User-space timestamp-counter reads return virtual time. |
| 0006 | A console that hands the VMM a whole buffer per exit, instead of a serial port's two exits per byte. |
| 0007 | The interrupt controller acknowledges interrupts by itself (auto-EOI), so an interrupt costs no exits for it. |
| 0008 | Block devices keep no I/O statistics, which read the clock for every request. |
| 0009 | The init reads the command to run from the VMM and hands back its exit status. |
| 0010 | The command's standard output and error go to the VMM a buffer per exit, apart from the console. |
| 0011 | The VMM can hold one thread for a while, and finds in a table where the kernel keeps what it needs to name it, and to show a program to a debugger. |

The build fails if the kernel image still contains a timestamp-counter read, or
if an exception entry path could escape the VMM's single-stepping.

## Tests

    scripts/check.sh             # the quick check: everything below but the soak, with a few runs each
    cargo test -p seedvm          # unit tests
    scripts/experiment.sh        # boots many times and checks every run is identical
    scripts/snapshots.sh         # checks snapshot, resume and branching
    scripts/workloads.sh         # runs the real-software workloads many times and checks they are identical
    scripts/soak.sh              # long runs, to catch rare counter errors
    scripts/nested.sh            # the same run on this machine and in a VM on it
    scripts/remote.sh HOST       # the same run on this machine and on another, over ssh

`scripts/remote.sh` is the test for a CPU this machine is not: it copies the
built VMM, guest and root image to HOST (any ssh destination with bash, jq and
python3; nothing is built there), runs the doctor, a seed and the quick
acceptance scripts there, resumes each machine's snapshot on the other, and
removes its copy again (`quick` as a second argument skips the acceptance
scripts).

Run `scripts/check.sh` after every change; it takes about six minutes on a
six-core laptop. Run the three scripts at their defaults (about 25 minutes)
and the soak before a release, and after a change to the VMM's run loop, the
guest kernel or the snapshot format: a rare disagreement needs the full
counts to show.

The scripts need the kernel, initramfs and VMM built first (and
`workloads.sh` builds the root filesystem), and jq, which reads each run's
result. They write a report under `out/`. Their quiet boots run in parallel
through `seedvm explore`, one per physical core of the affinity mask, or
`SEEDVM_JOBS` at a time; the boots that are stopped and continued run one at
a time on `SEEDVM_CPU` (default 2). `workloads.sh` also runs one seed on every
CPU the script may use and checks that the results agree. The soak takes
hours.

## Limitations

- One vCPU, Intel only, and two CPUs tested (an i7-8750H and a Xeon 8488C).
- The guest must run the patched kernel.
- No network device: programs in the guest talk over loopback only.
- With one vCPU, nothing comes between the parts of one instruction. An
  addition to memory in a single instruction without LOCK (`addq $1, total`)
  loses updates on a real machine with several CPUs, and never here.
- Debugging inside the guest (ptrace single-step, hardware watchpoints) is not
  supported and stops the VMM with an error (`seedvm gdb` debugs it from
  outside). So does 32-bit guest code.
- Each exact stop costs 5 to 8 ms of host time, and about 50 ms in a VM. A
  guest that computes for long stretches without exits (CPU-bound code) turns
  most timer deadlines into stops, which makes it markedly slower than one
  that makes exits often.
- Every exit and single-step is a return from the guest to the VMM, and much
  of its cost is the host kernel's. On the tested host (Linux 7.3, i7-8750H),
  a return costs about 6 µs, of which the speculative-execution mitigations
  take about 1.8 µs: an IBPB before every return to user space (VMSCAPE), the
  L1 data cache flush on entering the guest (L1TF), and page-table isolation.
  A host without them runs stops and exits about 30% faster.
- A power cut takes or leaves whole 4 KiB blocks. A disk may promise only
  512-byte sectors, so a program that is safe here could still find a block
  torn in the middle.
- Snapshots are tied to the kernel image and the disk image (not to the CPU:
  the i7-8750H and the Xeon 8488C resume each other's).
- Virtual time comes from one hardware counter. On the tested CPU, two
  counters on the same event were seen to disagree by a branch at certain
  points of guest code, so a run could count differently on a host where
  another program holds a different set of counters.

## Layout

| Path | Contents |
|---|---|
| `vmm/` | The VMM. |
| `guest-init/` | The guest's init and test workloads. |
| `kernel/` | Guest kernel config, patches and build script. |
| `rootfs/` | The root filesystem: package list and lock, build script, workloads. |
| `scripts/` | Initramfs build and the test scripts. |
| `examples/` | Programs with bugs on purpose: a flaky one, for explore and pinpoint, one that a power cut breaks, and a race in C, for gdb. `workloads.sh` runs them all. |
| `consumers/` | Harnesses that run other projects under seedvm: qarax's test suite, and a qarax cluster. |

## Licence

seedvm is licensed under either of the [MIT licence](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option. The exception is
`kernel/patches/`: the patches are derived from Linux and licensed under
GPL-2.0.
