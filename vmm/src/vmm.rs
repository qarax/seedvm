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

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_CAP_PMU_CAPABILITY, KVM_EXIT_INTERNAL_ERROR, KVM_PMU_CAP_DISABLE, KVMIO, kvm_enable_cap, kvm_interrupt,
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
use crate::exact::{self, MARGIN, Stepper, translate};
use crate::explain::Explain;
use crate::introspect::{self, Held, View};
use crate::machine::{self, Effect, Machine};
use crate::msr;
use crate::pause::{self, Pause};
use crate::powercut::Cut;
use crate::report::Json;
use crate::rng::Rng;
use crate::run::Command;
use crate::schedule::{Due, Fault, FaultPlan, Schedule};
use crate::snapshot::{self, Identity, VcpuState};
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

/// Why the run loop ended.
#[derive(Clone, Copy, Debug)]
enum End {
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
    fault: Fault,
    branch: u64,
    /// The instructions from there to where a pause landed.
    steps: u64,
    /// Virtual time as it came.
    vtime: u64,
    ns: u64,
    /// The thread a pause holds, once it does.
    held: Option<Held>,
}

impl Injected {
    fn to_json(&self) -> Json {
        let mut fields = vec![
            ("fault", Json::str(self.fault.name())),
            ("branch", Json::Num(self.branch)),
            ("vtime_ns", Json::Num(self.vtime)),
            ("ns", Json::Num(self.ns)),
        ];
        if self.fault == Fault::Pause {
            fields.push(("steps", Json::Num(self.steps)));
            fields.push(("held", Json::opt(self.held.as_ref(), Held::to_json)));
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
        self.faults.iter().filter(|f| f.fault == fault).count() as u64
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
    fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(self.seed);
        e.u64(self.counts.branches);
        e.u64(self.counts.instructions);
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
        let counts = Counts { branches: d.u64()?, instructions: d.u64()? };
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
fn create_vm(kernel: &[u8], memory: GuestMemoryMmap, disk: Option<block::BaseImage>) -> Result<Vm> {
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
    let cpuid = cpuid::guest_cpuid();
    vcpu.set_cpuid2(&cpuid).context("KVM_SET_CPUID2")?;
    let identity = Identity::new(kernel, &cpuid, boot::memory_size(&memory), disk);
    Ok(Vm { _kvm: kvm, _vm: vm, vcpu, memory, identity })
}

fn open_disk(path: Option<&Path>, wall: &mut WallTime) -> Result<Option<(Disk, block::BaseImage)>> {
    let started = Instant::now();
    let disk = path.map(Disk::open).transpose()?;
    wall.image = started.elapsed();
    Ok(disk)
}

pub fn run(args: &RunArgs) -> Result<Finished> {
    let mut wall = WallTime::new();
    let kernel = std::fs::read(&args.kernel).with_context(|| format!("reading {}", args.kernel.display()))?;
    let file = |path: &PathBuf| -> Result<Box<dyn Write>> {
        Ok(Box::new(std::io::BufWriter::new(
            File::create(path).with_context(|| format!("creating {}", path.display()))?,
        )))
    };
    let outputs = machine::Outputs {
        console: args.console.as_ref().map_or_else(|| Ok(Box::new(std::io::sink()) as Box<dyn Write>), file)?,
        stdout: args.stdout.as_ref().map_or_else(|| Ok(Box::new(std::io::stdout()) as Box<dyn Write>), file)?,
        stderr: args.stderr.as_ref().map_or_else(|| Ok(Box::new(std::io::stderr()) as Box<dyn Write>), file)?,
    };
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
            let vm = create_vm(&kernel, boot::anonymous_memory(*memory)?, image)?;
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
            let vm = create_vm(&kernel, loaded.memory, image)?;
            loaded.identity.check(&vm.identity)?;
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
    if let Some(at) = args.explain
        && at <= from
    {
        bail!("--explain {at} is not after branch {from}, where the run starts");
    }
    world.schedule.add_snapshots(&args.snapshot_at, from)?;
    if let Some(path) = &args.log {
        world.trace.log_to(path)?;
    }
    run_loop(vm, world, introspect::Kernel::new(&kernel)?, args, wall)
}

/// The guest's kernel as the VMM reads it (introspect.rs), as it runs now.
fn look<'a>(kernel: &introspect::Kernel, vcpu: &VcpuFd, memory: &'a GuestMemoryMmap) -> Result<Option<View<'a>>> {
    Ok(kernel.view(memory, vcpu.get_sregs().context("KVM_GET_SREGS")?.cr3))
}

fn run_loop(
    vm: Vm,
    mut world: World,
    kernel: introspect::Kernel,
    args: &RunArgs,
    mut wall: WallTime,
) -> Result<Finished> {
    // Pinned only now: loading a snapshot hashes its memory on several cores.
    pin_to_cpu(args.cpu)?;
    let Vm { vcpu, memory, identity, .. } = vm;
    let mut vcpu = vcpu;
    // The general registers come back with every return from KVM_RUN; the
    // special ones the stepper reads when it needs them (exact.rs).
    vcpu.set_sync_valid_reg(SyncReg::Register);
    exact::route_kicks(&vcpu)?;
    let mut regs = vcpu.get_regs().context("KVM_GET_REGS")?;

    let outputs_from = world.machine.output_bytes();
    let mut stepper = Stepper::new(world.entry_points);
    let mut counters = GuestCounters::open(world.counts, args.cpu)?;
    let mut stats = StopStats::default();
    let mut timers = TimerStats::default();
    let mut host_exits = 0u64;
    let mut saved = Vec::new();
    let mut explain = args.explain.map(Explain::new);
    // An interrupt was injected, and comes before the instruction at RIP.
    let mut injecting = false;
    // What the host time since the guest last left KVM_RUN goes to.
    let mut tail = Phase::Host;
    wall.startup_done();

    let end = loop {
        let World { machine, clock, schedule, trace, counts, idle, .. } = &mut world;
        // The time limit, as a stop like the others; a stall can carry virtual
        // time past it, and then the run ends at once.
        let limit_target = match args.max_virtual_time {
            Some(limit) if clock.now(counts.branches) >= limit => break End::Timeout,
            limit => limit.map(|l| clock.branch_target(l)),
        };
        // The next stop, and how to get there: freely with the alarm armed, or
        // single-stepping once it is within MARGIN. The timer's stop is at its
        // latest expiry; a guest exit may fire it before (timer.rs).
        let timer_target = machine.latest_timer_expiry().map(|d| clock.branch_target(d));
        // To explain a pause, every step around it is watched; where that
        // begins is a stop that does nothing.
        let watch_from = explain.as_ref().and_then(Explain::steps_from);
        let watching = watch_from.is_some_and(|from| from <= counts.branches);
        let watch_target = watch_from.filter(|_| !watching);
        let target = [schedule.next(timer_target), limit_target, watch_target].into_iter().flatten().min();
        if let Some(t) = target
            && t <= counts.branches
        {
            bail!("the next stop, at branch {t}, is not ahead of the guest (at {})", counts.branches);
        }
        let stepping = watching || machine.pause.coming() || target.is_some_and(|t| t - counts.branches <= MARGIN);
        if stepping {
            tail = Phase::Stop;
            counters.disarm()?;
            if !stepper.active() {
                stepper.start(&vcpu, &regs)?;
            }
            let user = stepper.before_step(&vcpu, &memory, &regs)?;
            if watching && let Some(explain) = &mut explain {
                explain.step(counts.branches);
                if !injecting
                    && let Some(user) = user
                    && let Some(view) = kernel.view(&memory, user.cr3)
                {
                    explain.observe(&view, &regs, &user);
                }
            }
        } else {
            if stepper.active() {
                stepper.stop(&vcpu)?;
            }
            match target {
                Some(t) => counters.arm(t - MARGIN, counts.branches)?,
                None => counters.disarm()?,
            }
        }
        vcpu.get_kvm_run().request_interrupt_window = u8::from(!stepping && machine.pic.has_request());

        wall.charge(tail);
        let result = vcpu.run();
        wall.charge(if stepping { Phase::Stop } else { Phase::Guest });
        tail = if stepping { Phase::Stop } else { Phase::Host };
        counts.branches = counters.branches()?;
        let now = clock.now(counts.branches);
        let exit = match result {
            Ok(VcpuExit::Intr) => Exit::Host,
            Err(e) if e.errno() == libc::EINTR => Exit::Host,
            Err(e) => return Err(e).with_context(|| format!("KVM_RUN after exit #{}", trace.exits())),
            Ok(VcpuExit::Debug(debug)) => Exit::Debug(debug.dr6),
            Ok(exit) => {
                timers.note(Fired::Exit, machine.advance(now), now);
                let handled = handle_exit(exit, machine, &memory, now);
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
                        if let Some(pause) = stats.faults.iter_mut().rev().find(|f| f.fault == Fault::Pause) {
                            pause.held = look(&kernel, &vcpu, &memory)?.and_then(|view| view.interrupted());
                            if let Some(explain) = &mut explain {
                                explain.held(pause.branch, pause.held.as_ref().map(|held| held.task));
                            }
                        }
                    }
                    Ok((Access { kind: ExitKind::IoOut, addr, .. }, _)) if *addr == u64::from(pause::OVER) => {
                        if let Some(explain) = &mut explain
                            && let Some(task) = look(&kernel, &vcpu, &memory)?.and_then(|view| view.current())
                        {
                            explain.over(task);
                        }
                    }
                    _ => {}
                }
                if let Some(log) = machine.disk_log().filter(|log| log.waiting()) {
                    log.stamp(look(&kernel, &vcpu, &memory)?.as_ref(), counts.branches, now)?;
                }
                // An event the guest armed for no later than now may be due now.
                timers.note(Fired::Exit, machine.advance(now), now);
                Exit::Guest(handled)
            }
        };
        regs = vcpu.sync_regs().regs;
        let seq = trace.exits();

