//! The VM and its single-threaded run loop.
//!
//! The core invariant: guest-visible state changes only at guest-caused exits
//! (port I/O, HLT, an interrupt window opening, MSR accesses) and at exact
//! stops, where the guest's branch count reaches a target from the schedule
//! (a timer's latest expiry, a probe, a fault or a snapshot), or a set number
//! of instructions after one (where a pause lands). When KVM_RUN returns
//! for a host reason (a signal, or a single-step on the way to a stop), the
//! loop re-enters the guest having changed nothing it can see.
//!
//! A run starts from a boot or from a snapshot; either way the loop is the
//! same, and a resumed run continues exactly as the snapshotted one would
//! have.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_CAP_PMU_CAPABILITY, KVM_EXIT_INTERNAL_ERROR, KVM_PMU_CAP_DISABLE, KVMIO, Msrs, kvm_enable_cap, kvm_interrupt,
    kvm_msr_entry, kvm_regs,
};
use kvm_ioctls::{Kvm, SyncReg, VcpuExit, VcpuFd, VmFd};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::ioctl::ioctl_with_ref;
use vmm_sys_util::ioctl_iow_nr;

use crate::block::{self, Disk, VirtioBlk};
use crate::boot::{self, RNG_SEED_LEN};
use crate::cmos::{self, Cmos};
use crate::codec::{Dec, Enc};
use crate::counters::{Counts, GuestCounters};
use crate::cpuid;
use crate::disklog::Header;
use crate::doctor;
use crate::exact::{self, Missed, Pace, Stepper, Trap, translate};
use crate::explain::Explain;
use crate::introspect::{self, Held, View};
use crate::machine::{self, Effect, Machine, Outputs, Skip};
use crate::msr;
use crate::net;
use crate::pause::{self, Pause};
use crate::powercut::Cut;
use crate::report::Json;
use crate::rng::Rng;
use crate::run::Command;
use crate::schedule::{Due, Fault, FaultPlan, Schedule};
use crate::snapshot::{self, Identity, Kept, VcpuState};
use crate::timer::EventTimer;
use crate::trace::{ExitKind, Record, STOP_PAUSE, STOP_PROBE, STOP_STALL, STOP_TIMER, Trace, VISIBLE, regs_array};
use crate::vtime::{NS_PER_BRANCH, VirtualClock};
use crate::walltime::{ExitClass, Phase, WallTime};

ioctl_iow_nr!(KVM_INTERRUPT, KVMIO, 0x86, kvm_interrupt);

/// The guest's kernel command line. lpj presets the delay loop so the kernel
/// does not calibrate it by spinning on jiffies: one loop is one conditional
/// branch, NS_PER_BRANCH virtual nanoseconds, and a jiffy is 10 ms (HZ=100).
/// panic=-1 with reboot=t turns a panic into a triple fault, which ends the
/// run with an error.
/// A disk is announced as a virtio-mmio device at its registers and IRQ.
fn cmdline(append: &str, disk: bool) -> String {
    let lpj = 10_000_000 / NS_PER_BRANCH;
    let mut line =
        format!("console=seedvm0 lpj={lpj} panic=-1 reboot=t random.trust_bootloader=on random.trust_cpu=off");
    if disk {
        line += &format!(" virtio_mmio.device={}K@{:#x}:{}", block::MMIO_SIZE >> 10, block::MMIO_BASE, block::IRQ);
    }
    if !append.is_empty() {
        line += " ";
        line += append;
    }
    line
}

/// The TSS that KVM on Intel needs placed somewhere outside guest RAM.
const TSS_ADDR: usize = 0xfffb_d000;
const RFLAGS_IF: u64 = 1 << 9;

/// How long the guest's programs may all wait unless the run asks for another
/// limit: an hour of virtual time, which an idle guest gets through in less
/// than a second.
pub const DEFAULT_MAX_IDLE_TIME: u64 = 3_600_000_000_000;

/// Where a run starts.
#[expect(clippy::large_enum_variant, reason = "a process makes one")]
pub enum Start {
    Boot {
        initramfs: PathBuf,
        seed: u64,
        append: String,
        /// Mean gap, in branches, between probe stops.
        probe_gap: Option<u64>,
        /// Guest RAM in bytes.
        memory: u64,
        /// How late the event timer may fire, in virtual nanoseconds.
        timer_slack: u64,
        /// What the guest init runs (none: its built-in experiment).
        command: Option<Command>,
        /// The power cut that ended the run this one comes after: it finds
        /// the disk as that left it, and the command's output so far.
        after: Option<Cut>,
        /// Where everything done to the disk goes (disklog.rs).
        disk_log: Option<PathBuf>,
    },
    Resume {
        snapshot: PathBuf,
    },
}

pub struct RunArgs {
    pub start: Start,
    pub kernel: PathBuf,
    /// The disk's base image (a resume must name the snapshot's).
    pub disk: Option<PathBuf>,
    pub cpu: usize,
    /// Branches between the alarm and an exact stop (exact.rs), until one
    /// comes too late for that.
    pub margin: u64,
    pub log: Option<PathBuf>,
    pub memory_dump: Option<PathBuf>,
    /// Branch counts at which this invocation stops for a snapshot.
    pub snapshot_at: Vec<u64>,
    /// Where snapshot stops save their snapshots (DIR/<branch count>).
    pub snapshots: Option<PathBuf>,
    /// The faults to inject, from here on.
    pub faults: Vec<(Fault, FaultPlan)>,
    /// No fault comes after this branch count.
    pub faults_until: Option<u64>,
    /// Report what happened around the pause at this branch count.
    pub explain: Option<u64>,
    /// Hash guest memory and the disk overlay at power-off.
    pub end_hashes: bool,
    /// End the run, with the verdict timeout, when virtual time reaches this.
    pub max_virtual_time: Option<u64>,
    /// End the run, with the verdict idle_timeout, once no program in the
    /// guest has run for this much virtual time.
    pub max_idle_time: u64,
    /// Where the console goes (nowhere without).
    pub console: Option<PathBuf>,
    /// Where the command's standard output and error go (seedvm's own
    /// without).
    pub stdout: Option<PathBuf>,
    pub stderr: Option<PathBuf>,
}

/// How a run ended, as a verdict an agent or script can act on. The
/// process exits with `exit_code`; 2 is a seedvm error (main.rs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The command exited with status 0 (or the built-in experiment ran).
    Success,
    /// The command exited with another status, was killed by a signal, or
    /// the guest powered off before reporting how it ended.
    Failed,
    /// Virtual time reached --max-virtual-time.
    Timeout,
    /// The guest idled with nothing that could ever wake it: no timer armed,
    /// or interrupts disabled.
    StuckIdle,
    /// No program in the guest ran for --max-idle-time, though the kernel's
    /// own timers went on waking it. Most often a deadlock.
    IdleTimeout,
    /// The guest kernel panicked or crashed (a triple fault).
    KernelPanic,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Success => "success",
            Verdict::Failed => "failed",
            Verdict::Timeout => "timeout",
            Verdict::StuckIdle => "stuck_idle",
            Verdict::IdleTimeout => "idle_timeout",
            Verdict::KernelPanic => "kernel_panic",
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            Verdict::Success => 0,
            Verdict::Failed => 1,
            Verdict::Timeout => 3,
            Verdict::StuckIdle => 4,
            Verdict::KernelPanic => 5,
            Verdict::IdleTimeout => 6,
        }
    }
}

/// Why a run ended.
#[derive(Clone, Copy, Debug)]
pub enum End {
    PowerOff,
    Timeout,
    StuckIdle,
    IdleTimeout,
    Shutdown,
}

/// A finished run: its verdict and its result (report.rs), which holds the
/// verdict too.
pub struct Finished {
    pub verdict: Verdict,
    pub report: Json,
}

/// A wait status as the result shows it.
fn status_json(status: u32) -> Json {
    if status & 0x7f == 0 {
        Json::Obj(vec![("exited", Json::Num(u64::from((status >> 8) & 0xff)))])
    } else {
        Json::Obj(vec![("signaled", Json::Num(u64::from(status & 0x7f)))])
    }
}

/// The CPU this process is on: where a run goes without --cpu. It is one the
/// process's affinity mask allows (taskset, a cpuset), and a run's results
/// are the same on every core.
pub fn current_cpu() -> Result<usize> {
    // SAFETY: no arguments; -1 on failure, with errno set.
    let cpu = unsafe { libc::sched_getcpu() };
    usize::try_from(cpu).map_err(|_| std::io::Error::last_os_error()).context("sched_getcpu")
}

