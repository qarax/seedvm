//! Exact stops: run the guest until its retired-branch count is exactly a
//! target T, i.e. to the first instruction boundary at which the counting
//! counter reads T.
//!
//! The branch alarm (counters.rs) overflows a margin of branches before T; its
//! SIGIO makes KVM_RUN return somewhere short of T. From there the vCPU
//! single-steps (KVM_GUESTDBG_SINGLESTEP, the trap flag) until the counter
//! reads T. An alarm that comes later than the margin allows (the PMI's skid)
//! has let the guest past T, and there is no way back: the run starts over
//! with WIDE_MARGIN, and is the same run up to there and beyond.
//!
//! Most of the way from the alarm to T goes by leaps, from one conditional
//! branch to the next (leap.rs). What follows is about the single-steps: the
//! last of the way, what no leap can cross, and all of it in a run that
//! started over, when the run is explained or debugged, and while an interrupt
//! waits.
//!
//! The kick is race-free: SIGIO is blocked in the VMM and unblocked only
//! inside KVM_RUN (KVM_SET_SIGNAL_MASK), so an overflow that lands while the
//! VMM is outside KVM_RUN stays pending and makes the next KVM_RUN return at
//! once; the VMM then drains it with sigtimedwait. Every decision is made
//! from the counter, never from the signal.
//!
//! Stepping with the trap flag has side effects the guest must not see:
//! - Exception and interrupt delivery, and SYSCALL, clear TF, so the guest
//!   would run unstepped. Hardware breakpoints on the kernel's entry points
//!   (`ENTRY_POINTS`) stop it on the first instruction it runs there, and
//!   stepping resumes. kernel/check-entry.sh checks that no IDT entry stub,
//!   early boot's included, retires a conditional branch before reaching one
//!   of them.
//! - TF lands in the flag images the CPU saves: the exception frame, R11 at
//!   SYSCALL, the word PUSHF pushes. Each is cleared where it is created (at
//!   the entry breakpoint, or right after a PUSHF is stepped).
//! - While single-stepping, KVM clears the STI/MOV SS interrupt shadow on
//!   every entry. So while stepping the VMM never asks for an interrupt
//!   window: it checks after every step whether the guest would accept the
//!   interrupt (KVM samples that before dropping the shadow) and delivers it
//!   there, which is where the window would have opened.
//! - KVM hides TF from KVM_GET_REGS while stepping, but sets it only at the
//!   RIP it was last told about. The VMM arms single-step again whenever TF
//!   may be gone: after IRET or POPF (it decodes each instruction before
//!   stepping it), after an entry breakpoint, and after any exit it handled:
//!   both before the step that follows and after it. For a read of a device's
//!   memory, that step is where KVM completes the instruction, and it leaves
//!   TF out of the RFLAGS it sets then, as RIP is past where it was armed.
//!   SYSRET is different: it traps on the TF it loads from R11, not on the TF
//!   it starts with, so the VMM puts TF in R11 for the step and takes it out
//!   again after. If the VMM ever missed a case, the guest would run
//!   unstepped until its next exit, and passing the target there stops the
//!   VMM.
//!
//! Decoding the next instruction needs the guest's page tables (CR3) and its
//! code segment, which are special registers. Reading those costs KVM some
//! forty VMCS fields, and where each of them is a trap to a hypervisor
//! below (seedvm in a VM on a CPU without VMCS shadowing) that was 40% of
//! a stop's time. So the stepper reads them once (`Paging`) and again only
//! after something that may have loaded them: an instruction that can
//! (`classify_one`), a kernel entry, or an exit the VMM handled.

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_GUESTDBG_ENABLE, KVM_GUESTDBG_SINGLESTEP, KVM_GUESTDBG_USE_HW_BP, KVMIO, kvm_guest_debug, kvm_regs,
};
use kvm_ioctls::VcpuFd;
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
use vmm_sys_util::ioctl::ioctl_with_ref;
use vmm_sys_util::ioctl_iow_nr;

use crate::leap::{self, Leap};
use crate::symbols;

/// Branches between the alarm's overflow and the target, unless a run asks for
/// another number. Each costs some seven single-steps, about 45 microseconds,
/// at every stop; too few, and a run starts over. What decides is the PMI's
/// skid: on the i7-8750H this was built on it was at most 54 branches over
/// 16,600 landings in etcd, and 45 where a division holds up a burst of
/// branches, the worst a program written for it did (every run reports its
/// own).
pub const MARGIN: u64 = 64;

/// The margin of a run that starts over, and the largest there is.
pub const WIDE_MARGIN: u64 = 128;

