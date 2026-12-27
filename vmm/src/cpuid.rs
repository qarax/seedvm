//! The CPU the guest sees: seedvm's own, the same on every host. Its CPUID
//! is a constant (`LEAVES` with `FEATURES` and `SOFTWARE_FEATURES`), and a
//! host whose KVM cannot offer every one of its `FEATURES` is refused
//! (`missing`, which the doctor's kvm check and VM creation call).
//!
//! The guest's programs act on CPUID: the kernel patches itself by it, and
//! glibc picks its string functions and sizes its copies by it. Each choice
//! changes how many branches they take, and virtual time counts branches, so
//! with the host's CPUID a seed's run would depend on the host's CPU model,
//! its microcode and any hypervisor between (QEMU gives a guest with the
//! host's CPU a 4 MiB L2 cache and no cache descriptors).
//!
//! The model is an Intel CPU with the i7-8750H's signature (family 6, model
//! 0x9e, stepping 10), caches and TLBs, the CPU seedvm was built on, and the
//! x86-64-v3 features with what Intel processors add from Broadwell on, so
//! that a Broadwell host can offer every one of them: nothing Skylake added
//! (CLFLUSHOPT, XSAVEC, XSAVES).
//! It has nothing that would let the guest observe host time, host
//! randomness or host performance counters, or that it would use behind
//! our back:
//!
//! - no TSC (nor TSC deadline, RDTSCP, invariant TSC, TPAUSE/UMWAIT or
//!   RDPID), no RDRAND or RDSEED, no PMU, debug store or processor trace;
//! - no local APIC or x2APIC, and none of KVM's paravirtual leaves;
//! - no TSX (its aborts depend on host interrupts), SGX or resource
//!   monitoring, and no thermal, power, frequency or topology leaves;
//! - no speculation controls, which describe the host's microcode (the guest
//!   kernel is built without mitigations), and no MPX, which later Intel
//!   CPUs dropped.

use anyhow::{Context, Result};
use kvm_bindings::{CpuId, KVM_CPUID_FLAG_SIGNIFCANT_INDEX, KVM_MAX_CPUID_ENTRIES, kvm_cpuid_entry2};
use kvm_ioctls::Kvm;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reg {
    Eax,
    Ebx,
    Ecx,
    Edx,
}

/// A feature of the model: one bit of one register of one leaf, named as
/// Linux names it in /proc/cpuinfo (an XSAVE state component by its own).
struct Feature {
    name: &'static str,
    leaf: u32,
    subleaf: u32,
    reg: Reg,
    bit: u32,
}

const fn feature(name: &'static str, leaf: u32, subleaf: u32, reg: Reg, bit: u32) -> Feature {
    Feature { name, leaf, subleaf, reg, bit }
}