/// The CPUs this process may run on (its affinity mask), in order.
pub fn allowed_cpus() -> Result<Vec<usize>> {
    // SAFETY: a zeroed cpu_set_t is an empty set, which the call fills in.
    let set = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return Err(std::io::Error::last_os_error()).context("sched_getaffinity");
        }
        set
    };
    // SAFETY: CPU_ISSET reads the set, for indexes inside it.
    Ok((0..libc::CPU_SETSIZE as usize).filter(|&cpu| unsafe { libc::CPU_ISSET(cpu, &set) }).collect())
}

fn pin_to_cpu(cpu: usize) -> Result<()> {
    // SAFETY: cpu_set_t is plain data; CPU_SET writes inside it, and
    // sched_setaffinity reads it.
    let rc = unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set)
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("pinning to CPU {cpu}"));
    }
    Ok(())
}

/// No virtual PMU: the guest cannot program counters (and its PMU MSRs do
/// not exist). Must happen before the vCPU is created; KVM can do it
/// (doctor::kvm_capabilities).
fn disable_vpmu(vm: &VmFd) -> Result<()> {
    let mut cap = kvm_enable_cap { cap: KVM_CAP_PMU_CAPABILITY, ..Default::default() };
    cap.args[0] = KVM_PMU_CAP_DISABLE.into();
    vm.enable_cap(&cap).context("disabling the vPMU")?;
    Ok(())
}

fn inject(vcpu: &VcpuFd, vector: u8) -> Result<()> {
    let irq = kvm_interrupt { irq: u32::from(vector) };
    // SAFETY: KVM_INTERRUPT reads one kvm_interrupt, which outlives the call.
    let rc = unsafe { ioctl_with_ref(vcpu, KVM_INTERRUPT(), &irq) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("KVM_INTERRUPT");
    }
    Ok(())
}

/// A guest-caused exit as the trace records it.
struct Access {
    kind: ExitKind,
    /// Port or MSR index.
    addr: u64,
    size: u64,
    data: u64,
}

impl Access {
    fn bare(kind: ExitKind) -> Self {
        Access { kind, addr: 0, size: 0, data: 0 }
    }

    fn class(&self) -> ExitClass {
        match self.kind {
            ExitKind::IoIn | ExitKind::IoOut => machine::port_class(self.addr as u16),
            ExitKind::MmioRead | ExitKind::MmioWrite => ExitClass::Virtio,
            ExitKind::Hlt => ExitClass::Hlt,
            ExitKind::IrqWindowOpen => ExitClass::Window,
            ExitKind::RdMsr | ExitKind::WrMsr => ExitClass::Msr,
            ExitKind::Shutdown => ExitClass::PowerOff,
            ExitKind::Stop => unreachable!("a stop is not an exit"),
        }
    }
}

/// Carries out what a guest-caused exit asks for.
fn handle_exit(
    exit: VcpuExit<'_>,
    machine: &mut Machine,
    memory: &GuestMemoryMmap,
    now: u64,
) -> Result<(Access, Effect)> {
    Ok(match exit {
        VcpuExit::IoIn(port, data) => {
            machine.io_in(port, data, now)?;
            let access =
                Access { kind: ExitKind::IoIn, addr: port.into(), size: data.len() as u64, data: le_value(data) };
            (access, Effect::None)
        }
        VcpuExit::IoOut(port, data) => {
            let effect = machine.io_out(port, data, now, memory)?;
            let access =
                Access { kind: ExitKind::IoOut, addr: port.into(), size: data.len() as u64, data: le_value(data) };
            (access, effect)
        }
        VcpuExit::MmioRead(addr, data) => {
            machine.mmio_read(addr, data)?;
            (Access { kind: ExitKind::MmioRead, addr, size: data.len() as u64, data: le_value(data) }, Effect::None)
        }
        VcpuExit::MmioWrite(addr, data) => {
            machine.mmio_write(addr, data, memory)?;
            (Access { kind: ExitKind::MmioWrite, addr, size: data.len() as u64, data: le_value(data) }, Effect::None)
        }
        VcpuExit::Hlt => (Access::bare(ExitKind::Hlt), Effect::None),
        VcpuExit::IrqWindowOpen => (Access::bare(ExitKind::IrqWindowOpen), Effect::None),
        VcpuExit::X86Rdmsr(m) => {
            msr::read_faults(m.index, m.reason)?;
            *m.error = 1;
            (Access { kind: ExitKind::RdMsr, addr: m.index.into(), size: 8, data: 0 }, Effect::None)
        }
        VcpuExit::X86Wrmsr(m) => {
            msr::write_faults(m.index, m.data, m.reason)?;
            *m.error = 1;
            (Access { kind: ExitKind::WrMsr, addr: m.index.into(), size: 8, data: m.data }, Effect::None)
        }
        VcpuExit::Shutdown => (Access::bare(ExitKind::Shutdown), Effect::Shutdown),
        VcpuExit::InternalError => bail!("KVM internal error"),
        other => bail!("unhandled exit {other:?}"),
    })
}

fn le_value(data: &[u8]) -> u64 {
    data.iter().rev().fold(0, |acc, b| acc << 8 | u64::from(*b))
}

/// The words on top of the guest stack, so an error can be traced to its
/// callers (resolve them with addr2line against vmlinux).
fn stack_words(memory: &GuestMemoryMmap, cr3: u64, rsp: u64) -> String {
    let words: Vec<String> = (0..48)
        .map_while(|i| {
            let pa = translate(memory, cr3, rsp + i * 8)?;
            memory.read_obj::<u64>(GuestAddress(pa)).ok()
        })
        .map(|w| format!("{w:#x}"))
        .collect();
    words.join(" ")
}

/// Writes guest RAM to `path`, byte for byte.
fn dump_memory(memory: &GuestMemoryMmap, path: &Path) -> Result<()> {
    let mut file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut chunk = vec![0u8; 1 << 20];
    for offset in (0..boot::memory_size(memory)).step_by(chunk.len()) {
        memory.read_slice(&mut chunk, GuestAddress(offset)).context("reading guest memory")?;
        file.write_all(&chunk).context("writing the memory dump")?;
    }
    Ok(())
}

/// What a return from KVM_RUN was, once the exit's data is consumed.
enum Exit {
    /// A signal interrupted KVM_RUN: host-caused.
    Host,
    /// A single-step or entry breakpoint, with DR6.
    Debug(u64),
    /// A guest-caused exit, already carried out.
    Guest(Result<(Access, Effect)>),
}

/// What the loop records and acts on. The set of these must be the same
/// whichever way a run reaches a point (stepping or running freely), so a
/// step that merely completes is none of them.
enum Event {
    Guest(Access, Effect),
    /// The interrupt window opened at a step: where the hardware window exit
    /// would have come if the guest had been running freely.
    WindowOpen,
    /// The guest reached the target branch count, or where a pause lands.
    Stop,
}

/// A fault this process injected.
struct Injected {
    branch: u64,
    /// Virtual time as it came.
    vtime: u64,
    ns: u64,
    what: What,
}

/// Which fault, and what only that one has.
enum What {
    Stall,
    Pause {
        /// The instructions from its stop to where it landed.
        steps: u64,
        /// The thread it holds, once it does.
        held: Option<Held>,
    },
    Partition {
        /// The nodes of each side, node 1's first.
        sides: [Vec<u8>; 2],
        /// The frames lost to it, by the nodes they went from and to.
        lost: BTreeMap<(u8, u8), u64>,
    },
}

impl Injected {
    fn fault(&self) -> Fault {
        match self.what {
            What::Stall => Fault::Stall,
            What::Pause { .. } => Fault::Pause,
            What::Partition { .. } => Fault::Partition,
        }
    }

