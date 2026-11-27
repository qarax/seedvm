//! Snapshots, taken at an exact stop: everything a run needs to continue in
//! a fresh process as though it had never stopped.
//!
//! A snapshot is a directory. `memory` is guest RAM, byte for byte (a sparse
//! file: zero pages are holes); a resume maps it privately (copy on write),
//! so any number of continuations share it and none changes it. `disk`, when
//! the run has a disk, is its overlay (the base image stays where it is, and
//! every continuation starts from its own copy of the overlay). `state` is
//! the format version, the environment the snapshot is valid in (the kernel
//! image, the guest CPUID, virtual-time constants, the memory size, the
//! disk's base image), the hashes of `memory` and `disk`, the vCPU, and the
//! VMM's state (encoded by vmm.rs). Nothing is fsynced: a host crash can lose
//! a snapshot.
//!
//! The vCPU is what KVM lets userspace get and set: general, special and
//! debug registers, the XSAVE area and XCRs, vCPU events, the MP state, and
//! every MSR on KVM_GET_MSR_INDEX_LIST that this vCPU has, plus every MSR the
//! guest can write (the MSR filter lets it write only the ones in msr.rs;
//! saving refuses if one of those cannot be read). Not saved, because
//! they do not exist here: a local APIC, nested state, kvmclock, SMM state
//! (KVM_GET_VCPU_EVENTS carries SMM flags), the PMU (disabled). At an exact
//! stop no port I/O or MSR access is half done in KVM, and no exception is in
//! flight (saving refuses if one is); an interrupt the VMM injected and the
//! STI/MOV SS shadow are in the vCPU events.

use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    CpuId, Msrs, kvm_cpuid_entry2, kvm_debugregs, kvm_mp_state, kvm_msr_entry, kvm_regs, kvm_sregs, kvm_vcpu_events,
    kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::{Cap, Kvm, VcpuFd};
use vm_memory::mmap::MmapRegionBuilder;
use vm_memory::{
    Address, FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion, GuestRegionMmap,
};

use crate::block::BaseImage;
use crate::boot;
use crate::codec::{Dec, Enc};
use crate::msr;
use crate::vtime::NS_PER_BRANCH;

pub const FORMAT_VERSION: u32 = 2;
const MAGIC: &[u8; 8] = b"SEEDVMSN";

/// What a snapshot is only valid in.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    kernel: [u8; 32],
    cpuid: Vec<kvm_cpuid_entry2>,
    ns_per_branch: u64,
    memory_size: u64,
    /// The disk's base image, when the run has a disk.
    disk: Option<BaseImage>,
}

impl Identity {
    pub fn new(kernel: &Path, cpuid: &CpuId, memory_size: u64, disk: Option<BaseImage>) -> Result<Self> {
        let image = fs::read(kernel).with_context(|| format!("reading {}", kernel.display()))?;
        Ok(Identity {
            kernel: *blake3::hash(&image).as_bytes(),
            cpuid: cpuid.as_slice().to_vec(),
            ns_per_branch: NS_PER_BRANCH,
            memory_size,
            disk,
        })
    }

    /// Refuses, saying what differs, unless `self` (the snapshot's) matches
    /// `here` (this process's).
    pub fn check(&self, here: &Identity) -> Result<()> {
        if self.kernel != here.kernel {
            bail!(
                "the snapshot was taken with kernel image {}, this one is {}",
                blake3::Hash::from(self.kernel).to_hex(),
                blake3::Hash::from(here.kernel).to_hex()
            );
        }
        if self.cpuid != here.cpuid {
            let differs = self
                .cpuid
                .iter()
                .zip(&here.cpuid)
                .find(|(a, b)| a != b)
                .map(|(a, b)| format!("leaf {:#x} subleaf {:#x}: snapshot {a:x?}, here {b:x?}", a.function, a.index))
                .unwrap_or_else(|| format!("{} leaves in the snapshot, {} here", self.cpuid.len(), here.cpuid.len()));
            bail!("the guest CPUID here differs from the snapshot's: {differs}");
        }
        if (self.ns_per_branch, self.memory_size) != (here.ns_per_branch, here.memory_size) {
            bail!(
                "the snapshot has {} ns per branch and {} bytes of RAM, this VMM {} and {}",
                self.ns_per_branch,
                self.memory_size,
                here.ns_per_branch,
                here.memory_size
            );
        }
        let image = |d: &Option<BaseImage>| match d {
            Some(d) => format!("disk image {} ({} bytes)", blake3::Hash::from(d.hash).to_hex(), d.size),
            None => "no disk".to_string(),
        };
        if self.disk != here.disk {
            bail!("the snapshot was taken with {}, this run has {}", image(&self.disk), image(&here.disk));
        }
        Ok(())
    }

