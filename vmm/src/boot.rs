//! Guest memory and the direct 64-bit boot of an ELF vmlinux, as Firecracker
//! does it: the kernel starts at its entry point in long mode, with identity
//! paging for the first GiB, a flat GDT, and boot_params in RSI.

use std::path::Path;

use anyhow::{Context, Result, bail};
use kvm_bindings::{kvm_fpu, kvm_regs, kvm_segment, kvm_userspace_memory_region};
use kvm_ioctls::{VcpuFd, VmFd};
use linux_loader::loader::bootparam::{boot_e820_entry, boot_params};
use linux_loader::loader::elf::Elf;
use linux_loader::loader::{Cmdline, KernelLoader, load_cmdline};
use vm_memory::{Address, Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion};

/// Guest RAM is one region from address 0 up to at most here; above it are
/// the disk's registers and the TSS KVM needs.
pub const MAX_MEMORY: u64 = 0xc000_0000;

const GDT_ADDR: u64 = 0x500;
const IDT_ADDR: u64 = 0x520;
const SETUP_DATA_ADDR: u64 = 0x6000;
const BOOT_PARAMS_ADDR: u64 = 0x7000;
const STACK_TOP: u64 = 0x8ff0;
const PML4_ADDR: u64 = 0x9000;
const PDPT_ADDR: u64 = 0xa000;
const PD_ADDR: u64 = 0xb000;
const CMDLINE_ADDR: u64 = 0x2_0000;
const CMDLINE_MAX: usize = 2048;
/// Low RAM ends where the EBDA would start; the BIOS area above it is a hole.
const EBDA_START: u64 = 0x9_fc00;
const HIGH_MEMORY: u64 = 0x10_0000;

const E820_RAM: u32 = 1;
const SETUP_RNG_SEED: u32 = 9;
pub const RNG_SEED_LEN: usize = 32;

/// `mib` MiB of guest RAM as bytes, if seedvm can give a guest that much.
pub fn memory_bytes(mib: u64) -> Result<u64> {
    match mib.checked_mul(1 << 20) {
        Some(size) if (16 << 20..=MAX_MEMORY).contains(&size) => Ok(size),
        _ => bail!("guest memory must be from 16 MiB to {} MiB", MAX_MEMORY >> 20),
    }
}

/// Anonymous, zero-filled guest RAM of `size` bytes (from memory_bytes).
pub fn anonymous_memory(size: u64) -> Result<GuestMemoryMmap> {
    GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), size as usize)]).context("allocating guest memory")
}

/// The size of guest RAM.
pub fn memory_size(memory: &GuestMemoryMmap) -> u64 {
    memory.last_addr().raw_value() + 1
}

/// Makes `memory` the guest's RAM.
pub fn register_memory(vm: &VmFd, memory: &GuestMemoryMmap) -> Result<()> {
    for (slot, region) in memory.iter().enumerate() {
        let host = region.get_host_address(vm_memory::MemoryRegionAddress(0)).context("guest memory host address")?;
        let region = kvm_userspace_memory_region {
            slot: slot as u32,
            guest_phys_addr: region.start_addr().raw_value(),
            memory_size: region.len(),
            userspace_addr: host as u64,
            flags: 0,
        };
        // SAFETY: the region describes memory this process owns, and `memory`
        // (which the caller keeps for the VM's lifetime) keeps it mapped.
        unsafe { vm.set_user_memory_region(region) }.context("KVM_SET_USER_MEMORY_REGION")?;
    }
    Ok(())
}