    fn to_json(&self) -> Json {
        let mut fields = vec![
            ("fault", Json::str(self.fault().name())),
            ("branch", Json::Num(self.branch)),
            ("vtime_ns", Json::Num(self.vtime)),
            ("ns", Json::Num(self.ns)),
        ];
        match &self.what {
            What::Stall => {}
            What::Pause { steps, held } => {
                fields.push(("steps", Json::Num(*steps)));
                fields.push(("held", Json::opt(held.as_ref(), Held::to_json)));
            }
            What::Partition { sides, lost } => {
                let nodes = |side: &Vec<u8>| Json::Arr(side.iter().map(|n| Json::Num((*n).into())).collect());
                let lost = lost.iter().map(|((from, to), frames)| {
                    Json::Obj(vec![
                        ("from", Json::Num((*from).into())),
                        ("to", Json::Num((*to).into())),
                        ("frames", Json::Num(*frames)),
                    ])
                });
                fields.push(("sides", Json::Arr(sides.iter().map(nodes).collect())));
                fields.push(("lost", Json::Arr(lost.collect())));
            }
        }
        Json::Obj(fields)
    }
}

/// Host-side statistics of exact stops (none of it is guest-visible).
#[derive(Default)]
struct StopStats {
    stops: u64,
    probes: u64,
    faults: Vec<Injected>,
    snapshots: u64,
    /// Alarm landings: KVM_RUN returned for the alarm's signal.
    landings: u64,
    /// Skid of each landing: branches past the alarm's overflow point.
    skids: Vec<u64>,
}

impl StopStats {
    fn count(&self, fault: Fault) -> u64 {
        self.faults.iter().filter(|f| f.fault() == fault).count() as u64
    }

    /// The last pause this process asked for: its branch count, and whom it
    /// holds.
    fn last_pause(&mut self) -> Option<(u64, &mut Option<Held>)> {
        self.faults.iter_mut().rev().find_map(|f| match &mut f.what {
            What::Pause { held, .. } => Some((f.branch, held)),
            What::Stall | What::Partition { .. } => None,
        })
    }

    /// The frames lost to the last partition this process made.
    fn last_partition(&mut self) -> Option<&mut BTreeMap<(u8, u8), u64>> {
        self.faults.iter_mut().rev().find_map(|f| match &mut f.what {
            What::Partition { lost, .. } => Some(lost),
            What::Stall | What::Pause { .. } => None,
        })
    }

    /// A histogram of the skids: bucket 0 counts skids of 0, bucket k > 0
    /// skids in [2^(k-1), 2^k).
    fn skid_histogram(&self) -> [u64; 16] {
        let mut buckets = [0u64; 16];
        for skid in &self.skids {
            buckets[(u64::BITS - skid.leading_zeros()).min(15) as usize] += 1;
        }
        buckets
    }
}

/// An attempt at the run that `missed` a stop, and was dropped for another.
struct Attempt {
    missed: Missed,
    took: Duration,
}

impl Attempt {
    fn to_json(&self) -> Json {
        let mut fields = match self.missed {
            Missed::Late { stop, margin, branches, .. } => vec![
                ("cause", Json::str("late alarm")),
                ("branch", Json::Num(stop)),
                ("margin", Json::Num(margin)),
                ("skid", Json::Num(branches - (stop - margin))),
            ],
            Missed::Astray { from, .. } => {
                vec![("cause", Json::str("leap gone astray")), ("branch", Json::Num(from))]
            }
        };
        fields.push(("ms", Json::Num(self.took.as_millis() as u64)));
        Json::Obj(fields)
    }
}

/// The frames that asked to pass from one node to another, and those that did
/// not (host-side statistics).
#[derive(Default)]
struct Frames {
    asked: u64,
    lost: u64,
}

/// Where the timer fired, for the host-side statistics.
#[derive(Clone, Copy)]
enum Fired {
    /// At a guest-caused exit at or after its deadline.
    Exit,
    /// At the exact stop at its latest expiry.
    Stop,
    /// The guest was idle, and virtual time skipped to the deadline (if it
    /// had not passed).
    Idle,
    /// A stall carried virtual time past the deadline.
    Stall,
}

/// When the timer fired relative to its deadline (host-side statistics; none
/// of it is guest-visible).
/// The guest's interrupt window is open with an interrupt requested, as a
/// step or a stop found it; a run without the stop would take KVM's
/// IrqWindowOpen exit here. As at that exit (and every guest exit), the
/// timer is brought up to now first, so the interrupt delivered is the one
/// that run delivers.
fn window_open(machine: &mut Machine, timers: &mut TimerStats, now: u64) -> (Access, Effect) {
    timers.note(Fired::Exit, machine.advance(now), now);
    (Access::bare(ExitKind::IrqWindowOpen), Effect::None)
}

#[derive(Default)]
struct TimerStats {
    /// Counts by `Fired`.
    places: [u64; 4],
    /// How late it fired, in virtual nanoseconds, each time but when idle
    /// (when it has nothing to preempt).
    late: Vec<u64>,
}

impl TimerStats {
    /// `deadline` is what `Machine::advance` returned at virtual time `now`.
    fn note(&mut self, place: Fired, deadline: Option<u64>, now: u64) {
        let Some(deadline) = deadline else { return };
        self.places[place as usize] += 1;
        if !matches!(place, Fired::Idle) {
            self.late.push(now - deadline);
        }
    }

    fn report(&mut self) -> Json {
        self.late.sort_unstable();
        let late = &self.late;
        let us = |p: usize| {
            Json::Num(late.get((late.len() * p / 100).min(late.len().saturating_sub(1))).map_or(0, |ns| ns / 1000))
        };
        let [exits, stops, idle, stalls] = self.places.map(Json::Num);
        Json::Obj(vec![
            ("fired", Json::Obj(vec![("exits", exits), ("stops", stops), ("idle", idle), ("stalls", stalls)])),
            (
                "late_us",
                Json::Obj(vec![
                    ("p50", us(50)),
                    ("p90", us(90)),
                    ("p99", us(99)),
                    ("max", Json::Num(late.last().map_or(0, |ns| ns / 1000))),
                ]),
            ),
        ])
    }
}

/// Everything of the VMM's that shapes what the guest does next: what a
/// snapshot saves besides the vCPU and memory.
struct World {
    /// The boot seed (reported; the generators it seeded are in the machine's
    /// timer, the schedule and guest memory).
    seed: u64,
    machine: Machine,
    clock: VirtualClock,
    schedule: Schedule,
    trace: Trace,
    counts: Counts,
    idle: Idle,
    entry_points: [u64; 4],
}

/// How long the guest's programs have all been waiting. The kernel's own
/// timers wake the guest every second or two whatever its programs wait for,
/// so a deadlock among them never leaves it with no timer armed.
#[derive(Default)]
struct Idle {
    /// Virtual time when the guest first went idle after a program ran.
    since: u64,
    /// A program ran since the guest last went idle, as a snapshot in between
    /// found it.
    ran: bool,
}

impl World {
    /// Everything of the run but the guest's memory, where it is now.
    fn state(&mut self, vcpu: &VcpuFd, counters: &mut GuestCounters) -> Result<snapshot::State> {
        self.idle.ran |= counters.programs_ran()?;
        let overlay = self.machine.block.as_ref().map(|b| {
            let mut e = Enc::default();
            b.disk.encode_overlay(&mut e);
            e.0
        });
        Ok(snapshot::State { vcpu: VcpuState::capture(vcpu)?, vmm: self.encode(), overlay })
    }

    fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(self.seed);
        e.u64(self.counts.branches);
        e.u64(self.clock.skipped());
        self.machine.encode(&mut e);
        self.schedule.encode(&mut e);
        self.trace.encode(&mut e);
        e.u64(self.idle.since);
        e.bool(self.idle.ran);
        for a in self.entry_points {
            e.u64(a);
        }
        e.0
    }

    fn decode(bytes: &[u8], disk: Option<Disk>, outputs: machine::Outputs) -> Result<Self> {
        let mut d = Dec::new(bytes);
        let seed = d.u64()?;
        let counts = Counts { branches: d.u64()?, instructions: 0 };
        let clock = VirtualClock::with_skipped(d.u64()?);
        let machine = Machine::decode(&mut d, disk, outputs)?;
        let (schedule, trace) = (Schedule::decode(&mut d)?, Trace::decode(&mut d)?);
        let idle = Idle { since: d.u64()?, ran: d.bool()? };
        let entry_points = [d.u64()?, d.u64()?, d.u64()?, d.u64()?];
        d.finish()?;
        Ok(World { seed, machine, clock, schedule, trace, counts, idle, entry_points })
    }
}