const FEATURES: &[Feature] = &[
    feature("fpu", 0x1, 0, Reg::Edx, 0),
    feature("vme", 0x1, 0, Reg::Edx, 1),
    feature("de", 0x1, 0, Reg::Edx, 2),
    feature("pse", 0x1, 0, Reg::Edx, 3),
    feature("msr", 0x1, 0, Reg::Edx, 5),
    feature("pae", 0x1, 0, Reg::Edx, 6),
    feature("cx8", 0x1, 0, Reg::Edx, 8),
    feature("sep", 0x1, 0, Reg::Edx, 11),
    feature("mtrr", 0x1, 0, Reg::Edx, 12),
    feature("pge", 0x1, 0, Reg::Edx, 13),
    feature("cmov", 0x1, 0, Reg::Edx, 15),
    feature("pat", 0x1, 0, Reg::Edx, 16),
    feature("pse36", 0x1, 0, Reg::Edx, 17),
    feature("clflush", 0x1, 0, Reg::Edx, 19),
    feature("mmx", 0x1, 0, Reg::Edx, 23),
    feature("fxsr", 0x1, 0, Reg::Edx, 24),
    feature("sse", 0x1, 0, Reg::Edx, 25),
    feature("sse2", 0x1, 0, Reg::Edx, 26),
    feature("ss", 0x1, 0, Reg::Edx, 27),
    feature("pni", 0x1, 0, Reg::Ecx, 0),
    feature("pclmulqdq", 0x1, 0, Reg::Ecx, 1),
    feature("ssse3", 0x1, 0, Reg::Ecx, 9),
    feature("fma", 0x1, 0, Reg::Ecx, 12),
    feature("cx16", 0x1, 0, Reg::Ecx, 13),
    feature("pcid", 0x1, 0, Reg::Ecx, 17),
    feature("sse4_1", 0x1, 0, Reg::Ecx, 19),
    feature("sse4_2", 0x1, 0, Reg::Ecx, 20),
    feature("movbe", 0x1, 0, Reg::Ecx, 22),
    feature("popcnt", 0x1, 0, Reg::Ecx, 23),
    feature("aes", 0x1, 0, Reg::Ecx, 25),
    feature("xsave", 0x1, 0, Reg::Ecx, 26),
    feature("avx", 0x1, 0, Reg::Ecx, 28),
    feature("f16c", 0x1, 0, Reg::Ecx, 29),
    feature("fsgsbase", 0x7, 0, Reg::Ebx, 0),
    feature("bmi1", 0x7, 0, Reg::Ebx, 3),
    feature("avx2", 0x7, 0, Reg::Ebx, 5),
    feature("smep", 0x7, 0, Reg::Ebx, 7),
    feature("bmi2", 0x7, 0, Reg::Ebx, 8),
    feature("erms", 0x7, 0, Reg::Ebx, 9),
    feature("invpcid", 0x7, 0, Reg::Ebx, 10),
    // The FPU's CS and DS are saved as zero: how the CPU behaves, which a
    // host must match.
    feature("zero_fcs_fds", 0x7, 0, Reg::Ebx, 13),
    feature("adx", 0x7, 0, Reg::Ebx, 19),
    feature("smap", 0x7, 0, Reg::Ebx, 20),
    feature("umip", 0x7, 0, Reg::Ecx, 2),
    feature("x87 state", 0xd, 0, Reg::Eax, 0),
    feature("sse state", 0xd, 0, Reg::Eax, 1),
    feature("avx state", 0xd, 0, Reg::Eax, 2),
    feature("xsaveopt", 0xd, 1, Reg::Eax, 0),
    feature("lahf_lm", 0x8000_0001, 0, Reg::Ecx, 0),
    feature("abm", 0x8000_0001, 0, Reg::Ecx, 5),
    feature("3dnowprefetch", 0x8000_0001, 0, Reg::Ecx, 8),
    feature("syscall", 0x8000_0001, 0, Reg::Edx, 11),
    feature("nx", 0x8000_0001, 0, Reg::Edx, 20),
    feature("pdpe1gb", 0x8000_0001, 0, Reg::Edx, 26),
    feature("lm", 0x8000_0001, 0, Reg::Edx, 29),
];

/// Features that are the hypervisor's to set, not the host's to have: KVM
/// shows the guest these bits whether or not it lists them as supported
/// (Linux 6.8 does not list `hypervisor`), so no host is checked for them.
const SOFTWARE_FEATURES: &[Feature] = &[feature("hypervisor", 0x1, 0, Reg::Ecx, 31)];

/// The model's physical and linear address bits; a host must have as many.
const PHYS_BITS: u32 = 39;
const VIRT_BITS: u32 = 48;