    fn encode(&self, e: &mut Enc) {
        e.bytes(&self.kernel);
        e.u64(self.cpuid.len() as u64);
        for entry in &self.cpuid {
            e.pod(entry);
        }
        e.u64(self.ns_per_branch);
        e.u64(self.memory_size);
        e.bool(self.disk.is_some());
        if let Some(disk) = &self.disk {
            e.bytes(&disk.hash);
            e.u64(disk.size);
        }
    }

    fn decode(d: &mut Dec) -> Result<Self> {
        let kernel = d.bytes()?.try_into().map_err(|_| anyhow::anyhow!("bad kernel hash in the snapshot"))?;
        let cpuid = (0..d.u64()?).map(|_| d.pod()).collect::<Result<_>>()?;
        let (ns_per_branch, memory_size) = (d.u64()?, d.u64()?);
        let disk = if d.bool()? {
            let hash = d.bytes()?.try_into().map_err(|_| anyhow::anyhow!("bad disk image hash in the snapshot"))?;
            Some(BaseImage { hash, size: d.u64()? })
        } else {
            None
        };
        Ok(Identity { kernel, cpuid, ns_per_branch, memory_size, disk })
    }
}

/// The vCPU's architectural state.
pub struct VcpuState {
    regs: kvm_regs,
    sregs: kvm_sregs,
    xsave: kvm_xsave,
    xcrs: kvm_xcrs,
    msrs: Vec<kvm_msr_entry>,
    debugregs: kvm_debugregs,
    events: kvm_vcpu_events,
    mp_state: kvm_mp_state,
}

/// The MSRs KVM saves and restores, and how many of them this vCPU has.
pub struct MsrSet {
    indices: Vec<u32>,
}

/// MSRs on KVM's list that a snapshot leaves out. The guest can neither read
/// nor write any of them (the MSR filter denies them, and CPUID hides the
/// features they belong to), and some hold host time, which would make two
/// snapshots of the same guest state differ:
/// - IA32_TIME_STAMP_COUNTER: host time; the guest never reads the TSC.
/// - KVM's paravirtual MSRs (kvmclock, steal time, async PF, PV EOI, poll
///   control): KVM also refuses to set them without KVM's CPUID leaves.
/// - Hyper-V's synthetic MSRs, some of which count host time.
fn left_out(index: u32) -> bool {
    matches!(index, 0x10 | 0x11 | 0x12 | 0x4b56_4d00..=0x4b56_4dff | 0x4000_0000..=0x4000_01ff)
}

impl MsrSet {
    /// KVM's list but what `left_out` names, plus every MSR the guest may
    /// write that KVM leaves off it (IA32_XSS, when the host supports no
    /// supervisor XSAVE components).
    pub fn new(kvm: &Kvm) -> Result<Self> {
        let list = kvm.get_msr_index_list().context("KVM_GET_MSR_INDEX_LIST")?;
        let mut indices: Vec<u32> = list.as_slice().iter().copied().filter(|i| !left_out(*i)).collect();
        for index in msr::guest_writable() {
            if !indices.contains(&index) {
                indices.push(index);
            }
        }
        Ok(MsrSet { indices })
    }
}

impl VcpuState {
    pub fn capture(vcpu: &VcpuFd, msr_set: &MsrSet) -> Result<Self> {
        let events = vcpu.get_vcpu_events().context("KVM_GET_VCPU_EVENTS")?;
        if events.exception.injected != 0 || events.exception.pending != 0 {
            bail!("an exception (vector {}) is in flight; snapshots are taken only where none is", events.exception.nr);
        }
        // An MSR this vCPU does not have reads as nothing; keep the rest.
        let mut msrs = Vec::new();
        for &index in &msr_set.indices {
            let mut one = Msrs::from_entries(&[kvm_msr_entry { index, ..Default::default() }]).unwrap();
            if vcpu.get_msrs(&mut one).context("KVM_GET_MSRS")? == 1 {
                msrs.push(one.as_slice()[0]);
            }
        }
        for index in msr::guest_writable() {
            if !msrs.iter().any(|m| m.index == index) {
                bail!("KVM cannot read MSR {index:#x}, which the guest may write");
            }
        }
        Ok(VcpuState {
            regs: vcpu.get_regs().context("KVM_GET_REGS")?,
            sregs: vcpu.get_sregs().context("KVM_GET_SREGS")?,
            xsave: vcpu.get_xsave().context("KVM_GET_XSAVE")?,
            xcrs: vcpu.get_xcrs().context("KVM_GET_XCRS")?,
            msrs,
            debugregs: vcpu.get_debug_regs().context("KVM_GET_DEBUGREGS")?,
            events,
            mp_state: vcpu.get_mp_state().context("KVM_GET_MP_STATE")?,
        })
    }