/// A VM with its memory and vCPU, before either is set up for a boot or a
/// resume.
struct Vm {
    _kvm: Kvm,
    _vm: VmFd,
    vcpu: VcpuFd,
    memory: GuestMemoryMmap,
    identity: Identity,
}

/// `kernel` is the vmlinux image.
fn identity(kernel: &[u8], memory: &GuestMemoryMmap, disk: Option<block::BaseImage>) -> Identity {
    Identity::new(kernel, &cpuid::guest_cpuid(), boot::memory_size(memory), disk)
}

fn create_vm(memory: GuestMemoryMmap, identity: Identity) -> Result<Vm> {
    let kvm = Kvm::new().context("opening /dev/kvm")?;
    doctor::kvm_capabilities(&kvm)?;
    // KVM_CREATE_VM fails with EINTR when a signal is pending as it registers
    // its MMU notifier (as when the run is being stopped and continued);
    // the guest does not exist yet, so trying again changes nothing.
    let vm = loop {
        match kvm.create_vm() {
            Err(e) if e.errno() == libc::EINTR => continue,
            created => break created.context("KVM_CREATE_VM")?,
        }
    };
    match doctor::guest_pmu(&kvm)? {
        doctor::GuestPmu::Disable => disable_vpmu(&vm)?,
        doctor::GuestPmu::Absent => {}
    }
    msr::install(&vm)?;
    vm.set_tss_address(TSS_ADDR).context("KVM_SET_TSS_ADDR")?;
    boot::register_memory(&vm, &memory)?;
    let vcpu = vm.create_vcpu(0).context("KVM_CREATE_VCPU")?;
    vcpu.set_cpuid2(&cpuid::guest_cpuid()).context("KVM_SET_CPUID2")?;
    Ok(Vm { _kvm: kvm, _vm: vm, vcpu, memory, identity })
}

fn open_disk(path: Option<&Path>, wall: &mut WallTime) -> Result<Option<(Disk, block::BaseImage)>> {
    let started = Instant::now();
    let disk = path.map(Disk::open).transpose()?;
    wall.image = started.elapsed();
    Ok(disk)
}

/// Runs the guest to its end. If it misses a stop, the run starts over,
/// carefully: it is deterministic, so it comes by the same way to where it
/// was, and this time stops there.
pub fn run(args: &RunArgs) -> Result<Finished> {
    let file = |path: &PathBuf| -> Result<Box<dyn Write>> {
        Ok(Box::new(std::io::BufWriter::new(
            File::create(path).with_context(|| format!("creating {}", path.display()))?,
        )))
    };
    let outputs = Outputs {
        console: args.console.as_ref().map_or_else(|| Ok(Box::new(std::io::sink()) as Box<dyn Write>), file)?,
        stdout: args.stdout.as_ref().map_or_else(|| Ok(Box::new(std::io::stdout()) as Box<dyn Write>), file)?,
        stderr: args.stderr.as_ref().map_or_else(|| Ok(Box::new(std::io::stderr()) as Box<dyn Write>), file)?,
    };
    let mut running = start(args, outputs, Pace::Quick { margin: args.margin })?;
    let end = match running.go(args, None) {
        Err(e) if e.is::<Missed>() => {
            let missed = Attempt { missed: e.downcast()?, took: running.wall.started().elapsed() };
            running = start(args, running.abandon()?, Pace::Careful)?;
            running.missed = Some(missed);
            running.go(args, None)?
        }
        ended => ended?,
    };
    match end {
        Some(end) => running.finish(args, end),
        None => unreachable!("nothing follows this run, to stop it"),
    }
}

/// The guest as `args` start it, about to run. What it prints goes to
/// `outputs`, and it comes to its stops at `pace`.
pub fn start(args: &RunArgs, outputs: Outputs, pace: Pace) -> Result<Running> {
    let mut wall = WallTime::new();
    let kernel = std::fs::read(&args.kernel).with_context(|| format!("reading {}", args.kernel.display()))?;
    let (vm, mut world) = match &args.start {
        Start::Boot { initramfs, seed, append, probe_gap, memory, timer_slack, command, after, disk_log } => {
            let mut disk = open_disk(args.disk.as_deref(), &mut wall)?;
            let mut command = command.clone();
            let mut epoch = cmos::EPOCH;
            if let Some(cut) = after {
                let (Some((disk, image)), Some(check)) = (&mut disk, command.take()) else {
                    bail!("--after-cut needs a disk, and a command to run on it");
                };
                let left = cut.leave(disk, image)?;
                epoch = left.epoch;
                command = Some(check.with_stdin(left.output)?);
            }
            if let Some(path) = disk_log {
                let Some((disk, image)) = &mut disk else { bail!("--disk-log needs a disk") };
                disk.log_to(path, &Header { image: image.clone(), epoch })?;
            }
            let (disk, image) = disk.unzip();
            let memory = boot::anonymous_memory(*memory)?;
            let identity = identity(&kernel, &memory, image);
            let vm = create_vm(memory, identity)?;
            let mut rng = Rng::new(*seed);
            let mut rng_seed = [0u8; RNG_SEED_LEN];
            rng.fill(&mut rng_seed);
            let timer = EventTimer::new(*timer_slack, Rng::new(rng.next_u64()));
            let line = cmdline(append, disk.is_some());
            let entry = boot::load(&vm.memory, &kernel, initramfs, &line, rng_seed)?;
            boot::setup_vcpu(&vm.vcpu, entry)?;
            let world = World {
                seed: *seed,
                machine: Machine::new(disk.map(VirtioBlk::new), Cmos::new(epoch), timer, command, outputs),
                clock: VirtualClock::default(),
                schedule: Schedule::new(rng, *probe_gap),
                trace: Trace::new(),
                counts: Counts { branches: 0, instructions: 0 },
                idle: Idle::default(),
                entry_points: exact::entry_points(&kernel)?,
            };
            (vm, world)
        }
        Start::Resume { snapshot } => {
            let loading = Instant::now();
            let loaded = snapshot::load(snapshot)?;
            wall.snapshot_load = loading.elapsed();
            let disk = open_disk(args.disk.as_deref(), &mut wall)?;
            let (disk, image) = disk.unzip();
            let identity = identity(&kernel, &loaded.memory, image);
            loaded.identity.check(&identity)?;
            let vm = create_vm(loaded.memory, identity)?;
            loaded.vcpu.restore(&vm.vcpu)?;
            let mut world = World::decode(&loaded.vmm, disk, outputs)?;
            if let Some(limit) = args.max_virtual_time
                && limit <= world.clock.now(world.counts.branches)
            {
                bail!(
                    "--max-virtual-time {limit} ns is not after the snapshot's virtual time ({} ns)",
                    world.clock.now(world.counts.branches)
                );
            }
            let loading = Instant::now();
            match (&mut world.machine.block, loaded.overlay_hash) {
                (Some(block), Some(hash)) => snapshot::load_overlay(snapshot, hash, |r| block.disk.decode_overlay(r))?,
                (None, None) => {}
                _ => unreachable!("Identity::check compared the snapshot's disk with this run's"),
            }
            wall.overlay_load = loading.elapsed();
            let here = exact::entry_points(&kernel)?;
            if world.entry_points != here {
                bail!(
                    "the snapshot's entry-point breakpoints {:x?} are not this VMM's for this kernel ({here:x?})",
                    world.entry_points
                );
            }
            (vm, world)
        }
    };
    let from = world.counts.branches;
    for (fault, plan) in &args.faults {
        world.schedule.replace_faults(*fault, *plan, from);
    }
    if let Some(until) = args.faults_until {
        world.schedule.end_faults(until);
    }
    // Whether the plan is this invocation's or the snapshot's.
    let nodes = world.machine.net.nodes();
    if nodes < 2 && world.schedule.plans(Fault::Partition) {
        bail!("--partitions needs two nodes or more to come between, and the run has {nodes} (--nodes)");
    }
    if let Some(at) = args.explain
        && at <= from
    {
        bail!("--explain {at} is not after branch {from}, where the run starts");
    }
    world.schedule.add_snapshots(&args.snapshot_at, from)?;
    if let Some(path) = &args.log {
        world.trace.log_to(path)?;
    }
    // Pinned only now: loading a snapshot hashes its memory on several cores.
    pin_to_cpu(args.cpu)?;
    let explain = args.explain.map(Explain::new);
    Running::new(vm, world, introspect::Kernel::new(&kernel)?, args.cpu, pace, explain, wall)
}