/// The model's leaves, each (leaf, subleaf, [EAX, EBX, ECX, EDX]) without
/// its features. A leaf not here, up to the highest, reads as zeros.
const LEAVES: [(u32, u32, [u32; 4]); 15] = [
    // The highest basic leaf, and "GenuineIntel".
    (0x0, 0, [0xd, 0x756e_6547, 0x6c65_746e, 0x4965_6e69]),
    // Family 6, model 0x9e, stepping 10; a 64-byte CLFLUSH line; one CPU,
    // APIC ID 0.
    (0x1, 0, [0x0009_06ea, 0x0000_0800, 0, 0]),
    // Cache and TLB descriptors.
    (0x2, 0, [0x7603_6301, 0x00f0_b5ff, 0, 0x00c3_0000]),
    // L1 data and instruction (32 KiB, 8 ways), L2 (256 KiB, 4 ways) and L3
    // (9 MiB, 12 ways), then the subleaf that ends the list.
    (0x4, 0, [0x1c00_4121, 0x01c0_003f, 0x0000_003f, 0]),
    (0x4, 1, [0x1c00_4122, 0x01c0_003f, 0x0000_003f, 0]),
    (0x4, 2, [0x1c00_4143, 0x00c0_003f, 0x0000_03ff, 0]),
    (0x4, 3, [0x1c03_c163, 0x02c0_003f, 0x0000_2fff, 6]),
    (0x4, 4, [0, 0, 0, 0]),
    // Structured extended features: subleaf 0 is the only one.
    (0x7, 0, [0, 0, 0, 0]),
    // XSAVE: 832 bytes for x87, SSE and AVX state (KVM keeps EBX current
    // with XCR0). No XSAVEC or XSAVES, so no compacted format and no
    // supervisor state.
    (0xd, 0, [0, 0x340, 0x340, 0]),
    (0xd, 1, [0, 0, 0, 0]),
    // AVX state: 256 bytes at offset 576.
    (0xd, 2, [0x100, 0x240, 0, 0]),
    (0x8000_0000, 0, [0x8000_0008, 0, 0, 0]),
    (0x8000_0001, 0, [0, 0, 0, 0]),
    // L2 again, as the extended leaf gives it.
    (0x8000_0006, 0, [0, 0, 0x0100_6040, 0]),
];

/// The model's address sizes leaf, apart from LEAVES for its constants.
const ADDRESS_SIZES: (u32, u32, [u32; 4]) = (0x8000_0008, 0, [VIRT_BITS << 8 | PHYS_BITS, 0, 0, 0]);

/// Leaves whose subleaf (ECX) selects what they return.
fn indexed(leaf: u32) -> bool {
    matches!(leaf, 0x4 | 0x7 | 0xd)
}

/// The guest's CPUID, the same on every host.
pub fn guest_cpuid() -> CpuId {
    let entries: Vec<kvm_cpuid_entry2> = LEAVES
        .iter()
        .chain([&ADDRESS_SIZES])
        .map(|&(function, index, mut regs)| {
            for f in FEATURES.iter().chain(SOFTWARE_FEATURES).filter(|f| f.leaf == function && f.subleaf == index) {
                regs[f.reg as usize] |= 1 << f.bit;
            }
            let [eax, ebx, ecx, edx] = regs;
            let flags = if indexed(function) { KVM_CPUID_FLAG_SIGNIFCANT_INDEX } else { 0 };
            kvm_cpuid_entry2 { function, index, flags, eax, ebx, ecx, edx, ..Default::default() }
        })
        .collect();
    CpuId::from_entries(&entries).expect("the model has fewer leaves than KVM's limit")
}

/// What the guest's CPU has that this host's KVM cannot offer: features by
/// name, and address sizes. Empty where seedvm can run.
pub fn missing(kvm: &Kvm) -> Result<Vec<String>> {
    let supported = kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).context("KVM_GET_SUPPORTED_CPUID")?;
    Ok(missing_from(supported.as_slice()))
}

