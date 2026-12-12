//! The CPUID the guest sees: what KVM supports, minus everything that would
//! let the guest observe host time, host randomness or host performance
//! counters, or that it would use behind our back (a local APIC, KVM's
//! paravirtual features).
//!
//! The caches are seedvm's own description (`CACHE_LEAVES`), not the host's:
//! they are what the host's leaves say about the machine rather than what
//! its instructions do, and a hypervisor above seedvm invents its own (QEMU
//! gives a guest that has the host's CPU a 4 MiB L2 cache and no cache
//! descriptors). Programs read them (the kernel prints them, glibc sizes
//! memcpy by them), so with the host's, a run inside a VM would differ from
//! the same run on the machine itself.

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

/// The caches and TLBs the guest is told it has: the i7-8750H's (the CPU
/// seedvm was built on), whatever the host says of its own. Each is
/// (leaf, subleaf, [EAX, EBX, ECX, EDX]).
const CACHE_LEAVES: [(u32, u32, [u32; 4]); 7] = [
    // Cache and TLB descriptors.
    (0x2, 0, [0x7603_6301, 0x00f0_b5ff, 0, 0x00c3_0000]),
    // L1 data and instruction (32 KiB, 8 ways), L2 (256 KiB, 4 ways) and L3
    // (9 MiB, 12 ways), then the subleaf that ends the list.
    (0x4, 0, [0x1c00_4121, 0x01c0_003f, 0x0000_003f, 0]),
    (0x4, 1, [0x1c00_4122, 0x01c0_003f, 0x0000_003f, 0]),
    (0x4, 2, [0x1c00_4143, 0x00c0_003f, 0x0000_03ff, 0]),
    (0x4, 3, [0x1c03_c163, 0x02c0_003f, 0x0000_2fff, 6]),
    (0x4, 4, [0, 0, 0, 0]),
    // L2 again, as the extended leaf gives it.
    (0x8000_0006, 0, [0, 0, 0x0100_6040, 0]),
];

fn is_cache_leaf(entry: &kvm_cpuid_entry2) -> bool {
    CACHE_LEAVES.iter().any(|(leaf, ..)| *leaf == entry.function)
}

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
        // EAX is reserved on Intel (zero); QEMU puts leaf 1's signature there.
        (0x8000_0001, _) => [!0, 0, 0, RDTSCP],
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
    guest_entries(supported.as_slice())
}

/// The guest's CPUID from KVM's: the host's leaves but the cache leaves,
/// each without what `cleared` names, with seedvm's cache leaves where the
/// host's first one was.
fn guest_entries(supported: &[kvm_cpuid_entry2]) -> Result<CpuId> {
    let mut entries: Vec<kvm_cpuid_entry2> = Vec::new();
    for entry in supported.iter().filter(|entry| !is_kvm_leaf(entry)) {
        if is_cache_leaf(entry) {
            // The host's first subleaf of a cache leaf stands for all of ours
            // (it has the flags KVM gives the leaf); its others are dropped.
            if entry.index == 0 {
                let ours = CACHE_LEAVES.iter().filter(|(leaf, ..)| *leaf == entry.function);
                entries.extend(ours.map(|&(_, index, [eax, ebx, ecx, edx])| kvm_cpuid_entry2 {
                    index,
                    eax,
                    ebx,
                    ecx,
                    edx,
                    ..*entry
                }));
            }
            continue;
        }
        let [eax, ebx, ecx, edx] = cleared(entry);
        entries.push(kvm_cpuid_entry2 {
            eax: entry.eax & !eax,
            ebx: entry.ebx & !ebx,
            ecx: entry.ecx & !ecx,
            edx: entry.edx & !edx,
            ..*entry
        });
    }
    CpuId::from_entries(&entries).map_err(|e| anyhow::anyhow!("building the guest CPUID: {e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(function: u32, index: u32, flags: u32, [eax, ebx, ecx, edx]: [u32; 4]) -> kvm_cpuid_entry2 {
        kvm_cpuid_entry2 { function, index, flags, eax, ebx, ecx, edx, ..Default::default() }
    }

    /// The leaves that describe caches, as KVM gives them on the i7-8750H
    /// and as it gives them in a QEMU guest with that CPU (-cpu host).
    #[test]
    fn the_guest_has_the_same_caches_on_the_machine_and_in_a_vm_on_it() {
        let on_the_machine = [
            leaf(0x2, 0, 0, [0x7603_6301, 0x00f0_b5ff, 0, 0x00c3_0000]),
            leaf(0x3, 0, 0, [0; 4]),
            leaf(0x4, 0, 1, [0x1c00_4121, 0x01c0_003f, 0x0000_003f, 0]),
            leaf(0x4, 1, 1, [0x1c00_4122, 0x01c0_003f, 0x0000_003f, 0]),
            leaf(0x4, 2, 1, [0x1c00_4143, 0x00c0_003f, 0x0000_03ff, 0]),
            leaf(0x4, 3, 1, [0x1c03_c163, 0x02c0_003f, 0x0000_2fff, 6]),
            leaf(0x4, 4, 1, [0; 4]),
            leaf(0x8000_0001, 0, 0, [0, 0, 0x121, 0x2c10_0800]),
            leaf(0x8000_0006, 0, 0, [0, 0, 0x0100_6040, 0]),
        ];
        let in_a_vm = [
            leaf(0x2, 0, 0, [1, 0, 0, 0xff]),
            leaf(0x3, 0, 0, [0; 4]),
            leaf(0x4, 0, 1, [0x0c00_0121, 0x01c0_003f, 0x0000_003f, 1]),
            leaf(0x4, 1, 1, [0x0c00_0122, 0x01c0_003f, 0x0000_003f, 1]),
            leaf(0x4, 2, 1, [0x0c00_0143, 0x03c0_003f, 0x0000_0fff, 1]),
            leaf(0x4, 3, 1, [0x0c00_c163, 0x03c0_003f, 0x0000_3fff, 6]),
            leaf(0x4, 4, 1, [0; 4]),
            leaf(0x8000_0001, 0, 0, [0x0009_06ea, 0, 0x121, 0x2c10_0800]),
            leaf(0x8000_0006, 0, 0, [0, 0, 0x1000_8040, 0]),
        ];
        let machine = guest_entries(&on_the_machine).unwrap();
        // On the CPU the cache leaves were taken from, the guest sees its
        // host's caches, as it did when they were the host's.
        let mut unchanged = on_the_machine;
        unchanged[7].edx &= !RDTSCP;
        assert_eq!(machine.as_slice(), unchanged);
        assert_eq!(guest_entries(&in_a_vm).unwrap().as_slice(), machine.as_slice());
    }

    #[test]
    fn a_host_with_another_number_of_caches_gives_the_guest_ours() {
        let host = [leaf(0x4, 0, 1, [0x121, 0x3f, 0x3f, 0]), leaf(0x4, 1, 1, [0; 4]), leaf(0x5, 0, 0, [0; 4])];
        let guest = guest_entries(&host).unwrap();
        let indexes: Vec<(u32, u32)> = guest.as_slice().iter().map(|e| (e.function, e.index)).collect();
        assert_eq!(indexes, [(4, 0), (4, 1), (4, 2), (4, 3), (4, 4), (5, 0)]);
        assert!(guest.as_slice()[..5].iter().all(|e| e.flags == 1));
    }
}
