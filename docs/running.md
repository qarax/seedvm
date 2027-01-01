# Running programs

## A first run

Build seedvm and install the guest as the [README](../README.md#quick-start)
says. The first kernel build downloads the Linux source (about 150 MB), verifies its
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
`stops` (how many exact stops, how far the alarm skidded, leaps and
single-steps per stop, and `missed`, why and at which branch the run had to
start over, `null` if it did not), `timer` (where timer interrupts fired: at a guest exit, at an exact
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
`branches`, `vtime_ns` and `skipped_ns`; `instructions` (the host CPU's count,
of this invocation's part of the run only: some CPUs' is a few off, see
[The guest's CPU](hosts.md#the-guests-cpu)); `memory` and
`disk` (with `--end-hashes`); `console` (where its output went, and its
size), and `stdout` and `stderr` (where the command's went, and their sizes;
`from` is how much of each the run had written before a resume began);
`snapshots` (what this invocation saved: each one's `path`, the `branch` it
was taken at, `ms` it took, `state_bytes` and `at_ms` after start); `faults`
(those this invocation injected: each one's `fault`, `stall`, `pause` or
`partition`, the `branch` and virtual time it came at, and how many `ns` it
lasts; for a pause the `steps` from there to the instruction it landed on,
and the thread it `held`, `null` if it found none; for a partition its two
`sides` and the frames `lost` to it); `net` (the `nodes` of the run, the
`frames` that went from one to another and how many were `lost`, see
[Partitioning the network](finding-bugs.md#partitioning-the-network)); `explain` (with `--explain`, see
[Pinpointing a failure](finding-bugs.md#pinpointing-a-failure)); and the statistics above. When seedvm fails once it has read its options, `--result`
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
`postgres` (pgbench), `etcd` (a three-member cluster), `etcd-nodes` (the
cluster with a member on each of three nodes, for `--nodes 3`) and `python`. The
command reaches the guest through the VMM, not the kernel command line, so
any arguments work; it is part of the run, and a snapshot carries it. The
result gains `disk.flushed` and `disk.unflushed`, the blocks the guest
wrote and did or did not flush.

The command's standard output and standard error are seedvm's own (or the
files `--stdout` and `--stderr` name), byte for byte and kept apart, so a run
composes like any other command:

    target/release/seedvm run --seed 1 --disk out/rootfs.ext4 -- sh -c 'seq 1 5' | wc -l

Its standard input is empty (/dev/null), but for a run after a power cut (see
[Cutting the power](finding-bugs.md#cutting-the-power)). The command's output also appears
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
override the image's. A run has no network to the outside, so the image must hold
everything the command needs. Layers compressed with zstd are not read yet.

## Options

| Option | Meaning |
|---|---|
| `-- COMMAND [ARGS...]` | Run this command in the root image (needs `--disk`). Without one, the init runs its built-in experiment. |
| `--env KEY=VALUE` | Set an environment variable for the command (repeatable). The command starts with `PATH` (the usual directories), `HOME=/root` and `LANG=C.UTF-8`. |
| `--workdir DIR` | The command's working directory (default `/`). |
| `--seed N` | Boot seed. Feeds the guest's random number generator, and draws which timers fire at an exact point, and where (see [How it works](internals.md#how-it-works)). |
| `--max-virtual-time DURATION` | End the run when virtual time reaches this, with the verdict `timeout` (on run or resume). |
| `--max-idle-time DURATION` | End the run when no program in the guest has run for this much virtual time, with the verdict `idle_timeout` (on run or resume; default `3600s`). |
| `--result FILE` | Write the run's result as JSON. |
| `--console FILE` | Write the guest's console (kernel, init and command output, in order) to FILE; without it the console is not kept. |
| `--stdout FILE`, `--stderr FILE` | Write the command's standard output or error to FILE instead of seedvm's own. |
| `--kernel VMLINUX`, `--initramfs CPIO` | The guest kernel and init (default: the installed ones, see [A first run](#a-first-run)). |
| `--append ARGS` | Extra kernel command line. The built-in experiment reads `seedvm.scale=N`. |
| `--memory MIB` | Guest RAM (default 256, at most 3072). |
| `--disk IMAGE` | A disk with this base image, which is never written and needs an index (`seedvm index IMAGE`). A resume must be given the snapshot's. |
| `--image IMAGE` | An imported image (`seedvm image import`) as the disk, with its configuration: without a command, the image's own runs. |
| `--cpu N` | Host core to pin the guest to (default: the one seedvm starts on, which its affinity mask allows; results are the same on every core). |
| `--timer-slack DURATION` | How late a timer interrupt may come, in virtual time (default 1 ms, at most 1 s). 0 makes every timer deadline an exact stop. Part of the run: a resume continues with its snapshot's. |
| `--snapshot-at B,...` | Stop at these branch counts (on run or resume: a snapshot carries none); given more than once, at all of them. |
| `--snapshots DIR` | Save a snapshot at each of those stops, in `DIR/<branch count>`. |
| `--nodes N` | Give the command N nodes (1 to 15), each with a network of its own and the address 10.0.0.N, and `/run/seedvm/node N COMMAND` to run a program in one (see [Partitioning the network](finding-bugs.md#partitioning-the-network)). Part of the run: a resume continues with its snapshot's. |
| `--stalls SEED:GAP:MAX` | Inject stalls about every `GAP` branches, each up to `MAX` (a DURATION) of virtual time, chosen by `SEED`. |
| `--pauses SEED:GAP:MAX` | Likewise pauses: each holds the thread that is running then, for up to `MAX` (at most 4.29 s), while the others run. |
| `--partitions SEED:GAP:MAX` | Likewise partitions: each splits the nodes in two for up to `MAX`, and what one side sends the other is lost (needs `--nodes` 2 or more). |
| `--faults-until BRANCH` | No fault comes after this branch count. Up to there the run is the one it is without this option. |
| `--explain BRANCH` | Report what the other threads did to the held one's memory during the pause at this branch count (see [Pinpointing a failure](finding-bugs.md#pinpointing-a-failure)). |
| `--disk-log FILE` | Log every block the guest writes, every flush, and what the command prints, in order (on run only). The guest cannot tell. |
| `--after-cut CUT` | Start from the disk a power cut left (on run only): CUT is a JSON file as `seedvm powercut` writes them. |
| `--probe-gap N` | Stop about every `N` branches and record the registers. Injects nothing; used to test exact stops. |
| `--margin N` | How many branches before an exact stop its alarm is set (default 64, at most 128). Changes only how long a run takes: with fewer a stop is quicker, but an alarm that comes too late for it makes the run start over, with 128 and single-steps alone. A very small one tests that. |
| `--log FILE` | Write a record of every exit. |
| `--memory-dump FILE` | Write guest RAM at power-off. |
| `--end-hashes` | Hash guest RAM and the disk overlay at power-off (`memory` and `disk.hash` in the result). Costs a pass over guest RAM, so it is off unless asked for; the test scripts ask. |

A DURATION is a number of nanoseconds, or a number followed by `ns`, `us`,
`ms` or `s` (`10s`, `500ms`).