    /// Onto a fresh vCPU whose CPUID is already set.
    pub fn restore(&self, vcpu: &VcpuFd) -> Result<()> {
        vcpu.set_sregs(&self.sregs).context("KVM_SET_SREGS")?;
        let msrs = Msrs::from_entries(&self.msrs).map_err(|e| anyhow::anyhow!("MSR list: {e:?}"))?;
        let set = vcpu.set_msrs(&msrs).context("KVM_SET_MSRS")?;
        if set != self.msrs.len() {
            bail!("KVM refused to restore MSR {:#x}", self.msrs[set].index);
        }
        vcpu.set_regs(&self.regs).context("KVM_SET_REGS")?;
        // SAFETY: a kvm_xsave of the size KVM_GET_XSAVE returned, which the
        // capability check in check_xsave_size keeps at 4 KiB.
        unsafe { vcpu.set_xsave(&self.xsave) }.context("KVM_SET_XSAVE")?;
        vcpu.set_xcrs(&self.xcrs).context("KVM_SET_XCRS")?;
        vcpu.set_debug_regs(&self.debugregs).context("KVM_SET_DEBUGREGS")?;
        vcpu.set_vcpu_events(&self.events).context("KVM_SET_VCPU_EVENTS")?;
        vcpu.set_mp_state(self.mp_state).context("KVM_SET_MP_STATE")?;
        Ok(())
    }

    fn encode(&self, e: &mut Enc) {
        e.pod(&self.regs);
        e.pod(&self.sregs);
        e.pod(&self.xsave);
        e.pod(&self.xcrs);
        e.u64(self.msrs.len() as u64);
        for m in &self.msrs {
            e.u32(m.index);
            e.u64(m.data);
        }
        e.pod(&self.debugregs);
        e.pod(&self.events);
        e.pod(&self.mp_state);
    }

    fn decode(d: &mut Dec) -> Result<Self> {
        let (regs, sregs, xsave, xcrs) = (d.pod()?, d.pod()?, d.pod()?, d.pod()?);
        let msrs = (0..d.u64()?)
            .map(|_| Ok(kvm_msr_entry { index: d.u32()?, data: d.u64()?, ..Default::default() }))
            .collect::<Result<_>>()?;
        Ok(VcpuState { regs, sregs, xsave, xcrs, msrs, debugregs: d.pod()?, events: d.pod()?, mp_state: d.pod()? })
    }
}

/// The XSAVE area must fit KVM_GET_XSAVE's 4 KiB (else KVM_GET_XSAVE2 would
/// be needed).
pub fn check_xsave_size(kvm: &Kvm) -> Result<()> {
    let size = kvm.check_extension_int(Cap::Xsave2);
    if size > 4096 {
        bail!("this CPU's XSAVE area is {size} bytes; snapshots support 4096");
    }
    Ok(())
}

fn memory_hash(memory: &GuestMemoryMmap) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    let mut chunk = vec![0u8; 1 << 20];
    for region in memory.iter() {
        let slice = region.as_volatile_slice().context("guest memory")?;
        for offset in (0..slice.len()).step_by(chunk.len()) {
            slice.subslice(offset, chunk.len()).context("guest memory")?.copy_to(&mut chunk[..]);
            hasher.update(&chunk);
        }
    }
    Ok(*hasher.finalize().as_bytes())
}

pub struct Saved {
    pub dir: PathBuf,
    pub millis: u128,
    pub state_bytes: usize,
}

