# Finding bugs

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
is the same on every host (see [The guest's CPU](hosts.md#the-guests-cpu)), so a
machine and a VM on it resume each other's snapshots, whatever CPU the VM
has. It
carries the run's timer slack, so a resume cannot change it. A resume checks
the memory file against its hash before the guest runs, reading only the pages
the file stores, on several cores, and then maps it, so guest RAM is read in
only as the guest touches it. With the snapshot's files in the host's page
cache, a snapshot of 1 GiB of RAM and a disk starts in under 100 ms; read from
disk, it takes as long as reading the pages it stores.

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

## When two runs differ

Record both runs with `--log`, then:

    target/release/seedvm diff A.log B.log        # the first exit where they differ
    target/release/seedvm console A.log A.out     # console lines with their branch counts (A.out: what the run printed)
    target/release/seedvm exits A.log             # every exit
    target/release/seedvm memdiff A.mem B.mem     # pages that differ (from --memory-dump)
