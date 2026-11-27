//! The execution trace: one record per guest-caused exit or stop, folded
//! into a chained BLAKE3 hash (each step hashes the previous hash and the
//! record, so the whole state is 32 bytes and a snapshot can carry it) and
//! optionally written to a log for `seedvm diff`.
//!
//! The hash covers everything in a record except the retired-instruction
//! count, which is recorded only so its stability can be compared with the
//! branch counter's. A snapshot stop leaves no record at all. A second hash
//! also leaves out probe stops (and the probe bit of a stop that also has a
//! visible reason), so it must not depend on where probes are.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use kvm_bindings::kvm_regs;

use crate::codec::{Dec, Enc};

/// Why the VMM stopped the guest at a branch count (a Stop record's addr).
pub const STOP_TIMER: u64 = 1;
pub const STOP_PROBE: u64 = 2;
pub const STOP_STALL: u64 = 4;
/// The reasons that change what the guest sees.
pub const VISIBLE: u64 = STOP_TIMER | STOP_STALL;

const MAGIC: &[u8; 8] = b"SEEDVML1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitKind {
    IoIn = 1,
    IoOut = 2,
    Hlt = 3,
    IrqWindowOpen = 4,
    RdMsr = 5,
    WrMsr = 6,
    /// An exact stop at a branch count; addr holds the STOP_* reasons.
    Stop = 7,
    MmioRead = 8,
    MmioWrite = 9,
}

impl ExitKind {
    fn from_code(code: u64) -> Result<Self> {
        Ok(match code {
            1 => ExitKind::IoIn,
            2 => ExitKind::IoOut,
            3 => ExitKind::Hlt,
            4 => ExitKind::IrqWindowOpen,
            5 => ExitKind::RdMsr,
            6 => ExitKind::WrMsr,
            7 => ExitKind::Stop,
            8 => ExitKind::MmioRead,
            9 => ExitKind::MmioWrite,
            _ => bail!("unknown exit kind {code} in log"),
        })
    }
}

const REG_NAMES: [&str; 18] = [
    "rax", "rbx", "rcx", "rdx", "rsi", "rdi", "rsp", "rbp", "r8", "r9", "r10", "r11", "r12", "r13", "r14", "r15",
    "rip", "rflags",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub seq: u64,
    pub kind: ExitKind,
    /// Port, MSR index or guest physical address.
    pub addr: u64,
    /// Access size in bytes (0 when there is no access).
    pub size: u64,
    /// The value read or written; for HLT, the virtual time skipped.
    pub data: u64,
    /// 0x100 | vector when an interrupt was injected at this exit, else 0.
    pub injected: u64,
    pub regs: [u64; 18],
    pub branches: u64,
    pub vtime: u64,
    /// Not hashed.
    pub instructions: u64,
}

pub fn regs_array(r: &kvm_regs) -> [u64; 18] {
    [
        r.rax, r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rsp, r.rbp, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15,
        r.rip, r.rflags,
    ]
}

const WORDS: usize = 27;

impl Record {
    fn hashed_words(&self) -> [u64; WORDS - 1] {
        let mut w = [0u64; WORDS - 1];
        w[..6].copy_from_slice(&[self.seq, self.kind as u64, self.addr, self.size, self.data, self.injected]);
        w[6..24].copy_from_slice(&self.regs);
        w[24] = self.branches;
        w[25] = self.vtime;
        w
    }

    fn to_bytes(&self) -> [u8; WORDS * 8] {
        let mut bytes = [0u8; WORDS * 8];
        for (chunk, word) in bytes.chunks_mut(8).zip(self.hashed_words().iter().chain([self.instructions].iter())) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    fn from_bytes(bytes: &[u8; WORDS * 8]) -> Result<Self> {
        let w: Vec<u64> = bytes.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        Ok(Record {
            seq: w[0],
            kind: ExitKind::from_code(w[1])?,
            addr: w[2],
            size: w[3],
            data: w[4],
            injected: w[5],
            regs: w[6..24].try_into().unwrap(),
            branches: w[24],
            vtime: w[25],
            instructions: w[26],
        })
    }

    /// Names of the hashed fields that differ between two records.
    fn differences(&self, other: &Record) -> Vec<&'static str> {
        let names = ["seq", "kind", "addr", "size", "data", "injected"]
            .into_iter()
            .chain(REG_NAMES)
            .chain(["branches", "vtime"]);
        names
            .zip(self.hashed_words().into_iter().zip(other.hashed_words()))
            .filter(|(_, (a, b))| a != b)
            .map(|(n, _)| n)
            .collect()
    }

    fn describe(&self) -> String {
        let mut s = format!(
            "#{} {:?} addr={:#x} size={} data={:#x} injected={:#x} branches={} vtime={} instructions={}\n",
            self.seq,
            self.kind,
            self.addr,
            self.size,
            self.data,
            self.injected,
            self.branches,
            self.vtime,
            self.instructions
        );
        for (i, (name, value)) in REG_NAMES.iter().zip(self.regs).enumerate() {
            s.push_str(&format!("  {name:>6}={value:#018x}"));
            if i % 4 == 3 {
                s.push('\n');
            }
        }
        s.push('\n');
        s
    }
}

pub struct Trace {
    all: [u8; 32],
    visible: [u8; 32],
    exits: u64,
    log: Option<BufWriter<File>>,
}

fn chain(state: &mut [u8; 32], words: &[u8]) {
    let mut h = blake3::Hasher::new();
    h.update(state);
    h.update(words);
    *state = *h.finalize().as_bytes();
}