/// Writes a snapshot of everything to `dir`, which must not exist yet:
/// `overlay` is the disk's, when the run has a disk.
pub fn save(
    dir: &Path,
    identity: &Identity,
    vcpu: &VcpuState,
    vmm: &[u8],
    memory: &GuestMemoryMmap,
    overlay: Option<&[u8]>,
) -> Result<Saved> {
    let started = Instant::now();
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::create_dir(dir).with_context(|| format!("creating snapshot directory {}", dir.display()))?;
    // A sparse file: pages that are all zero stay holes, which read as zero.
    let file = File::create(dir.join("memory")).context("creating the snapshot memory file")?;
    file.set_len(boot::memory_size(memory)).context("sizing the snapshot memory file")?;
    let mut chunk = vec![0u8; 1 << 20];
    for region in memory.iter() {
        let slice = region.as_volatile_slice().context("guest memory")?;
        for offset in (0..slice.len()).step_by(chunk.len()) {
            slice.subslice(offset, chunk.len()).context("guest memory")?.copy_to(&mut chunk[..]);
            for (i, page) in chunk.chunks(4096).enumerate() {
                if page.iter().any(|&b| b != 0) {
                    file.write_all_at(page, region.start_addr().raw_value() + (offset + i * 4096) as u64)
                        .context("writing the snapshot memory")?;
                }
            }
        }
    }
    if let Some(overlay) = overlay {
        fs::write(dir.join("disk"), overlay).context("writing the snapshot disk overlay")?;
    }
    let mut e = Enc::default();
    e.0.extend_from_slice(MAGIC);
    e.u32(FORMAT_VERSION);
    identity.encode(&mut e);
    e.bytes(&memory_hash(memory)?);
    e.bytes(&overlay.map_or(Vec::new(), |o| blake3::hash(o).as_bytes().to_vec()));
    vcpu.encode(&mut e);
    e.bytes(vmm);
    fs::write(dir.join("state"), &e.0).context("writing the snapshot state")?;
    Ok(Saved { dir: dir.to_path_buf(), millis: started.elapsed().as_millis(), state_bytes: e.0.len() })
}

pub struct Loaded {
    pub identity: Identity,
    pub vcpu: VcpuState,
    pub vmm: Vec<u8>,
    pub memory: GuestMemoryMmap,
    /// The disk overlay, when the snapshot has a disk.
    pub overlay: Option<Vec<u8>>,
}

/// Reads a snapshot and maps its memory privately. Refuses other format
/// versions, and memory that no longer matches its hash.
pub fn load(dir: &Path) -> Result<Loaded> {
    let state = fs::read(dir.join("state")).with_context(|| format!("reading {}/state", dir.display()))?;
    if state.len() < 12 || &state[..8] != MAGIC {
        bail!("{} is not a seedvm snapshot", dir.display());
    }
    let mut d = Dec::new(&state[8..]);
    let version = d.u32()?;
    if version != FORMAT_VERSION {
        bail!("{} has snapshot format version {version}; this VMM reads only version {FORMAT_VERSION}", dir.display());
    }
    let identity = Identity::decode(&mut d)?;
    let expected: [u8; 32] = d.bytes()?.try_into().map_err(|_| anyhow::anyhow!("bad memory hash in the snapshot"))?;
    let overlay_hash = d.bytes()?;
    let vcpu = VcpuState::decode(&mut d)?;
    let vmm = d.bytes()?.to_vec();
    d.finish()?;

    let file = File::open(dir.join("memory")).with_context(|| format!("opening {}/memory", dir.display()))?;
    if file.metadata()?.len() != identity.memory_size {
        bail!("{}/memory is not {} bytes", dir.display(), identity.memory_size);
    }
    let region = MmapRegionBuilder::new(identity.memory_size as usize)
        .with_file_offset(FileOffset::new(file, 0))
        .with_mmap_prot(libc::PROT_READ | libc::PROT_WRITE)
        .with_mmap_flags(libc::MAP_PRIVATE | libc::MAP_NORESERVE)
        .build()
        .map_err(|e| anyhow::anyhow!("mapping the snapshot memory: {e:?}"))?;
    let region = GuestRegionMmap::new(region, GuestAddress(0)).context("the snapshot memory region")?;
    let memory = GuestMemoryMmap::from_regions(vec![region]).map_err(|e| anyhow::anyhow!("guest memory: {e:?}"))?;
    if memory_hash(&memory)? != expected {
        bail!("{}/memory does not match the hash in its state file", dir.display());
    }
    let overlay = match (&identity.disk, overlay_hash) {
        (None, []) => None,
        (Some(_), hash) => {
            let overlay = fs::read(dir.join("disk")).with_context(|| format!("reading {}/disk", dir.display()))?;
            if blake3::hash(&overlay).as_bytes()[..] != *hash {
                bail!("{}/disk does not match the hash in its state file", dir.display());
            }
            Some(overlay)
        }
        (None, _) => bail!("{} has a disk overlay hash but no disk", dir.display()),
    };
    Ok(Loaded { identity, vcpu, vmm, memory, overlay })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_msr_the_guest_can_write_is_left_out() {
        for index in msr::guest_writable() {
            assert!(!left_out(index), "MSR {index:#x}");
        }
    }
}
