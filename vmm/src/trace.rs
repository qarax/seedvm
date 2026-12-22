//! The execution trace: one record per guest-caused exit or stop, folded
//! into a chained BLAKE3 hash and optionally written to a log for `seedvm
//! diff`. Records are folded in batches of `BATCH`: each step hashes the
//! previous hash and the batch's records, so a record costs a copy rather
//! than a hash of its own, and the state a snapshot carries is the 32-byte
//! hash and the records of the batch not yet complete.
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
use crate::machine;

/// Why the VMM stopped the guest at a branch count (a Stop record's addr).
pub const STOP_TIMER: u64 = 1;
pub const STOP_PROBE: u64 = 2;
pub const STOP_STALL: u64 = 4;
pub const STOP_PAUSE: u64 = 8;
/// The reasons that change what the guest sees.
pub const VISIBLE: u64 = STOP_TIMER | STOP_STALL | STOP_PAUSE;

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
    /// The guest shut down (a triple fault): the run ends here.
    Shutdown = 10,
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
            10 => ExitKind::Shutdown,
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

/// Records per step of the chained hash.
const BATCH: usize = 64;

/// One chained hash: its state and the records of the current batch.
#[derive(Clone)]
struct Chain {
    state: [u8; 32],
    batch: Vec<u8>,
}

impl Chain {
    fn new() -> Self {
        Chain { state: [0; 32], batch: Vec::with_capacity(BATCH * HASHED) }
    }

    fn add(&mut self, record: &[u8]) {
        self.batch.extend_from_slice(record);
        if self.batch.len() == BATCH * HASHED {
            self.fold();
        }
    }

    fn fold(&mut self) {
        let mut h = blake3::Hasher::new();
        h.update(&self.state);
        h.update(&self.batch);
        self.state = *h.finalize().as_bytes();
        self.batch.clear();
    }

    /// The hash of every record added: the last, incomplete batch folded in.
    fn finish(mut self) -> [u8; 32] {
        if !self.batch.is_empty() {
            self.fold();
        }
        self.state
    }

    fn encode(&self, e: &mut Enc) {
        e.bytes(&self.state);
        e.bytes(&self.batch);
    }

    fn decode(d: &mut Dec) -> Result<Self> {
        let state =
            d.bytes()?.try_into().map_err(|_| anyhow::anyhow!("a trace hash in the snapshot is not 32 bytes"))?;
        let batch = d.bytes()?;
        if !batch.len().is_multiple_of(HASHED) || batch.len() >= BATCH * HASHED {
            bail!("the snapshot's trace batch is {} bytes", batch.len());
        }
        let mut chain = Chain::new();
        chain.state = state;
        chain.batch.extend_from_slice(batch);
        Ok(chain)
    }
}

/// The bytes of a record that are hashed.
const HASHED: usize = (WORDS - 1) * 8;

pub struct Trace {
    all: Chain,
    visible: Chain,
    exits: u64,
    log: Option<BufWriter<File>>,
}

