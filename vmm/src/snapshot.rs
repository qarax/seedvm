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
//! a snapshot. The memory hash covers which pages hold something and what
//! (`PageHasher`), so a resume checks it by reading only the file's data,
//! never all of guest RAM.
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
use std::io::{BufReader, Read};
use std::ops::Range;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use kvm_bindings::{
    CpuId, Msrs, kvm_cpuid_entry2, kvm_debugregs, kvm_mp_state, kvm_msr_entry, kvm_regs, kvm_sregs, kvm_vcpu_events,
    kvm_xcrs, kvm_xsave,
};
use kvm_ioctls::VcpuFd;
use vm_memory::mmap::MmapRegionBuilder;
use vm_memory::{Bytes, FileOffset, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestRegionMmap};

use crate::block::BaseImage;
use crate::boot;
use crate::codec::{Dec, Enc};
use crate::msr;
use crate::vtime::NS_PER_BRANCH;

pub const FORMAT_VERSION: u32 = 13;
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
    /// `kernel` is the vmlinux image.
    pub fn new(kernel: &[u8], cpuid: &CpuId, memory_size: u64, disk: Option<BaseImage>) -> Self {
        Identity {
            kernel: *blake3::hash(kernel).as_bytes(),
            cpuid: cpuid.as_slice().to_vec(),
            ns_per_branch: NS_PER_BRANCH,
            memory_size,
            disk,
        }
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

impl VcpuState {
    /// The MSRs are the guest's (msr::guest_state), not all KVM lists: the
    /// rest the guest can neither read nor change, so they are as a new vCPU
    /// has them, and what a host's KVM lists is the host's (a KVM inside a
    /// VM lacks PMU MSRs the machine's has, and would refuse them).
    pub fn capture(vcpu: &VcpuFd) -> Result<Self> {
        let events = vcpu.get_vcpu_events().context("KVM_GET_VCPU_EVENTS")?;
        if events.exception.injected != 0 || events.exception.pending != 0 {
            bail!("an exception (vector {}) is in flight; snapshots are taken only where none is", events.exception.nr);
        }
        let entries: Vec<kvm_msr_entry> =
            msr::guest_state().map(|index| kvm_msr_entry { index, ..Default::default() }).collect();
        let mut msrs = Msrs::from_entries(&entries).map_err(|e| anyhow::anyhow!("MSR list: {e:?}"))?;
        let read = vcpu.get_msrs(&mut msrs).context("KVM_GET_MSRS")?;
        if read != entries.len() {
            bail!("KVM cannot read MSR {:#x}, which the guest may use", entries[read].index);
        }
        let msrs = msrs.as_slice().to_vec();
        let mut xsave = vcpu.get_xsave().context("KVM_GET_XSAVE")?;
        // Bytes 464 to 511 of the legacy area are software's: XSAVE and
        // FXSAVE leave them alone, so the guest never sees them, and the host
        // kernel puts its own XSAVE features there (as it does for ptrace),
        // which differ between hosts. Zeroed, the same guest state gives the
        // same snapshot on every host.
        xsave.region[464 / 4..512 / 4].fill(0);
        Ok(VcpuState {
            regs: vcpu.get_regs().context("KVM_GET_REGS")?,
            sregs: vcpu.get_sregs().context("KVM_GET_SREGS")?,
            xsave,
            xcrs: vcpu.get_xcrs().context("KVM_GET_XCRS")?,
            msrs,
            debugregs: vcpu.get_debug_regs().context("KVM_GET_DEBUGREGS")?,
            events,
            mp_state: vcpu.get_mp_state().context("KVM_GET_MP_STATE")?,
        })
    }

    /// Onto a vCPU whose CPUID is already set, and that is fresh or ran the
    /// same guest: what is not restored, no guest changes.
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

/// The page size of the memory hash.
const PAGE: usize = 4096;
static ZERO_PAGE: [u8; PAGE] = [0; PAGE];

/// The hash of guest memory: for each maximal run of pages that are not all
/// zero, in address order, the run's contents followed by its first page
/// number and its length in pages (8 bytes each, little-endian). It depends
/// only on what each page holds and where, so guest memory and a snapshot
/// file holding the same pages hash alike, whichever zero pages the file
/// stores as data and which as holes.
pub struct PageHasher {
    hasher: blake3::Hasher,
    /// The open run: its first page and length.
    run: Option<(u64, u64)>,
    /// The page after the last one seen.
    next: u64,
}

impl PageHasher {
    pub fn new() -> Self {
        PageHasher { hasher: blake3::Hasher::new(), run: None, next: 0 }
    }

    /// Consecutive pages from page number `first` on, which must not come
    /// before pages already seen; pages skipped over are zero.
    pub fn pages(&mut self, first: u64, bytes: &[u8]) {
        assert!(first >= self.next && bytes.len().is_multiple_of(PAGE), "pages out of order");
        if first != self.next {
            self.close();
        }
        // The start, in `bytes`, of the run's part not yet hashed.
        let mut unhashed = None;
        for (i, page) in bytes.as_chunks::<PAGE>().0.iter().enumerate() {
            if *page == ZERO_PAGE {
                if let Some(start) = unhashed.take() {
                    self.hasher.update(&bytes[start..i * PAGE]);
                }
                self.close();
            } else {
                self.run.get_or_insert((first + i as u64, 0)).1 += 1;
                unhashed.get_or_insert(i * PAGE);
            }
        }
        if let Some(start) = unhashed {
            self.hasher.update(&bytes[start..]);
        }
        self.next = first + (bytes.len() / PAGE) as u64;
    }

    fn close(&mut self) {
        if let Some((first, len)) = self.run.take() {
            self.hasher.update(&first.to_le_bytes());
            self.hasher.update(&len.to_le_bytes());
        }
    }

    pub fn finish(mut self) -> [u8; 32] {
        self.close();
        *self.hasher.finalize().as_bytes()
    }
}

/// Memory is hashed in segments of this many bytes, each by a PageHasher of
/// its own, so several threads can share the work; the memory hash is the
/// hash of the segments' hashes, in order.
const SEGMENT: u64 = 16 << 20;

/// The memory hash of `size` bytes of memory; `segment(start, end)` hashes
/// the pages of one segment with a PageHasher. Segments are hashed on as many
/// threads as there are cores for them (at most 8), which only read; all of
/// them have finished when this returns.
fn hash_by_segments(size: u64, segment: impl Fn(u64, u64) -> Result<[u8; 32]> + Sync) -> Result<[u8; 32]> {
    let count = size.div_ceil(SEGMENT) as usize;
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8).min(count.max(1));
    let next = AtomicUsize::new(0);
    let done: Vec<Vec<(usize, Result<[u8; 32]>)>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= count {
                            return mine;
                        }
                        let start = i as u64 * SEGMENT;
                        mine.push((i, segment(start, (start + SEGMENT).min(size))));
                    }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().expect("a memory hashing thread panicked")).collect()
    });
    let mut hashes = vec![[0u8; 32]; count];
    for (i, hash) in done.into_iter().flatten() {
        hashes[i] = hash?;
    }
    let mut hasher = blake3::Hasher::new();
    for hash in &hashes {
        hasher.update(hash);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// The memory hash of guest RAM.
pub fn memory_hash(memory: &GuestMemoryMmap) -> Result<[u8; 32]> {
    hash_by_segments(boot::memory_size(memory), |start, end| {
        let mut hasher = PageHasher::new();
        let mut piece = vec![0u8; 1 << 20];
        let mut at = start;
        while at < end {
            let n = piece.len().min((end - at) as usize);
            memory.read_slice(&mut piece[..n], GuestAddress(at)).context("reading guest memory")?;
            hasher.pages(at / PAGE as u64, &piece[..n]);
            at += n as u64;
        }
        Ok(hasher.finish())
    })
}

/// The memory hash of a snapshot's memory file of `size` bytes, read from
/// the file's data alone: its holes are zero, so they are not read.
fn file_memory_hash(file: &File, size: u64) -> Result<[u8; 32]> {
    let seek = |at: u64, whence: libc::c_int| -> std::io::Result<Option<u64>> {
        // SAFETY: lseek on a descriptor the caller owns. Threads share its
        // file offset, which is fine: every read is a pread at an offset of
        // its own.
        match unsafe { libc::lseek(file.as_raw_fd(), at as libc::off_t, whence) } {
            n if n >= 0 => Ok(Some(n as u64)),
            _ => match std::io::Error::last_os_error() {
                // No data at or after `at`.
                e if e.raw_os_error() == Some(libc::ENXIO) => Ok(None),
                e => Err(e),
            },
        }
    };
    hash_by_segments(size, |start, end| {
        let mut hasher = PageHasher::new();
        let mut piece = vec![0u8; 1 << 20];
        let mut at = start;
        while at < end {
            let Some(data) = seek(at, libc::SEEK_DATA).context("finding data in the snapshot memory file")? else {
                break;
            };
            if data >= end {
                break;
            }
            let hole =
                seek(data, libc::SEEK_HOLE).context("finding holes in the snapshot memory file")?.unwrap_or(size);
            // Whole pages, each once.
            let mut pos = (data / PAGE as u64 * PAGE as u64).max(at);
            let stop = hole.div_ceil(PAGE as u64).saturating_mul(PAGE as u64).min(end);
            while pos < stop {
                let n = piece.len().min((stop - pos) as usize);
                file.read_exact_at(&mut piece[..n], pos).context("reading the snapshot memory file")?;
                hasher.pages(pos / PAGE as u64, &piece[..n]);
                pos += n as u64;
            }
            at = stop;
        }
        Ok(hasher.finish())
    })
}

pub struct Saved {
    pub dir: PathBuf,
    pub millis: u128,
    pub state_bytes: usize,
}

/// Everything about a run but its memory.
pub struct State {
    pub vcpu: VcpuState,
    /// The VMM's (encoded by vmm.rs).
    pub vmm: Vec<u8>,
    /// The disk's, when the run has a disk.
    pub overlay: Option<Vec<u8>>,
}

/// Writes guest memory to `file`, which is empty: pages that are all zero stay
/// holes, which read as zero. Returns the runs of the others, in bytes.
fn write_memory(memory: &GuestMemoryMmap, file: &File) -> Result<Vec<Range<u64>>> {
    let size = boot::memory_size(memory);
    file.set_len(size).context("sizing the snapshot memory file")?;
    let mut piece = vec![0u8; 1 << 20];
    let mut runs: Vec<Range<u64>> = Vec::new();
    for at in (0..size).step_by(piece.len()) {
        let n = piece.len().min((size - at) as usize);
        memory.read_slice(&mut piece[..n], GuestAddress(at)).context("reading guest memory")?;
        for (i, page) in piece[..n].as_chunks::<PAGE>().0.iter().enumerate() {
            if *page != ZERO_PAGE {
                let page_at = at + (i * PAGE) as u64;
                file.write_all_at(page, page_at).context("writing the snapshot memory")?;
                match runs.last_mut() {
                    Some(run) if run.end == page_at => run.end += PAGE as u64,
                    _ => runs.push(page_at..page_at + PAGE as u64),
                }
            }
        }
    }
    Ok(runs)
}

/// A snapshot this process keeps to itself, in memory, to go on from again
/// (replay.rs).
pub struct Kept {
    pub state: State,
    memory: File,
    /// Where `memory` has data: whole pages, runs with little between them
    /// taken for one.
    data: Vec<Range<u64>>,
}

/// Runs of data closer than this are mapped as one.
const GAP: u64 = 16 * PAGE as u64;

impl Kept {
    pub fn new(state: State, memory: &GuestMemoryMmap) -> Result<Self> {
        // SAFETY: a NUL-terminated name; the new descriptor is the File's alone.
        let file = unsafe {
            let fd = libc::memfd_create(c"seedvm-kept".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error()).context("memfd_create");
            }
            File::from_raw_fd(fd)
        };
        let mut data: Vec<Range<u64>> = Vec::new();
        for run in write_memory(memory, &file)? {
            match data.last_mut() {
                Some(last) if run.start - last.end < GAP => last.end = run.end,
                _ => data.push(run),
            }
        }
        Ok(Kept { state, memory: file, data })
    }

    /// Makes `memory`, the guest's this was taken of, what it was then. The
    /// guest changes a copy of its own. Only the data is mapped from the file:
    /// reading a hole of a file in memory would fill it.
    pub fn restore(&self, memory: &GuestMemoryMmap) -> Result<()> {
        let map = |run: &Range<u64>, flags: libc::c_int, fd: libc::c_int| {
            let host = memory.get_host_address(GuestAddress(run.start)).context("guest memory host address")?;
            // SAFETY: replaces whole pages of guest memory, which this process
            // allocated and which is unmapped as a whole when it is dropped.
            // The vCPU is not running, and nothing keeps a reference into it.
            let mapped = unsafe {
                libc::mmap(
                    host.cast(),
                    (run.end - run.start) as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_FIXED | libc::MAP_NORESERVE | flags,
                    fd,
                    run.start as libc::off_t,
                )
            };
            if mapped == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error()).context("mapping memory that was kept");
            }
            Ok(())
        };
        map(&(0..boot::memory_size(memory)), libc::MAP_ANONYMOUS, -1)?;
        self.data.iter().try_for_each(|run| map(run, 0, self.memory.as_raw_fd()))
    }

    /// How much of the host's memory it takes.
    pub fn bytes(&self) -> Result<u64> {
        let overlay = self.state.overlay.as_ref().map_or(0, Vec::len);
        Ok(self.memory.metadata()?.blocks() * 512 + (self.state.vmm.len() + overlay) as u64)
    }
}

