//! Leaps: how the stepper crosses the instructions up to and with the next
//! conditional branch in one run of the guest, and not one by one.
//!
//! An exact stop is right after a conditional branch, so only what follows
//! one matters. From RIP the code is decoded ahead, along jumps and calls
//! whose target it names, to the next conditional branch. An execute
//! breakpoint on each of the two instructions that can follow it stops the
//! guest one branch further on, without the trap flag and what comes with it
//! (exact.rs). Where the way ahead cannot be told from the code, or the
//! stepper must see an instruction for itself, the leap ends before that one.
//!
//! The code may change after it was decoded: a guest that patches the very
//! instructions it is about to run, as Linux does at boot, leaves the way, and
//! may run past the leap's ends. A leap leaves nothing in the guest, so
//! wherever that is, the guest is right, only perhaps too far on. How many
//! branches it retires to each end is known beforehand, so too many show in
//! the count, and the run starts over, without leaps. As many by another way
//! would not show, and do not matter, but for where a stop is due: that is at
//! the first instruction after its branch and no later. So the last branch
//! before a stop is never leapt over, but stepped to.

use iced_x86::{Code, Decoder, DecoderOptions, Instruction, OpKind, Register};
use kvm_bindings::kvm_regs;

/// The instructions decoded ahead, at most: a leap that finds no branch in
/// them ends after them.
const LONGEST: usize = 64;

/// Where a leap ends, and the conditional branches retired by then. The second
/// is the first again if there is only one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leap {
    pub ends: [(u64, u64); 2],
}

/// Plans a leap from `regs.rip`; none if the instruction there has to be
/// stepped. `read` reads guest virtual memory up to the first unmapped page,
/// and returns how much. `alone` says of an instruction's bytes whether the
/// stepper must see it. `entries` are the breakpoints set beside the leap's.
pub fn plan(
    regs: &kvm_regs,
    entries: &[u64],
    read: impl Fn(u64, &mut [u8]) -> usize,
    alone: impl Fn(&[u8]) -> bool,
) -> Option<Leap> {
    let start = regs.rip;
    let mut path = Vec::with_capacity(LONGEST);
    let mut code = [0u8; 128];
    let (mut from, mut len) = (start, read(start, &mut code));
    let mut ip = start;
    let ends = loop {
        if path.len() == LONGEST {
            break [(ip, 0); 2];
        }
        // An instruction has at most 15 bytes; what stepping asks about one
        // takes in the next as well.
        if !(from..from + 96).contains(&ip) {
            (from, len) = (ip, read(ip, &mut code));
        }
        let bytes = &code[((ip - from) as usize).min(len)..len];
        let i = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE).decode();
        if i.is_invalid() || alone(bytes) {
            break [(ip, 0); 2];
        }
        let next = if i.is_jcc_short_or_near() {
            // The guest stops at an end the first time it comes there, which
            // is before the branch if it is on the way.
            break [i.near_branch_target(), i.next_ip()]
                .map(|end| (end, u64::from(!path[..].contains(&end) && end != ip)));
        } else if i.is_jmp_short_or_near() || i.is_call_near() {
            i.near_branch_target()
        } else if runs_on(&i) {
            i.next_ip()
        } else if ip == start
            && let Some(target) = indirect(&i, regs, &read)
        {
            target
        } else {
            break [(ip, 0); 2];
        };
        path.push(ip);
        ip = next;
    };
    // The guest would stop where it is, before it ran anything.
    let here = |at: u64| at == start;
    (!ends.iter().any(|(end, _)| here(*end)) && !entries.iter().copied().any(here)).then_some(Leap { ends })
}

/// Whether the instruction can only go on to the one after it, or fault. What
/// iced calls a call are the SYSCALL and VMCALL kinds too.
fn runs_on(i: &Instruction) -> bool {
    use iced_x86::FlowControl::*;
    match i.flow_control() {
        Next => true,
        UnconditionalBranch | IndirectBranch | ConditionalBranch | Return | Call | IndirectCall | Interrupt
        | XbeginXabortXend | Exception => false,
    }
}

/// Where a near return, or a jump or call through a register or memory, goes
/// if it is the next instruction to run.
fn indirect(i: &Instruction, regs: &kvm_regs, read: &impl Fn(u64, &mut [u8]) -> usize) -> Option<u64> {
    let load = |va| {
        let mut word = [0u8; 8];
        (read(va, &mut word) == 8).then(|| u64::from_le_bytes(word))
    };
    if matches!(i.code(), Code::Retnq | Code::Retnq_imm16) {
        return load(regs.rsp);
    }
    if !matches!(i.code(), Code::Jmp_rm64 | Code::Call_rm64) {
        return None;
    }
    match i.op0_kind() {
        OpKind::Register => general(i.op0_register(), regs),
        // (FS and GS have bases that only the special registers tell.)
        _ => load(i.virtual_address(0, 0, |reg, _, _| general(reg, regs))?),
    }
}