impl Trace {
    pub fn new() -> Self {
        Trace { all: Chain::new(), visible: Chain::new(), exits: 0, log: None }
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

    /// Whether records go to a log (which is the only place their instruction
    /// counts go).
    pub fn logging(&self) -> bool {
        self.log.is_some()
    }

    pub fn record(&mut self, record: &Record) -> Result<()> {
        let bytes = record.to_bytes();
        self.all.add(&bytes[..HASHED]);
        if record.kind != ExitKind::Stop || record.addr & VISIBLE != 0 {
            let mut visible = record.clone();
            if visible.kind == ExitKind::Stop {
                visible.addr &= VISIBLE;
            }
            // The sequence number counts the invisible records too.
            visible.seq = 0;
            self.visible.add(&visible.to_bytes()[..HASHED]);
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
        Ok((self.all.finish(), self.visible.finish()))
    }

    pub fn encode(&self, e: &mut Enc) {
        self.all.encode(e);
        self.visible.encode(e);
        e.u64(self.exits);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        Ok(Trace { all: Chain::decode(d)?, visible: Chain::decode(d)?, exits: d.u64()?, log: None })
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

    /// The next record; none at the end of the log, and an error for a
    /// record cut short.
    fn next(&mut self) -> Result<Option<Record>> {
        let mut buf = [0u8; WORDS * 8];
        let mut filled = 0;
        while filled < buf.len() {
            match self.reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e).with_context(|| format!("reading {}", self.path)),
            }
        }
        match filled {
            0 => Ok(None),
            n if n == buf.len() => Ok(Some(Record::from_bytes(&buf)?)),
            n => bail!("{} ends in the middle of a record ({n} of its {} bytes)", self.path, buf.len()),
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

/// Prints every exit of a log as "branches<TAB>seq<TAB>kind<TAB>addr".
pub fn exits(log: &Path) -> Result<()> {
    let mut reader = LogReader::open(log)?;
    while let Some(r) = reader.next()? {
        println!("{}\t{}\t{:?}\t{:#x}", r.branches, r.seq, r.kind, r.addr);
    }
    Ok(())
}

/// `seedvm console`: each line the guest wrote to its console, with the
/// branch count and exit number of the console write its first byte came in
/// (for choosing where to stop a run). `output` is the run's console
/// (`--console`): the log says how many of its bytes each console or command
/// output write carried.
pub fn console(log: &Path, output: &Path, out: &mut impl Write) -> Result<()> {
    let text = std::fs::read(output).with_context(|| format!("reading {}", output.display()))?;
    let mut reader = LogReader::open(log)?;
    let (mut at, mut line, mut start) = (0, Vec::new(), None);
    while let Some(r) = reader.next()? {
        let console = [machine::SEEDVM_CONSOLE, machine::SEEDVM_STDOUT, machine::SEEDVM_STDERR];
        if r.kind == ExitKind::IoOut && console.iter().any(|p| r.addr == u64::from(*p)) {
            let len = (r.data & 0xfff) as usize;
            let Some(bytes) = text.get(at..at + len) else {
                bail!("{} ends before the console writes {} logs", output.display(), log.display());
            };
            at += len;
            for &byte in bytes {
                start.get_or_insert((r.branches, r.seq));
                if byte == b'\n' {
                    let (branches, seq) = start.take().unwrap();
                    writeln!(out, "{branches}\t{seq}\t{}", String::from_utf8_lossy(&line))?;
                    line.clear();
                } else {
                    line.push(byte);
                }
            }
        }
    }
    // The last line, which a run that timed out or panicked often leaves
    // without its newline.
    if let Some((branches, seq)) = start {
        writeln!(out, "{branches}\t{seq}\t{}", String::from_utf8_lossy(&line))?;
    }
    if at != text.len() {
        bail!("{} holds {} bytes, the console writes {} logs {at}", output.display(), text.len(), log.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(seq: u64) -> Record {
        Record {
            seq,
            kind: if seq.is_multiple_of(7) { ExitKind::Stop } else { ExitKind::IoIn },
            addr: if seq.is_multiple_of(14) { STOP_PROBE } else { STOP_TIMER },
            size: 4,
            data: seq * 3,
            injected: 0,
            regs: [seq; 18],
            branches: seq * 1000,
            vtime: seq * 2000,
            instructions: seq * 5000,
        }
    }

    #[test]
    fn a_trace_carried_through_a_snapshot_ends_with_the_same_hashes() {
        let mut straight = Trace::new();
        for seq in 0..300 {
            straight.record(&record(seq)).unwrap();
        }
        let mut first = Trace::new();
        for seq in 0..130 {
            first.record(&record(seq)).unwrap();
        }
        let mut e = Enc::default();
        first.encode(&mut e);
        let mut resumed = Trace::decode(&mut Dec::new(&e.0)).unwrap();
        for seq in 130..300 {
            resumed.record(&record(seq)).unwrap();
        }
        assert_eq!(resumed.exits(), 300);
        assert_eq!(resumed.finish().unwrap(), straight.finish().unwrap());
    }

    /// A log of `records`, cut to `len` bytes when given.
    fn log(records: &[Record], len: Option<usize>) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        std::fs::create_dir_all(&dir).unwrap();
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("trace-{}-{n}", std::process::id()));
        let mut bytes = MAGIC.to_vec();
        records.iter().for_each(|r| bytes.extend_from_slice(&r.to_bytes()));
        bytes.truncate(len.unwrap_or(bytes.len()));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn a_record_cut_short_is_an_error() {
        let whole = log(&[record(1), record(2)], None);
        let mut reader = LogReader::open(&whole).unwrap();
        assert!(reader.next().unwrap().is_some() && reader.next().unwrap().is_some());
        assert!(reader.next().unwrap().is_none());
        let cut = log(&[record(1), record(2)], Some(8 + WORDS * 8 + 5));
        let mut reader = LogReader::open(&cut).unwrap();
        assert!(reader.next().unwrap().is_some());
        assert!(reader.next().is_err());
        std::fs::remove_file(whole).unwrap();
        std::fs::remove_file(cut).unwrap();
    }

    #[test]
    fn the_console_keeps_a_last_line_without_a_newline() {
        let write = |seq: u64, len: u64| Record {
            kind: ExitKind::IoOut,
            addr: u64::from(machine::SEEDVM_CONSOLE),
            data: 0x1000 | len,
            ..record(seq)
        };
        let path = log(&[write(1, 2), write(2, 3)], None);
        let output = path.with_extension("out");
        std::fs::write(&output, b"a\nbcd").unwrap();
        let mut lines = Vec::new();
        console(&path, &output, &mut lines).unwrap();
        assert_eq!(String::from_utf8(lines).unwrap(), "1000\t1\ta\n2000\t2\tbcd\n");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(output).unwrap();
    }

    #[test]
    fn every_record_counts() {
        let hashes = |skip: u64| {
            let mut t = Trace::new();
            (0..100).filter(|s| *s != skip).for_each(|seq| t.record(&record(seq)).unwrap());
            t.finish().unwrap()
        };
        assert_ne!(hashes(3).0, hashes(99).0);
        assert_ne!(hashes(99).0, hashes(1000).0);
        // A probe stop is left out of the second hash only.
        assert_ne!(hashes(14).0, hashes(1000).0);
        assert_eq!(hashes(14).1, hashes(1000).1);
    }
}