/// Writes a snapshot of everything to `dir`, which must not exist yet.
pub fn save(dir: &Path, identity: &Identity, state: &State, memory: &GuestMemoryMmap) -> Result<Saved> {
    let started = Instant::now();
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::create_dir(dir).with_context(|| format!("creating snapshot directory {}", dir.display()))?;
    let file = File::create(dir.join("memory")).context("creating the snapshot memory file")?;
    write_memory(memory, &file)?;
    let memory_hash = memory_hash(memory)?;
    let overlay = state.overlay.as_deref();
    if let Some(overlay) = overlay {
        fs::write(dir.join("disk"), overlay).context("writing the snapshot disk overlay")?;
    }
    let mut e = Enc::default();
    e.0.extend_from_slice(MAGIC);
    e.u32(FORMAT_VERSION);
    identity.encode(&mut e);
    e.bytes(&memory_hash);
    e.bytes(&overlay.map_or(Vec::new(), |o| blake3::hash(o).as_bytes().to_vec()));
    state.vcpu.encode(&mut e);
    e.bytes(&state.vmm);
    fs::write(dir.join("state"), &e.0).context("writing the snapshot state")?;
    Ok(Saved { dir: dir.to_path_buf(), millis: started.elapsed().as_millis(), state_bytes: e.0.len() })
}

