# Internals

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
  takes it the rest of the way from branch to branch, with a breakpoint on
  either side of the next one (`vmm/src/leap.rs`), and the last of it
  instruction by instruction (`vmm/src/exact.rs`). The interrupt comes some
  branches late, now and then more than were allowed for; and a guest that
  changes the code right ahead of it can run past the breakpoints. Then it is
  past the stop, and the run starts over, allowing for more and with
  single-steps alone: it is deterministic, so it comes back the same way.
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
- **A partition is an answer, not a state.** A run's nodes are network
  namespaces joined by a bridge, and the guest kernel asks the VMM about
  every frame the bridge forwards from one node to another, with a port read:
  an exit the guest causes. The VMM answers from the partition in force and
  the virtual time (`vmm/src/net.rs`). So a partition begins at a seeded
  branch count like any fault, ends at a virtual time without a stop of its
  own, changes a run only through the frames it loses, and the guest holds
  nothing of it that a snapshot would have to carry.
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
  (see [The guest's CPU](hosts.md#the-guests-cpu)): programs act on it, and the
  host's would tie a run to the host's CPU model and microcode and to any
  hypervisor above seedvm.

## Guest kernel

Linux 6.16.9 with a minimal single-CPU configuration (`kernel/seedvm.config`,
which also says why each option is there) and fifteen patches:

| Patch | What it does |
|---|---|
| 0001 | The kernel's timestamp-counter reads return a guest-local counter. |
| 0002 | User-space timestamp-counter reads trap into the kernel. |
| 0003 | Adds a clock (64 bits, read in one exit), a timer and power-off that talk to the VMM. |
| 0004 | Any debug exception panics, so a single-stepping bug cannot pass silently. |
| 0005 | User-space timestamp-counter reads return virtual time. |
| 0006 | A console that hands the VMM a whole buffer per exit, instead of a serial port's two exits per byte. |
| 0007 | The interrupt controller acknowledges interrupts by itself (auto-EOI), so an interrupt costs no exits for it. |
| 0008 | Block devices keep no I/O statistics, which read the clock for every request and every flush. |
| 0009 | The init reads the command to run from the VMM and hands back its exit status. |
| 0010 | The command's standard output and error go to the VMM a buffer per exit, apart from the console. |
| 0011 | The VMM can hold one thread for a while, and finds in a table where the kernel keeps what it needs to name it, and to show a program to a debugger. |
| 0012 | Every frame that goes from one node of a run to another asks the VMM whether it passes. |
| 0013 | A page that a write fault makes writable is flushed from the TLB, so the write never faults a second time, which it otherwise may at the CPU's whim. |
| 0014 | The disk's interrupt handler does not ask the device why it came, which took two exits for every request. |
| 0015 | The search for an MP table, which took 10 ms of every boot, can be configured out. |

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
scripts). When one of the scripts fails there, all their files come back first,
to `out/remote/there/`, the logs of perturbed runs that disagreed among them.

The soak can run on HOST too, from a copy that stays there. HOST needs jq,
`/dev/kvm` writable and `kernel.perf_event_paranoid` at 1 (`remote.sh` sees
to the last two):

    tar -czf - target/release/seedvm out/vmlinux out/initramfs.cpio scripts |
        ssh HOST 'mkdir -p seedvm && tar -C seedvm -xzf -'
    ssh HOST 'cd seedvm && setsid -f scripts/soak.sh >soak.log 2>&1 </dev/null'

Its verdict is the last line of `seedvm/out/soak/report.txt` there.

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

- One vCPU, Intel only, and four CPUs tested (see
  [Requirements](hosts.md#requirements)).
- The guest must run the patched kernel.
- No network device: programs in the guest talk over loopback and between the
  nodes of a run (`--nodes`), never to the outside. The network between nodes
  is IPv4 only, and the one thing that can go wrong on it is a partition in
  two: frames are not delayed, reordered or lost one way only.
- With one vCPU, nothing comes between the parts of one instruction. An
  addition to memory in a single instruction without LOCK (`addq $1, total`)
  loses updates on a real machine with several CPUs, and never here.
- Debugging inside the guest (ptrace single-step, hardware watchpoints) is not
  supported and stops the VMM with an error (`seedvm gdb` debugs it from
  outside). So does 32-bit guest code.
- Each exact stop costs about 0.6 ms of host time, and about 4 ms in a VM. A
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
| `examples/` | Programs with bugs on purpose: a flaky one, for explore and pinpoint, one that a power cut breaks, a race in C, for gdb, and a lock that a partition breaks. `workloads.sh` runs them all. |
| `consumers/` | Harnesses that run other projects under seedvm: qarax's test suite, and a qarax cluster. |
