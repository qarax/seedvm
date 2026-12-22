//! The disk log (`run --disk-log`): everything the guest did to its disk, and
//! what the command printed, in order. A disk with a write-back cache has
//! after a power cut every block written before the last flush, and of those
//! written since any that it happened to get to. The log holds enough to put
//! together each of these disks, and to say what the program had promised by
//! then (powercut.rs).
//!
//! The unit is a 4 KiB block, written whole or not at all; a longer write is
//! one record for each. A block that comes from the page cache has the name of
//! its file (introspect.rs). The guest cannot tell that it is logged.

use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::block::{BLOCK, BaseImage, Block};
use crate::codec::{Dec, Enc};
use crate::introspect::View;

const MAGIC: &[u8; 8] = b"SEEDVMDL";
const VERSION: u32 = 1;
/// The longest record: a block and the name of its file.
const LONGEST: usize = 64 << 10;

/// What the log starts with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// The disk's base image: the log has only what was written over it.
    pub image: BaseImage,
    /// The guest's wall clock at virtual time zero, in seconds since 1970.
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Block `index` was written; with the file it belongs to and the offset
    /// in it, for a page of a file's.
    Write { index: u64, block: Block, file: Option<(String, u64)> },
    /// Everything written before is on the disk to stay.
    Flush,
    /// The command wrote this to its standard output.
    Output(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub branch: u64,
    pub vtime: u64,
    pub event: Event,
}

/// What happened in an exit, before `stamp` says when.
enum New {
    /// `page` is where in guest memory the block came from.
    Write {
        index: u64,
        block: Block,
        page: u64,
    },
    Flush,
    Output(Vec<u8>),
}

/// The log being written.
pub struct DiskLog {
    out: BufWriter<File>,
    new: Vec<New>,
}

impl DiskLog {
    pub fn create(path: &Path, header: &Header) -> Result<Self> {
        let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut e = Enc::default();
        e.0.extend_from_slice(MAGIC);
        e.u32(VERSION);
        e.0.extend_from_slice(&header.image.hash);
        e.u64(header.image.size);
        e.u64(header.epoch);
        let mut out = BufWriter::new(file);
        out.write_all(&e.0).context("writing the disk log")?;
        Ok(DiskLog { out, new: Vec::new() })
    }

    pub fn write(&mut self, index: u64, block: Block, page: u64) {
        self.new.push(New::Write { index, block, page });
    }

    pub fn flush(&mut self) {
        self.new.push(New::Flush);
    }

    pub fn output(&mut self, bytes: &[u8]) {
        self.new.push(New::Output(bytes.to_vec()));
    }

    /// Whether something waits for `stamp`.
    pub fn waiting(&self) -> bool {
        !self.new.is_empty()
    }

    /// Logs what the exit at `branch` did. The pages written are still what
    /// they were then: the guest has not run since.
    pub fn stamp(&mut self, view: Option<&View>, branch: u64, vtime: u64) -> Result<()> {
        for new in std::mem::take(&mut self.new) {
            let event = match new {
                New::Write { index, block, page } => {
                    Event::Write { index, block, file: view.and_then(|v| v.file_at(page)) }
                }
                New::Flush => Event::Flush,
                New::Output(bytes) => Event::Output(bytes),
            };
            self.append(&Record { branch, vtime, event })?;
        }
        Ok(())
    }

    fn append(&mut self, record: &Record) -> Result<()> {
        let mut e = Enc::default();
        e.u64(record.branch);
        e.u64(record.vtime);
        match &record.event {
            Event::Write { index, block, file } => {
                e.u8(1);
                e.u64(*index);
                e.0.extend_from_slice(&block[..]);
                e.bool(file.is_some());
                if let Some((path, offset)) = file {
                    e.bytes(path.as_bytes());
                    e.u64(*offset);
                }
            }
            Event::Flush => e.u8(2),
            Event::Output(bytes) => {
                e.u8(3);
                e.bytes(bytes);
            }
        }
        self.out.write_all(&(e.0.len() as u32).to_le_bytes()).context("writing the disk log")?;
        self.out.write_all(&e.0).context("writing the disk log")
    }

