//! The VM and its single-threaded run loop.
//!
//! The core invariant: guest-visible state changes only at guest-caused exits
//! (port I/O, HLT, an interrupt window opening, MSR accesses) and at exact
//! stops, where the guest's branch count reaches a target from the schedule
//! (a timer's latest expiry, a probe, a stall or a snapshot). When KVM_RUN returns
//! for a host reason (a signal, or a single-step on the way to a stop), the
//! loop re-enters the guest having changed nothing it can see.
//!
//! A run starts from a boot or from a snapshot; either way the loop is the
//! same, and a resumed run continues exactly as the snapshotted one would
//! have.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use kvm_bindings::{
    KVM_CAP_PMU_CAPABILITY, KVM_EXIT_INTERNAL_ERROR, KVM_PMU_CAP_DISABLE, KVMIO, kvm_enable_cap, kvm_interrupt,
};
use kvm_ioctls::{Cap, Kvm, SyncReg, VcpuExit, VcpuFd, VmFd};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::ioctl::ioctl_with_ref;
use vmm_sys_util::ioctl_iow_nr;

use crate::block::{self, Disk, VirtioBlk};
use crate::boot::{self, RNG_SEED_LEN};
use crate::codec::{Dec, Enc};
use crate::counters::{Counts, GuestCounters};
use crate::cpuid;
use crate::exact::{self, MARGIN, Stepper, translate};
use crate::machine::{self, Effect, Machine};
use crate::msr;
use crate::rng::Rng;
use crate::schedule::{Due, Schedule, StallPlan};
use crate::snapshot::{self, Identity, MsrSet, VcpuState};
use crate::trace::{ExitKind, Record, STOP_PROBE, STOP_STALL, STOP_TIMER, Trace, VISIBLE, regs_array};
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

/// Where a run starts.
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
    /// The stall fault, from here on.
    pub stalls: Option<StallPlan>,
    /// Hash guest memory and the disk overlay at power-off.
    pub end_hashes: bool,
}

/// Guest memory's and the disk overlay's hashes at power-off.
pub struct EndHashes {
    /// `snapshot::memory_hash` of guest RAM.
    pub memory: [u8; 32],
    /// The overlay's, when the run has a disk.
    pub disk: Option<blake3::Hash>,
}

pub struct Summary {
    pub exits: u64,
    /// The trace hash without the invisible stops (probes, snapshots).
    pub trace_without_stops: [u8; 32],
    /// Host-side statistics (exact stops, where the wall time went), as
    /// key=value pairs.
    pub host: String,
    /// Returns from KVM_RUN for host reasons (signals), which change nothing.
    pub host_exits: u64,
    pub trace: [u8; 32],
    pub branches: u64,
    pub instructions: u64,
    pub vtime: u64,
    pub skipped: u64,
    /// How late the event timer may fire (the machine's, from the boot).
    pub timer_slack: u64,
    /// When the run was asked for them.
    pub hashes: Option<EndHashes>,
    /// The disk overlay's flushed and unflushed block counts, when the run
    /// has a disk.
    pub disk_written: Option<(usize, usize)>,
    /// Console bytes the guest had written before this process began.
    pub console_from: u64,
    pub wall: Duration,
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
/// not exist). Must happen before the vCPU is created.
fn disable_vpmu(vm: &VmFd) -> Result<()> {
    let supported = vm.check_extension_raw(KVM_CAP_PMU_CAPABILITY.into());
    if supported & KVM_PMU_CAP_DISABLE as i32 == 0 {
        bail!("KVM cannot disable the vPMU (KVM_CAP_PMU_CAPABILITY is {supported:#x})");
    }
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
        VcpuExit::Shutdown => bail!("the guest shut down (a triple fault: a panic with reboot=t, or a crash)"),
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
    /// The guest reached the target branch count.
    Stop,
}

/// Host-side statistics of exact stops (none of it is guest-visible).
#[derive(Default)]
struct StopStats {
    stops: u64,
    probes: u64,
    stalls: u64,
    snapshots: u64,
    /// Alarm landings: KVM_RUN returned for the alarm's signal.
    landings: u64,
    /// Skid of each landing: branches past the alarm's overflow point.
    skids: Vec<u64>,
}

impl StopStats {
    /// The largest skid, and a histogram: bucket 0 counts skids of 0, bucket
    /// k > 0 skids in [2^(k-1), 2^k).
    fn skid_summary(&self) -> String {
        let mut buckets = [0u64; 16];
        for skid in &self.skids {
            buckets[(u64::BITS - skid.leading_zeros()).min(15) as usize] += 1;
        }
        let hist: Vec<String> = buckets.iter().map(u64::to_string).collect();
        format!("skid_max={} skid_hist={}", self.skids.iter().max().unwrap_or(&0), hist.join(","))
    }
}

/// Where the timer fired, for the host-side statistics.
#[derive(Clone, Copy)]
enum Fired {
    /// At a guest-caused exit at or after its deadline.
    Exit,
    /// At the exact stop at its latest expiry.
    Stop,
    /// The guest was idle, and virtual time skipped to the deadline.
    Idle,
    /// A stall carried virtual time past the deadline.
    Stall,
}

/// When the timer fired relative to its deadline (host-side statistics; none
/// of it is guest-visible).
#[derive(Default)]
struct TimerStats {
    /// Counts by `Fired`.
    places: [u64; 4],
    /// How late it fired, in virtual nanoseconds, each time but when idle
    /// (which is never late).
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