/// Loads the kernel (the vmlinux image), initramfs, command line, boot
/// entropy and the boot structures; returns the kernel's entry point.
pub fn load(
    memory: &GuestMemoryMmap,
    kernel: &[u8],
    initramfs: &Path,
    cmdline: &str,
    rng_seed: [u8; RNG_SEED_LEN],
) -> Result<u64> {
    let loaded = Elf::load(memory, None, &mut std::io::Cursor::new(kernel), Some(GuestAddress(HIGH_MEMORY)))
        .context("loading the kernel")?;

    let size = memory_size(memory);
    let initrd = std::fs::read(initramfs).with_context(|| format!("reading {}", initramfs.display()))?;
    // At the top of the first GiB, which the early kernel maps.
    let initrd_addr = match size.min(1 << 30).checked_sub(initrd.len() as u64) {
        Some(top) if top & !0xfff >= loaded.kernel_end => top & !0xfff,
        _ => bail!("the initramfs ({} bytes) does not fit above the kernel", initrd.len()),
    };
    memory.write_slice(&initrd, GuestAddress(initrd_addr)).context("writing the initramfs")?;

    let mut line = Cmdline::new(CMDLINE_MAX).context("command line")?;
    line.insert_str(cmdline).context("command line")?;
    load_cmdline(memory, GuestAddress(CMDLINE_ADDR), &line).context("writing the command line")?;

    // One setup_data node: SETUP_RNG_SEED, which Linux mixes into its RNG and
    // credits (random.trust_bootloader), then wipes.
    let mut setup_data = Vec::with_capacity(16 + RNG_SEED_LEN);
    setup_data.extend_from_slice(&0u64.to_le_bytes());
    setup_data.extend_from_slice(&SETUP_RNG_SEED.to_le_bytes());
    setup_data.extend_from_slice(&(RNG_SEED_LEN as u32).to_le_bytes());
    setup_data.extend_from_slice(&rng_seed);
    memory.write_slice(&setup_data, GuestAddress(SETUP_DATA_ADDR)).context("writing setup_data")?;

    let mut params = boot_params::default();
    params.hdr.type_of_loader = 0xff;
    params.hdr.boot_flag = 0xaa55;
    params.hdr.header = 0x5372_6448;
    params.hdr.cmd_line_ptr = CMDLINE_ADDR as u32;
    params.hdr.cmdline_size = cmdline.len() as u32;
    params.hdr.kernel_alignment = 0x0100_0000;
    params.hdr.ramdisk_image = initrd_addr as u32;
    params.hdr.ramdisk_size = initrd.len() as u32;
    params.hdr.setup_data = SETUP_DATA_ADDR;
    params.e820_table[0] = boot_e820_entry { addr: 0, size: EBDA_START, r#type: E820_RAM };
    params.e820_table[1] = boot_e820_entry { addr: HIGH_MEMORY, size: size - HIGH_MEMORY, r#type: E820_RAM };
    params.e820_entries = 2;
    memory.write_obj(params, GuestAddress(BOOT_PARAMS_ADDR)).context("writing boot_params")?;

    // Identity map the first GiB with 2 MiB pages.
    memory.write_obj(PDPT_ADDR | 0x03, GuestAddress(PML4_ADDR)).context("page tables")?;
    memory.write_obj(PD_ADDR | 0x03, GuestAddress(PDPT_ADDR)).context("page tables")?;
    for i in 0..512u64 {
        memory.write_obj((i << 21) | 0x83, GuestAddress(PD_ADDR + i * 8)).context("page tables")?;
    }

    for (i, entry) in GDT.iter().enumerate() {
        memory.write_obj(*entry, GuestAddress(GDT_ADDR + i as u64 * 8)).context("writing the GDT")?;
    }
    memory.write_obj(0u64, GuestAddress(IDT_ADDR)).context("writing the IDT")?;

    Ok(loaded.kernel_load.raw_value())
}

/// Null, 64-bit code, data and TSS descriptors.
const GDT: [u64; 4] = [0, gdt_entry(0xa09b, 0, 0xfffff), gdt_entry(0xc093, 0, 0xfffff), gdt_entry(0x808b, 0, 0xfffff)];

const fn gdt_entry(flags: u64, base: u64, limit: u64) -> u64 {
    ((base & 0xff00_0000) << (56 - 24))
        | ((flags & 0x0000_f0ff) << 40)
        | ((limit & 0x000f_0000) << (48 - 16))
        | ((base & 0x00ff_ffff) << 16)
        | (limit & 0x0000_ffff)
}

fn segment(index: usize) -> kvm_segment {
    let entry = GDT[index];
    let bit = |n: u32| ((entry >> n) & 1) as u8;
    let granular = bit(55);
    let limit = (((entry >> 32) & 0x000f_0000) | (entry & 0xffff)) as u32;
    let present = bit(47);
    kvm_segment {
        base: ((entry >> 32) & 0xff00_0000) | ((entry >> 16) & 0x00ff_ffff),
        limit: if granular == 1 { (limit << 12) | 0xfff } else { limit },
        selector: (index * 8) as u16,
        type_: ((entry >> 40) & 0xf) as u8,
        present,
        dpl: ((entry >> 45) & 0x3) as u8,
        db: bit(54),
        s: bit(44),
        l: bit(53),
        g: granular,
        avl: bit(52),
        unusable: u8::from(present == 0),
        padding: 0,
    }
}

const CR0_PE: u64 = 1;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;

/// Long mode at the kernel entry point, boot_params in RSI.
pub fn setup_vcpu(vcpu: &VcpuFd, entry: u64) -> Result<()> {
    let mut sregs = vcpu.get_sregs().context("KVM_GET_SREGS")?;
    let (code, data, tss) = (segment(1), segment(2), segment(3));
    sregs.cs = code;
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = tss;
    sregs.gdt.base = GDT_ADDR;
    sregs.gdt.limit = (GDT.len() * 8 - 1) as u16;
    sregs.idt.base = IDT_ADDR;
    sregs.idt.limit = 7;
    sregs.cr3 = PML4_ADDR;
    sregs.cr4 |= CR4_PAE;
    sregs.cr0 |= CR0_PE | CR0_PG;
    sregs.efer |= EFER_LME | EFER_LMA;
    // KVM resets APIC_BASE to enabled even without an in-kernel local APIC,
    // and derives CPUID.1:EDX.APIC from that bit: disable it, so the APIC
    // stays hidden.
    sregs.apic_base = 0;
    vcpu.set_sregs(&sregs).context("KVM_SET_SREGS")?;

    let fpu = kvm_fpu { fcw: 0x37f, mxcsr: 0x1f80, ..Default::default() };
    vcpu.set_fpu(&fpu).context("KVM_SET_FPU")?;

    let regs = kvm_regs {
        rflags: 0x2,
        rip: entry,
        rsp: STACK_TOP,
        rbp: STACK_TOP,
        rsi: BOOT_PARAMS_ADDR,
        ..Default::default()
    };
    vcpu.set_regs(&regs).context("KVM_SET_REGS")?;
    Ok(())
}
