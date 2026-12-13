//! The guest's retired conditional branches, which drive virtual time,
//! counted by the host PMU in guest mode only (guest ring 0 and ring 3,
//! nothing of the host). Retired instructions are counted the same way, for
//! comparison only; they drive nothing.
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

use anyhow::{Context, Result, bail};

const PERF_TYPE_HARDWARE: u32 = 0;
const PERF_TYPE_RAW: u32 = 4;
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

const SKYLAKE: Core = Core { name: "Skylake", branch_event: 0x01c4 };
const SUNNY_COVE_ON: Core = Core { name: "Sunny Cove or later", branch_event: 0x11c4 };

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

    /// Its kind of core, if seedvm counts on it, from Intel's event lists
    /// (github.com/intel/perfmon: mapfile.csv, then each model's core
    /// events). Hybrid models (Alder Lake on) are not here: their two kinds
    /// of core have two PMUs, with different events.
    pub fn core(&self) -> Option<&'static Core> {
        if self.vendor != "GenuineIntel" || self.family != 6 {
            return None;
        }
        match self.model {
            // Skylake, Kaby Lake, Coffee Lake and Comet Lake; Skylake-SP,
            // Cascade Lake and Cooper Lake.
            0x4e | 0x5e | 0x8e | 0x9e | 0xa5 | 0xa6 | 0x55 => Some(&SKYLAKE),
            // Ice Lake, Tiger Lake and Rocket Lake; Ice Lake-SP, Sapphire
            // Rapids, Emerald Rapids and Granite Rapids.
            0x7d | 0x7e | 0x8c | 0x8d | 0xa7 | 0x6a | 0x6c | 0x8f | 0xcf | 0xad | 0xae => Some(&SUNNY_COVE_ON),
            _ => None,
        }
    }
}

impl fmt::Display for Processor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} family {} model {:#x}", self.vendor, self.family, self.model)
    }
}

/// The branch event of this host's core. Runs and the doctor's counter
/// check come after its cpu check, which refuses a host without one.
fn branch_event() -> Result<u64> {
    let processor = Processor::this();
    match processor.core() {
        Some(core) => Ok(core.branch_event),
        None => bail!("seedvm does not know the branch event of this CPU ({processor})"),
    }
}

const PERF_FLAG_FD_CLOEXEC: libc::c_ulong = 1 << 3;

// perf_event_attr flag bits.
const PINNED: u64 = 1 << 2;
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
    fn open(name: &'static str, type_: u32, config: u64) -> Result<Self> {
        Ok(Counter { file: open_guest_event(name, type_, config, 0, 0)?, name })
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
}

/// Whether this host lets seedvm count the guest's branches and read the
/// count from user space (doctor.rs): opens and maps the event `open` does.
pub fn check_user_read() -> Result<(), Unavailable> {
    let name = "retired conditional branches";
    let file = open_guest_event(name, PERF_TYPE_RAW, branch_event().map_err(Unavailable::Open)?, NEVER, 0).map_err(
        |e| match e.root_cause().downcast_ref::<std::io::Error>().and_then(std::io::Error::raw_os_error) {
            Some(libc::EACCES | libc::EPERM) => Unavailable::Denied(e),
            _ => Unavailable::Open(e),
        },
    )?;
    UserCounter::map(&file, name).map_err(Unavailable::UserRead)?;
    Ok(())
}

impl UserCounter {
    fn map(file: &File, name: &str) -> Result<Self> {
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
                "the {name} counter cannot be read from user space (RDPMC); \
                 /sys/bus/event_source/devices/cpu/rdpmc must not be 0"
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

/// The counters, offset by the counts a snapshot was taken at, so they
/// continue where the snapshotted run left off, and the alarm.
pub struct GuestCounters {
    base: Counts,
    branches: Counter,
    branches_user: UserCounter,
    instructions: Counter,
    /// The branch count at which the armed alarm overflows.
    armed: Option<u64>,
}

impl GuestCounters {
    pub fn open(base: Counts) -> Result<Self> {
        let file = open_guest_event("retired conditional branches", PERF_TYPE_RAW, branch_event()?, NEVER, 0)?;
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
        let branches_user = UserCounter::map(&file, "retired conditional branches")?;
        Ok(GuestCounters {
            base,
            branches_user,
            branches: Counter { file, name: "retired conditional branches" },
            instructions: Counter::open("retired instructions", PERF_TYPE_HARDWARE, PERF_COUNT_HW_INSTRUCTIONS)?,
            armed: None,
        })
    }

    /// Read with RDPMC, which needs no system call: this is read after every
    /// return from KVM_RUN. It agreed with read() at every return over the
    /// workloads, probe and perturbed runs when it was introduced.
    pub fn branches(&mut self) -> Result<u64> {
        Ok(self.base.branches + self.branches_user.read(self.branches.name)?)
    }

    pub fn instructions(&mut self) -> Result<u64> {
        Ok(self.base.instructions + self.instructions.read()?)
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

    #[test]
    fn each_core_counts_its_own_conditional_branch_event() {
        let event = |vendor, eax| Processor::from_cpuid(vendor, eax).core().map(|c| c.branch_event);
        assert_eq!(event("GenuineIntel", 0x0009_06ea), Some(0x01c4)); // i7-8750H
        assert_eq!(event("GenuineIntel", 0x0005_0657), Some(0x01c4)); // Cascade Lake
        assert_eq!(event("GenuineIntel", 0x0007_06e5), Some(0x11c4)); // Ice Lake
        assert_eq!(event("GenuineIntel", 0x0008_06f8), Some(0x11c4)); // Sapphire Rapids
        assert_eq!(event("GenuineIntel", 0x000a_06d1), Some(0x11c4)); // Granite Rapids
        assert_eq!(event("GenuineIntel", 0x0009_0672), None); // Alder Lake, hybrid
        assert_eq!(event("AuthenticAMD", 0x00a2_0f10), None);
    }
}