impl Trace {
    pub fn new() -> Self {
        Trace { all: [0; 32], visible: [0; 32], exits: 0, log: None }
    }

    /// Writes every record from now on to `path`.
    pub fn log_to(&mut self, path: &Path) -> Result<()> {
        let mut w = BufWriter::new(File::create(path).with_context(|| format!("creating {}", path.display()))?);
        w.write_all(MAGIC)?;
        self.log = Some(w);
        Ok(())
    }

    pub fn exits(&self) -> u64 {
        self.exits
    }

    pub fn record(&mut self, record: &Record) -> Result<()> {
        let bytes = record.to_bytes();
        chain(&mut self.all, &bytes[..(WORDS - 1) * 8]);
        if record.kind != ExitKind::Stop || record.addr & VISIBLE != 0 {
            let mut visible = record.clone();
            if visible.kind == ExitKind::Stop {
                visible.addr &= VISIBLE;
            }
            // The sequence number counts the invisible records too.
            visible.seq = 0;
            chain(&mut self.visible, &visible.to_bytes()[..(WORDS - 1) * 8]);
        }
        self.exits += 1;
        if let Some(log) = &mut self.log {
            log.write_all(&bytes).context("writing the trace log")?;
        }
        Ok(())
    }

    /// The trace hash, and the hash without the invisible stops.
    pub fn finish(self) -> Result<([u8; 32], [u8; 32])> {
        if let Some(mut log) = self.log {
            log.flush().context("writing the trace log")?;
        }
        Ok((self.all, self.visible))
    }

    pub fn encode(&self, e: &mut Enc) {
        e.bytes(&self.all);
        e.bytes(&self.visible);
        e.u64(self.exits);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let hash = |d: &mut Dec| -> Result<[u8; 32]> {
            d.bytes()?.try_into().map_err(|_| anyhow::anyhow!("a trace hash in the snapshot is not 32 bytes"))
        };
        Ok(Trace { all: hash(d)?, visible: hash(d)?, exits: d.u64()?, log: None })
    }
}

struct LogReader {
    reader: BufReader<File>,
    path: String,
}

impl LogReader {
    fn open(path: &Path) -> Result<Self> {
        let mut reader = BufReader::new(File::open(path).with_context(|| format!("opening {}", path.display()))?);
        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic).with_context(|| format!("reading {}", path.display()))?;
        if &magic != MAGIC {
            bail!("{} is not a seedvm trace log", path.display());
        }
        Ok(LogReader { reader, path: path.display().to_string() })
    }

    fn next(&mut self) -> Result<Option<Record>> {
        let mut buf = [0u8; WORDS * 8];
        match self.reader.read_exact(&mut buf) {
            Ok(()) => Ok(Some(Record::from_bytes(&buf)?)),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path)),
        }
    }
}

/// `seedvm diff`: the first exit where two logs diverge, with both records,
/// and separately the first exit where the instruction counts differ.
/// Returns whether the logs are identical (ignoring instruction counts).
pub fn diff(a: &Path, b: &Path) -> Result<bool> {
    let (mut la, mut lb) = (LogReader::open(a)?, LogReader::open(b)?);
    let mut previous: Option<Record> = None;
    let mut instructions_reported = false;
    let mut common = 0u64;
    loop {
        match (la.next()?, lb.next()?) {
            (Some(x), Some(y)) => {
                if !instructions_reported && x.instructions != y.instructions {
                    instructions_reported = true;
                    println!(
                        "instruction counts first differ at exit #{}: {} vs {} (branches {} vs {})",
                        x.seq, x.instructions, y.instructions, x.branches, y.branches
                    );
                }
                let fields = x.differences(&y);
                if !fields.is_empty() {
                    println!("first divergence at exit #{}, in {:?}", x.seq, fields);
                    if let Some(p) = previous {
                        println!("previous exit (identical in both):\n{}", p.describe());
                    }
                    println!("{}:\n{}", la.path, x.describe());
                    println!("{}:\n{}", lb.path, y.describe());
                    return Ok(false);
                }
                common += 1;
                previous = Some(x);
            }
            (None, None) => {
                if !instructions_reported {
                    println!("instruction counts agree at all {common} exits");
                }
                println!("identical: {common} exits");
                return Ok(true);
            }
            (Some(extra), None) | (None, Some(extra)) => {
                println!(
                    "identical for {common} exits, then one log ends; the other continues with:\n{}",
                    extra.describe()
                );
                return Ok(false);
            }
        }
    }
}

/// `seedvm console`: each line the guest wrote to its console, with the
/// branch count and exit number at which its first byte was written (for
/// choosing where to stop a run).
/// Prints every exit of a log as "branches<TAB>seq<TAB>kind<TAB>addr".
pub fn exits(log: &Path) -> Result<()> {
    let mut reader = LogReader::open(log)?;
    while let Some(r) = reader.next()? {
        println!("{}\t{}\t{:?}\t{:#x}", r.branches, r.seq, r.kind, r.addr);
    }
    Ok(())
}

pub fn console(log: &Path) -> Result<()> {
    let mut reader = LogReader::open(log)?;
    let mut line = Vec::new();
    let mut start = None;
    while let Some(r) = reader.next()? {
        if r.kind == ExitKind::IoOut && r.addr == 0x3f8 {
            start.get_or_insert((r.branches, r.seq));
            let byte = r.data as u8;
            if byte == b'\n' {
                let (branches, seq) = start.take().unwrap();
                println!("{branches}\t{seq}\t{}", String::from_utf8_lossy(&line).trim_end_matches('\r'));
                line.clear();
            } else {
                line.push(byte);
            }
        }
    }
    Ok(())
}