    fn summary(&mut self) -> String {
        self.late.sort_unstable();
        let late = &self.late;
        let us =
            |p: usize| late.get((late.len() * p / 100).min(late.len().saturating_sub(1))).map_or(0, |ns| ns / 1000);
        let [exits, stops, idle, stalls] = self.places;
        format!(
            "timer_fired=exits:{exits},stops:{stops},idle:{idle},stalls:{stalls} timer_late_us=p50:{},p90:{},p99:{},max:{}",
            us(50),
            us(90),
            us(99),
            late.last().map_or(0, |ns| ns / 1000)
        )
    }
}

/// Everything of the VMM's that shapes what the guest does next: what a
/// snapshot saves besides the vCPU and memory.
struct World {
    machine: Machine,
    clock: VirtualClock,
    schedule: Schedule,
    trace: Trace,
    counts: Counts,
    entry_points: [u64; 4],
}

impl World {
    fn encode(&self) -> Vec<u8> {
        let mut e = Enc::default();
        e.u64(self.counts.branches);
        e.u64(self.counts.instructions);
        e.u64(self.clock.skipped());
        self.machine.encode(&mut e);
        self.schedule.encode(&mut e);
        self.trace.encode(&mut e);
        for a in self.entry_points {
            e.u64(a);
        }
        e.0
    }