/// How a run comes to its exact stops. None of it shows in the guest.
#[derive(Clone, Copy, Debug)]
pub enum Pace {
    /// Alarms this close to the stops, and leaps from there (leap.rs). Either
    /// can miss a stop, and the run starts over then.
    Quick { margin: u64 },
    /// The widest margin, and single-steps alone. To miss a stop is an error.
    Careful,
}

impl Pace {
    pub fn margin(self) -> u64 {
        match self {
            Pace::Quick { margin } => margin,
            Pace::Careful => WIDE_MARGIN,
        }
    }
}

/// How the guest came past a stop, or may have. Nothing can take it back, but
/// it is the guest it should be, only too far on.
#[derive(Debug)]
pub enum Missed {
    /// The alarm came too late: the guest ran freely up to the stop or past it.
    Late { stop: u64, branches: u64, margin: u64, rip: u64 },
    /// The guest left the way that was decoded for a leap: it changed the code
    /// there as it went.
    Astray { leap: Leap, from: u64, branches: u64, rip: u64 },
}

impl std::fmt::Display for Missed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Missed::Late { stop, branches, margin, rip } => write!(
                f,
                "missed the stop at branch {stop}: the guest is at branch {branches} (alarm at {}, margin {margin}, \
                 running freely), rip {rip:#x}",
                stop - margin
            ),
            Missed::Astray { leap, from, branches, rip } => write!(
                f,
                "a leap from branch {from} to {:x?} went astray: the guest is at branch {branches}, rip {rip:#x}",
                leap.ends
            ),
        }
    }
}

impl std::error::Error for Missed {}

pub const TF: u64 = 1 << 8;
pub const RF: u64 = 1 << 16;
const DR6_BS: u64 = 1 << 14;
/// Which of the debug registers stopped the guest.
pub const DR6_TRAPS: u64 = 0xf;
/// How many of them there are.
pub const TRAPS: usize = 4;

/// Where exception and interrupt delivery and SYSCALL enter the guest kernel,
/// with interrupts off: one hardware execute breakpoint each. Exceptions
/// before trap_init (the early IDT) enter at early_idt_handler_common.
/// SYSCALL from 32-bit code (entry_SYSCALL32_ignore) has none: the VMM never
/// steps 32-bit code (`before_step` refuses), so it cannot step into one.
const ENTRY_POINTS: [&str; 4] = ["entry_SYSCALL_64", "early_idt_handler_common", "error_entry", "asm_exc_int3"];

/// How to find the RFLAGS image a breakpoint's entry point inherits.
#[derive(Clone, Copy, Debug)]
enum FlagsImage {
    /// SYSCALL saved RFLAGS in R11.
    R11,
    /// The exception frame is on the stack at this offset from RSP.
    Stack(u64),
}

const IMAGES: [FlagsImage; 4] = [
    FlagsImage::R11,
    // Jumped to from the early IDT stub: vector, error code, RIP, CS, RFLAGS.
    FlagsImage::Stack(32),
    // Called from the IDT stub: return address, error code, RIP, CS, RFLAGS.
    FlagsImage::Stack(32),
    // The IDT entry itself: RIP, CS, RFLAGS.
    FlagsImage::Stack(16),
];

ioctl_iow_nr!(KVM_SET_SIGNAL_MASK, KVMIO, 0x8b, [u8; 4]);

/// What stops a guest that runs freely: a debug register of the CPU's, which
/// the guest cannot see (stepping needs all of them for itself).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trap {
    /// Before the instruction at this address runs.
    Execute(u64),
    /// After `len` bytes there are written, wherever from: 1, 2, 4 or 8, and
    /// aligned to that.
    Write { address: u64, len: u64 },
}

/// Sets `traps` (at most `TRAPS`) in place of any set before.
pub fn set_traps(vcpu: &VcpuFd, traps: &[Trap]) -> Result<()> {
    let mut debug = kvm_guest_debug::default();
    if !traps.is_empty() {
        debug.control = KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP;
        let mut dr7 = 0x400;
        for (i, trap) in traps.iter().enumerate() {
            let (address, how) = match *trap {
                Trap::Execute(address) => (address, 0),
                Trap::Write { address, len } => (address, 0b01 | [0b00, 0b01, 0b11, 0b10][len.ilog2() as usize] << 2),
            };
            debug.arch.debugreg[i] = address;
            dr7 |= 1 << (2 * i) | how << (16 + 4 * i);
        }
        debug.arch.debugreg[7] = dr7;
    }
    vcpu.set_guest_debug(&debug).context("KVM_SET_GUEST_DEBUG")
}