/// Whether an interrupt was injected that the guest has not taken yet.
fn injecting(vcpu: &VcpuFd) -> Result<bool> {
    Ok(vcpu.get_vcpu_events().context("KVM_GET_VCPU_EVENTS")?.interrupt.injected != 0)
}

/// The GS base of the program that was running when the guest entered its
/// kernel.
pub fn kernel_gs_base(vcpu: &VcpuFd) -> Result<u64> {
    const KERNEL_GS_BASE: u32 = 0xc000_0102;
    let entry = kvm_msr_entry { index: KERNEL_GS_BASE, ..Default::default() };
    let mut msrs = Msrs::from_entries(&[entry]).map_err(|e| anyhow::anyhow!("MSR list: {e:?}"))?;
    if vcpu.get_msrs(&mut msrs).context("KVM_GET_MSRS")? != 1 {
        bail!("KVM cannot read MSR {KERNEL_GS_BASE:#x}");
    }
    Ok(msrs.as_slice()[0].data)
}

/// The guest's kernel as the VMM reads it (introspect.rs), as it runs now.
fn look<'a>(kernel: &introspect::Kernel, vcpu: &VcpuFd, memory: &'a GuestMemoryMmap) -> Result<Option<View<'a>>> {
    Ok(kernel.view(memory, vcpu.get_sregs().context("KVM_GET_SREGS")?.cr3))
}

/// Whether the guest can be looked at where it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Not between two instructions: an exit is half done.
    Unsettled,
    /// Between two instructions, and no follower has seen it here.
    Fresh,
    /// A trap stopped it here, for a follower to see.
    Trapped,
    Seen,
}

/// The guest between two of its instructions, as a follower sees it.
pub struct Now<'a> {
    pub branch: u64,
    pub regs: &'a kvm_regs,
    pub cr3: u64,
    pub memory: &'a GuestMemoryMmap,
    kernel: &'a introspect::Kernel,
}

impl<'a> Now<'a> {
    /// The guest's kernel, once it runs.
    pub fn view(&self) -> Option<View<'a>> {
        self.kernel.view(self.memory, self.cr3)
    }
}

/// What goes along with a run and can stop it at an instruction (replay.rs).
/// It sees the guest and never touches it, so the run stays the same.
pub trait Follow {
    /// From this branch count on it sees every instruction (none: only those
    /// the run steps itself, and those `traps` stop at).
    fn steps_from(&self) -> Option<u64>;
    /// What stops the guest while it runs freely, at most `exact::TRAPS`.
    fn traps(&self) -> &[Trap];
    /// The instruction at RIP is what comes next; whether the run stops here.
    fn see(&mut self, now: &Now) -> Result<bool>;
}

/// A run: about to start, or stopped by a follower between two instructions.
pub struct Running {
    vm: Vm,
    world: World,
    kernel: introspect::Kernel,
    stepper: Stepper,
    counters: GuestCounters,
    /// The general registers.
    regs: kvm_regs,
    place: Place,
    /// An interrupt was injected, and comes before the instruction at RIP.
    injecting: bool,
    /// The traps set.
    traps: Vec<Trap>,
    explain: Option<Explain>,
    stats: StopStats,
    timers: TimerStats,
    frames: Frames,
    host_exits: u64,
    pace: Pace,
    /// The attempt before this one, if that missed a stop.
    missed: Option<Attempt>,
    /// The snapshots saved: each one's directory, and how the result tells of
    /// it.
    saved: Vec<(PathBuf, Json)>,
    /// How much of each output the run had written before this process.
    outputs_from: [u64; 3],
    /// What the host time since the guest last left KVM_RUN goes to.
    tail: Phase,
    wall: WallTime,
}

impl Running {
    fn new(
        mut vm: Vm,
        world: World,
        kernel: introspect::Kernel,
        cpu: usize,
        pace: Pace,
        explain: Option<Explain>,
        mut wall: WallTime,
    ) -> Result<Self> {
        // The general registers come back with every return from KVM_RUN; the
        // special ones the stepper reads when it needs them (exact.rs).
        vm.vcpu.set_sync_valid_reg(SyncReg::Register);
        exact::route_kicks(&vm.vcpu)?;
        wall.startup_done();
        Ok(Running {
            regs: vm.vcpu.get_regs().context("KVM_GET_REGS")?,
            place: Place::Seen,
            injecting: injecting(&vm.vcpu)?,
            stepper: Stepper::new(world.entry_points),
            counters: GuestCounters::open(world.counts.branches, cpu)?,
            traps: Vec::new(),
            explain,
            stats: StopStats::default(),
            timers: TimerStats::default(),
            frames: Frames::default(),
            host_exits: 0,
            pace,
            missed: None,
            saved: Vec::new(),
            outputs_from: world.machine.output_bytes(),
            tail: Phase::Host,
            wall,
            vm,
            world,
            kernel,
        })
    }

