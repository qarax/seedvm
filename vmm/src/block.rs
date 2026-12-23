//! The guest's disk: a virtio-mmio block device (virtio 1.x, one split
//! queue) over a read-only base image and an overlay of the blocks the guest
//! has written.
//!
//! Requests complete synchronously inside the exit that notifies the queue:
//! no ioeventfd, no threads. The interrupt goes to the PIC as an edge when
//! the device's interrupt status goes from clear to set; the driver takes
//! every completed request from the used ring when it handles it.
//!
//! The base image is opened read-only and never written, so any number of
//! runs share it. Its index (`seedvm index`) holds a hash of each 64 KiB
//! chunk; each chunk is checked the first time the guest reads from it, and
//! the hash of the index is the image's identity in snapshots. The overlay belongs to the run (a snapshot carries it) and
//! tracks which written blocks the guest has flushed (VIRTIO_BLK_T_FLUSH)
//! and which it has not.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use virtio_queue::{Queue, QueueState, QueueT};
use vm_memory::{Address, Bytes, GuestMemoryBackend, GuestMemoryMmap, VolatileSlice};

use crate::codec::{Dec, Enc};
use crate::disklog::{DiskLog, Header};

/// Where the device's registers are, and its interrupt line.
pub const MMIO_BASE: u64 = 0xd000_0000;
pub const MMIO_SIZE: u64 = 0x1000;
pub const IRQ: u8 = 5;

/// The overlay's unit, and the virtio-blk sector.
pub const BLOCK: usize = 4096;
const SECTOR: u64 = 512;
const QUEUE_SIZE: u16 = 256;

// virtio-mmio registers (version 2).
const MAGIC_VALUE: u64 = 0x000;
const VERSION: u64 = 0x004;
const DEVICE_ID: u64 = 0x008;
const VENDOR_ID: u64 = 0x00c;
const DEVICE_FEATURES: u64 = 0x010;
const DEVICE_FEATURES_SEL: u64 = 0x014;
const DRIVER_FEATURES: u64 = 0x020;
const DRIVER_FEATURES_SEL: u64 = 0x024;
const QUEUE_SEL: u64 = 0x030;
const QUEUE_NUM_MAX: u64 = 0x034;
const QUEUE_NUM: u64 = 0x038;
const QUEUE_READY: u64 = 0x044;
const QUEUE_NOTIFY: u64 = 0x050;
const INTERRUPT_STATUS: u64 = 0x060;
const INTERRUPT_ACK: u64 = 0x064;
const STATUS: u64 = 0x070;
const QUEUE_DESC_LOW: u64 = 0x080;
const QUEUE_DESC_HIGH: u64 = 0x084;
const QUEUE_DRIVER_LOW: u64 = 0x090;
const QUEUE_DRIVER_HIGH: u64 = 0x094;
const QUEUE_DEVICE_LOW: u64 = 0x0a0;
const QUEUE_DEVICE_HIGH: u64 = 0x0a4;
const CONFIG_GENERATION: u64 = 0x0fc;
const CONFIG: u64 = 0x100;

const STATUS_FEATURES_OK: u32 = 8;
const INTERRUPT_USED_BUFFER: u32 = 1;

const VIRTIO_F_VERSION_1: u64 = 1 << 32;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
/// What the device offers: virtio 1.x, multi-segment requests, and a
/// write-back cache the driver must flush (so the guest's fsyncs reach us).
const DEVICE_FEATURE_BITS: u64 = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_GET_ID: u32 = 8;
const VIRTIO_BLK_S_OK: u8 = 0;
const DISK_ID: &[u8] = b"seedvm-disk";

pub type Block = Box<[u8; BLOCK]>;

/// The base image is checked in chunks of this size, each the first time the
/// guest reads from it, against the image's index.
pub const CHUNK: usize = 64 << 10;
const INDEX_MAGIC: &[u8; 8] = b"SEEDVMIX";
const INDEX_VERSION: u32 = 1;
const INDEX_HEADER: usize = 8 + 4 + 4 + 8;

/// Where an image's index lives: next to it, with ".index" appended.
pub fn index_path(image: &Path) -> PathBuf {
    let mut path = image.as_os_str().to_owned();
    path.push(".index");
    PathBuf::from(path)
}