    fn decode(bytes: &[u8], disk: Option<Disk>) -> Result<Self> {
        let mut d = Dec::new(bytes);
        let counts = Counts { branches: d.u64()?, instructions: d.u64()? };
        let clock = VirtualClock::with_skipped(d.u64()?);
        let machine = Machine::decode(&mut d, disk)?;
        let (schedule, trace) = (Schedule::decode(&mut d)?, Trace::decode(&mut d)?);
        let entry_points = [d.u64()?, d.u64()?, d.u64()?, d.u64()?];
        d.finish()?;
        Ok(World { machine, clock, schedule, trace, counts, entry_points })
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
    msrs: MsrSet,
}

/// `kernel` is the vmlinux image.
fn create_vm(kernel: &[u8], memory: GuestMemoryMmap, disk: Option<block::BaseImage>) -> Result<Vm> {
    let kvm = Kvm::new().context("opening /dev/kvm")?;
    if !kvm.check_extension(Cap::SyncRegs) {
        bail!("KVM lacks KVM_CAP_SYNC_REGS");
    }
    snapshot::check_xsave_size(&kvm)?;
    // KVM_CREATE_VM fails with EINTR when a signal is pending as it registers
    // its MMU notifier (as when the run is being stopped and continued);
    // the guest does not exist yet, so trying again changes nothing.
    let vm = loop {
        match kvm.create_vm() {
            Err(e) if e.errno() == libc::EINTR => continue,
            created => break created.context("KVM_CREATE_VM")?,
        }
    };
    disable_vpmu(&vm)?;
    msr::install(&vm)?;
    vm.set_tss_address(TSS_ADDR).context("KVM_SET_TSS_ADDR")?;
    boot::register_memory(&vm, &memory)?;
    let vcpu = vm.create_vcpu(0).context("KVM_CREATE_VCPU")?;
    let cpuid = cpuid::guest_cpuid(&kvm)?;
    vcpu.set_cpuid2(&cpuid).context("KVM_SET_CPUID2")?;
    let identity = Identity::new(kernel, &cpuid, boot::memory_size(&memory), disk);
    let msrs = MsrSet::new(&kvm)?;
    Ok(Vm { _kvm: kvm, _vm: vm, vcpu, memory, identity, msrs })
}

fn open_disk(path: Option<&Path>, wall: &mut WallTime) -> Result<Option<(Disk, block::BaseImage)>> {
    let started = Instant::now();
    let disk = path.map(Disk::open).transpose()?;
    wall.image = started.elapsed();
    Ok(disk)
}

pub fn run(args: &RunArgs) -> Result<Summary> {
    let mut wall = WallTime::new();
    let kernel = std::fs::read(&args.kernel).with_context(|| format!("reading {}", args.kernel.display()))?;
    let (vm, mut world) = match &args.start {
        Start::Boot { initramfs, seed, append, probe_gap, memory, timer_slack } => {
            let disk = open_disk(args.disk.as_deref(), &mut wall)?;
            let (disk, image) = disk.unzip();
            let vm = create_vm(&kernel, boot::anonymous_memory(*memory)?, image)?;
            let mut rng = Rng::new(*seed);
            let mut rng_seed = [0u8; RNG_SEED_LEN];
            rng.fill(&mut rng_seed);
            let line = cmdline(append, disk.is_some());
            let entry = boot::load(&vm.memory, &kernel, initramfs, &line, rng_seed)?;
            boot::setup_vcpu(&vm.vcpu, entry)?;
            let mut world = World {
                machine: Machine::new(disk.map(VirtioBlk::new), *timer_slack),
                clock: VirtualClock::default(),
                schedule: Schedule::new(rng, *probe_gap, args.stalls),
                trace: Trace::new(),
                counts: Counts { branches: 0, instructions: 0 },
                entry_points: exact::entry_points(&kernel)?,
            };
            world.schedule.add_snapshots(&args.snapshot_at, 0)?;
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
            let mut world = World::decode(&loaded.vmm, disk)?;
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
            if let Some(plan) = args.stalls {
                world.schedule.replace_stalls(plan, world.counts.branches);
            }
            world.schedule.add_snapshots(&args.snapshot_at, world.counts.branches)?;
            eprintln!(
                "seedvm-resume: branch {} from {} in {} ms",
                world.counts.branches,
                snapshot.display(),
                wall.started().elapsed().as_millis()
            );
            (vm, world)
        }
    };
    if let Some(path) = &args.log {
        world.trace.log_to(path)?;
    }
    run_loop(vm, world, args, wall)
}

fn run_loop(vm: Vm, mut world: World, args: &RunArgs, mut wall: WallTime) -> Result<Summary> {
    // Pinned only now: loading a snapshot hashes its memory on several cores.
    pin_to_cpu(args.cpu)?;
    let Vm { vcpu, memory, identity, msrs, .. } = vm;
    let mut vcpu = vcpu;
    // The special registers are synced only while stepping, which is the
    // only time they are needed (exact.rs decodes and scrubs through them).
    vcpu.set_sync_valid_reg(SyncReg::Register);
    exact::route_kicks(&vcpu)?;
    let mut regs = vcpu.get_regs().context("KVM_GET_REGS")?;
    let mut sregs = vcpu.get_sregs().context("KVM_GET_SREGS")?;

    let console_from = world.machine.console_bytes();
    let mut stepper = Stepper::new(world.entry_points);
    let mut counters = GuestCounters::open(world.counts)?;
    let mut stats = StopStats::default();
    let mut timers = TimerStats::default();
    let mut host_exits = 0u64;
    // What the host time since the guest last left KVM_RUN goes to.
    let mut tail = Phase::Host;
    wall.startup_done();

    loop {
        let World { machine, clock, schedule, trace, counts, .. } = &mut world;
        // The next stop, and how to get there: freely with the alarm armed, or
        // single-stepping once it is within MARGIN. The timer's stop is at its
        // latest expiry; a guest exit at or after its deadline fires it before.
        let timer_target = machine.latest_timer_expiry().map(|d| clock.branch_target(d));
        let target = schedule.next(timer_target);
        if let Some(t) = target
            && t <= counts.branches
        {
            bail!("the next stop, at branch {t}, is not ahead of the guest (at {})", counts.branches);
        }
        let stepping = target.is_some_and(|t| t - counts.branches <= MARGIN);
        if stepping {
            tail = Phase::Stop;
            counters.disarm()?;
            if !stepper.active() {
                stepper.start(&vcpu, &regs)?;
                sregs = vcpu.get_sregs().context("KVM_GET_SREGS")?;
                vcpu.set_sync_valid_reg(SyncReg::SystemRegister);
            }
            stepper.before_step(&vcpu, &memory, &regs, &sregs)?;
        } else {
            if stepper.active() {
                stepper.stop(&vcpu)?;
                vcpu.clear_sync_valid_reg(SyncReg::SystemRegister);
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
                // An event the guest armed for no later than now is due now.
                timers.note(Fired::Exit, machine.advance(now), now);
                Exit::Guest(handled)
            }
        };
        let synced = vcpu.sync_regs();
        regs = synced.regs;
        if stepping {
            sregs = synced.sregs;
        }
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
                regs = stepper.after_debug_exit(&vcpu, &memory, dr6, &regs, &sregs)?;
                if target == Some(counts.branches) {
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
        let main = match event {
            Event::Guest(access, effect) => Some((access, effect)),
            Event::WindowOpen => {
                timers.note(Fired::Exit, machine.advance(now), now);
                Some((Access::bare(ExitKind::IrqWindowOpen), Effect::None))
            }
            Event::Stop => {
                let at = counts.branches;
                let mut reasons = 0;
                // Only the timer's own stop and a stall may fire the timer: a
                // probe or snapshot stop between its deadline and its latest
                // expiry must leave it be, or the stop would be visible.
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
                            stats.stalls += 1;
                            clock.stall(ns);
                            stalled += ns;
                            let after = clock.now(at);
                            timers.note(Fired::Stall, machine.advance(after), after);
                        }
                        Due::Snapshot => snapshot_here = true,
                    }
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
                    (machine.pic.has_request() && ready).then(|| (Access::bare(ExitKind::IrqWindowOpen), Effect::None))
                }
            }
        };

