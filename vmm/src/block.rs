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
//! runs share it. The overlay belongs to the run (a snapshot carries it) and
//! tracks which written blocks the guest has flushed (VIRTIO_BLK_T_FLUSH)
//! and which it has not.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use virtio_queue::{Queue, QueueState, QueueT};
use vm_memory::{Address, Bytes, GuestMemoryMmap};

use crate::codec::{Dec, Enc};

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

type Block = Box<[u8; BLOCK]>;

/// The read-only base image and the blocks written over it.
pub struct Disk {
    base: File,
    size: u64,
    /// Written, and flushed since.
    flushed: BTreeMap<u64, Block>,
    /// Written since the last flush.
    pending: BTreeMap<u64, Block>,
}

/// What a snapshot needs to know about the base image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseImage {
    pub hash: [u8; 32],
    pub size: u64,
}

impl Disk {
    /// Opens the base image read-only, with an empty overlay.
    pub fn open(path: &Path) -> Result<(Disk, BaseImage)> {
        let base = File::open(path).with_context(|| format!("opening the disk image {}", path.display()))?;
        let size = base.metadata()?.len();
        if size == 0 || !size.is_multiple_of(BLOCK as u64) {
            bail!("the disk image {} is {size} bytes, not a whole number of {BLOCK}-byte blocks", path.display());
        }
        let mut hasher = blake3::Hasher::new();
        let mut chunk = vec![0u8; 1 << 20];
        let mut offset = 0;
        while offset < size {
            let n = chunk.len().min((size - offset) as usize);
            base.read_exact_at(&mut chunk[..n], offset).context("reading the disk image")?;
            hasher.update(&chunk[..n]);
            offset += n as u64;
        }
        let image = BaseImage { hash: *hasher.finalize().as_bytes(), size };
        Ok((Disk { base, size, flushed: BTreeMap::new(), pending: BTreeMap::new() }, image))
    }

    fn block(&self, index: u64) -> Result<Block> {
        if let Some(b) = self.pending.get(&index).or_else(|| self.flushed.get(&index)) {
            return Ok(b.clone());
        }
        let mut b: Block = Box::new([0; BLOCK]);
        self.base.read_exact_at(&mut b[..], index * BLOCK as u64).context("reading the disk image")?;
        Ok(b)
    }

    fn check_range(&self, offset: u64, len: usize) -> Result<()> {
        if offset.checked_add(len as u64).is_none_or(|end| end > self.size) {
            bail!("disk access of {len} bytes at {offset:#x} runs past the {}-byte disk", self.size);
        }
        Ok(())
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.check_range(offset, buf.len())?;
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let (index, within) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
            let n = (BLOCK - within).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&self.block(index)?[within..within + n]);
            done += n;
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.check_range(offset, data.len())?;
        let mut done = 0;
        while done < data.len() {
            let at = offset + done as u64;
            let (index, within) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
            let n = (BLOCK - within).min(data.len() - done);
            let mut block = self.block(index)?;
            block[within..within + n].copy_from_slice(&data[done..done + n]);
            self.pending.insert(index, block);
            done += n;
        }
        Ok(())
    }

    /// Everything written so far is now durable.
    fn flush(&mut self) {
        self.flushed.append(&mut self.pending);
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

    pub fn decode_overlay(&mut self, d: &mut Dec) -> Result<()> {
        let mut decode = || -> Result<BTreeMap<u64, Block>> {
            let mut map = BTreeMap::new();
            for _ in 0..d.u64()? {
                let index = d.u64()?;
                let mut block: Block = Box::new([0; BLOCK]);
                block.copy_from_slice(d.take(BLOCK)?);
                map.insert(index, block);
            }
            Ok(map)
        };
        self.flushed = decode()?;
        self.pending = decode()?;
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
        let sector: u64 = memory.read_obj(header.addr().unchecked_add(8)).context("virtio-blk request header")?;
        let mut written = 0u32;
        match kind {
            VIRTIO_BLK_T_IN | VIRTIO_BLK_T_OUT => {
                let mut offset = sector * SECTOR;
                for d in data {
                    if d.is_write_only() != (kind == VIRTIO_BLK_T_IN) {
                        bail!("virtio-blk: data descriptor with the wrong direction for request type {kind}");
                    }
                    let mut buf = vec![0u8; d.len() as usize];
                    if kind == VIRTIO_BLK_T_IN {
                        self.disk.read(offset, &mut buf)?;
                        memory.write_slice(&buf, d.addr()).context("virtio-blk: writing read data")?;
                        written += d.len();
                    } else {
                        memory.read_slice(&mut buf, d.addr()).context("virtio-blk: reading write data")?;
                        self.disk.write(offset, &buf)?;
                    }
                    offset += u64::from(d.len());
                }
            }
            VIRTIO_BLK_T_FLUSH => self.disk.flush(),
            VIRTIO_BLK_T_GET_ID => {
                let [d] = data else { bail!("virtio-blk: GET_ID with {} data descriptors", data.len()) };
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

    fn disk(blocks: u64) -> Disk {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        std::fs::create_dir_all(&dir).unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("block-{}-{n}", std::process::id()));
        std::fs::write(&path, vec![7u8; blocks as usize * BLOCK]).unwrap();
        let (disk, image) = Disk::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(image.size, blocks * BLOCK as u64);
        disk
    }

    #[test]
    fn writes_land_in_the_overlay_and_flush_moves_them() {
        let mut d = disk(4);
        d.write(4096 + 512, &[1u8; 1024]).unwrap();
        let mut buf = [0u8; 2048];
        d.read(4096, &mut buf).unwrap();
        assert!(buf[..512].iter().all(|&b| b == 7));
        assert!(buf[512..1536].iter().all(|&b| b == 1));
        assert!(buf[1536..].iter().all(|&b| b == 7));
        assert_eq!(d.written(), (0, 1));
        d.flush();
        assert_eq!(d.written(), (1, 0));
        d.write(0, &[2u8; 8192]).unwrap();
        assert_eq!(d.written(), (1, 2));
        assert!(d.read(4 * 4096 - 512, &mut [0u8; 1024]).is_err());
    }

    #[test]
    fn the_overlay_round_trips() {
        let mut d = disk(4);
        d.write(0, &[3u8; 600]).unwrap();
        d.flush();
        d.write(8192, &[4u8; 4096]).unwrap();
        let mut e = Enc::default();
        d.encode_overlay(&mut e);
        let mut copy = disk(4);
        copy.decode_overlay(&mut Dec::new(&e.0)).unwrap();
        assert_eq!(copy.written(), (1, 1));
        assert_eq!(copy.overlay_hash(), d.overlay_hash());
    }
}