        if let Some(t) = target {
            // Running freely, the guest must stop short of the target; stepping,
            // it may reach it but never pass it.
            if counts.branches > t || (!stepping && counts.branches >= t) {
                bail!(
                    "missed the stop at branch {t}: the guest is at branch {} (alarm at {:?}, margin {MARGIN}, {}), rip {:#x}\n\
                     last debug exits: {}",
                    counts.branches,
                    counters.armed(),
                    if stepping { "stepping" } else { "running freely" },
                    regs.rip,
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
        injecting &= matches!(exit, Exit::Host);
        let event = match exit {
            Exit::Host => {
                host_exits += 1;
                exact::drain_kicks();
                continue;
            }
            Exit::Debug(dr6) => {
                if !stepping {
                    bail!("debug exit (dr6 {dr6:#x}) while not stepping, at rip {:#x}", regs.rip);
                }
                regs = stepper.after_debug_exit(&vcpu, &memory, dr6, &regs)?;
                let landed = machine.pause.step(introspect::in_user(regs.rip));
                if landed || target == Some(counts.branches) {
                    Event::Stop
                } else if machine.pic.has_request() && ready {
                    Event::WindowOpen
                } else {
                    continue;
                }
            }
            Exit::Guest(handled) => {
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
                        Ok(s) => stack_words(&memory, s.cr3, regs.rsp),
                        Err(e) => format!("unknown (KVM_GET_SREGS: {e})"),
                    };
                    format!("at exit #{seq}, rip {:#x}, virtual time {now} ns{detail}\nstack: {stack}", regs.rip)
                })?;
                if !stepping {
                    tail = Phase::Exit(access.class());
                }
                Event::Guest(access, effect)
            }
        };