/// `seedvm index`: writes the index of `image`, the BLAKE3 hash of each of
/// its `CHUNK`-byte chunks, to `index_path(image)`; returns that path.
pub fn write_index(image: &Path) -> Result<PathBuf> {
    let file = File::open(image).with_context(|| format!("opening {}", image.display()))?;
    let size = file.metadata()?.len();
    let mut index = Vec::with_capacity(INDEX_HEADER + chunks(size) * 32);
    index.extend_from_slice(INDEX_MAGIC);
    index.extend_from_slice(&INDEX_VERSION.to_le_bytes());
    index.extend_from_slice(&(CHUNK as u32).to_le_bytes());
    index.extend_from_slice(&size.to_le_bytes());
    let mut chunk = vec![0u8; CHUNK];
    for i in 0..chunks(size) {
        let n = chunk_len(size, i);
        file.read_exact_at(&mut chunk[..n], (i * CHUNK) as u64)
            .with_context(|| format!("reading {}", image.display()))?;
        index.extend_from_slice(blake3::hash(&chunk[..n]).as_bytes());
    }
    let path = index_path(image);
    let part = path.with_extension("index.part");
    std::fs::write(&part, &index).with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, &path).with_context(|| format!("renaming {} to {}", part.display(), path.display()))?;
    Ok(path)
}

fn chunks(size: u64) -> usize {
    size.div_ceil(CHUNK as u64) as usize
}

fn chunk_len(size: u64, i: usize) -> usize {
    CHUNK.min((size - (i * CHUNK) as u64) as usize)
}

/// The read-only base image, checked against its index as it is read, and
/// the blocks written over it.
pub struct Disk {
    base: File,
    /// For error messages.
    path: PathBuf,
    size: u64,
    /// Each chunk's hash, from the index.
    chunk_hashes: Vec<[u8; 32]>,
    /// Which chunks have been read and found to match.
    checked: Vec<bool>,
    /// Written, and flushed since.
    flushed: BTreeMap<u64, Block>,
    /// Written since the last flush.
    pending: BTreeMap<u64, Block>,
    /// Where every write and flush goes too, if the run keeps a log.
    pub log: Option<DiskLog>,
}

/// What a snapshot needs to know about the base image: the hash of its
/// index, which stands for its contents, and its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseImage {
    pub hash: [u8; 32],
    pub size: u64,
}

impl Disk {
    /// Opens the base image read-only, with an empty overlay. Reads only its
    /// index; the chunks are checked as the guest reads them.
    pub fn open(path: &Path) -> Result<(Disk, BaseImage)> {
        let base = File::open(path).with_context(|| format!("opening the disk image {}", path.display()))?;
        let size = base.metadata()?.len();
        if size == 0 || !size.is_multiple_of(BLOCK as u64) {
            bail!("the disk image {} is {size} bytes, not a whole number of {BLOCK}-byte blocks", path.display());
        }
        let index_file = index_path(path);
        let index = std::fs::read(&index_file).with_context(|| {
            format!(
                "reading {}, the index of the disk image (build it with: seedvm index {})",
                index_file.display(),
                path.display()
            )
        })?;
        let header_ok = index.len() >= INDEX_HEADER
            && &index[..8] == INDEX_MAGIC
            && index[8..12] == INDEX_VERSION.to_le_bytes()
            && index[12..16] == (CHUNK as u32).to_le_bytes();
        if !header_ok {
            bail!("{} is not a seedvm image index of this version", index_file.display());
        }
        let indexed_size = u64::from_le_bytes(index[16..24].try_into().unwrap());
        if indexed_size != size || index.len() != INDEX_HEADER + chunks(size) * 32 {
            bail!(
                "{} is the index of a {indexed_size}-byte image, but {} is {size} bytes: the image changed after it \
                 was indexed (seedvm index {} builds it again)",
                index_file.display(),
                path.display(),
                path.display()
            );
        }
        let chunk_hashes = index[INDEX_HEADER..].as_chunks::<32>().0.to_vec();
        let image = BaseImage { hash: *blake3::hash(&index).as_bytes(), size };
        let disk = Disk {
            base,
            path: path.to_path_buf(),
            size,
            checked: vec![false; chunk_hashes.len()],
            chunk_hashes,
            flushed: BTreeMap::new(),
            pending: BTreeMap::new(),
            log: None,
        };
        Ok((disk, image))
    }