/// The value of a general register, or the base of a segment that has none.
pub fn general(reg: Register, regs: &kvm_regs) -> Option<u64> {
    Some(match reg.full_register() {
        Register::RAX => regs.rax,
        Register::RBX => regs.rbx,
        Register::RCX => regs.rcx,
        Register::RDX => regs.rdx,
        Register::RSI => regs.rsi,
        Register::RDI => regs.rdi,
        Register::RSP => regs.rsp,
        Register::RBP => regs.rbp,
        Register::R8 => regs.r8,
        Register::R9 => regs.r9,
        Register::R10 => regs.r10,
        Register::R11 => regs.r11,
        Register::R12 => regs.r12,
        Register::R13 => regs.r13,
        Register::R14 => regs.r14,
        Register::R15 => regs.r15,
        Register::ES | Register::CS | Register::SS | Register::DS => 0,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plans from the start of `code`, which is at 0x1000.
    fn from(code: &[u8], regs: kvm_regs) -> Option<Leap> {
        let read = |va: u64, buf: &mut [u8]| {
            let Some(rest) = va.checked_sub(0x1000).and_then(|at| code.get(at as usize..)) else { return 0 };
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            n
        };
        plan(&kvm_regs { rip: 0x1000, ..regs }, &[0x9000], read, |bytes| bytes[0] == 0xcf)
    }

    fn ends(code: &[u8]) -> Option<[(u64, u64); 2]> {
        from(code, kvm_regs::default()).map(|leap| leap.ends)
    }

    #[test]
    fn it_ends_on_either_side_of_the_next_branch() {
        // nop; jne +2
        assert_eq!(ends(&[0x90, 0x75, 0x02]), Some([(0x1005, 1), (0x1003, 1)]));
        // jmp +1; (hlt); nop; je -6, which is the hlt
        assert_eq!(ends(&[0xeb, 0x01, 0xf4, 0x90, 0x74, 0xfc]), Some([(0x1002, 1), (0x1006, 1)]));
        // call +0; pop %rax; jb +0: both sides are one
        assert_eq!(ends(&[0xe8, 0, 0, 0, 0, 0x58, 0x72, 0]), Some([(0x1008, 1); 2]));
    }

    #[test]
    fn a_loop_entered_from_above_is_stopped_at_its_head_first() {
        // nop; 1: nop; nop; jne 1b
        assert_eq!(ends(&[0x90, 0x90, 0x90, 0x75, 0xfc]), Some([(0x1001, 0), (0x1005, 1)]));
        // nop; 1: jne 1b
        assert_eq!(ends(&[0x90, 0x75, 0xfe]), Some([(0x1001, 0), (0x1003, 1)]));
        // 1: nop; jne 1b: the guest is at an end already
        assert_eq!(ends(&[0x90, 0x75, 0xfd]), None);
    }

    #[test]
    fn it_ends_before_what_must_be_stepped() {
        assert_eq!(ends(&[0x90, 0xc3]), Some([(0x1001, 0); 2])); // nop; ret
        assert_eq!(ends(&[0x90, 0x0f, 0x05]), Some([(0x1001, 0); 2])); // nop; syscall
        assert_eq!(ends(&[0x90, 0xcc]), Some([(0x1001, 0); 2])); // nop; int3
        assert_eq!(ends(&[0x90, 0xe2, 0x10]), Some([(0x1001, 0); 2])); // nop; loop
        assert_eq!(ends(&[0x90, 0xe3, 0x10]), Some([(0x1001, 0); 2])); // nop; jrcxz
        assert_eq!(ends(&[0x90, 0xcf]), Some([(0x1001, 0); 2])); // nop; what `alone` names
        assert_eq!(ends(&[0x90]), Some([(0x1001, 0); 2])); // nop; unmapped
        assert_eq!(ends(&[0x0f, 0x05]), None);
        assert_eq!(ends(&[0xe2, 0x10]), None);
        assert_eq!(ends(&[]), None);
        assert_eq!(ends(&[0x90; 100]), Some([(0x1040, 0); 2]));
    }

    #[test]
    fn it_follows_an_indirect_jump_that_comes_first() {
        // jmp *%rax; (hlt); nop; jne +0
        let code = [0xff, 0xe0, 0xf4, 0x90, 0x75, 0];
        let leap = from(&code, kvm_regs { rax: 0x1003, ..Default::default() }).unwrap();
        assert_eq!(leap.ends, [(0x1006, 1); 2]);
        // ret, to the address after it; nop; jne +0
        let code = [0xc3, 0x09, 0x10, 0, 0, 0, 0, 0, 0, 0x90, 0x75, 0];
        let leap = from(&code, kvm_regs { rsp: 0x1001, ..Default::default() }).unwrap();
        assert_eq!(leap.ends, [(0x100c, 1); 2]);
        // ret, with its stack unmapped
        assert_eq!(from(&code, kvm_regs { rsp: 0x8000, ..Default::default() }), None);
        // jmp *%gs:(%rax)
        assert_eq!(ends(&[0x65, 0xff, 0x20]), None);
    }

    #[test]
    fn it_does_not_start_on_an_entry_point() {
        let read = |_: u64, buf: &mut [u8]| {
            buf.copy_from_slice(&[0x90, 0x75, 0x02].repeat(64)[..buf.len()]);
            buf.len()
        };
        assert_eq!(plan(&kvm_regs { rip: 0x9000, ..Default::default() }, &[0x9000], read, |_| false), None);
    }
}