pub struct Loaded {
    pub identity: Identity,
    pub vcpu: VcpuState,
    pub vmm: Vec<u8>,
    pub memory: GuestMemoryMmap,
    /// The disk overlay's hash, when the snapshot has a disk (`load_overlay`).
    pub overlay_hash: Option<[u8; 32]>,
}

/// Reads a snapshot, checks its memory file against its hash (reading the
/// file's data, not the mapping) and maps it privately. Refuses other format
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
    if file_memory_hash(&file, identity.memory_size)? != expected {
        bail!("{}/memory does not match the hash in its state file", dir.display());
    }
    let region = MmapRegionBuilder::new(identity.memory_size as usize)
        .with_file_offset(FileOffset::new(file, 0))
        .with_mmap_prot(libc::PROT_READ | libc::PROT_WRITE)
        .with_mmap_flags(libc::MAP_PRIVATE | libc::MAP_NORESERVE)
        .build()
        .map_err(|e| anyhow::anyhow!("mapping the snapshot memory: {e:?}"))?;
    let region = GuestRegionMmap::new(region, GuestAddress(0)).context("the snapshot memory region")?;
    let memory = GuestMemoryMmap::from_regions(vec![region]).map_err(|e| anyhow::anyhow!("guest memory: {e:?}"))?;
    let overlay_hash = match (&identity.disk, overlay_hash) {
        (None, []) => None,
        (Some(_), hash) => Some(hash.try_into().map_err(|_| anyhow::anyhow!("bad disk overlay hash in the snapshot"))?),
        (None, _) => bail!("{} has a disk overlay hash but no disk", dir.display()),
    };
    Ok(Loaded { identity, vcpu, vmm, memory, overlay_hash })
}