/// Blocks SIGIO in this thread except inside KVM_RUN.
pub fn route_kicks(vcpu: &VcpuFd) -> Result<()> {
    // SAFETY: sigset_t is plain data, initialized by sigemptyset and
    // pthread_sigmask before it is read.
    let running_mask = unsafe {
        let mut sigio: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut sigio);
        libc::sigaddset(&mut sigio, libc::SIGIO);
        let mut old: libc::sigset_t = std::mem::zeroed();
        if libc::pthread_sigmask(libc::SIG_BLOCK, &sigio, &mut old) != 0 {
            bail!("blocking SIGIO failed");
        }
        libc::sigdelset(&mut old, libc::SIGIO);
        old
    };
    // struct kvm_signal_mask: a u32 length, then the kernel's 8-byte sigset.
    let mut arg = [0u8; 12];
    arg[..4].copy_from_slice(&8u32.to_le_bytes());
    // SAFETY: the kernel sigset is the first 8 bytes of the libc sigset_t.
    let kernel_set: [u8; 8] = unsafe { std::ptr::read((&running_mask as *const libc::sigset_t).cast()) };
    arg[4..].copy_from_slice(&kernel_set);
    // SAFETY: KVM_SET_SIGNAL_MASK reads a kvm_signal_mask of the length it declares.
    let rc = unsafe { ioctl_with_ref(vcpu, KVM_SET_SIGNAL_MASK(), &arg) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("KVM_SET_SIGNAL_MASK");
    }
    Ok(())
}

/// Consumes any pending kick.
pub fn drain_kicks() {
    // SAFETY: sigset_t and timespec are plain data; sigtimedwait with a zero
    // timeout only dequeues a pending SIGIO, which is blocked.
    unsafe {
        let mut sigio: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut sigio);
        libc::sigaddset(&mut sigio, libc::SIGIO);
        let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        while libc::sigtimedwait(&sigio, std::ptr::null_mut(), &zero) == libc::SIGIO {}
    }
}

/// Translates a guest virtual address through the guest's 4-level page
/// tables; None when it is not mapped.
pub fn translate(memory: &GuestMemoryMmap, cr3: u64, va: u64) -> Option<u64> {
    translate_page(memory, cr3, va).map(|(pa, _)| pa)
}

/// As `translate`, and whether the mapping lets a program write there.
pub fn translate_page(memory: &GuestMemoryMmap, cr3: u64, va: u64) -> Option<(u64, bool)> {
    const ADDR: u64 = 0x000f_ffff_ffff_f000;
    let mut table = cr3 & ADDR;
    let mut writable = true;
    for (level, shift) in [(4, 39), (3, 30), (2, 21), (1, 12)] {
        let entry: u64 = memory.read_obj(GuestAddress(table + ((va >> shift) & 0x1ff) * 8)).ok()?;
        if entry & 1 == 0 {
            return None;
        }
        writable &= entry & 2 != 0;
        if level == 1 || entry & 0x80 != 0 {
            let page = entry & ADDR & !((1u64 << shift) - 1);
            return Some((page | (va & ((1u64 << shift) - 1)), writable));
        }
        table = entry & ADDR;
    }
    unreachable!("level 1 always returns")
}

/// Reads guest virtual memory up to the first unmapped page; how much it read.
pub fn read_virt(memory: &GuestMemoryMmap, cr3: u64, va: u64, buf: &mut [u8]) -> usize {
    let mut done = 0;
    while done < buf.len() {
        let at = va + done as u64;
        let in_page = (0x1000 - (at & 0xfff)) as usize;
        let n = in_page.min(buf.len() - done);
        match translate(memory, cr3, at) {
            Some(pa) if memory.read_slice(&mut buf[done..done + n], GuestAddress(pa)).is_ok() => done += n,
            _ => break,
        }
    }
    done
}

/// Clears TF in the flags image at guest virtual address `va`; whether it
/// was set.
fn clear_tf_at(memory: &GuestMemoryMmap, cr3: u64, va: u64) -> Result<bool> {
    // TF is bit 8: the second byte of the image, whatever its width.
    let pa = translate(memory, cr3, va + 1).with_context(|| format!("flags image at {va:#x} is not mapped"))?;
    let byte: u8 = memory.read_obj(GuestAddress(pa))?;
    if byte & 1 == 0 {
        return Ok(false);
    }
    memory.write_obj(byte & !1, GuestAddress(pa))?;
    Ok(true)
}

/// What the instruction about to be stepped does to RFLAGS, as far as
/// stepping cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlagsUse {
    /// PUSHF: saves an image with our TF in it; the instruction's length.
    Push(u64),
    /// IRET, POPF: load RFLAGS, and with it drop our TF. They still trap
    /// after themselves (TF was set when they began), so stepping only has
    /// to arm TF again.
    Load,
    /// SYSRET: loads RFLAGS from R11, and unlike IRET traps (or not) on the
    /// TF it loads, so without TF in R11 the guest would run on unstepped.
    Sysret,
    Other,
}