fn missing_from(supported: &[kvm_cpuid_entry2]) -> Vec<String> {
    let reg = |leaf: u32, subleaf: u32, reg: Reg| {
        let entry = supported.iter().find(|e| e.function == leaf && e.index == subleaf);
        entry.map_or(0, |e| [e.eax, e.ebx, e.ecx, e.edx][reg as usize])
    };
    let mut missing: Vec<String> = FEATURES
        .iter()
        .filter(|f| reg(f.leaf, f.subleaf, f.reg) & 1 << f.bit == 0)
        .map(|f| f.name.to_string())
        .collect();
    let sizes = reg(0x8000_0008, 0, Reg::Eax);
    let (phys, virt) = (sizes & 0xff, sizes >> 8 & 0xff);
    if phys < PHYS_BITS {
        missing.push(format!("{PHYS_BITS} physical address bits (it has {phys})"));
    }
    if virt < VIRT_BITS {
        missing.push(format!("{VIRT_BITS} linear address bits (it has {virt})"));
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(function: u32, index: u32, flags: u32, [eax, ebx, ecx, edx]: [u32; 4]) -> kvm_cpuid_entry2 {
        kvm_cpuid_entry2 { function, index, flags, eax, ebx, ecx, edx, ..Default::default() }
    }

    /// The feature leaves as KVM gives them on the i7-8750H.
    fn i7_8750h() -> Vec<kvm_cpuid_entry2> {
        vec![
            leaf(0x0, 0, 0, [0x16, 0x756e_6547, 0x6c65_746e, 0x4965_6e69]),
            leaf(0x1, 0, 0, [0x0009_06ea, 0x0010_0800, 0xf7fa_b223, 0x0f8b_fbff]),
            leaf(0x7, 0, 1, [0, 0x009c_67ab, 0x0000_0004, 0xbc00_0400]),
            leaf(0xd, 0, 1, [0x1f, 0x440, 0x440, 0]),
            leaf(0xd, 1, 1, [0xf, 0x3c0, 0, 0]),
            leaf(0x8000_0001, 0, 0, [0, 0, 0x121, 0x2c10_0800]),
            leaf(0x8000_0008, 0, 0, [0x0027_3027, 0x4100_d000, 0, 0]),
        ]
    }

    fn model_reg(function: u32, index: u32, reg: Reg) -> u32 {
        let cpuid = guest_cpuid();
        let e = cpuid.as_slice().iter().find(|e| e.function == function && e.index == index);
        e.map_or(0, |e| [e.eax, e.ebx, e.ecx, e.edx][reg as usize])
    }

    #[test]
    fn the_cpu_seedvm_was_built_on_can_show_the_model() {
        assert!(missing_from(&i7_8750h()).is_empty(), "{:?}", missing_from(&i7_8750h()));
        // What the guest saw there before the model, less MPX, the
        // speculation controls and what Skylake added.
        assert_eq!(model_reg(0x1, 0, Reg::Ecx), 0xb6da_3203);
        assert_eq!(model_reg(0x1, 0, Reg::Edx), 0x0f8b_b96f);
        assert_eq!(model_reg(0x7, 0, Reg::Ebx), 0x0018_27a9);
        assert_eq!(model_reg(0x7, 0, Reg::Edx), 0);
        assert_eq!(model_reg(0xd, 0, Reg::Eax), 0x7);
        assert_eq!(model_reg(0xd, 1, Reg::Eax), 0x1, "XSAVEOPT alone");
        assert_eq!(model_reg(0x8000_0008, 0, Reg::Eax), 0x3027);
    }

    #[test]
    fn a_broadwell_host_can_show_the_model() {
        // The i7-8750H less what Skylake added: CLFLUSHOPT, and XSAVEC,
        // XGETBV1 and XSAVES.
        let mut host = i7_8750h();
        host[2].ebx &= !(1 << 23);
        host[4].eax &= !0xe;
        assert!(missing_from(&host).is_empty(), "{:?}", missing_from(&host));
    }

    #[test]
    fn a_host_is_refused_for_each_feature_or_address_bit_it_lacks() {
        let mut host = i7_8750h();
        host[2].ebx &= !(1 << 5 | 1 << 8); // avx2, bmi2
        host[6].eax = 0x0000_3024; // 36 physical address bits
        assert_eq!(missing_from(&host), ["avx2", "bmi2", "39 physical address bits (it has 36)"]);
        assert!(missing_from(&[]).contains(&"lm".to_string()));
    }

    #[test]
    fn a_host_need_not_list_what_is_the_hypervisors_to_set() {
        let mut host = i7_8750h();
        host[1].ecx &= !(1 << 31); // hypervisor, as Linux 6.8 lists leaf 1
        assert!(missing_from(&host).is_empty(), "{:?}", missing_from(&host));
        assert_ne!(model_reg(0x1, 0, Reg::Ecx) & 1 << 31, 0, "the guest still has hypervisor");
    }

    #[test]
    fn a_host_with_more_than_the_model_changes_nothing_the_guest_sees() {
        let mut host = i7_8750h();
        host[2].ebx |= 1 << 16 | 1 << 29; // AVX-512F, SHA
        host[3].eax |= 0xe0; // AVX-512 state
        host[6].eax = 0x0000_302e; // 46 physical address bits
        assert!(missing_from(&host).is_empty());
        // guest_cpuid takes nothing from the host.
        assert_eq!(model_reg(0x7, 0, Reg::Ebx) & (1 << 16 | 1 << 29), 0);
    }

    /// What the guest must not have, by (name, leaf, subleaf, register, bit).
    const HIDDEN: &[(&str, u32, u32, Reg, u32)] = &[
        ("tsc", 0x1, 0, Reg::Edx, 4),
        ("mce", 0x1, 0, Reg::Edx, 7),
        ("apic", 0x1, 0, Reg::Edx, 9),
        ("mca", 0x1, 0, Reg::Edx, 14),
        ("ds", 0x1, 0, Reg::Edx, 21),
        ("acpi", 0x1, 0, Reg::Edx, 22),
        ("ht", 0x1, 0, Reg::Edx, 28),
        ("tm", 0x1, 0, Reg::Edx, 29),
        ("pbe", 0x1, 0, Reg::Edx, 31),
        ("dtes64", 0x1, 0, Reg::Ecx, 2),
        ("monitor", 0x1, 0, Reg::Ecx, 3),
        ("ds_cpl", 0x1, 0, Reg::Ecx, 4),
        ("vmx", 0x1, 0, Reg::Ecx, 5),
        ("smx", 0x1, 0, Reg::Ecx, 6),
        ("est", 0x1, 0, Reg::Ecx, 7),
        ("tm2", 0x1, 0, Reg::Ecx, 8),
        ("xtpr", 0x1, 0, Reg::Ecx, 14),
        ("pdcm", 0x1, 0, Reg::Ecx, 15),
        ("x2apic", 0x1, 0, Reg::Ecx, 21),
        ("tsc_deadline_timer", 0x1, 0, Reg::Ecx, 24),
        ("rdrand", 0x1, 0, Reg::Ecx, 30),
        ("tsc_adjust", 0x7, 0, Reg::Ebx, 1),
        ("sgx", 0x7, 0, Reg::Ebx, 2),
        ("hle", 0x7, 0, Reg::Ebx, 4),
        ("rtm", 0x7, 0, Reg::Ebx, 11),
        ("cqm", 0x7, 0, Reg::Ebx, 12),
        ("mpx", 0x7, 0, Reg::Ebx, 14),
        ("rdt_a", 0x7, 0, Reg::Ebx, 15),
        ("rdseed", 0x7, 0, Reg::Ebx, 18),
        ("intel_pt", 0x7, 0, Reg::Ebx, 25),
        ("waitpkg", 0x7, 0, Reg::Ecx, 5),
        ("rdpid", 0x7, 0, Reg::Ecx, 22),
        ("sgx_lc", 0x7, 0, Reg::Ecx, 30),
        ("md_clear", 0x7, 0, Reg::Edx, 10),
        ("hybrid_cpu", 0x7, 0, Reg::Edx, 15),
        ("spec_ctrl", 0x7, 0, Reg::Edx, 26),
        ("arch_capabilities", 0x7, 0, Reg::Edx, 29),
        ("rdtscp", 0x8000_0001, 0, Reg::Edx, 27),
        ("constant_tsc", 0x8000_0007, 0, Reg::Edx, 8),
    ];

    #[test]
    fn the_guest_has_no_host_time_randomness_counters_or_apic() {
        for &(name, function, index, reg, bit) in HIDDEN {
            assert_eq!(model_reg(function, index, reg) & 1 << bit, 0, "{name}");
        }
        let cpuid = guest_cpuid();
        for e in cpuid.as_slice() {
            // Thermal and power, performance monitoring, topology, SGX,
            // processor trace, TSC and frequency, and KVM's own leaves.
            assert!(!matches!(e.function, 0x6 | 0xa | 0xb | 0x12 | 0x14..=0x1f | 0x4000_0000..=0x4fff_ffff), "{e:x?}");
            assert!(e.function <= 0xd || e.function >= 0x8000_0000, "{e:x?}");
        }
        assert_eq!(model_reg(0x8000_0008, 0, Reg::Ebx), 0, "no speculation controls in the extended leaf");
    }
}