/// Streams the disk overlay of the snapshot in `dir` into `decode` while
/// another thread checks the file against `expected`, the hash `load` read
/// from its state. Both have finished, and the hash matched, when this
/// returns Ok.
pub fn load_overlay(dir: &Path, expected: [u8; 32], decode: impl FnOnce(&mut dyn Read) -> Result<()>) -> Result<()> {
    let path = dir.join("disk");
    let file = File::open(&path).with_context(|| format!("opening {}", path.display()))?;
    let (decoded, hash) = std::thread::scope(|s| {
        let hashing = s.spawn(|| -> Result<blake3::Hash> {
            let mut hasher = blake3::Hasher::new();
            let mut piece = vec![0u8; 1 << 20];
            let mut at = 0;
            loop {
                let n = file.read_at(&mut piece, at).with_context(|| format!("reading {}", path.display()))?;
                if n == 0 {
                    return Ok(hasher.finalize());
                }
                hasher.update(&piece[..n]);
                at += n as u64;
            }
        });
        let decoded = decode(&mut BufReader::with_capacity(1 << 20, &file));
        (decoded, hashing.join().expect("the overlay hashing thread panicked"))
    });
    if *hash?.as_bytes() != expected {
        bail!("{} does not match the hash in its state file", path.display());
    }
    decoded.with_context(|| format!("decoding {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGES: u64 = 600;

    fn guest(pages: &[(u64, &[u8])]) -> GuestMemoryMmap {
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), PAGES as usize * PAGE)]).unwrap();
        for (page, bytes) in pages {
            memory.write_slice(bytes, GuestAddress(page * PAGE as u64)).unwrap();
        }
        memory
    }

    /// A memory file of `PAGES` pages holding `pages` as data, the rest holes.
    fn memory_file(name: &str, pages: &[(u64, &[u8])]) -> (File, PathBuf) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("memory-{name}-{}", std::process::id()));
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(PAGES * PAGE as u64).unwrap();
        for (page, bytes) in pages {
            file.write_all_at(bytes, page * PAGE as u64).unwrap();
        }
        (file, path)
    }

    #[test]
    fn the_memory_hash_ignores_how_zero_pages_are_stored() {
        let (run, one) = (vec![1u8; 3 * PAGE], [2u8; 10]);
        let from_memory = memory_hash(&guest(&[(2, &run), (300, &one)])).unwrap();
        // The same pages, with zero pages stored as data in between and on
        // both sides of the non-zero ones.
        let zeros = vec![0u8; 5 * PAGE];
        let (file, path) = memory_file("zeros", &[(0, &zeros), (2, &run), (299, &zeros[..3 * PAGE]), (300, &one)]);
        assert_eq!(file_memory_hash(&file, PAGES * PAGE as u64).unwrap(), from_memory);
        fs::remove_file(path).unwrap();
        // The hash of empty memory is the hash of an empty file.
        let (file, path) = memory_file("empty", &[]);
        assert_eq!(file_memory_hash(&file, PAGES * PAGE as u64).unwrap(), memory_hash(&guest(&[])).unwrap());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn memory_and_file_agree_across_segments() {
        let size = 2 * SEGMENT + 5 * PAGE as u64;
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), size as usize)]).unwrap();
        // A run across the first segment boundary, and the last page.
        let run = vec![4u8; 6 * PAGE];
        let (at, last) = (SEGMENT - 3 * PAGE as u64, size - PAGE as u64);
        memory.write_slice(&run, GuestAddress(at)).unwrap();
        memory.write_slice(&[5u8; PAGE], GuestAddress(last)).unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("memory-segments-{}", std::process::id()));
        let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        file.set_len(size).unwrap();
        file.write_all_at(&run, at).unwrap();
        file.write_all_at(&[5u8; PAGE], last).unwrap();
        assert_eq!(file_memory_hash(&file, size).unwrap(), memory_hash(&memory).unwrap());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_memory_hash_depends_on_contents_and_positions() {
        let page = [3u8; PAGE];
        let hash = |pages: &[(u64, &[u8])]| memory_hash(&guest(pages)).unwrap();
        let base = hash(&[(10, &page), (11, &page)]);
        assert_ne!(base, hash(&[(10, &page), (12, &page)]));
        assert_ne!(base, hash(&[(11, &page), (12, &page)]));
        assert_ne!(base, hash(&[(10, &page), (11, &page[..PAGE - 1])]));
        assert_ne!(base, hash(&[(10, &page)]));
        assert_eq!(base, hash(&[(10, &page), (11, &page), (40, &[0u8; 8])]));
    }
}