    /// Drops the run, for the same one to start over. What it saved the other
    /// saves again, so that goes; what it printed stays, and is left out of
    /// the outputs that the other gets.
    fn abandon(self) -> Result<Outputs> {
        for (dir, _) in &self.saved {
            std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))?;
        }
        let printed = self.printed();
        let rest = |out, i: usize| Box::new(Skip { out, left: printed[i] - self.outputs_from[i] });
        let Outputs { console, stdout, stderr } = self.world.machine.into_outputs();
        Ok(Outputs { console: rest(console, 0), stdout: rest(stdout, 1), stderr: rest(stderr, 2) })
    }

    /// Everything about the run where a follower stopped it, to go on from
    /// there again.
    pub fn keep(&mut self) -> Result<Kept> {
        let state = self.world.state(&self.vm.vcpu, &mut self.counters)?;
        Kept::new(state, &self.vm.memory)
    }

    /// Makes the run what it was when it was `kept`; what it prints from there
    /// on it has printed before, and goes nowhere.
    pub fn back_to(&mut self, kept: &Kept) -> Result<()> {
        let vcpu = &mut self.vm.vcpu;
        if self.place == Place::Unsettled {
            // The run ended in the middle of an exit, and KVM finishes that
            // the next time it is to run the guest: not in the one to come.
            vcpu.set_kvm_immediate_exit(1);
            match vcpu.run() {
                Err(e) if e.errno() == libc::EINTR => {}
                Err(e) => return Err(e).context("KVM_RUN to finish an exit"),
                Ok(exit) => bail!("KVM ran the guest when it was only to finish an exit: {exit:?}"),
            }
            vcpu.set_kvm_immediate_exit(0);
        }
        exact::set_traps(vcpu, &[])?;
        self.traps.clear();
        kept.restore(&self.vm.memory)?;
        kept.state.vcpu.restore(vcpu)?;
        let silent = || Box::new(std::io::sink()) as Box<dyn Write>;
        let outputs = Outputs { console: silent(), stdout: silent(), stderr: silent() };
        let disk = self.world.machine.block.take().map(|b| b.disk);
        self.world = World::decode(&kept.state.vmm, disk, outputs)?;
        if let (Some(block), Some(overlay)) = (&mut self.world.machine.block, &kept.state.overlay) {
            block.disk.decode_overlay(&mut overlay.as_slice())?;
        }
        self.counters.rebase(self.world.counts.branches)?;
        self.stepper = Stepper::new(self.world.entry_points);
        self.regs = self.vm.vcpu.get_regs().context("KVM_GET_REGS")?;
        self.place = Place::Seen;
        self.injecting = injecting(&self.vm.vcpu)?;
        Ok(())
    }

    /// The guest where a follower stopped it.
    pub fn now(&self) -> Result<Now<'_>> {
        Ok(Now {
            branch: self.world.counts.branches,
            regs: &self.regs,
            cr3: self.vm.vcpu.get_sregs().context("KVM_GET_SREGS")?.cr3,
            memory: &self.vm.memory,
            kernel: &self.kernel,
        })
    }

    /// How much it has printed so far: on the console, and the command on its
    /// standard output and error.
    pub fn printed(&self) -> [u64; 3] {
        self.world.machine.output_bytes()
    }

    /// Virtual time where a follower stopped it.
    pub fn vtime(&self) -> u64 {
        self.world.clock.now(self.world.counts.branches)
    }

    pub fn vcpu(&self) -> &VcpuFd {
        &self.vm.vcpu
    }

    /// The guest's disk, with everything written to it so far.
    pub fn disk(&mut self) -> Option<&mut Disk> {
        self.world.machine.block.as_mut().map(|b| &mut b.disk)
    }

    /// Runs the guest to the end of the run, or to where `follow` stops it
    /// (none).
    pub fn go(&mut self, args: &RunArgs, mut follow: Option<&mut dyn Follow>) -> Result<Option<End>> {
        loop {
            let Vm { vcpu, memory, identity, .. } = &mut self.vm;
            let World { machine, clock, schedule, trace, counts, idle, .. } = &mut self.world;
            let (kernel, stepper, counters) = (&self.kernel, &mut self.stepper, &mut self.counters);
            let (stats, timers, frames) = (&mut self.stats, &mut self.timers, &mut self.frames);
            let vcpu: &mut VcpuFd = vcpu;
            // The time limit, as a stop like the others; a stall can carry virtual
            // time past it, and then the run ends at once.
            let limit_target = match args.max_virtual_time {
                Some(limit) if clock.now(counts.branches) >= limit => return Ok(Some(End::Timeout)),
                limit => limit.map(|l| clock.branch_target(l)),
            };
            // The next stop, and how to get there: freely with the alarm armed, or
            // single-stepping once it is within the margin. The timer's stop is at its
            // latest expiry; a guest exit may fire it before (timer.rs).
            let timer_target = machine.latest_timer_expiry().map(|d| clock.branch_target(d));
            // To explain a pause, every step around it is watched; where that
            // begins is a stop that does nothing.
            let watch_from = self.explain.as_ref().and_then(Explain::steps_from);
            let watching = watch_from.is_some_and(|from| from <= counts.branches);
            let watch_target = watch_from.filter(|_| !watching);
            // A follower may want the same.
            let follow_from = follow.as_ref().and_then(|f| f.steps_from());
            let following = follow_from.is_some_and(|from| from <= counts.branches);
            let follow_target = follow_from.filter(|_| !following);
            let target =
                [schedule.next(timer_target), limit_target, watch_target, follow_target].into_iter().flatten().min();
            if let Some(t) = target
                && t <= counts.branches
            {
                bail!("the next stop, at branch {t}, is not ahead of the guest (at {})", counts.branches);
            }
            let stepping = watching
                || following
                || machine.pause.coming()
                || target.is_some_and(|t| t - counts.branches <= self.pace.margin());
            // The instruction at RIP is the next thing to happen, unless an
            // interrupt comes before it.
            if let Some(follow) = &mut follow
                && !self.injecting
                && (self.place == Place::Trapped || (self.place == Place::Fresh && stepping))
            {
                self.place = Place::Seen;
                let cr3 = stepper.cr3(vcpu)?;
                let now = Now { branch: counts.branches, regs: &self.regs, cr3, memory, kernel };
                if follow.see(&now)? {
                    return Ok(None);
                }
                // It may want something else from here on.
                continue;
            }
            if stepping {
                self.tail = Phase::Stop;
                counters.disarm()?;
                if !stepper.active() {
                    stepper.start(vcpu, &self.regs)?;
                    self.traps.clear();
                }
                // Only the stop matters, and no instruction on the way there?
                // (The last branch is stepped to: leap.rs.)
                let leaps = matches!(self.pace, Pace::Quick { .. })
                    && target.is_some_and(|t| t - counts.branches > 1)
                    && !watching
                    && follow.is_none()
                    && !machine.pause.coming()
                    && !machine.pic.has_request();
                if !(leaps && stepper.leap(vcpu, memory, &self.regs, counts.branches)?) {
                    let user = stepper.before_step(vcpu, memory, &self.regs)?;
                    if watching && let Some(explain) = &mut self.explain {
                        explain.step(counts.branches);
                        if !self.injecting
                            && let Some(user) = user
                            && let Some(view) = kernel.view(memory, user.cr3)
                        {
                            explain.observe(&view, &self.regs, &user);
                        }
                    }
                }
            } else {
                if stepper.active() {
                    stepper.stop(vcpu)?;
                }
                let traps = follow.as_ref().map_or(&[] as &[Trap], |f| f.traps());
                if self.traps != traps {
                    exact::set_traps(vcpu, traps)?;
                    self.traps = traps.to_vec();
                }
                // The instruction here has been seen: go on past it. (It runs
                // next, or faults and is run again, for which the CPU sets RF
                // itself. If an interrupt is to come first, the window for it
                // opens before the trap: no RF then, or its frame would show it.)
                let interrupted = machine.pic.has_request() && vcpu.get_kvm_run().ready_for_interrupt_injection != 0;
                if self.place == Place::Seen
                    && !self.injecting
                    && !interrupted
                    && traps.contains(&Trap::Execute(self.regs.rip))
                {
                    self.regs.rflags |= exact::RF;
                    vcpu.set_regs(&self.regs).context("KVM_SET_REGS")?;
                }
                match target {
                    Some(t) => counters.arm(t - self.pace.margin(), counts.branches)?,
                    None => counters.disarm()?,
                }
            }
            vcpu.get_kvm_run().request_interrupt_window = u8::from(!stepping && machine.pic.has_request());

            let from = (counts.branches, regs_array(&self.regs));
            self.wall.charge(self.tail);
            let result = vcpu.run();
            self.wall.charge(if stepping { Phase::Stop } else { Phase::Guest });
            self.tail = if stepping { Phase::Stop } else { Phase::Host };
            counts.branches = counters.branches()?;
            let now = clock.now(counts.branches);
            let exit = match result {
                Ok(VcpuExit::Intr) => Exit::Host,
                Err(e) if e.errno() == libc::EINTR => Exit::Host,
                Err(e) => return Err(e).with_context(|| format!("KVM_RUN after exit #{}", trace.exits())),
                Ok(VcpuExit::Debug(debug)) => Exit::Debug(debug.dr6),
                Ok(exit) => {
                    timers.note(Fired::Exit, machine.advance(now), now);
                    let handled = handle_exit(exit, machine, memory, now);
                    if let Ok((Access { kind: ExitKind::IoIn, addr, .. }, _)) = &handled
                        && *addr == u64::from(machine::SEEDVM_CLOCK)
                    {
                        // The clock is 64 bits, read in one exit: the IN gives the
                        // guest the low half (machine.rs), and the high half goes
                        // in EDX through the synced registers, which KVM writes
                        // back before it completes the IN (kernel patch 0003).
                        vcpu.sync_regs_mut().regs.rdx = now >> 32;
                        vcpu.set_sync_dirty_reg(SyncReg::Register);
                    }
                    match &handled {
                        // The guest takes the last pause asked for: by this
                        // process, or by the one that took the snapshot.
                        Ok((Access { kind: ExitKind::IoIn, addr, data, .. }, _))
                            if *addr == u64::from(pause::LENGTH) && *data != 0 =>
                        {
                            if let Some((branch, held)) = stats.last_pause() {
                                *held = look(kernel, vcpu, memory)?.and_then(|view| view.interrupted());
                                if let Some(explain) = &mut self.explain {
                                    explain.held(branch, held.as_ref().map(|held| held.task));
                                }
                            }
                        }
                        Ok((Access { kind: ExitKind::IoOut, addr, .. }, _)) if *addr == u64::from(pause::OVER) => {
                            if let Some(explain) = &mut self.explain
                                && let Some(task) = look(kernel, vcpu, memory)?.and_then(|view| view.current())
                            {
                                explain.over(task);
                            }
                        }
                        _ => {}
                    }
                    // A frame asked whether it passes. One that does not is
                    // lost to the last partition: this process's, or that of
                    // the one that took the snapshot.
                    if let Ok((Access { kind: ExitKind::IoIn, addr, data, .. }, _)) = &handled
                        && let Some(link) = u16::try_from(*addr).ok().and_then(net::link)
                    {
                        frames.asked += 1;
                        if *data != 0 {
                            frames.lost += 1;
                            if let Some(lost) = stats.last_partition() {
                                *lost.entry(link).or_default() += 1;
                            }
                        }
                    }
                    if let Some(log) = machine.disk_log().filter(|log| log.waiting()) {
                        log.stamp(look(kernel, vcpu, memory)?.as_ref(), counts.branches, now)?;
                    }
                    // An event the guest armed for no later than now may be due now.
                    timers.note(Fired::Exit, machine.advance(now), now);
                    Exit::Guest(handled)
                }
            };
            self.regs = vcpu.sync_regs().regs;
            let seq = trace.exits();

            if let Some(t) = target {
                // Running freely, the guest must stop short of the target: a late
                // alarm is no fault of the run's. Nor is a leap that never ended,
                // and only a debug exit ends one. Stepping, the guest may reach
                // the target but never pass it, and if it does the stepper is
                // wrong.
                let (branches, margin, rip) = (counts.branches, self.pace.margin(), self.regs.rip);
                if !stepping && branches >= t {
                    return Err(Missed::Late { stop: t, branches, margin, rip }.into());
                }
                if branches >= t
                    && !matches!(exit, Exit::Debug(_))
                    && let Some(astray) = stepper.astray(rip, branches)
                {
                    return Err(astray.into());
                }
                if branches > t && !stepper.leaping() {
                    bail!(
                        "missed the stop at branch {t}: the guest is at branch {} (stepping), rip {:#x}\n\
                         last debug exits: {}",
                        counts.branches,
                        self.regs.rip,
                        stepper.recent()
                    );
                }
                if let (false, Exit::Host, Some(at)) = (stepping, &exit, counters.armed())
                    && counts.branches >= at
                {
                    stats.landings += 1;
                    stats.skids.push(counts.branches - at);
                }
            }

            let ready = vcpu.get_kvm_run().ready_for_interrupt_injection != 0;
            self.injecting &= matches!(exit, Exit::Host);
            let event = match exit {
                Exit::Host => {
                    if from != (counts.branches, regs_array(&self.regs)) {
                        self.place = Place::Fresh;
                    }
                    self.host_exits += 1;
                    exact::drain_kicks();
                    continue;
                }
                Exit::Debug(dr6) if !stepping => {
                    if dr6 & exact::DR6_TRAPS == 0 || self.traps.is_empty() {
                        bail!("debug exit (dr6 {dr6:#x}) while not stepping, at rip {:#x}", self.regs.rip);
                    }
                    self.place = Place::Trapped;
                    continue;
                }
                Exit::Debug(dr6) => {
                    self.place = Place::Fresh;
                    self.regs = stepper.after_debug_exit(vcpu, memory, dr6, &self.regs, counts.branches)?;
                    let landed = machine.pause.step(introspect::in_user(self.regs.rip));
                    if landed || target == Some(counts.branches) {
                        Event::Stop
                    } else if machine.pic.has_request() && ready {
                        Event::WindowOpen
                    } else {
                        continue;
                    }
                }
                Exit::Guest(handled) => {
                    self.place = Place::Unsettled;
                    let (access, effect) = handled.with_context(|| {
                        let run = vcpu.get_kvm_run();
                        let detail = if run.exit_reason == KVM_EXIT_INTERNAL_ERROR {
                            // SAFETY: the exit reason says `internal` is the live union member.
                            let internal = unsafe { run.__bindgen_anon_1.internal };
                            format!(
                                ", suberror {} data {:x?}",
                                internal.suberror,
                                &internal.data[..internal.ndata as usize]
                            )
                        } else {
                            String::new()
                        };
                        let stack = match vcpu.get_sregs() {
                            Ok(s) => stack_words(memory, s.cr3, self.regs.rsp),
                            Err(e) => format!("unknown (KVM_GET_SREGS: {e})"),
                        };
                        format!(
                            "at exit #{seq}, rip {:#x}, virtual time {now} ns{detail}\nstack: {stack}",
                            self.regs.rip
                        )
                    })?;
                    if !stepping {
                        self.tail = Phase::Exit(access.class());
                    }
                    Event::Guest(access, effect)
                }
            };

            let mut snapshot_here = false;
            let mut ending = None;
            let main = match event {
                Event::Guest(access, effect) => Some((access, effect)),
                Event::WindowOpen => Some(window_open(machine, timers, now)),
                Event::Stop if limit_target == Some(counts.branches) => {
                    // The time limit: the run ends here, before anything else
                    // due here happens but a snapshot. Nothing is recorded: the
                    // guest runs no further.
                    snapshot_here = schedule.take(counts.branches).contains(&Due::Snapshot);
                    stats.stops += 1;
                    ending = Some(End::Timeout);
                    None
                }
                Event::Stop => {
                    let at = counts.branches;
                    let mut reasons = 0;
                    // Only the timer's own stop and a stall may fire the timer: a
                    // probe or snapshot stop between its deadline and its latest
                    // expiry must leave it be, or the stop would be visible. (A
                    // pause changes no clock.)
                    if timer_target == Some(at) {
                        reasons |= STOP_TIMER;
                        timers.note(Fired::Stop, machine.advance(now), now);
                    }
                    let mut stalled = 0;
                    for due in schedule.take(at) {
                        match due {
                            Due::Probe => {
                                reasons |= STOP_PROBE;
                                stats.probes += 1;
                            }
                            Due::Stall(ns) => {
                                reasons |= STOP_STALL;
                                clock.stall(ns);
                                stalled += ns;
                                let after = clock.now(at);
                                timers.note(Fired::Stall, machine.advance(after), after);
                                stats.faults.push(Injected { branch: at, vtime: now, ns, what: What::Stall });
                            }
                            Due::Pause { ns, steps } => {
                                let ns = u32::try_from(ns).context("a pause longer than 32 bits hold")?;
                                machine.pause = Pause::new(at, steps, ns, introspect::in_user(self.regs.rip));
                            }
                            // No reason for the stop: the guest sees a
                            // partition only in the frames it loses.
                            Due::Partition { ns, pick } => {
                                // From now, which a stall at this stop has moved.
                                let vtime = clock.now(at);
                                let sides = machine.net.split(pick, vtime.saturating_add(ns));
                                let what = What::Partition { sides, lost: BTreeMap::new() };
                                stats.faults.push(Injected { branch: at, vtime, ns, what });
                            }
                            Due::Snapshot => snapshot_here = true,
                        }
                    }
                    if let Some(pause::Coming { branch, steps, ns, .. }) = machine.land_pause() {
                        reasons |= STOP_PAUSE;
                        let what = What::Pause { steps, held: None };
                        stats.faults.push(Injected { branch, vtime: now, ns: ns.into(), what });
                    }
                    stats.stops += 1;
                    if reasons & VISIBLE != 0 {
                        Some((Access { kind: ExitKind::Stop, addr: reasons, size: 0, data: stalled }, Effect::None))
                    } else {
                        // Invisible to the guest: a probe records the registers
                        // and a snapshot stop records nothing; then the run does
                        // what it would have done here without the stop.
                        if reasons & STOP_PROBE != 0 {
                            if trace.logging() {
                                counts.instructions = counters.instructions()?;
                            }
                            trace.record(&Record {
                                seq,
                                kind: ExitKind::Stop,
                                addr: reasons,
                                size: 0,
                                data: 0,
                                injected: 0,
                                regs: regs_array(&self.regs),
                                branches: counts.branches,
                                vtime: now,
                                instructions: counts.instructions,
                            })?;
                        }
                        (machine.pic.has_request() && ready).then(|| window_open(machine, timers, now))
                    }
                }
            };

            let mut effect = Effect::None;
            if let Some((Access { kind, addr, size, mut data }, main_effect)) = main {
                effect = main_effect;
                if kind == ExitKind::Hlt && !machine.pic.has_request() {
                    if counters.programs_ran()? || idle.ran {
                        *idle = Idle { since: now, ran: false };
                    }
                    let idle_limit = idle.since.saturating_add(args.max_idle_time);
                    let (limit, end) = match args.max_virtual_time {
                        Some(limit) if limit <= idle_limit => (limit, End::Timeout),
                        _ => (idle_limit, End::IdleTimeout),
                    };
                    // Idle: nothing to deliver, so jump to the next event, or to
                    // the limit if that comes first. With interrupts disabled or
                    // no timer armed, nothing can ever wake the guest.
                    match machine.next_deadline().filter(|_| self.regs.rflags & RFLAGS_IF != 0) {
                        None => ending = Some(End::StuckIdle),
                        Some(deadline) if limit <= deadline => {
                            data = clock.skip_to(counts.branches, limit);
                            ending = Some(end);
                        }
                        Some(deadline) => {
                            data = clock.skip_to(counts.branches, deadline);
                            timers.note(Fired::Idle, machine.wake(), clock.now(counts.branches));
                        }
                    }
                }
                // Nothing is delivered to a guest that shut down.
                let injected = if effect != Effect::Shutdown && machine.pic.has_request() && ready {
                    let vector = machine.pic.acknowledge();
                    inject(vcpu, vector)?;
                    self.injecting = true;
                    0x100 | u64::from(vector)
                } else {
                    0
                };

                // An exit the VMM handled or an injection may have taken TF away.
                stepper.disturbed();
                // The instruction count drives nothing; it is read for the log
                // (to compare with the branch count) and at the end.
                if trace.logging() {
                    counts.instructions = counters.instructions()?;
                }
                trace.record(&Record {
                    seq: trace.exits(),
                    kind,
                    addr,
                    size,
                    data,
                    injected,
                    regs: regs_array(&self.regs),
                    branches: counts.branches,
                    vtime: now,
                    instructions: counts.instructions,
                })?;
            }
            if snapshot_here && let Some(dir) = &args.snapshots {
                self.wall.charge(self.tail);
                stats.snapshots += 1;
                let at = counts.branches;
                let state = self.world.state(vcpu, counters)?;
                let snapshot = snapshot::save(&dir.join(at.to_string()), identity, &state, memory)?;
                let told = Json::Obj(vec![
                    ("path", Json::str(snapshot.dir.display().to_string())),
                    ("branch", Json::Num(at)),
                    ("ms", Json::Num(snapshot.millis as u64)),
                    ("state_bytes", Json::Num(snapshot.state_bytes as u64)),
                    ("at_ms", Json::Num(self.wall.started().elapsed().as_millis() as u64)),
                ]);
                self.saved.push((snapshot.dir, told));
                self.wall.charge(Phase::Snapshot);
            }
            match (effect, ending) {
                (Effect::PowerOff, _) => return Ok(Some(End::PowerOff)),
                (Effect::Shutdown, _) => return Ok(Some(End::Shutdown)),
                (Effect::None, Some(end)) => return Ok(Some(end)),
                (Effect::None, None) => {}
            }
        }
    }

    /// The result of a run that came to its `end`.
    pub fn finish(self, args: &RunArgs, end: End) -> Result<Finished> {
        let Running { vm, mut world, stepper, mut counters, explain, stats, mut timers, mut wall, .. } = self;
        let memory = vm.memory;
        wall.charge(self.tail);
        world.counts.instructions = counters.instructions()?;
        let ending = Instant::now();
        world.machine.flush_outputs()?;
        let World { seed, trace, counts, clock, machine, .. } = world;
        let status = machine.status();
        let verdict = match end {
            End::PowerOff if status == Some(0) => Verdict::Success,
            End::PowerOff => Verdict::Failed,
            End::Timeout => Verdict::Timeout,
            End::StuckIdle => Verdict::StuckIdle,
            End::IdleTimeout => Verdict::IdleTimeout,
            End::Shutdown => Verdict::KernelPanic,
        };
        let exits = trace.exits();
        let (trace, trace_without_stops) = trace.finish()?;
        let memory_hash = if args.end_hashes { Some(snapshot::memory_hash(&memory)?) } else { None };
        if let Some(path) = &args.memory_dump {
            dump_memory(&memory, path)?;
        }
        wall.end = ending.elapsed();

        let hex = |h: [u8; 32]| Json::str(blake3::Hash::from(h).to_hex().as_str());
        let path = |p: &Path| Json::str(p.display().to_string());
        let (initramfs, after, resumed_from) = match &args.start {
            Start::Boot { initramfs, after, .. } => (Some(initramfs), after.as_ref(), None),
            Start::Resume { snapshot } => (None, None, Some(snapshot)),
        };
        // Where an output went (`unset` without a file), how much of it the run
        // had written before this process (a resume's start) and since.
        let written = machine.output_bytes();
        let output = |file: Option<&Path>, unset: Json, i: usize| {
            Json::Obj(vec![
                ("path", file.map_or(unset, path)),
                ("from", Json::Num(self.outputs_from[i])),
                ("bytes", Json::Num(written[i] - self.outputs_from[i])),
            ])
        };
        let s = &stepper.stats;
        let per_stop = |n: u64| Json::Num(n.checked_div(stats.stops).unwrap_or(0));
        let report = Json::Obj(vec![
            ("verdict", Json::str(verdict.name())),
            ("exit_code", Json::Num(verdict.exit_code().into())),
            ("status", Json::opt(status, status_json)),
            (
                "run",
                Json::Obj(vec![
                    ("seed", Json::Num(seed)),
                    ("timer_slack_ns", Json::Num(machine.timer_slack())),
                    ("command", Json::opt(machine.command(), Command::to_json)),
                    ("max_virtual_time_ns", Json::opt(args.max_virtual_time, Json::Num)),
                    ("max_idle_time_ns", Json::Num(args.max_idle_time)),
                    ("kernel", path(&args.kernel)),
                    ("initramfs", Json::opt(initramfs, |p| path(p))),
                    ("disk", Json::opt(args.disk.as_deref(), path)),
                    ("resumed_from", Json::opt(resumed_from, |p| path(p))),
                    ("after_cut", Json::opt(after, Cut::to_json)),
                ]),
            ),
            ("trace", hex(trace)),
            ("trace_without_stops", hex(trace_without_stops)),
            ("exits", Json::Num(exits)),
            ("host_exits", Json::Num(self.host_exits)),
            ("branches", Json::Num(counts.branches)),
            ("instructions", Json::Num(counts.instructions)),
            ("vtime_ns", Json::Num(clock.now(counts.branches))),
            ("skipped_ns", Json::Num(clock.skipped())),
            ("memory", Json::opt(memory_hash, hex)),
            (
                "disk",
                Json::opt(machine.block.as_ref(), |b| {
                    let (flushed, unflushed) = b.disk.written();
                    Json::Obj(vec![
                        ("hash", if args.end_hashes { hex(*b.disk.overlay_hash().as_bytes()) } else { Json::Null }),
                        ("flushed", Json::Num(flushed as u64)),
                        ("unflushed", Json::Num(unflushed as u64)),
                    ])
                }),
            ),
            ("console", output(args.console.as_deref(), Json::Null, 0)),
            ("stdout", output(args.stdout.as_deref(), Json::str("stdout"), 1)),
            ("stderr", output(args.stderr.as_deref(), Json::str("stderr"), 2)),
            ("snapshots", Json::Arr(self.saved.into_iter().map(|(_, told)| told).collect())),
            ("faults", Json::Arr(stats.faults.iter().map(Injected::to_json).collect())),
            (
                "net",
                Json::Obj(vec![
                    ("nodes", Json::Num(machine.net.nodes().into())),
                    ("frames", Json::Num(self.frames.asked)),
                    ("lost", Json::Num(self.frames.lost)),
                ]),
            ),
            ("explain", Json::opt(explain, Explain::report)),
            (
                "stops",
                Json::Obj(vec![
                    ("count", Json::Num(stats.stops)),
                    ("probes", Json::Num(stats.probes)),
                    ("stalls", Json::Num(stats.count(Fault::Stall))),
                    ("pauses", Json::Num(stats.count(Fault::Pause))),
                    ("partitions", Json::Num(stats.count(Fault::Partition))),
                    ("snapshots", Json::Num(stats.snapshots)),
                    ("margin", Json::Num(self.pace.margin())),
                    ("missed", Json::opt(self.missed.as_ref(), Attempt::to_json)),
                    ("landings", Json::Num(stats.landings)),
                    ("skid_max", Json::Num(stats.skids.iter().copied().max().unwrap_or(0))),
                    ("skid_hist", Json::Arr(stats.skid_histogram().into_iter().map(Json::Num).collect())),
                    ("steps", Json::Num(s.steps)),
                    ("steps_per_stop", per_stop(s.steps)),
                    ("leaps", Json::Num(s.leaps)),
                    ("leaps_per_stop", per_stop(s.leaps)),
                    ("us_per_stop", per_stop(wall.stops().as_micros() as u64)),
                    ("rearms", Json::Num(s.rearms)),
                    ("entry_stops", Json::Num(s.entries)),
                    ("tf_scrubbed", Json::Num(s.scrubbed)),
                    ("pushf_fixed", Json::Num(s.pushf)),
                ]),
            ),
            ("timer", timers.report()),
            ("wall", wall.report()),
        ]);
        Ok(Finished { verdict, report })
    }
}
