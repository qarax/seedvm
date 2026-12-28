//! Which MSRs the guest may touch, and how each access is handled.
//!
//! KVM's MSR filter denies everything by default and allows only the MSRs in
//! `DECISIONS` that KVM handles itself (each holds guest state only). Every
//! other access exits to the VMM: the ones with a decision here get it, and
//! any other one stops the VMM with an error naming the MSR. So no MSR the
//! guest uses goes unexamined.

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    KVM_CAP_X86_USER_SPACE_MSR, KVM_MSR_EXIT_REASON_FILTER, KVM_MSR_EXIT_REASON_INVAL, KVM_MSR_EXIT_REASON_UNKNOWN,
    kvm_enable_cap,
};
use kvm_ioctls::{MsrExitReason, MsrFilterDefaultAction, MsrFilterRange, MsrFilterRangeFlags, VmFd};

/// What happens when the guest reads or writes an MSR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    /// KVM handles the access in the kernel.
    Kvm,
    /// The VMM injects #GP, as a CPU without the MSR would.
    Fault,
}

struct Decision {
    index: u32,
    name: &'static str,
    read: Rule,
    write: Rule,
}

const fn kvm(index: u32, name: &'static str) -> Decision {
    Decision { index, name, read: Rule::Kvm, write: Rule::Kvm }
}

/// Every MSR the guest may access. The KVM-handled ones hold only guest
/// state or a value KVM fixes when the vCPU is created: none reflects host
/// time, host counters or anything else that varies between runs.
const DECISIONS: &[Decision] = &[
    // Long mode, system calls and segment bases.
    kvm(0xc000_0080, "IA32_EFER"),
    kvm(0xc000_0081, "IA32_STAR"),
    kvm(0xc000_0082, "IA32_LSTAR"),
    kvm(0xc000_0083, "IA32_CSTAR"),
    kvm(0xc000_0084, "IA32_FMASK"),
    kvm(0xc000_0100, "IA32_FS_BASE"),
    kvm(0xc000_0101, "IA32_GS_BASE"),
    kvm(0xc000_0102, "IA32_KERNEL_GS_BASE"),
    kvm(0x174, "IA32_SYSENTER_CS"),
    kvm(0x175, "IA32_SYSENTER_ESP"),
    kvm(0x176, "IA32_SYSENTER_EIP"),
    // There is no local APIC, so the MSR does not exist: #GP, which is what
    // Linux's rdmsr_safe() probe in check_x2apic() expects.
    Decision { index: 0x1b, name: "IA32_APIC_BASE", read: Rule::Fault, write: Rule::Fault },
    // KVM's per-vCPU software value (0: nothing locked or enabled).
    kvm(0x3a, "IA32_FEATURE_CONTROL"),
    // The guest's CPU has no speculation controls (cpuid.rs): #GP, as on a
    // CPU without them.
    Decision { index: 0x48, name: "IA32_SPEC_CTRL", read: Rule::Fault, write: Rule::Fault },
    // Microcode revision: KVM returns a fixed per-vCPU value and drops guest
    // writes (Linux writes 0, runs CPUID, then reads it).
    kvm(0x8b, "IA32_BIOS_SIGN_ID"),
    // KVM fixes it from what the host CPU is not vulnerable to, and the
    // guest's CPU does not have it (cpuid.rs): #GP.
    Decision { index: 0x10a, name: "IA32_ARCH_CAPABILITIES", read: Rule::Fault, write: Rule::Fault },
    // Read-only KVM software value (advertises CPUID faulting).
    kvm(0xce, "MSR_PLATFORM_INFO"),
    // KVM's software CPUID-faulting switch.
    kvm(0x140, "MSR_MISC_FEATURES_ENABLES"),
    // KVM's per-vCPU software value.
    kvm(0x1a0, "IA32_MISC_ENABLE"),
    // Memory types.
    kvm(0x277, "IA32_PAT"),
    // Supervisor XSAVE state components. The guest's CPU has no XSAVES
    // (cpuid.rs), so it has no such MSR: #GP, as on a CPU without XSAVES.
    Decision { index: 0xda0, name: "IA32_XSS", read: Rule::Fault, write: Rule::Fault },
];

/// Names of MSRs that must never be accessed, for clearer errors.
const FORBIDDEN_NAMES: &[(u32, &str)] = &[
    (0x10, "IA32_TIME_STAMP_COUNTER (host time)"),
    (0x3b, "IA32_TSC_ADJUST (host time)"),
    (0x6e0, "IA32_TSC_DEADLINE (host time)"),
    (0xe7, "IA32_MPERF (host counter)"),
    (0xe8, "IA32_APERF (host counter)"),
];

/// The MSRs a snapshot holds: every one KVM handles for the guest, which are
/// all the guest can reach (the filter sends any other access to the VMM,
/// which keeps no MSR). EFER, FS_BASE and GS_BASE are not among them: they
/// travel in the special registers (KVM_GET_SREGS).
pub fn guest_state() -> impl Iterator<Item = u32> {
    const IN_SREGS: [u32; 3] = [0xc000_0080, 0xc000_0100, 0xc000_0101];
    DECISIONS
        .iter()
        .filter(|d| (d.read == Rule::Kvm || d.write == Rule::Kvm) && !IN_SREGS.contains(&d.index))
        .map(|d| d.index)
}