        let mut snapshot_here = false;
        let mut ending = None;
        let main = match event {
            Event::Guest(access, effect) => Some((access, effect)),
            Event::WindowOpen => Some(window_open(machine, &mut timers, now)),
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
                            let fault = Fault::Stall;
                            stats.faults.push(Injected { fault, branch: at, steps: 0, vtime: now, ns, held: None });
                        }
                        Due::Pause { ns, steps } => {
                            let ns = u32::try_from(ns).context("a pause longer than 32 bits hold")?;
                            machine.pause = Pause::new(at, steps, ns, introspect::in_user(regs.rip));
                        }
                        Due::Snapshot => snapshot_here = true,
                    }
                }
                if let Some(pause::Coming { branch, steps, ns, .. }) = machine.land_pause() {
                    reasons |= STOP_PAUSE;
                    let (fault, ns) = (Fault::Pause, ns.into());
                    stats.faults.push(Injected { fault, branch, steps, vtime: now, ns, held: None });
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
                            regs: regs_array(&regs),
                            branches: counts.branches,
                            vtime: now,
                            instructions: counts.instructions,
                        })?;
                    }
                    (machine.pic.has_request() && ready).then(|| window_open(machine, &mut timers, now))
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
                match machine.next_deadline().filter(|_| regs.rflags & RFLAGS_IF != 0) {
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
                inject(&vcpu, vector)?;
                injecting = true;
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
                regs: regs_array(&regs),
                branches: counts.branches,
                vtime: now,
                instructions: counts.instructions,
            })?;
        }
        if snapshot_here && let Some(dir) = &args.snapshots {
            wall.charge(tail);
            stats.snapshots += 1;
            counts.instructions = counters.instructions()?;
            idle.ran |= counters.programs_ran()?;
            let at = counts.branches;
            let overlay = world.machine.block.as_ref().map(|b| {
                let mut e = Enc::default();
                b.disk.encode_overlay(&mut e);
                e.0
            });
            let snapshot = snapshot::save(
                &dir.join(at.to_string()),
                &identity,
                &VcpuState::capture(&vcpu)?,
                &world.encode(),
                &memory,
                overlay.as_deref(),
            )?;
            saved.push(Json::Obj(vec![
                ("path", Json::str(snapshot.dir.display().to_string())),
                ("branch", Json::Num(world.counts.branches)),
                ("ms", Json::Num(snapshot.millis as u64)),
                ("state_bytes", Json::Num(snapshot.state_bytes as u64)),
                ("at_ms", Json::Num(wall.started().elapsed().as_millis() as u64)),
            ]));
            wall.charge(Phase::Snapshot);
        }
        match (effect, ending) {
            (Effect::PowerOff, _) => break End::PowerOff,
            (Effect::Shutdown, _) => break End::Shutdown,
            (Effect::None, Some(end)) => break end,
            (Effect::None, None) => {}
        }
    };

    wall.charge(tail);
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
            ("from", Json::Num(outputs_from[i])),
            ("bytes", Json::Num(written[i] - outputs_from[i])),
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
        ("host_exits", Json::Num(host_exits)),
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
        ("snapshots", Json::Arr(saved)),
        ("faults", Json::Arr(stats.faults.iter().map(Injected::to_json).collect())),
        ("explain", Json::opt(explain, Explain::report)),
        (
            "stops",
            Json::Obj(vec![
                ("count", Json::Num(stats.stops)),
                ("probes", Json::Num(stats.probes)),
                ("stalls", Json::Num(stats.count(Fault::Stall))),
                ("pauses", Json::Num(stats.count(Fault::Pause))),
                ("snapshots", Json::Num(stats.snapshots)),
                ("landings", Json::Num(stats.landings)),
                ("skid_max", Json::Num(stats.skids.iter().copied().max().unwrap_or(0))),
                ("skid_hist", Json::Arr(stats.skid_histogram().into_iter().map(Json::Num).collect())),
                ("steps", Json::Num(s.steps)),
                ("steps_per_stop", per_stop(s.steps)),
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