/// What a step is about to run, as far as stepping cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Next {
    flags: FlagsUse,
    /// It may load what `Paging` holds, which must be read again after it.
    loads_paging: bool,
}

/// Decodes the instruction at `rip` far enough to tell what stepping must
/// know of it. Bytes past an unmapped page are not read: fetching them will
/// fault, and the exception's entry breakpoint catches that.
fn next(memory: &GuestMemoryMmap, cr3: u64, rip: u64) -> Result<Next> {
    let mut bytes = [0u8; 32];
    let n = read_virt(memory, cr3, rip, &mut bytes);
    classify(&bytes[..n])
}

/// One instruction, as far as stepping cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum One {
    Plain(Next),
    /// MOV to SS, of this length.
    MovSs(usize),
}

fn classify_one(bytes: &[u8]) -> One {
    let prefixes = bytes
        .iter()
        .take_while(|b| {
            matches!(b, 0x26 | 0x2e | 0x36 | 0x3e | 0x64 | 0x65 | 0x66 | 0x67 | 0xf0 | 0xf2 | 0xf3 | 0x40..=0x4f)
        })
        .count();
    let plain = |flags, loads_paging| One::Plain(Next { flags, loads_paging });
    match &bytes[prefixes..] {
        [0x9c, ..] => plain(FlagsUse::Push(prefixes as u64 + 1), false),
        [0x9d, ..] => plain(FlagsUse::Load, false),
        // What loads CS without entering the kernel at an entry point (those
        // the stepper sees as entry breakpoints): IRET, SYSRET, SYSENTER and
        // SYSEXIT, far RET, far CALL and JMP (FF /3 and /5). What loads CR3:
        // a move to a control register (taken to be CR3 whichever it names).
        [0xcf, ..] => plain(FlagsUse::Load, true),
        [0x0f, 0x07, ..] => plain(FlagsUse::Sysret, true),
        [0x0f, 0x22 | 0x34 | 0x35, ..] | [0xca | 0xcb, ..] => plain(FlagsUse::Other, true),
        // What loads FS or GS: POP, LFS and LGS, MOV; and their bases alone:
        // WRFSBASE and WRGSBASE, F3 0F AE /2 and /3 on a register.
        [0x0f, 0xa1 | 0xa9 | 0xb4 | 0xb5, ..] => plain(FlagsUse::Other, true),
        [0x8e, modrm, ..] if matches!((modrm >> 3) & 7, 4 | 5) => plain(FlagsUse::Other, true),
        [0x0f, 0xae, modrm, ..] if matches!(modrm >> 3, 0o32 | 0o33) && bytes[..prefixes].contains(&0xf3) => {
            plain(FlagsUse::Other, true)
        }
        [0xff, modrm, ..] if matches!((modrm >> 3) & 7, 3 | 5) => plain(FlagsUse::Other, true),
        // MOV Sreg, r/m with ModRM.reg = 2 (SS). POP SS does not exist in
        // 64-bit mode.
        [0x8e, modrm, rest @ ..] if (modrm >> 3) & 7 == 2 => {
            let (md, rm) = (modrm >> 6, modrm & 7);
            let sib = md != 3 && rm == 4;
            let disp = match (md, rm) {
                (0, 5) => 4,
                (0, 4) if rest.first().is_some_and(|s| s & 7 == 5) => 4,
                (1, _) => 1,
                (2, _) => 4,
                _ => 0,
            };
            One::MovSs(prefixes + 2 + usize::from(sib) + disp)
        }
        _ => plain(FlagsUse::Other, false),
    }
}

/// MOV SS holds the single-step trap until after the next instruction, so a
/// step over it runs both: what matters is then the second one, placed after
/// the first.
fn classify(bytes: &[u8]) -> Result<Next> {
    Ok(match classify_one(bytes) {
        One::Plain(next) => next,
        One::MovSs(len) => match classify_one(&bytes[len.min(bytes.len())..]) {
            One::Plain(Next { flags: FlagsUse::Push(n), loads_paging }) => {
                Next { flags: FlagsUse::Push(len as u64 + n), loads_paging }
            }
            One::Plain(next) => next,
            One::MovSs(_) => bail!("two MOV SS in a row while single-stepping are not supported"),
        },
    })
}

/// What stepping needs of the guest's special registers: where its page
/// tables are, whether its code is 64-bit, and the program that runs, if one
/// does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Paging {
    cr3: u64,
    cs: u16,
    long_mode: bool,
    user: Option<User>,
}

/// The special registers a program's memory operands go by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct User {
    pub cr3: u64,
    pub fs_base: u64,
    pub gs_base: u64,
}