    /// Checks every chunk of the base image that bytes [offset, offset + len)
    /// fall in and that has not been checked yet.
    fn check_chunks(&mut self, offset: u64, len: usize) -> Result<()> {
        let (first, last) = ((offset / CHUNK as u64) as usize, ((offset + len as u64 - 1) / CHUNK as u64) as usize);
        let mut chunk = Vec::new();
        for i in first..=last {
            if self.checked[i] {
                continue;
            }
            chunk.resize(chunk_len(self.size, i), 0);
            self.base.read_exact_at(&mut chunk, (i * CHUNK) as u64).context("reading the disk image")?;
            if blake3::hash(&chunk).as_bytes() != &self.chunk_hashes[i] {
                bail!(
                    "bytes {:#x}..{:#x} of the disk image {} do not match its index: the image changed after it was \
                     indexed",
                    i * CHUNK,
                    i * CHUNK + chunk.len(),
                    self.path.display()
                );
            }
            self.checked[i] = true;
        }
        Ok(())
    }

    fn written_block(&self, index: u64) -> Option<&Block> {
        self.pending.get(&index).or_else(|| self.flushed.get(&index))
    }

    /// One block as the guest sees it.
    pub fn block(&mut self, index: u64) -> Result<Block> {
        if let Some(b) = self.written_block(index) {
            return Ok(b.clone());
        }
        let at = index * BLOCK as u64;
        self.check_chunks(at, BLOCK)?;
        let mut b: Block = Box::new([0; BLOCK]);
        self.base.read_exact_at(&mut b[..], at).context("reading the disk image")?;
        Ok(b)
    }