    /// Everything logged so far reaches the file.
    pub fn finish(&mut self) -> Result<()> {
        self.out.flush().context("writing the disk log")
    }
}

/// A log being read, record by record.
pub struct Reader {
    input: BufReader<File>,
    pub header: Header,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("opening the disk log {}", path.display()))?;
        let mut input = BufReader::new(file);
        let mut raw = [0u8; 8 + 4 + 32 + 8 + 8];
        input.read_exact(&mut raw).with_context(|| format!("{} is not a disk log", path.display()))?;
        let mut d = Dec::new(&raw);
        if d.take(8)? != MAGIC || d.u32()? != VERSION {
            bail!("{} is not a disk log of this version", path.display());
        }
        let image = BaseImage { hash: d.take(32)?.try_into().expect("32 bytes"), size: d.u64()? };
        Ok(Reader { input, header: Header { image, epoch: d.u64()? } })
    }

    fn read(&mut self) -> Result<Option<Record>> {
        let mut len = [0u8; 4];
        match self.input.read(&mut len[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => self.input.read_exact(&mut len[1..])?,
            Err(e) if e.kind() == ErrorKind::Interrupted => return self.read(),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_le_bytes(len) as usize;
        if len > LONGEST {
            bail!("a record of {len} bytes");
        }
        let mut raw = vec![0u8; len];
        self.input.read_exact(&mut raw)?;
        let mut d = Dec::new(&raw);
        let (branch, vtime) = (d.u64()?, d.u64()?);
        let event = match d.u8()? {
            1 => {
                let index = d.u64()?;
                let block = Box::new(d.take(BLOCK)?.try_into().expect("a block"));
                let file = if d.bool()? { Some((String::from_utf8(d.bytes()?.to_vec())?, d.u64()?)) } else { None };
                Event::Write { index, block, file }
            }
            2 => Event::Flush,
            3 => Event::Output(d.bytes()?.to_vec()),
            tag => bail!("a record of kind {tag}"),
        };
        d.finish()?;
        Ok(Some(Record { branch, vtime, event }))
    }
}

impl Iterator for Reader {
    type Item = Result<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        self.read().context("reading the disk log").transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_logged_is_read_back() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("disk-log-{}", std::process::id()));
        let header = Header { image: BaseImage { hash: [7; 32], size: 8 * BLOCK as u64 }, epoch: 9 };
        let mut log = DiskLog::create(&path, &header).unwrap();
        assert!(!log.waiting());
        log.write(3, Box::new([5; BLOCK]), 0x1000);
        log.flush();
        assert!(log.waiting());
        log.stamp(None, 10, 20).unwrap();
        assert!(!log.waiting());
        log.output(b"done\n");
        log.stamp(None, 11, 21).unwrap();
        let named = Event::Write { index: 4, block: Box::new([6; BLOCK]), file: Some(("/a".into(), 4096)) };
        log.append(&Record { branch: 12, vtime: 22, event: named.clone() }).unwrap();
        log.finish().unwrap();

        let reader = Reader::open(&path).unwrap();
        assert_eq!(reader.header, header);
        let records: Vec<Record> = reader.map(Result::unwrap).collect();
        let at = |branch, vtime, event| Record { branch, vtime, event };
        assert_eq!(
            records,
            [
                at(10, 20, Event::Write { index: 3, block: Box::new([5; BLOCK]), file: None }),
                at(10, 20, Event::Flush),
                at(11, 21, Event::Output(b"done\n".to_vec())),
                at(12, 22, named),
            ]
        );
        // One cut short is an error, not a shorter log.
        let whole = std::fs::read(&path).unwrap();
        std::fs::write(&path, &whole[..whole.len() - 1]).unwrap();
        assert!(Reader::open(&path).unwrap().last().unwrap().is_err());
        std::fs::write(&path, b"something else").unwrap();
        assert!(Reader::open(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
