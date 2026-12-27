//! The guest's retired conditional branches, which drive virtual time,
//! counted by the host PMU in guest mode only (guest ring 0 and ring 3,
//! nothing of the host). Retired instructions are counted the same way, for
//! comparison only: they drive nothing and are in no snapshot, since the CPU
//! may miscount them. (Broadwell does, by a few in 2e9 and differently each
//! time: Intel's erratum BDF46 on the Xeon E5 v4, which has no fix. Its
//! conditional branches have no such erratum.) Those of guest ring 3 are
//! counted apart, only to tell whether any program ran (vmm.rs, the idle
//! limit).
//!
//! The branch event is also the alarm that makes exact stops possible (see
//! exact.rs): it samples, its overflow sends SIGIO to the vCPU thread, and
//! arming it only changes its period. It must be one event: two events on
//! the same branch event, on different hardware counters, were seen to
//! disagree by a branch at fixed points of guest user code (on the
//! i7-8750H, while the guest ran freely, never while it was single-stepped),
//! and an alarm on a second event then fired early.
//!
//! All are perf events on the calling thread, which must be the vCPU thread.
//! Counting all of guest ring 0 needs perf_event_paranoid <= 1 or CAP_PERFMON.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;

use anyhow::{Context, Result, bail};

const PERF_TYPE_HARDWARE: u32 = 0;
const PERF_COUNT_HW_INSTRUCTIONS: u64 = 1;

/// A kind of Intel core seedvm counts on, and how its PMU names the guest's
/// retired conditional branches: BR_INST_RETIRED.CONDITIONAL (COND in later
/// lists), as the event select with the unit mask above it (perf list:
/// cpu/event=0xc4,umask=.../). The kernel's perf driver adds the USR, OS and
/// EN bits itself, from the exclude_* flags.
#[derive(Debug, PartialEq, Eq)]
pub struct Core {
    pub name: &'static str,
    branch_event: u64,
}

const BROADWELL: Core = Core { name: "Broadwell", branch_event: 0x01c4 };
const SKYLAKE: Core = Core { name: "Skylake", branch_event: 0x01c4 };
const SUNNY_COVE_ON: Core = Core { name: "Sunny Cove or later", branch_event: 0x11c4 };
const GRACEMONT_ON: Core = Core { name: "Gracemont or later", branch_event: 0x7ec4 };
const COUGAR_COVE: Core = Core { name: "Cougar Cove", branch_event: 0x07c4 };
const DARKMONT: Core = Core { name: "Darkmont", branch_event: 0x07c4 };

/// The kinds of core a model has.
#[derive(Debug, PartialEq, Eq)]
pub enum Cores {
    One(&'static Core),
    /// Performance and efficient cores, each kind counted on a PMU of its
    /// own with an event of its own.
    Hybrid {
        p: &'static Core,
        e: &'static Core,
    },
}

/// This host's processor, as CPUID leaves 0 and 1 name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Processor {
    pub vendor: String,
    pub family: u32,
    pub model: u32,
}

impl Processor {
    pub fn this() -> Self {
        let (leaf0, eax) = (std::arch::x86_64::__cpuid(0), std::arch::x86_64::__cpuid(1).eax);
        let vendor: Vec<u8> = [leaf0.ebx, leaf0.edx, leaf0.ecx].iter().flat_map(|r| r.to_le_bytes()).collect();
        Processor::from_cpuid(&String::from_utf8_lossy(&vendor), eax)
    }

    /// The family and model in leaf 1's EAX, the extended family and model
    /// folded in as the vendors define.
    fn from_cpuid(vendor: &str, eax: u32) -> Self {
        let base_family = (eax >> 8) & 0xf;
        let family = if base_family == 0xf { base_family + ((eax >> 20) & 0xff) } else { base_family };
        let base_model = (eax >> 4) & 0xf;
        let model =
            if base_family == 6 || base_family == 0xf { base_model | ((eax >> 16) & 0xf) << 4 } else { base_model };
        Processor { vendor: vendor.to_string(), family, model }
    }