    /// The bytes at `offset` as the guest sees them, for someone else.
    pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.check_range(offset, buf.len())?;
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let within = (at % BLOCK as u64) as usize;
            let n = (BLOCK - within).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&self.block(at / BLOCK as u64)?[within..within + n]);
            done += n;
        }
        Ok(())
    }

    fn check_range(&self, offset: u64, len: usize) -> Result<()> {
        if offset.checked_add(len as u64).is_none_or(|end| end > self.size) {
            bail!("disk access of {len} bytes at {offset:#x} runs past the {}-byte disk", self.size);
        }
        Ok(())
    }

    /// Reads `dest.len()` bytes at `offset` straight into guest memory:
    /// written blocks from the overlay, each run of other blocks from the
    /// base image in one read.
    fn read(&mut self, offset: u64, dest: &VolatileSlice<'_>) -> Result<()> {
        self.check_range(offset, dest.len())?;
        let piece = |done: usize| {
            let at = offset + done as u64;
            let within = (at % BLOCK as u64) as usize;
            (at / BLOCK as u64, within, (BLOCK - within).min(dest.len() - done))
        };
        let mut done = 0;
        while done < dest.len() {
            let (index, within, n) = piece(done);
            if let Some(b) = self.written_block(index) {
                dest.subslice(done, n)?.copy_from(&b[within..within + n]);
                done += n;
                continue;
            }
            let start = done;
            done += n;
            while done < dest.len() && self.written_block(piece(done).0).is_none() {
                done += piece(done).2;
            }
            let at = offset + start as u64;
            self.check_chunks(at, done - start)?;
            let part = dest.subslice(start, done - start)?;
            let guard = part.ptr_guard_mut();
            // SAFETY: the guard points at part.len() bytes of guest memory,
            // which stays mapped while the guard lives. The vCPU is stopped in
            // the exit that made this request and nothing else touches guest
            // memory, so the slice is the only access to those bytes.
            let bytes = unsafe { std::slice::from_raw_parts_mut(guard.as_ptr(), part.len()) };
            self.base.read_exact_at(bytes, at).context("reading the disk image")?;
        }
        Ok(())
    }

    /// Writes `src` (guest memory, from `page` on) at `offset`, into the
    /// overlay.
    fn write(&mut self, offset: u64, src: &VolatileSlice<'_>, page: u64) -> Result<()> {
        self.check_range(offset, src.len())?;
        let mut done = 0;
        while done < src.len() {
            let at = offset + done as u64;
            let (index, within) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
            let n = (BLOCK - within).min(src.len() - done);
            // A whole block replaces what was there; part of one changes it.
            let mut block = if n == BLOCK { Box::new([0; BLOCK]) } else { self.block(index)? };
            src.subslice(done, n)?.copy_to(&mut block[within..within + n]);
            if let Some(log) = &mut self.log {
                log.write(index, block.clone(), page + done as u64);
            }
            self.pending.insert(index, block);
            done += n;
        }
        Ok(())
    }

    /// Everything written so far is now durable.
    fn flush(&mut self) {
        self.flushed.append(&mut self.pending);
        if let Some(log) = &mut self.log {
            log.flush();
        }
    }

    /// Block `index` as an earlier run left it, before this one starts.
    pub fn leave(&mut self, index: u64, block: Block) -> Result<()> {
        self.check_range(index.saturating_mul(BLOCK as u64), BLOCK)?;
        self.flushed.insert(index, block);
        Ok(())
    }

    /// Logs every write and flush from here on, after what an earlier run
    /// left.
    pub fn log_to(&mut self, path: &Path, header: &Header) -> Result<()> {
        let mut log = DiskLog::create(path, header)?;
        for (index, block) in &self.flushed {
            log.write(*index, block.clone(), 0);
        }
        log.flush();
        log.stamp(None, 0, 0)?;
        self.log = Some(log);
        Ok(())
    }

    /// Blocks written and flushed, and written but not flushed.
    pub fn written(&self) -> (usize, usize) {
        (self.flushed.len(), self.pending.len())
    }

    /// The overlay: each block's index and contents, flushed ones first.
    pub fn encode_overlay(&self, e: &mut Enc) {
        for map in [&self.flushed, &self.pending] {
            e.u64(map.len() as u64);
            for (index, block) in map {
                e.u64(*index);
                e.0.extend_from_slice(&block[..]);
            }
        }
    }

    /// Reads what `encode_overlay` wrote, to its end.
    pub fn decode_overlay(&mut self, r: &mut dyn Read) -> Result<()> {
        fn read_u64(r: &mut dyn Read) -> Result<u64> {
            let mut bytes = [0u8; 8];
            r.read_exact(&mut bytes).context("the disk overlay ends early")?;
            Ok(u64::from_le_bytes(bytes))
        }
        fn read_map(r: &mut dyn Read) -> Result<BTreeMap<u64, Block>> {
            let mut map = BTreeMap::new();
            for _ in 0..read_u64(r)? {
                let index = read_u64(r)?;
                let mut block: Block = Box::new([0; BLOCK]);
                r.read_exact(&mut block[..]).context("the disk overlay ends early")?;
                map.insert(index, block);
            }
            Ok(map)
        }
        self.flushed = read_map(r)?;
        self.pending = read_map(r)?;
        if r.read(&mut [0u8; 1])? != 0 {
            bail!("the disk overlay has bytes left over");
        }
        Ok(())
    }

    /// A hash of the overlay (which blocks hold what, and which are flushed).
    pub fn overlay_hash(&self) -> blake3::Hash {
        let mut e = Enc::default();
        self.encode_overlay(&mut e);
        blake3::hash(&e.0)
    }
}

/// The virtio-mmio transport and the block device behind it.
pub struct VirtioBlk {
    pub disk: Disk,
    status: u32,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u32,
    queue: Queue,
    interrupt_status: u32,
}

fn word(offset: u64, data: &[u8]) -> Result<u32> {
    match data {
        [a, b, c, d] => Ok(u32::from_le_bytes([*a, *b, *c, *d])),
        _ => bail!("virtio-mmio: {}-byte write to register {offset:#x}", data.len()),
    }
}

impl VirtioBlk {
    pub fn new(disk: Disk) -> Self {
        VirtioBlk {
            disk,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            queue: Queue::new(QUEUE_SIZE).expect("a power-of-two queue size"),
            interrupt_status: 0,
        }
    }

    fn reset(&mut self) {
        self.status = 0;
        self.driver_features = 0;
        self.queue.reset();
        self.interrupt_status = 0;
    }