        let mut effect = Effect::None;
        if let Some((Access { kind, addr, size, mut data }, main_effect)) = main {
            effect = main_effect;
            if kind == ExitKind::Hlt && !machine.pic.has_request() {
                // Idle: nothing to deliver, so jump to the next event.
                if regs.rflags & RFLAGS_IF == 0 {
                    bail!("the guest halted with interrupts disabled at rip {:#x} (exit #{})", regs.rip, trace.exits());
                }
                let deadline = machine.next_deadline().ok_or_else(|| {
                    anyhow!("the guest is idle with no timer armed at rip {:#x} (exit #{})", regs.rip, trace.exits())
                })?;
                data = clock.skip_to(counts.branches, deadline);
                let after = clock.now(counts.branches);
                timers.note(Fired::Idle, machine.advance(after), after);
            }
            let injected = if machine.pic.has_request() && ready {
                let vector = machine.pic.acknowledge();
                inject(&vcpu, vector)?;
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
            let at = counts.branches;
            let overlay = world.machine.block.as_ref().map(|b| {
                let mut e = Enc::default();
                b.disk.encode_overlay(&mut e);
                e.0
            });
            let saved = snapshot::save(
                &dir.join(at.to_string()),
                &identity,
                &VcpuState::capture(&vcpu, &msrs)?,
                &world.encode(),
                &memory,
                overlay.as_deref(),
            )?;
            eprintln!(
                "seedvm-snapshot: branch {} to {} in {} ms ({} bytes of state), {} ms after start",
                world.counts.branches,
                saved.dir.display(),
                saved.millis,
                saved.state_bytes,
                wall.started().elapsed().as_millis()
            );
            wall.charge(Phase::Snapshot);
        }
        if effect == Effect::PowerOff {
            break;
        }
    }

    wall.charge(tail);
    world.counts.instructions = counters.instructions()?;
    let ending = Instant::now();
    let World { trace, counts, clock, machine, .. } = world;
    let timer_slack = machine.timer_slack();
    let disk_written = machine.block.as_ref().map(|b| b.disk.written());
    let exits = trace.exits();
    let (trace, trace_without_stops) = trace.finish()?;
    let hashes = if args.end_hashes {
        Some(EndHashes {
            memory: snapshot::memory_hash(&memory)?,
            disk: machine.block.as_ref().map(|b| b.disk.overlay_hash()),
        })
    } else {
        None
    };
    if let Some(path) = &args.memory_dump {
        dump_memory(&memory, path)?;
    }
    wall.end = ending.elapsed();
    let s = &stepper.stats;
    let host = format!(
        "stops={} probes={} stalls={} snapshots={} landings={} {} steps={} steps_per_stop={} us_per_stop={} rearms={} \
         entry_stops={} tf_scrubbed={} pushf_fixed={} {} {}",
        stats.stops,
        stats.probes,
        stats.stalls,
        stats.snapshots,
        stats.landings,
        stats.skid_summary(),
        s.steps,
        s.steps.checked_div(stats.stops).unwrap_or(0),
        (wall.stops().as_micros() as u64).checked_div(stats.stops).unwrap_or(0),
        s.rearms,
        s.entries,
        s.scrubbed,
        s.pushf,
        timers.summary(),
        wall.summary()
    );
    Ok(Summary {
        exits,
        host_exits,
        trace,
        trace_without_stops,
        branches: counts.branches,
        instructions: counts.instructions,
        vtime: clock.now(counts.branches),
        skipped: clock.skipped(),
        timer_slack,
        hashes,
        disk_written,
        console_from,
        host,
        wall: wall.started().elapsed(),
    })
}