    /// Its kinds of core, if seedvm counts on them, from Intel's event lists
    /// (github.com/intel/perfmon: mapfile.csv, then each model's core
    /// events).
    pub fn cores(&self) -> Option<Cores> {
        if self.vendor != "GenuineIntel" || self.family != 6 {
            return None;
        }
        match self.model {
            // Broadwell; Broadwell-EP and -EX (Xeon E5 and E7 v4) and
            // Broadwell-DE (Xeon D-1500).
            0x3d | 0x47 | 0x4f | 0x56 => Some(Cores::One(&BROADWELL)),
            // Skylake, Kaby Lake, Coffee Lake and Comet Lake; Skylake-SP,
            // Cascade Lake and Cooper Lake.
            0x4e | 0x5e | 0x8e | 0x9e | 0xa5 | 0xa6 | 0x55 => Some(Cores::One(&SKYLAKE)),
            // Ice Lake, Tiger Lake and Rocket Lake; Ice Lake-SP, Sapphire
            // Rapids, Emerald Rapids and Granite Rapids.
            0x7d | 0x7e | 0x8c | 0x8d | 0xa7 | 0x6a | 0x6c | 0x8f | 0xcf | 0xad | 0xae => {
                Some(Cores::One(&SUNNY_COVE_ON))
            }
            // Alder Lake, Raptor Lake, Meteor Lake, Lunar Lake and Arrow Lake.
            0x97 | 0x9a | 0xb7 | 0xba | 0xbf | 0xaa | 0xac | 0xb5 | 0xbd | 0xc5 | 0xc6 => {
                Some(Cores::Hybrid { p: &SUNNY_COVE_ON, e: &GRACEMONT_ON })
            }
            // Panther Lake's cores (Intel's list gives 0xd5 and 0xe5 the same).
            0xcc | 0xd5 | 0xe5 => Some(Cores::Hybrid { p: &COUGAR_COVE, e: &DARKMONT }),
            _ => None,
        }
    }
}

impl fmt::Display for Processor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} family {} model {:#x}", self.vendor, self.family, self.model)
    }
}

/// Where the kernel lists its PMUs, each a directory with its perf type.
const PMU_DEVICES: &str = "/sys/bus/event_source/devices";

/// A core PMU: its directory's name under PMU_DEVICES, and perf's type for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pmu {
    pub name: &'static str,
    type_: u32,
}

impl Pmu {
    /// A generic hardware event (PERF_COUNT_HW_*) on this PMU: perf's
    /// extended type in the config's top half, which picks one PMU of a
    /// hybrid CPU (for "cpu" it is PERF_TYPE_RAW, which perf assumes anyway).
    fn hardware(&self, event: u64) -> u64 {
        u64::from(self.type_) << 32 | event
    }
}

/// Performance or efficient core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    P,
    E,
}

#[derive(Debug, PartialEq, Eq)]
struct HybridPmu {
    kind: Kind,
    pmu: Pmu,
    cpus: Vec<usize>,
}

/// The kernel's core PMUs: "cpu" where the CPU has one kind of core, and on
/// a hybrid CPU "cpu_core" and "cpu_atom", each counting on its own CPUs.
#[derive(Debug, PartialEq, Eq)]
enum CorePmus {
    One(Pmu),
    Hybrid(Vec<HybridPmu>),
}

fn read_pmu(root: &Path, name: &'static str) -> Result<Option<Pmu>> {
    let path = root.join(name).join("type");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let type_ = text.trim().parse().with_context(|| format!("{}: not a PMU type", path.display()))?;
            Ok(Some(Pmu { name, type_ }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// A CPU list as sysfs writes one: "0-3,8,10-11".
fn parse_cpus(text: &str) -> Option<Vec<usize>> {
    let mut cpus = Vec::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        cpus.extend(first.parse::<usize>().ok()?..=last.parse().ok()?);
    }
    Some(cpus)
}

fn core_pmus(root: &Path) -> Result<CorePmus> {
    if let Some(cpu) = read_pmu(root, "cpu")? {
        return Ok(CorePmus::One(cpu));
    }
    let mut hybrid = Vec::new();
    for (name, kind) in [("cpu_core", Kind::P), ("cpu_atom", Kind::E)] {
        if let Some(pmu) = read_pmu(root, name)? {
            let path = root.join(name).join("cpus");
            let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let cpus = parse_cpus(&text).with_context(|| format!("{}: not a CPU list", path.display()))?;
            hybrid.push(HybridPmu { kind, pmu, cpus });
        }
    }
    if hybrid.is_empty() {
        bail!("this machine has no CPU performance counters the kernel can use (no core PMU in {})", root.display());
    }
    Ok(CorePmus::Hybrid(hybrid))
}

/// How the guest's branches are counted on one CPU: on which core PMU, as
/// which kind of core (on a hybrid CPU).
#[derive(Debug, PartialEq, Eq)]
pub struct Counting {
    pub pmu: Pmu,
    pub core: &'static Core,
    pub kind: Option<Kind>,
}

impl fmt::Display for Counting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            None => write!(f, "a {} core", self.core.name),
            Some(Kind::P) => write!(f, "a performance core ({})", self.core.name),
            Some(Kind::E) => write!(f, "an efficient core ({})", self.core.name),
        }
    }
}