    /// virtio_blk_config: capacity in sectors, size_max (unused), seg_max.
    fn config(&self) -> [u8; 16] {
        let mut c = [0u8; 16];
        c[..8].copy_from_slice(&(self.disk.size / SECTOR).to_le_bytes());
        c[12..16].copy_from_slice(&u32::from(QUEUE_SIZE - 2).to_le_bytes());
        c
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        if offset >= CONFIG {
            let config = self.config();
            let at = (offset - CONFIG) as usize;
            let Some(bytes) = config.get(at..at + data.len()) else {
                bail!("virtio-blk: {}-byte config read at {at:#x}", data.len());
            };
            data.copy_from_slice(bytes);
            return Ok(());
        }
        let value: u32 = match offset {
            MAGIC_VALUE => 0x7472_6976,
            VERSION => 2,
            DEVICE_ID => 2,
            // "seed", little-endian.
            VENDOR_ID => 0x6465_6573,
            DEVICE_FEATURES => match self.device_features_sel {
                0 => DEVICE_FEATURE_BITS as u32,
                1 => (DEVICE_FEATURE_BITS >> 32) as u32,
                _ => 0,
            },
            QUEUE_NUM_MAX if self.queue_sel == 0 => u32::from(QUEUE_SIZE),
            QUEUE_READY if self.queue_sel == 0 => u32::from(self.queue.ready()),
            // Queues other than 0 do not exist.
            QUEUE_NUM_MAX | QUEUE_READY => 0,
            INTERRUPT_STATUS => self.interrupt_status,
            STATUS => self.status,
            CONFIG_GENERATION => 0,
            _ => bail!("virtio-mmio: read of register {offset:#x}"),
        };
        match data.len() {
            4 => data.copy_from_slice(&value.to_le_bytes()),
            n => bail!("virtio-mmio: {n}-byte read of register {offset:#x}"),
        }
        Ok(())
    }

    /// Returns whether the interrupt line should pulse.
    pub fn write(&mut self, offset: u64, data: &[u8], memory: &GuestMemoryMmap) -> Result<bool> {
        let value = word(offset, data)?;
        let queue_reg = matches!(
            offset,
            QUEUE_NUM
                | QUEUE_READY
                | QUEUE_DESC_LOW
                | QUEUE_DESC_HIGH
                | QUEUE_DRIVER_LOW
                | QUEUE_DRIVER_HIGH
                | QUEUE_DEVICE_LOW
                | QUEUE_DEVICE_HIGH
        );
        if queue_reg && self.queue_sel != 0 {
            bail!("virtio-mmio: write to register {offset:#x} of queue {}, which does not exist", self.queue_sel);
        }
        match offset {
            DEVICE_FEATURES_SEL => self.device_features_sel = value,
            DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            DRIVER_FEATURES => match self.driver_features_sel {
                0 => self.driver_features = (self.driver_features & !0xffff_ffff) | u64::from(value),
                1 => self.driver_features = (self.driver_features & 0xffff_ffff) | (u64::from(value) << 32),
                sel => bail!("virtio-mmio: driver features word {sel}"),
            },
            QUEUE_SEL => self.queue_sel = value,
            QUEUE_NUM => self.queue.set_size(value as u16),
            QUEUE_READY => self.queue.set_ready(value == 1),
            QUEUE_DESC_LOW => self.queue.set_desc_table_address(Some(value), None),
            QUEUE_DESC_HIGH => self.queue.set_desc_table_address(None, Some(value)),
            QUEUE_DRIVER_LOW => self.queue.set_avail_ring_address(Some(value), None),
            QUEUE_DRIVER_HIGH => self.queue.set_avail_ring_address(None, Some(value)),
            QUEUE_DEVICE_LOW => self.queue.set_used_ring_address(Some(value), None),
            QUEUE_DEVICE_HIGH => self.queue.set_used_ring_address(None, Some(value)),
            QUEUE_NOTIFY => return self.notify(value, memory),
            INTERRUPT_ACK => self.interrupt_status &= !value,
            STATUS if value == 0 => self.reset(),
            STATUS => {
                if value & STATUS_FEATURES_OK != 0 && self.status & STATUS_FEATURES_OK == 0 {
                    let extra = self.driver_features & !DEVICE_FEATURE_BITS;
                    if extra != 0 || self.driver_features & VIRTIO_F_VERSION_1 == 0 {
                        bail!(
                            "virtio-blk: the driver accepted features {:#x}; the device offers {DEVICE_FEATURE_BITS:#x} and needs VERSION_1",
                            self.driver_features
                        );
                    }
                }
                self.status = value;
            }
            _ => bail!("virtio-mmio: write of {value:#x} to register {offset:#x}"),
        }
        Ok(false)
    }

