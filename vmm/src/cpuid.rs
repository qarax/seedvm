//! The CPUID the guest sees: what KVM supports, minus everything that would
//! let the guest observe host time, host randomness or host performance
//! counters, or that it would use behind our back (a local APIC, KVM's
//! paravirtual features).

use anyhow::{Context, Result};
use kvm_bindings::{CpuId, KVM_MAX_CPUID_ENTRIES, kvm_cpuid_entry2};
use kvm_ioctls::Kvm;

const fn bit(n: u32) -> u32 {
    1 << n
}

// Leaf 1 EDX.
const TSC: u32 = bit(4);
const MCE: u32 = bit(7);
const APIC: u32 = bit(9);
const MCA: u32 = bit(14);
const DS: u32 = bit(21);
const ACPI_THERMAL: u32 = bit(22);
const HTT: u32 = bit(28);
const TM: u32 = bit(29);
const PBE: u32 = bit(31);
// Leaf 1 ECX.
const DTES64: u32 = bit(2);
const MONITOR: u32 = bit(3);
const DS_CPL: u32 = bit(4);
const VMX: u32 = bit(5);
const SMX: u32 = bit(6);
const EST: u32 = bit(7);
const TM2: u32 = bit(8);
const XTPR: u32 = bit(14);
const PDCM: u32 = bit(15);
const X2APIC: u32 = bit(21);
const TSC_DEADLINE: u32 = bit(24);
const RDRAND: u32 = bit(30);
// Leaf 7 subleaf 0 EBX.
const TSC_ADJUST: u32 = bit(1);
const SGX: u32 = bit(2);
const HLE: u32 = bit(4);
const RTM: u32 = bit(11);
const PQM: u32 = bit(12);
const PQE: u32 = bit(15);
const RDSEED: u32 = bit(18);
const INTEL_PT: u32 = bit(25);
// Leaf 7 subleaf 0 ECX.
const WAITPKG: u32 = bit(5);
const RDPID: u32 = bit(22);
const SGX_LC: u32 = bit(30);
// Leaf 7 subleaf 0 EDX.
const RTM_ALWAYS_ABORT: u32 = bit(11);
const TSX_FORCE_ABORT: u32 = bit(13);
const HYBRID: u32 = bit(15);
// Leaf 0x8000_0001 EDX.
const RDTSCP: u32 = bit(27);
// Leaf 0x8000_0007 EDX.
const INVARIANT_TSC: u32 = bit(8);

/// What each leaf loses, as (EAX, EBX, ECX, EDX) masks of bits to clear.
fn cleared(entry: &kvm_cpuid_entry2) -> [u32; 4] {
    match (entry.function, entry.index) {
        (0x1, _) => [
            0,
            // Initial APIC ID and logical processor count: one CPU, ID 0.
            0xffff_0000,
            // No time stamp deadline or x2APIC, no RDRAND (host entropy), no
            // perfmon capabilities MSR, and no VMX, thermal or debug-store
            // features we do not emulate.
            DTES64 | MONITOR | DS_CPL | VMX | SMX | EST | TM2 | XTPR | PDCM | X2APIC | TSC_DEADLINE | RDRAND,
            // No TSC, no local APIC, no machine checks, no hyperthreading,
            // no thermal monitoring or debug store.
            TSC | MCE | APIC | MCA | DS | ACPI_THERMAL | HTT | TM | PBE,
        ],
        // Thermal and power management: APIC timer, HWP, EPB.
        (0x6, _) => [!0, !0, !0, !0],
        (0x7, 0) => [
            0,
            // No TSC adjust MSR, SGX, TSX (its aborts depend on host
            // interrupts), resource monitoring, RDSEED or processor trace.
            TSC_ADJUST | SGX | HLE | RTM | PQM | PQE | RDSEED | INTEL_PT,
            // No TPAUSE/UMWAIT (TSC deadlines), RDPID (reads TSC_AUX).
            WAITPKG | RDPID | SGX_LC,
            RTM_ALWAYS_ABORT | TSX_FORCE_ABORT | HYBRID,
        ],
        // Architectural performance monitoring: the guest has no vPMU.
        (0xa, _) => [!0, !0, !0, !0],
        // x2APIC topology: the x2APIC ID is 0.
        (0xb | 0x1f, _) => [0, 0, 0, !0],
        // SGX, processor trace, TSC/crystal ratio, processor frequency.
        (0x12 | 0x14 | 0x15 | 0x16, _) => [!0, !0, !0, !0],
        (0x8000_0001, _) => [0, 0, 0, RDTSCP],
        (0x8000_0007, _) => [0, 0, 0, INVARIANT_TSC],
        _ => [0, 0, 0, 0],
    }
}

/// KVM's own leaves at 0x4000_0000: its signature and every paravirtual
/// feature (kvmclock, steal time, async PF, PV EOI, PV IPI, ...).
fn is_kvm_leaf(entry: &kvm_cpuid_entry2) -> bool {
    (0x4000_0000..=0x4000_00ff).contains(&entry.function)
}

pub fn guest_cpuid(kvm: &Kvm) -> Result<CpuId> {
    let supported = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).context("KVM_GET_SUPPORTED_CPUID")?;
    let entries: Vec<kvm_cpuid_entry2> = supported
        .as_slice()
        .iter()
        .filter(|entry| !is_kvm_leaf(entry))
        .map(|entry| {
            let [eax, ebx, ecx, edx] = cleared(entry);
            kvm_cpuid_entry2 {
                eax: entry.eax & !eax,
                ebx: entry.ebx & !ebx,
                ecx: entry.ecx & !ecx,
                edx: entry.edx & !edx,
                ..*entry
            }
        })
        .collect();
    CpuId::from_entries(&entries).map_err(|e| anyhow::anyhow!("building the guest CPUID: {e:?}"))
}