fn decision(index: u32) -> Option<&'static Decision> {
    DECISIONS.iter().find(|d| d.index == index)
}

fn name(index: u32) -> &'static str {
    match decision(index) {
        Some(d) => d.name,
        None => FORBIDDEN_NAMES.iter().find(|(i, _)| *i == index).map_or("no decision", |(_, n)| n),
    }
}

/// The filter's two windows, which cover every index in `DECISIONS`.
const WINDOWS: [u32; 2] = [0x0000_0000, 0xc000_0000];
const WINDOW_MSRS: u32 = 0x2000;

fn bitmap(base: u32, allowed: impl Fn(&Decision) -> bool) -> Vec<u8> {
    let mut bits = vec![0u8; (WINDOW_MSRS / 8) as usize];
    for d in DECISIONS.iter().filter(|d| allowed(d)) {
        if (base..base + WINDOW_MSRS).contains(&d.index) {
            let offset = d.index - base;
            bits[(offset / 8) as usize] |= 1 << (offset % 8);
        }
    }
    bits
}

/// Turns on MSR exits to user space and installs the filter; KVM can do
/// both (doctor::kvm_capabilities).
pub fn install(vm: &VmFd) -> Result<()> {
    let mut cap = kvm_enable_cap { cap: KVM_CAP_X86_USER_SPACE_MSR, ..Default::default() };
    cap.args[0] = u64::from(KVM_MSR_EXIT_REASON_INVAL | KVM_MSR_EXIT_REASON_UNKNOWN | KVM_MSR_EXIT_REASON_FILTER);
    vm.enable_cap(&cap).context("enabling KVM_CAP_X86_USER_SPACE_MSR")?;

    let bitmaps: Vec<(u32, MsrFilterRangeFlags, Vec<u8>)> = WINDOWS
        .iter()
        .flat_map(|&base| {
            [
                (base, MsrFilterRangeFlags::READ, bitmap(base, |d| d.read == Rule::Kvm)),
                (base, MsrFilterRangeFlags::WRITE, bitmap(base, |d| d.write == Rule::Kvm)),
            ]
        })
        .collect();
    let ranges: Vec<MsrFilterRange> = bitmaps
        .iter()
        .map(|(base, flags, bits)| MsrFilterRange { flags: *flags, base: *base, msr_count: WINDOW_MSRS, bitmap: bits })
        .collect();
    vm.set_msr_filter(MsrFilterDefaultAction::DENY, &ranges).context("KVM_X86_SET_MSR_FILTER")?;
    Ok(())
}

fn describe(reason: MsrExitReason) -> &'static str {
    if reason.contains(MsrExitReason::Filter) {
        "denied by the filter"
    } else if reason.contains(MsrExitReason::Unknown) {
        "unknown to KVM"
    } else {
        "an invalid access according to KVM"
    }
}

/// An access that exited to the VMM: Ok when its decision is to fault (the
/// caller then injects #GP), an error naming the MSR otherwise.
fn check_fault(rule: Option<Rule>, access: &str, index: u32, reason: MsrExitReason) -> Result<()> {
    match rule {
        Some(Rule::Fault) => Ok(()),
        Some(Rule::Kvm) => bail!(
            "guest {access} of MSR {index:#x} ({}) was {}, but KVM should have handled it",
            name(index),
            describe(reason)
        ),
        None => bail!("guest {access} of MSR {index:#x} ({}), {}", name(index), describe(reason)),
    }
}

/// A guest RDMSR that exited: Ok means inject #GP.
pub fn read_faults(index: u32, reason: MsrExitReason) -> Result<()> {
    check_fault(decision(index).map(|d| d.read), "read", index, reason)
}

/// A guest WRMSR that exited: Ok means inject #GP.
pub fn write_faults(index: u32, value: u64, reason: MsrExitReason) -> Result<()> {
    check_fault(decision(index).map(|d| d.write), &format!("write of {value:#x}"), index, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_decision_is_inside_a_filter_window() {
        for d in DECISIONS {
            assert!(
                WINDOWS.iter().any(|base| (*base..*base + WINDOW_MSRS).contains(&d.index)),
                "MSR {:#x} ({}) is outside the filter windows",
                d.index,
                d.name
            );
        }
    }

    #[test]
    fn bitmaps_allow_exactly_the_kvm_handled_msrs() {
        let low = bitmap(0, |d| d.read == Rule::Kvm);
        assert_eq!(low[0x277 / 8] & (1 << (0x277 % 8)), 1 << (0x277 % 8));
        assert_eq!(low[0x10 / 8] & (1 << (0x10 % 8)), 0);
        let high = bitmap(0xc000_0000, |d| d.write == Rule::Kvm);
        assert_eq!(high[0x80 / 8] & (1 << (0x80 % 8)), 1 << (0x80 % 8));
        let allowed: u32 = low.iter().chain(high.iter()).map(|b| b.count_ones()).sum();
        assert_eq!(allowed as usize, DECISIONS.iter().filter(|d| d.read == Rule::Kvm).count());
    }
}