    /// Carries out every request the driver has made available.
    fn notify(&mut self, queue: u32, memory: &GuestMemoryMmap) -> Result<bool> {
        if queue != 0 || !self.queue.ready() || !self.queue.is_valid(memory) {
            bail!("virtio-blk: notify for queue {queue}, which is not ready and valid");
        }
        let mut completed = false;
        while let Some(chain) = self.queue.pop_descriptor_chain(memory) {
            let head = chain.head_index();
            let descriptors: Vec<_> = chain.collect();
            let written = self.request(&descriptors, memory)?;
            self.queue.add_used(memory, head, written).map_err(|e| anyhow::anyhow!("virtio-blk: used ring: {e:?}"))?;
            completed = true;
        }
        let raise = completed && self.interrupt_status & INTERRUPT_USED_BUFFER == 0;
        if completed {
            self.interrupt_status |= INTERRUPT_USED_BUFFER;
        }
        Ok(raise)
    }

    /// One request: header, data, status. Returns the bytes written to the
    /// driver's buffers.
    fn request(
        &mut self,
        descriptors: &[virtio_queue::desc::split::Descriptor],
        memory: &GuestMemoryMmap,
    ) -> Result<u32> {
        let [header, data @ .., status] = descriptors else {
            bail!("virtio-blk: a request of {} descriptors", descriptors.len());
        };
        if header.is_write_only() || header.len() < 16 || !status.is_write_only() || status.len() < 1 {
            bail!("virtio-blk: malformed request header or status descriptor");
        }
        let kind: u32 = memory.read_obj(header.addr()).context("virtio-blk request header")?;
        let sector_at = header.addr().checked_add(8).context("virtio-blk: a request header past the address space")?;
        let sector: u64 = memory.read_obj(sector_at).context("virtio-blk request header")?;
        let mut written = 0u32;
        match kind {
            VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => {
                let mut offset = sector.checked_mul(SECTOR).context("virtio-blk: a sector past any disk")?;
                for d in data {
                    if d.is_write_only() != (kind == VIRTIO_BLK_T_IN) {
                        bail!("virtio-blk: data descriptor with the wrong direction for request type {kind}");
                    }
                    let buffer = memory.get_slice(d.addr(), d.len() as usize).context("virtio-blk: a data buffer")?;
                    if kind == VIRTIO_BLK_T_IN {
                        self.disk.read(offset, &buffer)?;
                        written += d.len();
                    } else {
                        self.disk.write(offset, &buffer, d.addr().raw_value())?;
                    }
                    offset = offset.checked_add(u64::from(d.len())).context("virtio-blk: a request past any disk")?;
                }
            }
            VIRTIO_BLK_T_FLUSH => self.disk.flush(),
            VIRTIO_BLK_T_GET_ID => {
                let [d] = data else { bail!("virtio-blk: GET_ID with {} data descriptors", data.len()) };
                if !d.is_write_only() {
                    bail!("virtio-blk: GET_ID with a buffer the device may not write");
                }
                let mut id = vec![0u8; d.len() as usize];
                let n = DISK_ID.len().min(id.len());
                id[..n].copy_from_slice(&DISK_ID[..n]);
                memory.write_slice(&id, d.addr()).context("virtio-blk: writing the ID")?;
                written += d.len();
            }
            other => bail!("virtio-blk: request type {other}, which the device does not offer"),
        }
        memory.write_obj(VIRTIO_BLK_S_OK, status.addr()).context("virtio-blk: writing the status")?;
        Ok(written + 1)
    }