impl Paging {
    fn read(vcpu: &VcpuFd) -> Result<Self> {
        let sregs = vcpu.get_sregs().context("KVM_GET_SREGS")?;
        Ok(Paging {
            cr3: sregs.cr3,
            cs: sregs.cs.selector,
            long_mode: sregs.cs.l == 1,
            // The kernel changes the bases as it switches threads: they are the
            // program's only while it runs.
            user: (sregs.cs.selector & 3 == 3).then_some(User {
                cr3: sregs.cr3,
                fs_base: sregs.fs.base,
                gs_base: sregs.gs.base,
            }),
        })
    }
}

#[derive(Default, Debug)]
pub struct Stats {
    pub steps: u64,
    pub leaps: u64,
    pub rearms: u64,
    pub entries: u64,
    pub scrubbed: u64,
    pub pushf: u64,
}

pub struct Stepper {
    breakpoints: [u64; 4],
    /// The last debug exits (RIP, DR6, whether single-step had been armed
    /// for them), for error reports.
    recent: std::collections::VecDeque<(u64, u64, bool)>,
    armed_now: bool,
    active: bool,
    /// Whether TF may be gone from the guest's RFLAGS, so single-step must be
    /// armed again before the next step.
    rearm: bool,
    /// The next step may complete the instruction of an exit the VMM handled,
    /// and lose TF by that.
    completes_exit: bool,
    /// The RIP after a PUSHF being stepped.
    pushf_next: Option<u64>,
    /// TF was put in R11 for a SYSRET being stepped; take it out again.
    sysret_r11: bool,
    /// The special registers as last read, while nothing since can have
    /// loaded them.
    paging: Option<Paging>,
    /// The leap the guest is on, and its branch count at the start.
    leap: Option<(Leap, u64)>,
    pub stats: Stats,
}

/// The addresses of `ENTRY_POINTS` in `vmlinux`, the kernel image.
pub fn entry_points(vmlinux: &[u8]) -> Result<[u64; 4]> {
    Ok(symbols::lookup(vmlinux, &ENTRY_POINTS)?.try_into().unwrap())
}