fn counting(cores: &Cores, pmus: CorePmus, cpu: usize) -> Result<Counting> {
    match (cores, pmus) {
        (Cores::One(core), CorePmus::One(pmu)) => Ok(Counting { pmu, core, kind: None }),
        // A hybrid model with one kind of core on (its efficient cores
        // turned off): the kernel gives it one PMU.
        (Cores::Hybrid { p, .. }, CorePmus::One(pmu)) => Ok(Counting { pmu, core: p, kind: None }),
        (Cores::Hybrid { p, e }, CorePmus::Hybrid(pmus)) => {
            let listed: Vec<String> = pmus.iter().map(|h| format!("{} has {:?}", h.pmu.name, h.cpus)).collect();
            let Some(h) = pmus.into_iter().find(|h| h.cpus.contains(&cpu)) else {
                bail!("CPU {cpu} is on none of this CPU's core PMUs ({})", listed.join("; "));
            };
            let core = match h.kind {
                Kind::P => p,
                Kind::E => e,
            };
            Ok(Counting { pmu: h.pmu, core, kind: Some(h.kind) })
        }
        (Cores::One(_), CorePmus::Hybrid(_)) => {
            bail!("the kernel has the PMUs of a hybrid CPU, and Intel's lists say this model is not one")
        }
    }
}

/// Why the guest's branches cannot be counted on a CPU.
#[derive(Debug)]
pub enum Uncountable {
    /// The kernel has no core PMU.
    NoCounters(anyhow::Error),
    /// seedvm does not count on this CPU, or on this one of its cores.
    Cpu(anyhow::Error),
}

/// How the guest's branches are counted on CPU `cpu` of this host.
pub fn counting_on(cpu: usize) -> Result<Counting, Uncountable> {
    let processor = Processor::this();
    let cores = processor.cores().ok_or_else(|| {
        Uncountable::Cpu(anyhow::anyhow!("seedvm does not know the branch event of this CPU ({processor})"))
    })?;
    let pmus = core_pmus(Path::new(PMU_DEVICES)).map_err(Uncountable::NoCounters)?;
    counting(&cores, pmus, cpu).map_err(Uncountable::Cpu)
}

const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;

// perf_event_attr flag bits.
const PINNED: u64 = 1 << 2;
const EXCLUDE_KERNEL: u64 = 1 << 5;
const EXCLUDE_HV: u64 = 1 << 6;
const EXCLUDE_HOST: u64 = 1 << 19;

/// struct perf_event_attr, PERF_ATTR_SIZE_VER8.
#[repr(C)]
#[derive(Default)]
struct PerfEventAttr {
    type_: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
    config2: u64,
    branch_sample_type: u64,
    sample_regs_user: u64,
    sample_stack_user: u32,
    clockid: i32,
    sample_regs_intr: u64,
    aux_watermark: u32,
    sample_max_stack: u16,
    reserved_2: u16,
    aux_sample_size: u32,
    reserved_3: u32,
    sig_data: u64,
    config3: u64,
}

const _: () = assert!(std::mem::size_of::<PerfEventAttr>() == 136);