    /// The transport's and the queue's registers (the overlay travels apart).
    pub fn encode(&self, e: &mut Enc) {
        for v in
            [self.status, self.device_features_sel, self.driver_features_sel, self.queue_sel, self.interrupt_status]
        {
            e.u32(v);
        }
        e.u64(self.driver_features);
        let q = self.queue.state();
        for v in [q.max_size, q.next_avail, q.next_used, q.size] {
            e.u32(u32::from(v));
        }
        e.bool(q.event_idx_enabled);
        e.bool(q.ready);
        for v in [q.desc_table, q.avail_ring, q.used_ring] {
            e.u64(v);
        }
    }

    pub fn decode(d: &mut Dec, disk: Disk) -> Result<Self> {
        let [status, device_features_sel, driver_features_sel, queue_sel, interrupt_status] =
            [d.u32()?, d.u32()?, d.u32()?, d.u32()?, d.u32()?];
        let driver_features = d.u64()?;
        let mut half = || -> Result<u16> { Ok(u16::try_from(d.u32()?)?) };
        let (max_size, next_avail, next_used, size) = (half()?, half()?, half()?, half()?);
        let state = QueueState {
            max_size,
            next_avail,
            next_used,
            size,
            event_idx_enabled: d.bool()?,
            ready: d.bool()?,
            desc_table: d.u64()?,
            avail_ring: d.u64()?,
            used_ring: d.u64()?,
        };
        let queue = Queue::try_from(state).map_err(|e| anyhow::anyhow!("restoring the virtio queue: {e:?}"))?;
        Ok(VirtioBlk {
            disk,
            status,
            device_features_sel,
            driver_features_sel,
            driver_features,
            queue_sel,
            queue,
            interrupt_status,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch image of `blocks` blocks of 7s, indexed; the caller removes it.
    fn image(blocks: u64) -> PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        std::fs::create_dir_all(&dir).unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("block-{}-{n}", std::process::id()));
        std::fs::write(&path, vec![7u8; blocks as usize * BLOCK]).unwrap();
        write_index(&path).unwrap();
        path
    }

    fn remove(path: &Path) {
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(index_path(path)).unwrap();
    }

    fn disk(blocks: u64) -> Disk {
        let path = image(blocks);
        let (disk, image) = Disk::open(&path).unwrap();
        remove(&path);
        assert_eq!(image.size, blocks * BLOCK as u64);
        disk
    }

    fn read(d: &mut Disk, offset: u64, buf: &mut [u8]) -> Result<()> {
        d.read(offset, &VolatileSlice::from(buf))
    }

    fn write(d: &mut Disk, offset: u64, data: &[u8]) -> Result<()> {
        let mut copy = data.to_vec();
        d.write(offset, &VolatileSlice::from(&mut copy[..]), 0)
    }

    #[test]
    fn a_request_past_any_disk_or_into_a_read_only_buffer_is_an_error() {
        use virtio_queue::desc::split::Descriptor;
        use vm_memory::GuestAddress;
        const DEVICE_WRITES: u16 = 2; // VRING_DESC_F_WRITE
        let memory = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 1 << 20)]).unwrap();
        let mut blk = VirtioBlk::new(disk(4));
        let header = |kind: u32, sector: u64| {
            memory.write_obj(kind, GuestAddress(0x1000)).unwrap();
            memory.write_obj(sector, GuestAddress(0x1008)).unwrap();
            Descriptor::new(0x1000, 16, 0, 0)
        };
        let data = Descriptor::new(0x2000, 512, DEVICE_WRITES, 0);
        let status = Descriptor::new(0x3000, 1, DEVICE_WRITES, 0);
        // A sector whose byte offset does not fit in 64 bits (it used to wrap
        // to a small one).
        assert!(blk.request(&[header(VIRTIO_BLK_T_IN, u64::MAX / 256), data, status], &memory).is_err());
        // The ID into a buffer the device may not write.
        let read_only = Descriptor::new(0x2000, 20, 0, 0);
        assert!(blk.request(&[header(VIRTIO_BLK_T_GET_ID, 0), read_only, status], &memory).is_err());
        assert!(blk.request(&[header(VIRTIO_BLK_T_IN, 0), data, status], &memory).is_ok());
    }

    #[test]
    fn writes_land_in_the_overlay_and_flush_moves_them() {
        let mut d = disk(4);
        write(&mut d, 4096 + 512, &[1u8; 1024]).unwrap();
        let mut buf = [0u8; 2048];
        read(&mut d, 4096, &mut buf).unwrap();
        assert!(buf[..512].iter().all(|&b| b == 7));
        assert!(buf[512..1536].iter().all(|&b| b == 1));
        assert!(buf[1536..].iter().all(|&b| b == 7));
        assert_eq!(d.written(), (0, 1));
        d.flush();
        assert_eq!(d.written(), (1, 0));
        write(&mut d, 0, &[2u8; 8192]).unwrap();
        assert_eq!(d.written(), (1, 2));
        assert!(read(&mut d, 4 * 4096 - 512, &mut [0u8; 1024]).is_err());
    }

    #[test]
    fn a_read_mixes_overlay_blocks_and_runs_of_base_blocks() {
        let mut d = disk(40);
        write(&mut d, 3 * 4096, &[5u8; 4096]).unwrap();
        write(&mut d, 20 * 4096 + 100, &[6u8; 10]).unwrap();
        let mut buf = vec![0u8; 30 * 4096];
        read(&mut d, 4096, &mut buf).unwrap();
        for (i, b) in buf.iter().enumerate() {
            let at = 4096 + i;
            let expected = match at {
                _ if at / 4096 == 3 => 5,
                _ if (20 * 4096 + 100..20 * 4096 + 110).contains(&at) => 6,
                _ => 7,
            };
            assert_eq!(*b, expected, "byte {at:#x}");
        }
    }

    #[test]
    fn a_changed_image_is_refused_where_it_changed() {
        // Three chunks; the second changes after indexing.
        let path = image(3 * (CHUNK / BLOCK) as u64);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(&[8], CHUNK as u64 + 10).unwrap();
        let (mut d, _) = Disk::open(&path).unwrap();
        let mut buf = [0u8; 4096];
        read(&mut d, 0, &mut buf).unwrap();
        read(&mut d, 2 * CHUNK as u64, &mut buf).unwrap();
        let err = read(&mut d, CHUNK as u64 + 8192, &mut buf).unwrap_err();
        assert!(format!("{err:#}").contains("do not match its index"), "{err:#}");
        // A whole-block write needs no read, and so no check.
        write(&mut d, CHUNK as u64, &[1u8; 4096]).unwrap();
        remove(&path);
    }

    #[test]
    fn an_index_of_another_size_or_none_is_refused() {
        let path = image(4);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(&[0u8; BLOCK], 4 * BLOCK as u64).unwrap();
        let err = Disk::open(&path).err().unwrap();
        assert!(format!("{err:#}").contains("changed after it was indexed"), "{err:#}");
        remove(&path);
        std::fs::write(&path, vec![7u8; BLOCK]).unwrap();
        let err = Disk::open(&path).err().unwrap();
        assert!(format!("{err:#}").contains("seedvm index"), "{err:#}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_index_hash_stands_for_the_contents() {
        let (a, b) = (image(4), image(4));
        let ((_, ia), (_, ib)) = (Disk::open(&a).unwrap(), Disk::open(&b).unwrap());
        assert_eq!(ia, ib);
        std::fs::write(&b, vec![9u8; 4 * BLOCK]).unwrap();
        write_index(&b).unwrap();
        assert_ne!(Disk::open(&b).unwrap().1, ia);
        remove(&a);
        remove(&b);
    }

    #[test]
    fn the_overlay_round_trips() {
        let mut d = disk(4);
        write(&mut d, 0, &[3u8; 600]).unwrap();
        d.flush();
        write(&mut d, 8192, &[4u8; 4096]).unwrap();
        let mut e = Enc::default();
        d.encode_overlay(&mut e);
        let mut copy = disk(4);
        copy.decode_overlay(&mut &e.0[..]).unwrap();
        let mut longer = e.0.clone();
        longer.push(0);
        assert!(disk(4).decode_overlay(&mut &longer[..]).is_err());
        assert!(disk(4).decode_overlay(&mut &e.0[..e.0.len() - 1]).is_err());
        assert_eq!(copy.written(), (1, 1));
        assert_eq!(copy.overlay_hash(), d.overlay_hash());
    }
}