impl Stepper {
    pub fn new(breakpoints: [u64; 4]) -> Self {
        Stepper {
            breakpoints,
            recent: std::collections::VecDeque::new(),
            armed_now: false,
            active: false,
            rearm: true,
            completes_exit: false,
            pushf_next: None,
            sysret_r11: false,
            paging: None,
            leap: None,
            stats: Stats::default(),
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// The last debug exits, oldest first, for error reports.
    pub fn recent(&self) -> String {
        self.recent
            .iter()
            .map(|(rip, dr6, armed)| format!("{rip:#x}/dr6 {:#x}{}", dr6 & 0x400f, if *armed { "/armed" } else { "" }))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn set_debug(&self, vcpu: &VcpuFd, on: bool) -> Result<()> {
        let mut debug = kvm_guest_debug::default();
        if on {
            debug.control = KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_SINGLESTEP | KVM_GUESTDBG_USE_HW_BP;
            debug.arch.debugreg[..4].copy_from_slice(&self.breakpoints);
            // L0-L3, execute, one byte; bit 10 is reserved and reads as 1.
            debug.arch.debugreg[7] = 0x400 | 0x55;
        }
        vcpu.set_guest_debug(&debug).context("KVM_SET_GUEST_DEBUG")
    }

    /// The guest itself must not use TF or the debug registers: the trap flag
    /// and DR7 are ours while stepping.
    fn check_guest_debug_state(vcpu: &VcpuFd, regs: &kvm_regs) -> Result<()> {
        if regs.rflags & TF != 0 {
            bail!("the guest set the trap flag at rip {:#x}; guest single-stepping is not supported", regs.rip);
        }
        let dr = vcpu.get_debug_regs().context("KVM_GET_DEBUGREGS")?;
        if dr.dr7 & 0xff != 0 {
            bail!(
                "the guest enabled hardware breakpoints (DR7 {:#x}); guest debug registers are not supported",
                dr.dr7
            );
        }
        Ok(())
    }

    pub fn start(&mut self, vcpu: &VcpuFd, regs: &kvm_regs) -> Result<()> {
        Self::check_guest_debug_state(vcpu, regs)?;
        self.active = true;
        self.rearm = true;
        self.paging = None;
        Ok(())
    }

    /// Something other than a step happened (an exit the VMM handled, an
    /// interrupt it injected): TF may be gone, arm it again, now and after
    /// the step that completes the exit, and the interrupt's delivery loads
    /// CS.
    pub fn disturbed(&mut self) {
        self.rearm = true;
        self.completes_exit = true;
        self.paging = None;
    }

    /// The guest's special registers, read again if something may have loaded
    /// them.
    fn paging(&mut self, vcpu: &VcpuFd) -> Result<Paging> {
        Ok(match self.paging {
            Some(paging) => paging,
            None => *self.paging.insert(Paging::read(vcpu)?),
        })
    }

    /// Where the guest's page tables are, stepping or not.
    pub fn cr3(&mut self, vcpu: &VcpuFd) -> Result<u64> {
        Ok(if self.active { self.paging(vcpu)?.cr3 } else { Paging::read(vcpu)?.cr3 })
    }

    pub fn stop(&mut self, vcpu: &VcpuFd) -> Result<()> {
        self.set_debug(vcpu, false)?;
        self.active = false;
        self.leap = None;
        self.pushf_next = None;
        if self.sysret_r11 {
            bail!("stepping ended with TF still in R11 for a SYSRET");
        }
        // What tells the stepper that one of these was loaded is its own
        // reading of the guest's instructions: had it missed a load of CR3, it
        // decoded what followed through the wrong page tables.
        if let Some(kept) = self.paging.take() {
            let now = Paging::read(vcpu)?;
            if kept != now {
                bail!(
                    "the guest's CR3, CS, FS or GS changed at a step that could not change it: {kept:x?} became {now:x?}"
                );
            }
        }
        let regs = vcpu.get_regs().context("KVM_GET_REGS")?;
        Self::check_guest_debug_state(vcpu, &regs)
    }

    /// The entry points that a leap has breakpoints on, by their place in
    /// `ENTRY_POINTS`: those an exception can take the guest to. It ends before
    /// a SYSCALL or an INT3.
    const LEAP_ENTRIES: [usize; 2] = [1, 2];

    /// Sets out on a leap from here, if there is one: whether the next KVM_RUN
    /// takes the guest to its end, and not one step. Nothing may want to see
    /// the instructions on the way, and no interrupt may be waiting.
    pub fn leap(&mut self, vcpu: &VcpuFd, memory: &GuestMemoryMmap, regs: &kvm_regs, branches: u64) -> Result<bool> {
        let Paging { cr3, long_mode, .. } = self.paging(vcpu)?;
        if !long_mode {
            return Ok(false);
        }
        let entries = Self::LEAP_ENTRIES.map(|i| self.breakpoints[i]);
        let alone = |bytes: &[u8]| match classify_one(bytes) {
            One::Plain(Next { flags, loads_paging }) => loads_paging || flags == FlagsUse::Sysret,
            // It would hold back a breakpoint on the next instruction.
            One::MovSs(_) => true,
        };
        let Some(leap) = leap::plan(regs, &entries, |va, buf| read_virt(memory, cr3, va, buf), alone) else {
            return Ok(false);
        };
        let mut debug = kvm_guest_debug { control: KVM_GUESTDBG_ENABLE | KVM_GUESTDBG_USE_HW_BP, ..Default::default() };
        let [(a, _), (b, _)] = leap.ends;
        debug.arch.debugreg[..4].copy_from_slice(&[a, b, entries[0], entries[1]]);
        debug.arch.debugreg[7] = 0x400 | 0x55;
        vcpu.set_guest_debug(&debug).context("KVM_SET_GUEST_DEBUG")?;
        self.leap = Some((leap, branches));
        // That took TF away. And an exit the VMM handled is completed on the
        // way, before any step.
        self.rearm = true;
        self.completes_exit = false;
        self.pushf_next = None;
        self.armed_now = false;
        Ok(true)
    }

    /// Whether the last KVM_RUN was a leap whose end has not been seen to.
    pub fn leaping(&self) -> bool {
        self.leap.is_some()
    }

    /// That leap as one gone astray, which left the guest here.
    pub fn astray(&self, rip: u64, branches: u64) -> Option<Missed> {
        self.leap.map(|(leap, from)| Missed::Astray { leap, from, branches, rip })
    }

    /// Before each stepping KVM_RUN: note a PUSHF about to run, and arm the
    /// trap flag at the current RIP when it may be gone. (KVM sets TF only
    /// when told to, at the RIP it is told about; IRET, POPF and SYSRET load
    /// RFLAGS without it, and event delivery clears it.)
    /// Returns the program the step belongs to, if it is one's.
    pub fn before_step(&mut self, vcpu: &VcpuFd, memory: &GuestMemoryMmap, regs: &kvm_regs) -> Result<Option<User>> {
        self.leap = None;
        let paging = self.paging(vcpu)?;
        if !paging.long_mode {
            bail!("stepping outside 64-bit mode (CS {:#x}) is not supported", paging.cs);
        }
        let Next { flags, loads_paging } = next(memory, paging.cr3, regs.rip)?;
        if loads_paging {
            self.paging = None;
        }
        self.pushf_next = match flags {
            FlagsUse::Push(len) => Some(regs.rip + len),
            FlagsUse::Load | FlagsUse::Sysret | FlagsUse::Other => None,
        };
        if flags == FlagsUse::Sysret {
            // SYSRET traps right after itself when the RFLAGS it loads has TF.
            // Setting registers drops KVM's TF, so arm single-step again too.
            let mut with_tf = *regs;
            with_tf.r11 |= TF;
            vcpu.set_regs(&with_tf).context("KVM_SET_REGS")?;
            self.sysret_r11 = true;
            self.rearm = true;
        }
        self.armed_now = self.rearm;
        if self.rearm {
            self.set_debug(vcpu, true)?;
            self.stats.rearms += 1;
        }
        // After this instruction runs, TF must be put back if it loads RFLAGS,
        // or if KVM completes it for an exit.
        self.rearm = flags == FlagsUse::Load || std::mem::take(&mut self.completes_exit);
        Ok(paging.user)
    }

    /// Handles a KVM_EXIT_DEBUG while stepping: a step completed (DR6.BS),
    /// the guest reached an entry point or a leap's end (DR6.Bn), or both.
    /// Returns the registers as the guest now has them.
    pub fn after_debug_exit(
        &mut self,
        vcpu: &VcpuFd,
        memory: &GuestMemoryMmap,
        dr6: u64,
        regs: &kvm_regs,
        branches: u64,
    ) -> Result<kvm_regs> {
        if self.recent.len() == 24 {
            self.recent.pop_front();
        }
        self.recent.push_back((regs.rip, dr6, self.armed_now));
        let stepped = dr6 & DR6_BS != 0;
        let entry = match self.leap.take() {
            None => (0..4).find(|i| dr6 & (1 << i) != 0 && regs.rip == self.breakpoints[*i]),
            Some((leap, from)) => {
                self.stats.leaps += 1;
                let end = leap.ends.iter().find(|(at, _)| *at == regs.rip);
                // An exception on the way comes before the branch.
                let retired = end.map_or(0, |(_, retired)| *retired);
                if branches - from != retired {
                    return Err(Missed::Astray { leap, from, branches, rip: regs.rip }.into());
                }
                if end.is_some() {
                    return Ok(*regs);
                }
                Self::LEAP_ENTRIES.into_iter().find(|i| regs.rip == self.breakpoints[*i])
            }
        };
        if !stepped && entry.is_none() {
            bail!("unexpected debug exit: dr6 {dr6:#x} at rip {:#x}", regs.rip);
        }
        if stepped {
            self.stats.steps += 1;
            if self.pushf_next.take() == Some(regs.rip) {
                // The PUSHF ran: its image (2 or 8 bytes) is at the new RSP.
                if clear_tf_at(memory, self.paging(vcpu)?.cr3, regs.rsp)? {
                    self.stats.pushf += 1;
                }
            }
        }
        let mut regs = *regs;
        if self.sysret_r11 {
            // R11 as the guest would have it: its RFLAGS image without our TF.
            regs.r11 &= !TF;
            vcpu.set_regs(&regs).context("KVM_SET_REGS")?;
            self.sysret_r11 = false;
            self.rearm = true;
        }
        if let Some(i) = entry {
            self.stats.entries += 1;
            // Entering the kernel loaded CS.
            self.paging = None;
            match IMAGES[i] {
                FlagsImage::R11 => {
                    if regs.r11 & TF != 0 {
                        regs.r11 &= !TF;
                        self.stats.scrubbed += 1;
                    }
                }
                FlagsImage::Stack(offset) => {
                    if clear_tf_at(memory, self.paging(vcpu)?.cr3, regs.rsp + offset)? {
                        self.stats.scrubbed += 1;
                    }
                }
            }
            // Resume past the breakpoint. Setting the registers away from the
            // RIP single-step was armed at drops TF, so arm it again.
            regs.rflags |= RF;
            vcpu.set_regs(&regs).context("KVM_SET_REGS")?;
            self.pushf_next = None;
            self.rearm = true;
        }
        Ok(regs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_the_instructions_that_save_or_load_rflags() {
        let c = |b: &[u8]| classify(b).unwrap().flags;
        assert_eq!(c(&[0x9c, 0x58]), FlagsUse::Push(1)); // pushf; pop %rax
        assert_eq!(c(&[0x66, 0x9c]), FlagsUse::Push(2)); // pushfw
        assert_eq!(c(&[0x9d]), FlagsUse::Load); // popf
        assert_eq!(c(&[0x48, 0xcf]), FlagsUse::Load); // iretq
        assert_eq!(c(&[0x48, 0x0f, 0x07]), FlagsUse::Sysret); // sysretq
        assert_eq!(c(&[0x0f, 0x07]), FlagsUse::Sysret); // sysretl
        assert_eq!(c(&[0x0f, 0x05]), FlagsUse::Other); // syscall
        assert_eq!(c(&[0x48, 0x89, 0x9c, 0x24, 0x10]), FlagsUse::Other); // 0x9c as a ModRM byte
        assert_eq!(c(&[0xe8, 0x9c, 0x9d, 0, 0]), FlagsUse::Other); // call with 0x9c in its offset
        assert_eq!(c(&[]), FlagsUse::Other); // unmapped
    }

    #[test]
    fn a_step_over_mov_ss_is_judged_by_the_next_instruction() {
        let c = |b: &[u8]| classify(b).unwrap().flags;
        assert_eq!(c(&[0x8e, 0xd0, 0x9c]), FlagsUse::Push(3)); // mov %eax,%ss; pushf
        assert_eq!(c(&[0x8e, 0x54, 0x24, 0x10, 0x9c]), FlagsUse::Push(5)); // mov 0x10(%rsp),%ss; pushf
        assert_eq!(c(&[0x8e, 0x15, 1, 2, 3, 4, 0x9d]), FlagsUse::Load); // mov disp(%rip),%ss; popf
        assert_eq!(c(&[0x8e, 0x14, 0x25, 1, 2, 3, 4, 0x9c]), FlagsUse::Push(8)); // mov abs32,%ss via SIB
        assert_eq!(c(&[0x8e, 0x50, 0x08, 0x0f, 0x07]), FlagsUse::Sysret); // mov 8(%rax),%ss; sysret
        assert_eq!(c(&[0x8e, 0xd8, 0x9c]), FlagsUse::Other); // mov %eax,%ds is not MOV SS
        assert_eq!(c(&[0x8e, 0xd0]), FlagsUse::Other); // the next instruction is unmapped
        assert!(classify(&[0x8e, 0xd0, 0x8e, 0xd0]).is_err());
    }

    #[test]
    fn knows_the_instructions_that_load_what_paging_holds() {
        let loads = |b: &[u8]| classify(b).unwrap().loads_paging;
        assert!(loads(&[0x0f, 0x22, 0xd8])); // mov %rax,%cr3
        assert!(loads(&[0x41, 0x0f, 0x22, 0xdc])); // mov %r12,%cr3
        assert!(loads(&[0x0f, 0x22, 0xe0])); // mov %rax,%cr4: taken for one too
        assert!(loads(&[0x48, 0xcf])); // iretq
        assert!(loads(&[0x48, 0x0f, 0x07])); // sysretq
        assert!(loads(&[0x0f, 0x07])); // sysretl, to 32-bit code
        assert!(loads(&[0x0f, 0x34])); // sysenter
        assert!(loads(&[0x48, 0x0f, 0x35])); // sysexitq
        assert!(loads(&[0xcb])); // lret
        assert!(loads(&[0x48, 0xca, 0x08, 0x00])); // lretq $8
        assert!(loads(&[0xff, 0x2c, 0x24])); // ljmp *(%rsp)
        assert!(loads(&[0x48, 0xff, 0x18])); // lcall *(%rax)
        assert!(loads(&[0x8e, 0xd0, 0x48, 0xcf])); // mov %eax,%ss; iretq
        assert!(loads(&[0x8e, 0xe0])); // mov %eax,%fs
        assert!(loads(&[0x0f, 0xa9])); // pop %gs
        assert!(!loads(&[0x8e, 0xd8])); // mov %eax,%ds
        assert!(loads(&[0xf3, 0x48, 0x0f, 0xae, 0xd0])); // wrfsbase %rax
        assert!(loads(&[0xf3, 0x48, 0x0f, 0xae, 0xdb])); // wrgsbase %rbx
        assert!(!loads(&[0xf3, 0x48, 0x0f, 0xae, 0xc0])); // rdfsbase %rax
        assert!(!loads(&[0x0f, 0xae, 0x10])); // ldmxcsr (%rax)
        assert!(!loads(&[0xff, 0xe0])); // jmp *%rax
        assert!(!loads(&[0xff, 0x10])); // call *(%rax)
        assert!(!loads(&[0xff, 0x30])); // push (%rax)
        assert!(!loads(&[0xc3])); // ret
        assert!(!loads(&[0x9d])); // popf
        assert!(!loads(&[0x0f, 0x20, 0xd8])); // mov %cr3,%rax
        assert!(!loads(&[0x0f, 0x05])); // syscall: seen at its entry breakpoint
        assert!(!loads(&[0x0f, 0x01, 0xf8])); // swapgs
        assert!(!loads(&[0xc5, 0xf8, 0x77])); // vzeroupper
    }
}