/// A pinned perf event counting guest-mode events on the calling thread.
fn open_guest_event(name: &str, type_: u32, config: u64, sample_period: u64, extra_flags: u64) -> Result<File> {
    let attr = PerfEventAttr {
        type_,
        size: std::mem::size_of::<PerfEventAttr>() as u32,
        config,
        sample_period,
        flags: PINNED | EXCLUDE_HV | EXCLUDE_HOST | extra_flags,
        ..Default::default()
    };
    // SAFETY: attr is a valid perf_event_attr of the size it declares;
    // the call returns a new file descriptor or -1.
    let fd = unsafe {
        libc::syscall(libc::SYS_perf_event_open, &attr as *const PerfEventAttr, 0, -1, -1, PERF_FLAG_FD_CLOEXEC)
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        let why = match err.raw_os_error() {
            Some(libc::EACCES | libc::EPERM) => {
                let paranoid = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid").unwrap_or_default();
                format!(
                    "; kernel.perf_event_paranoid is {}, and counting the guest kernel's events needs 1 or less, \
                     or CAP_PERFMON",
                    paranoid.trim()
                )
            }
            // No PMU driver has the event: the kernel found no counters.
            Some(libc::ENOENT) => "; this machine has no CPU performance counters the kernel can use".to_string(),
            _ => String::new(),
        };
        return Err(err).with_context(|| format!("perf_event_open({name}, guest only){why}"));
    }
    // SAFETY: fd is a file descriptor we just opened and nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

struct Counter {
    file: File,
    name: &'static str,
}

impl Counter {
    /// Counting from now.
    fn open(name: &'static str, type_: u32, config: u64, extra_flags: u64) -> Result<Self> {
        Ok(Counter { file: open_guest_event(name, type_, config, 0, extra_flags)?, name })
    }

    /// The count so far. A pinned event is never multiplexed: if it cannot
    /// stay on the PMU it goes into an error state and reads as end of file.
    /// (So there is no time_enabled/time_running check: perf's bookkeeping of
    /// those can disagree by microseconds for an event that ran throughout.)
    fn read(&mut self) -> Result<u64> {
        let mut buf = [0u8; 8];
        let n = self.file.read(&mut buf).with_context(|| format!("reading the {} counter", self.name))?;
        if n != buf.len() {
            bail!("the {} counter was taken off the PMU (read {n} bytes)", self.name);
        }
        Ok(u64::from_ne_bytes(buf))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Counts {
    pub branches: u64,
    /// Those this process ran: a resume starts at none.
    pub instructions: u64,
}

/// A period no run reaches: the alarm, disarmed.
const NEVER: u64 = u64::MAX >> 2;

/// The first page of a perf event's mmap (struct perf_event_mmap_page), as
/// far as reading the counter with RDPMC needs it.
#[repr(C)]
struct PerfMmapPage {
    version: u32,
    compat_version: u32,
    lock: u32,
    index: u32,
    offset: i64,
    time_enabled: u64,
    time_running: u64,
    capabilities: u64,
    pmc_width: u16,
}

const CAP_USER_RDPMC: u64 = 1 << 2;

/// Reads an event's count from user space: the perf mmap page gives the
/// hardware counter and the offset to add to it, under a sequence lock.
struct UserCounter {
    page: *const PerfMmapPage,
}

impl Drop for UserCounter {
    fn drop(&mut self) {
        // SAFETY: unmaps the page map() mapped, which nothing uses after this.
        unsafe { libc::munmap(self.page as *mut libc::c_void, 4096) };
    }
}

/// Why this host cannot count the guest's branches as seedvm does.
pub enum Unavailable {
    /// perf refused this process the event (EACCES or EPERM).
    Denied(anyhow::Error),
    /// perf would not open the event for another reason.
    Open(anyhow::Error),
    /// The count cannot be read from user space (RDPMC).
    UserRead(anyhow::Error),
    /// seedvm does not count on this CPU, or on this one of its cores.
    Cpu(anyhow::Error),
}

/// Whether this host lets seedvm count the guest's branches and read the
/// count from user space on CPU `cpu` (doctor.rs): opens and maps the event
/// `open` does.
pub fn check_user_read(cpu: usize) -> Result<(), Unavailable> {
    let name = "retired conditional branches";
    let counting = counting_on(cpu).map_err(|e| match e {
        Uncountable::NoCounters(e) => Unavailable::Open(e),
        Uncountable::Cpu(e) => Unavailable::Cpu(e),
    })?;
    let file =
        open_guest_event(name, counting.pmu.type_, counting.core.branch_event, NEVER, 0).map_err(|e| {
            match e.root_cause().downcast_ref::<std::io::Error>().and_then(std::io::Error::raw_os_error) {
                Some(libc::EACCES | libc::EPERM) => Unavailable::Denied(e),
                _ => Unavailable::Open(e),
            }
        })?;
    UserCounter::map(&file, name, &counting.pmu).map_err(Unavailable::UserRead)?;
    Ok(())
}

impl UserCounter {
    fn map(file: &File, name: &str, pmu: &Pmu) -> Result<Self> {
        // SAFETY: maps the event's first page read-only; perf allows that
        // page alone for any event. Drop unmaps it.
        let page =
            unsafe { libc::mmap(std::ptr::null_mut(), 4096, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        if page == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("mapping the {name} counter"));
        }
        let counter = UserCounter { page: page.cast() };
        // SAFETY: the page is mapped and perf has filled it in.
        let capabilities = unsafe { std::ptr::read_volatile(&(*counter.page).capabilities) };
        if capabilities & CAP_USER_RDPMC == 0 {
            bail!(
                "the {name} counter cannot be read from user space (RDPMC); {PMU_DEVICES}/{}/rdpmc must not be 0",
                pmu.name
            );
        }
        Ok(counter)
    }

    /// The count; an error if the event is not on the PMU, which for a
    /// pinned event of this thread, read while the thread runs, means perf
    /// took it off (its error state).
    fn read(&self, name: &str) -> Result<u64> {
        let p = self.page;
        loop {
            // SAFETY: the page stays mapped; perf updates it under `lock`,
            // and the loop retries until a read sees no update.
            // The event is this thread's own, and perf updates the page only on
            // this CPU in this thread's context (schedule in and out, the PMI),
            // so a read never overlaps an update; the recheck covers preemption
            // between the reads.
            let (seq, index, offset, width) = unsafe {
                let seq = std::ptr::read_volatile(&(*p).lock);
                std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                (
                    seq,
                    std::ptr::read_volatile(&(*p).index),
                    std::ptr::read_volatile(&(*p).offset),
                    std::ptr::read_volatile(&(*p).pmc_width),
                )
            };
            if index == 0 {
                bail!("the {name} counter was taken off the PMU");
            }
            let (lo, hi): (u32, u32);
            // SAFETY: RDPMC of the counter perf says this event is on;
            // cap_user_rdpmc says user space may.
            unsafe {
                std::arch::asm!("rdpmc", in("ecx") index - 1, out("eax") lo, out("edx") hi, options(nomem, nostack))
            };
            // The counter is pmc_width bits wide and counts up from a
            // negative start (the alarm's period): sign-extend it.
            let raw = (((u64::from(hi) << 32 | u64::from(lo)) << (64 - width)) as i64 >> (64 - width)) as u64;
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            // SAFETY: as above.
            if unsafe { std::ptr::read_volatile(&(*p).lock) } == seq {
                return Ok((offset as u64).wrapping_add(raw));
            }
        }
    }
}

/// The counters, that of the branches offset by the count a snapshot was
/// taken at, so it continues where the snapshotted run left off, and the alarm.
pub struct GuestCounters {
    base: u64,
    branches: Counter,
    branches_user: UserCounter,
    instructions: Counter,
    /// Instructions of the guest's programs, and how many `programs_ran` last
    /// saw.
    programs: Counter,
    programs_seen: u64,
    /// The branch count at which the armed alarm overflows.
    armed: Option<u64>,
}

impl GuestCounters {
    /// On the calling thread, which runs on CPU `cpu` only.
    pub fn open(base: u64, cpu: usize) -> Result<Self> {
        let counting = counting_on(cpu).map_err(|(Uncountable::NoCounters(e) | Uncountable::Cpu(e))| e)?;
        let name = "retired conditional branches";
        let file = open_guest_event(name, counting.pmu.type_, counting.core.branch_event, NEVER, 0)?;
        let fd = file.as_raw_fd();
        // SAFETY: gettid has no preconditions.
        let owner = FOwnerEx { kind: F_OWNER_TID, pid: unsafe { libc::gettid() } };
        // SAFETY: fcntls on our own fd; owner outlives the call.
        unsafe {
            if libc::fcntl(fd, F_SETOWN_EX, &owner) != 0
                || libc::fcntl(fd, F_SETSIG, libc::SIGIO) != 0
                || libc::fcntl(fd, libc::F_SETFL, libc::O_ASYNC) != 0
            {
                return Err(std::io::Error::last_os_error()).context("routing the branch alarm's overflow to SIGIO");
            }
        }
        let branches_user = UserCounter::map(&file, name, &counting.pmu)?;
        let instructions = counting.pmu.hardware(PERF_COUNT_HW_INSTRUCTIONS);
        Ok(GuestCounters {
            base,
            branches_user,
            branches: Counter { file, name },
            instructions: Counter::open("retired instructions", PERF_TYPE_HARDWARE, instructions, 0)?,
            programs: Counter::open(
                "retired user-mode instructions",
                PERF_TYPE_HARDWARE,
                instructions,
                EXCLUDE_KERNEL,
            )?,
            programs_seen: 0,
            armed: None,
        })
    }

    /// Read with RDPMC, which needs no system call: this is read after every
    /// return from KVM_RUN. It agreed with read() at every return over the
    /// workloads, probe and perturbed runs when it was introduced.
    pub fn branches(&mut self) -> Result<u64> {
        Ok(self.base.wrapping_add(self.branches_user.read(self.branches.name)?))
    }

    /// Those since the counters were opened.
    pub fn instructions(&mut self) -> Result<u64> {
        self.instructions.read()
    }

    /// Counts on from `branches`, as for a run that goes on from there: fewer,
    /// too, so what is added to the CPU's count can be below zero.
    pub fn rebase(&mut self, branches: u64) -> Result<()> {
        self.disarm()?;
        self.base = branches.wrapping_sub(self.branches_user.read(self.branches.name)?);
        // Whatever ran a program until now was not that run.
        self.programs_ran()?;
        Ok(())
    }

    /// Whether the guest has run any program (anything in ring 3) since this
    /// was last asked. It compares counts and gives none, so a miscount (see
    /// above) changes the answer only if the counter moves while no program
    /// runs, or stands still while one does.
    pub fn programs_ran(&mut self) -> Result<bool> {
        let count = self.programs.read()?;
        Ok(std::mem::replace(&mut self.programs_seen, count) != count)
    }

    /// The branch count at which the armed alarm overflows.
    pub fn armed(&self) -> Option<u64> {
        self.armed
    }

    /// Overflow once the guest's branch count reaches `at`, counting from
    /// `now` (the count when the guest last stopped running). Setting the
    /// period restarts the event's countdown and keeps its count.
    pub fn arm(&mut self, at: u64, now: u64) -> Result<()> {
        if self.armed != Some(at) {
            set_period(&self.branches.file, at - now)?;
            self.armed = Some(at);
        }
        Ok(())
    }

    pub fn disarm(&mut self) -> Result<()> {
        if self.armed.take().is_some() {
            set_period(&self.branches.file, NEVER)?;
        }
        Ok(())
    }
}

// fcntl commands and struct f_owner_ex, from <linux/fcntl.h> (not in libc).
const F_SETSIG: libc::c_int = 10;
const F_SETOWN_EX: libc::c_int = 15;
const F_OWNER_TID: libc::c_int = 0;

#[repr(C)]
struct FOwnerEx {
    kind: libc::c_int,
    pid: libc::pid_t,
}

/// _IOW('$', 4, __u64)
const PERF_EVENT_IOC_PERIOD: libc::c_ulong = 0x4008_2404;

fn set_period(file: &File, period: u64) -> Result<()> {
    // SAFETY: PERF_EVENT_IOC_PERIOD on a perf event fd reads one u64 through
    // the pointer, which outlives the call.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), PERF_EVENT_IOC_PERIOD, &period as *const u64) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("setting the branch alarm's period");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extended_family_and_model_count() {
        let fm = |vendor, eax| {
            let p = Processor::from_cpuid(vendor, eax);
            (p.family, p.model)
        };
        assert_eq!(fm("GenuineIntel", 0x0009_06ea), (6, 0x9e)); // i7-8750H
        assert_eq!(fm("AuthenticAMD", 0x00a2_0f10), (0x19, 0x21)); // a Zen 3 Ryzen
        assert_eq!(fm("GenuineIntel", 0x0000_0f41), (0xf, 0x4)); // a Pentium 4
    }

    fn cores(vendor: &str, eax: u32) -> Option<Cores> {
        Processor::from_cpuid(vendor, eax).cores()
    }

    #[test]
    fn each_core_counts_its_own_conditional_branch_event() {
        let one = |eax| match cores("GenuineIntel", eax) {
            Some(Cores::One(core)) => Some(core.branch_event),
            _ => None,
        };
        assert_eq!(one(0x0004_06f1), Some(0x01c4)); // Xeon E5-2609 v4
        assert_eq!(one(0x0009_06ea), Some(0x01c4)); // i7-8750H
        assert_eq!(one(0x0005_0657), Some(0x01c4)); // Cascade Lake
        assert_eq!(one(0x0007_06e5), Some(0x11c4)); // Ice Lake
        assert_eq!(one(0x0008_06f8), Some(0x11c4)); // Sapphire Rapids
        assert_eq!(one(0x000a_06d1), Some(0x11c4)); // Granite Rapids
        let hybrid = |eax| match cores("GenuineIntel", eax) {
            Some(Cores::Hybrid { p, e }) => Some((p.branch_event, e.branch_event)),
            _ => None,
        };
        assert_eq!(hybrid(0x0009_0672), Some((0x11c4, 0x7ec4))); // Alder Lake
        assert_eq!(hybrid(0x000b_06f1), Some((0x11c4, 0x7ec4))); // Raptor Lake
        assert_eq!(hybrid(0x000c_06c0), Some((0x07c4, 0x07c4))); // Panther Lake
        assert_eq!(cores("GenuineIntel", 0x0000_06e8), None); // a Core Duo
        assert_eq!(cores("AuthenticAMD", 0x00a2_0f10), None);
    }

    /// A scratch PMU directory: (name, type, CPU list or "" for none).
    fn pmus(test: &str, list: &[(&str, &str, &str)]) -> std::path::PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../target/test-scratch/pmus-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("software")).unwrap();
        for (name, type_, cpus) in list {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("type"), format!("{type_}\n")).unwrap();
            if !cpus.is_empty() {
                std::fs::write(root.join(name).join("cpus"), format!("{cpus}\n")).unwrap();
            }
        }
        root
    }

    #[test]
    fn a_cpu_list_reads_as_sysfs_writes_it() {
        assert_eq!(parse_cpus("0-3,8,10-11\n"), Some(vec![0, 1, 2, 3, 8, 10, 11]));
        assert_eq!(parse_cpus("5"), Some(vec![5]));
        assert_eq!(parse_cpus("0-x"), None);
    }

    #[test]
    fn a_run_counts_on_the_pmu_and_with_the_event_of_its_cpus_kind_of_core() {
        let skylake = Cores::One(&SKYLAKE);
        let alder = Cores::Hybrid { p: &SUNNY_COVE_ON, e: &GRACEMONT_ON };
        let one = core_pmus(&pmus("one", &[("cpu", "4", "")])).unwrap();
        let c = counting(&skylake, one, 3).unwrap();
        assert_eq!((c.pmu.type_, c.core.branch_event, c.kind), (4, 0x01c4, None));
        assert_eq!(c.pmu.hardware(PERF_COUNT_HW_INSTRUCTIONS), 4 << 32 | 1);

        let hybrid = pmus("hybrid", &[("cpu_core", "8", "0-11"), ("cpu_atom", "10", "12-19")]);
        let c = counting(&alder, core_pmus(&hybrid).unwrap(), 4).unwrap();
        assert_eq!((c.pmu.name, c.pmu.type_, c.core.branch_event, c.kind), ("cpu_core", 8, 0x11c4, Some(Kind::P)));
        let c = counting(&alder, core_pmus(&hybrid).unwrap(), 15).unwrap();
        assert_eq!((c.pmu.name, c.pmu.type_, c.core.branch_event, c.kind), ("cpu_atom", 10, 0x7ec4, Some(Kind::E)));
        assert_eq!(c.pmu.hardware(PERF_COUNT_HW_INSTRUCTIONS), 10 << 32 | 1);
        assert!(counting(&alder, core_pmus(&hybrid).unwrap(), 20).is_err());
        assert!(counting(&skylake, core_pmus(&hybrid).unwrap(), 4).is_err());

        // A hybrid model with its efficient cores off has one PMU.
        let c = counting(&alder, core_pmus(&pmus("p-only", &[("cpu", "4", "")])).unwrap(), 2).unwrap();
        assert_eq!((c.core.branch_event, c.kind), (0x11c4, None));

        assert!(core_pmus(&pmus("none", &[])).is_err());
    }
}
