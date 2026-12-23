//! `seedvm gdb`: a run in the debugger, forwards and backwards.
//!
//! `seedvm gdbserver` speaks gdb's remote protocol on its standard input and
//! output (`target remote | seedvm gdbserver ...`); `seedvm gdb` starts a gdb
//! with one. The debugger sees one program of the run: its threads, their
//! registers and its memory. replay.rs takes the guest to wherever it is
//! wanted; here is only what the two sides say.
//!
//! The run is a recording: gdb can go anywhere in it and look at everything,
//! and change nothing. Breakpoints and watchpoints are not put into the
//! guest; they are places replay.rs looks for.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

use crate::doctor;
use crate::ext4::Inode;
use crate::introspect::{Task, Thread};
use crate::replay::{Break, Event, Program, Registers, Replay, Stop, Stops, What};
use crate::runs::quote;
use crate::vmm::{RunArgs, Start};

/// What gdb and the server put in one packet at most.
const PACKET: usize = 1 << 17;
/// The most bytes one watchpoint may cover: more than gdb asks for, for any
/// variable of a basic type, and few enough for the debug registers.
const WATCH: u64 = 64;

/// What to look at, and the run.
struct Session {
    run: RunArgs,
    pid: Option<u32>,
    at: At,
}

/// Where in the program's history to begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Begin,
    Branch(u64),
    End,
}

impl At {
    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "end" => At::End,
            _ => At::Branch(
                value.parse().with_context(|| format!("--at {value:?} is neither a branch count nor \"end\""))?,
            ),
        })
    }
}

impl Session {
    /// Parses what follows `gdbserver`: its own options, and run's or (with
    /// --snapshot) resume's.
    fn parse(args: &[String]) -> Result<Self> {
        let (mut pid, mut at) = (None, At::Begin);
        let mut rest = Vec::new();
        let mut it = args.iter();
        while let Some(flag) = it.next() {
            let mut value = || it.next().with_context(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--" => {
                    rest.push(flag.clone());
                    rest.extend(it.by_ref().cloned());
                }
                "--pid" => pid = Some(value()?.parse().context("--pid")?),
                "--at" => at = At::parse(value()?)?,
                "--end-hashes" => rest.push(flag.clone()),
                _ => {
                    let value = value()?.clone();
                    rest.extend([flag.clone(), value]);
                }
            }
        }
        let resume = rest.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--snapshot");
        let (run, result) = crate::parse_run(resume, rest.into_iter())?;
        let files = [&run.log, &run.memory_dump, &run.snapshots, &run.console, &run.stdout, &run.stderr, &result];
        let disk_log = matches!(&run.start, Start::Boot { disk_log: Some(_), .. });
        if files.iter().any(|file| file.is_some()) || disk_log || run.explain.is_some() {
            bail!(
                "a run in the debugger goes over the same ground many times, and writes no files: leave out the options for them, and --explain"
            );
        }
        Ok(Session { run, pid, at })
    }
}

/// `seedvm gdb`: `args` are what follows it.
pub fn gdb(args: Vec<String>) -> Result<ExitCode> {
    let mut gdb = Command::new("gdb");
    // The run takes its time before the first answer.
    gdb.args(["-q", "-ex", "set remotetimeout 3600"]);
    let (mut commands, mut server) = (Vec::new(), Vec::new());
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--ex" => commands.extend(["-ex".to_string(), it.next().context("--ex needs a value")?]),
            "--batch" => {
                gdb.arg("-batch");
            }
            "--" => {
                server.push(arg);
                server.extend(it.by_ref());
            }
            _ => server.push(arg),
        }
    }
    // A mistake in them is better told here than by a gdb without a target.
    Session::parse(&server)?;
    let program = std::env::current_exe().context("finding this program's file")?;
    let words = [program.display().to_string(), "gdbserver".to_string()];
    let server = words.iter().chain(&server).map(|word| quote(word)).collect::<Vec<_>>().join(" ");
    let error = gdb.args(["-ex", &format!("target remote | exec {server}")]).args(commands).exec();
    Err(error).context("starting gdb (is it installed?)")
}

/// `seedvm gdbserver`: `args` are what follows it.
pub fn gdbserver(args: Vec<String>) -> Result<ExitCode> {
    let session = Session::parse(&args)?;
    let mut link = Link { input: BufReader::new(std::io::stdin()), output: std::io::stdout(), acks: true };
    let (replay, program) = match open(session) {
        Ok(opened) => opened,
        Err(error) => {
            // gdb shows what its server says when the connection ends, but not
            // when it breaks, as it does if gdb's first packet is left unread.
            link.receive()?;
            return Err(error);
        }
    };
    let mut server = Server {
        link,
        tid: program.pid,
        replay,
        program,
        breaks: BTreeMap::new(),
        writes: BTreeSet::new(),
        files: Vec::new(),
        shown: 0,
        explains_errors: false,
    };
    let on_cpu = server.on_cpu()?;
    server.choose_thread(on_cpu)?;
    server.serve()?;
    Ok(ExitCode::SUCCESS)
}

/// Goes through the run once, and to where the session begins.
fn open(Session { run, pid, at }: Session) -> Result<(Replay, Program)> {
    let boot = match &run.start {
        Start::Boot { initramfs, memory, .. } => Some((initramfs.as_path(), *memory)),
        Start::Resume { .. } => None,
    };
    doctor::require(doctor::checks(&run.kernel, run.cpu, boot))?;
    let mut replay = Replay::new(run)?;
    let pid = match pid {
        Some(pid) => pid,
        None => {
            // Process 1 is the guest's init, which starts the command.
            let runs = |e: &&Event| e.pid != 1 && matches!(e.what, What::Found(_) | What::Started(_));
            replay.events.iter().find(runs).context("the run starts no program")?.pid
        }
    };
    let by = match at {
        At::Branch(branch) => Some(branch),
        At::Begin | At::End => None,
    };
    let program = match replay.open(pid, by) {
        Ok(program) => program,
        Err(error) => bail!("{error:#}; the run's programs:\n{}", programs(&replay).trim_end()),
    };
    match at {
        At::Begin => {}
        At::Branch(branch) => replay.seek(&program, branch)?,
        At::End => replay.seek(&program, program.end.branch)?,
    }
    eprintln!(
        "seedvm: {} (pid {pid}), from branch {} to {}; it {}",
        replay.executable(&program)?,
        program.begin.branch,
        program.end.branch,
        ending(&program)
    );
    Ok((replay, program))
}

fn status(status: u32) -> String {
    match (status & 0x7f, status >> 8 & 0xff) {
        (0, code) => format!("exited with status {code}"),
        (signal, _) => format!("was killed by signal {signal}"),
    }
}

/// How the program's history ends.
fn ending(program: &Program) -> String {
    program
        .status
        .map_or_else(|| "was replaced by another program, or still there when the run ended".to_string(), status)
}

/// The run's programs, a line for each thing that happened to one.
fn programs(replay: &Replay) -> String {
    let line = |e: &Event| {
        let what = match &e.what {
            What::Found(path) => format!("running already: {path}"),
            What::Created => "created".to_string(),
            What::Started(path) => format!("started {path}"),
            What::Ended(code) => format!("a thread {}", status(*code)),
        };
        format!("  branch {:>12}  pid {:>5}  {what}\n", e.at.branch, e.pid)
    };
    replay.events.iter().map(line).collect()
}

/// Packets, each way.
struct Link<R, W> {
    input: R,
    output: W,
    /// Whether each packet is acknowledged; not once gdb has asked for none.
    acks: bool,
}

impl<R: BufRead, W: Write> Link<R, W> {
    /// The next packet's contents; none once gdb is gone.
    fn receive(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            // Between packets come acknowledgements, and an interrupt, which
            // finds the guest stopped already.
            let mut skipped = Vec::new();
            self.input.read_until(b'$', &mut skipped).context("reading from gdb")?;
            if skipped.last() != Some(&b'$') {
                return Ok(None);
            }
            let mut packet = Vec::new();
            self.input.read_until(b'#', &mut packet).context("reading from gdb")?;
            let mut sum = [0u8; 2];
            if packet.pop() != Some(b'#') || self.input.read_exact(&mut sum).is_err() {
                return Ok(None);
            }
            let good = std::str::from_utf8(&sum).ok().and_then(|sum| u8::from_str_radix(sum, 16).ok())
                == Some(checksum(&packet));
            if self.acks {
                self.output.write_all(if good { b"+" } else { b"-" }).context("writing to gdb")?;
                self.output.flush().context("writing to gdb")?;
            }
            if good {
                return Ok(Some(packet));
            }
        }
    }

    fn send(&mut self, packet: &[u8]) -> Result<()> {
        let mut framed = Vec::with_capacity(packet.len() + 4);
        framed.push(b'$');
        framed.extend_from_slice(packet);
        framed.extend_from_slice(format!("#{:02x}", checksum(packet)).as_bytes());
        self.output.write_all(&framed).context("writing to gdb")?;
        self.output.flush().context("writing to gdb")
    }
}

fn checksum(packet: &[u8]) -> u8 {
    packet.iter().fold(0, |sum, b| sum.wrapping_add(*b))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let pairs = text.as_bytes().chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
    if text.len().is_multiple_of(2) { pairs.collect() } else { None }
}

fn number(text: &str) -> Option<u64> {
    u64::from_str_radix(text, 16).ok()
}

/// "ADDRESS,LENGTH" and the like.
fn pair(text: &str) -> Option<(u64, u64)> {
    let (a, b) = text.split_once(',')?;
    Some((number(a)?, number(b)?))
}

/// Binary data as a packet may hold it.
fn escape(bytes: &[u8]) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(bytes.len());
    for b in bytes {
        match b {
            b'#' | b'$' | b'}' | b'*' => escaped.extend([b'}', b ^ 0x20]),
            _ => escaped.push(*b),
        }
    }
    escaped
}

/// The part of a document that gdb asked for, "OFFSET,LENGTH".
fn part(document: &[u8], range: &str) -> Option<Vec<u8>> {
    let (offset, len) = pair(range)?;
    let rest = document.get(offset as usize..).unwrap_or_default();
    // Escaping can double it.
    let n = rest.len().min(len as usize).min(PACKET / 2);
    let more = if n < rest.len() { b"m" } else { b"l" };
    Some([&more[..], &escape(&rest[..n])].concat())
}

/// The thread gdb names, "pPID.TID" in hexadecimal; none for any or all.
fn thread_id(text: &str) -> Option<u32> {
    let tid = text.strip_prefix('p').map_or(text, |rest| rest.split_once('.').map_or("0", |(_, tid)| tid));
    number(tid).map(|tid| tid as u32).filter(|tid| *tid != 0)
}

/// The conditions of a breakpoint: any number of "XLENGTH,EXPRESSION".
fn conditions(mut text: &str) -> Option<Vec<Vec<u8>>> {
    let mut all = Vec::new();
    while let Some(rest) = text.strip_prefix('X') {
        let (len, rest) = rest.split_once(',')?;
        let (code, rest) = rest.split_at_checked(number(len)? as usize * 2)?;
        all.push(unhex(code)?);
        text = rest;
    }
    text.is_empty().then_some(all)
}

/// What a resume asks for: a thread to step until it is out of a range of
/// addresses, everything else going on; or only going on.
fn resumed(actions: &str, chosen: u32) -> Option<Option<(u32, std::ops::Range<u64>)>> {
    for action in actions.split(';') {
        let (what, thread) = action.split_once(':').unwrap_or((action, ""));
        let thread = thread_id(thread).unwrap_or(chosen);
        match what.as_bytes().first()? {
            b's' | b'S' => return Some(Some((thread, 0..0))),
            b'r' => return pair(&what[1..]).map(|(start, end)| Some((thread, start..end))),
            b'c' | b'C' => {}
            _ => return None,
        }
    }
    Some(None)
}

/// One of the registers, as gdb knows it.
struct Register {
    feature: &'static str,
    name: String,
    bits: u32,
    kind: &'static str,
    /// None when the thread's are not known.
    value: Option<Vec<u8>>,
}

/// Every register, in the order that numbers them for gdb.
fn registers(of: &Registers) -> Vec<Register> {
    let r = &of.regs;
    let mut all = Vec::new();
    let mut add = |feature, name: &str, bits: u32, kind, value: Option<Vec<u8>>| {
        all.push(Register { feature, name: name.to_string(), bits, kind, value });
    };
    let core = "org.gnu.gdb.i386.core";
    for (name, value) in
        [("rax", r.rax), ("rbx", r.rbx), ("rcx", r.rcx), ("rdx", r.rdx), ("rsi", r.rsi), ("rdi", r.rdi)]
    {
        add(core, name, 64, "int64", Some(value.to_le_bytes().into()));
    }
    add(core, "rbp", 64, "data_ptr", Some(r.rbp.to_le_bytes().into()));
    add(core, "rsp", 64, "data_ptr", Some(r.rsp.to_le_bytes().into()));
    for (i, value) in [r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14, r.r15].into_iter().enumerate() {
        add(core, &format!("r{}", i + 8), 64, "int64", Some(value.to_le_bytes().into()));
    }
    add(core, "rip", 64, "code_ptr", Some(r.rip.to_le_bytes().into()));
    add(core, "eflags", 32, "i386_eflags", Some((r.rflags as u32).to_le_bytes().into()));
    // A 64-bit program's, always.
    for (name, value) in [("cs", 0x33u32), ("ss", 0x2b), ("ds", 0), ("es", 0), ("fs", 0), ("gs", 0)] {
        add(core, name, 32, "int32", Some(value.to_le_bytes().into()));
    }
    // The XSAVE area: the x87's part, SSE's, and from byte 576 the upper halves
    // of AVX's, if bit 2 of the word at 512 says they are not all zero.
    let area = |at: usize, len: usize| of.vector.as_ref().map(|v| v[at..at + len].to_vec());
    let wide = |at: usize, len: usize| {
        area(at, len).map(|mut v| {
            v.resize(4, 0);
            v
        })
    };
    for i in 0..8 {
        add(core, &format!("st{i}"), 80, "i387_ext", area(32 + i * 16, 10));
    }
    add(core, "fctrl", 32, "int", wide(0, 2));
    add(core, "fstat", 32, "int", wide(2, 2));
    // Two bits for each register, empty (3) or not; here is one for each.
    let tags = area(4, 1).map(|v| (0..8).map(|i| if v[0] >> i & 1 == 0 { 3u32 << (2 * i) } else { 0 }).sum::<u32>());
    add(core, "ftag", 32, "int", tags.map(|tags| tags.to_le_bytes().into()));
    for (name, at, len) in [("fiseg", 12, 2), ("fioff", 8, 4), ("foseg", 20, 2), ("fooff", 16, 4), ("fop", 6, 2)] {
        add(core, name, 32, "int", wide(at, len));
    }
    for i in 0..16 {
        add("org.gnu.gdb.i386.sse", &format!("xmm{i}"), 128, "vec128", area(160 + i * 16, 16));
    }
    add("org.gnu.gdb.i386.sse", "mxcsr", 32, "int", area(24, 4));
    add("org.gnu.gdb.i386.linux", "orig_rax", 64, "int64", Some(of.orig_rax.to_le_bytes().into()));
    add("org.gnu.gdb.i386.segments", "fs_base", 64, "int64", Some(of.fs_base.to_le_bytes().into()));
    add("org.gnu.gdb.i386.segments", "gs_base", 64, "int64", Some(of.gs_base.to_le_bytes().into()));
    let upper = of.vector.as_ref().is_some_and(|v| v[512] & 4 != 0);
    for i in 0..16 {
        let value = if upper { area(576 + i * 16, 16) } else { of.vector.as_ref().map(|_| vec![0; 16]) };
        add("org.gnu.gdb.i386.avx", &format!("ymm{i}h"), 128, "uint128", value);
    }
    all
}

/// The registers' description for gdb.
fn target_xml() -> String {
    let none = Registers { regs: Default::default(), orig_rax: 0, fs_base: 0, gs_base: 0, vector: None };
    let mut xml = "<?xml version=\"1.0\"?><!DOCTYPE target SYSTEM \"gdb-target.dtd\"><target version=\"1.0\">\
                   <architecture>i386:x86-64</architecture><osabi>GNU/Linux</osabi>"
        .to_string();
    let mut feature = "";
    for register in registers(&none) {
        if register.feature != feature {
            if !feature.is_empty() {
                xml += "</feature>";
            }
            feature = register.feature;
            xml += &format!("<feature name=\"{feature}\">");
            match feature {
                "org.gnu.gdb.i386.core" => {
                    xml += "<flags id=\"i386_eflags\" size=\"4\">";
                    let flags = [
                        ("CF", 0),
                        ("PF", 2),
                        ("AF", 4),
                        ("ZF", 6),
                        ("SF", 7),
                        ("TF", 8),
                        ("IF", 9),
                        ("DF", 10),
                        ("OF", 11),
                        ("NT", 14),
                        ("RF", 16),
                        ("VM", 17),
                        ("AC", 18),
                        ("VIF", 19),
                        ("VIP", 20),
                        ("ID", 21),
                    ];
                    for (name, bit) in flags {
                        xml += &format!("<field name=\"{name}\" start=\"{bit}\" end=\"{bit}\"/>");
                    }
                    xml += "</flags>";
                }
                "org.gnu.gdb.i386.sse" => {
                    let parts = [
                        ("v4_float", "ieee_single", 4),
                        ("v2_double", "ieee_double", 2),
                        ("v16_int8", "int8", 16),
                        ("v8_int16", "int16", 8),
                        ("v4_int32", "int32", 4),
                        ("v2_int64", "int64", 2),
                    ];
                    for (name, kind, count) in parts {
                        xml += &format!("<vector id=\"{name}s\" type=\"{kind}\" count=\"{count}\"/>");
                    }
                    xml += "<union id=\"vec128\">";
                    for (name, ..) in parts {
                        xml += &format!("<field name=\"{name}\" type=\"{name}s\"/>");
                    }
                    xml += "<field name=\"uint128\" type=\"uint128\"/></union>";
                }
                _ => {}
            }
        }
        let Register { name, bits, kind, .. } = register;
        xml += &format!("<reg name=\"{name}\" bitsize=\"{bits}\" type=\"{kind}\"/>");
    }
    xml + "</feature></target>"
}

/// A register's value for gdb, two digits a byte.
fn value(register: &Register) -> String {
    register.value.as_ref().map_or_else(|| "xx".repeat(register.bits as usize / 8), |value| hex(value))
}

/// struct stat as gdb's file protocol has it.
fn stat(inode: &Inode) -> Vec<u8> {
    let mut stat = Vec::new();
    for word in [0, inode.number, inode.mode.into(), inode.links.into(), 0, 0, 0] {
        stat.extend(word.to_be_bytes());
    }
    for long in [inode.size, 4096, inode.size.div_ceil(512)] {
        stat.extend(long.to_be_bytes());
    }
    for time in [inode.modified; 3] {
        stat.extend(time.to_be_bytes());
    }
    stat
}

/// A file gdb has open.
enum Open {
    /// On the guest's disk.
    File(Inode),
    /// The program's /proc/PID/maps, which is no file here.
    Text(Vec<u8>),
}

/// The errors of gdb's file protocol.
const ENOENT: &str = "F-1,2";
const EBADF: &str = "F-1,9";
const EACCES: &str = "F-1,d";
const EINVAL: &str = "F-1,16";

struct Server<R, W> {
    link: Link<R, W>,
    replay: Replay,
    program: Program,
    /// The thread gdb looks at.
    tid: u32,
    /// Breakpoints: the kind gdb takes each for (0 software, 1 hardware) and
    /// the address; and the conditions.
    breaks: BTreeMap<(u64, u64), Vec<Vec<u8>>>,
    /// Watchpoints: address and length.
    writes: BTreeSet<(u64, u64)>,
    /// The files gdb has open, by their descriptors.
    files: Vec<Option<Open>>,
    /// How much of what the command prints gdb has shown.
    shown: usize,
    /// Whether gdb shows the text of an error.
    explains_errors: bool,
}

impl<R: BufRead, W: Write> Server<R, W> {
    fn serve(&mut self) -> Result<()> {
        while let Some(packet) = self.link.receive()? {
            let packet = String::from_utf8_lossy(&packet).into_owned();
            let gone = packet == "k" || packet.starts_with("vKill") || packet.starts_with('D');
            let reply = if gone { b"OK".to_vec() } else { self.answer(&packet)? };
            self.link.send(&reply)?;
            if packet == "QStartNoAckMode" {
                self.link.acks = false;
            }
            if gone {
                break;
            }
        }
        Ok(())
    }

    /// The reply to a packet: an empty one to those not known.
    fn answer(&mut self, packet: &str) -> Result<Vec<u8>> {
        let wrong = || b"E01".to_vec();
        if let Some(rest) = packet.strip_prefix("qXfer:") {
            return Ok(self.document(rest)?.unwrap_or_default());
        }
        if let Some(rest) = packet.strip_prefix("vFile:") {
            return self.file(rest);
        }
        if let Some(command) = packet.strip_prefix("qRcmd,") {
            let command = unhex(command).unwrap_or_default();
            let said = self.monitor(String::from_utf8_lossy(&command).trim())?;
            return Ok(hex(said.as_bytes()).into_bytes());
        }
        if let Some(offered) = packet.strip_prefix("qSupported") {
            self.explains_errors = offered.contains("error-message+");
            return Ok(format!(
                "PacketSize={PACKET:x};QStartNoAckMode+;multiprocess+;swbreak+;hwbreak+;vContSupported+;ReverseStep+;\
                 ReverseContinue+;ConditionalBreakpoints+;qXfer:features:read+;qXfer:auxv:read+;qXfer:exec-file:read+;qXfer:threads:read+"
            )
            .into_bytes());
        }
        if let Some(actions) = packet.strip_prefix("vCont;") {
            return match resumed(actions, self.tid) {
                Some(step) => self.forward(step),
                None => Ok(wrong()),
            };
        }
        let text = match packet {
            "QStartNoAckMode" | "qSymbol::" => "OK".to_string(),
            "vCont?" => "vCont;c;C;s;S;r".to_string(),
            "?" => self.stopped(""),
            "qC" => format!("QC{}", self.thread_name(self.tid)),
            "bs" => return self.backward(true),
            "bc" => return self.backward(false),
            "g" => {
                let Some(task) = self.task(self.tid)? else { return Ok(wrong()) };
                registers(&self.replay.registers(task)?).iter().map(value).collect()
            }
            "qfThreadInfo" => {
                let threads = self.replay.threads(&self.program)?;
                format!("m{}", threads.iter().map(|(_, t)| self.thread_name(t.tid)).collect::<Vec<_>>().join(","))
            }
            "qsThreadInfo" => "l".to_string(),
            // gdb leaves a program it found there running, and does not ask.
            _ if packet.starts_with("qAttached") => "1".to_string(),
            _ if packet.starts_with('H') => {
                if let Some(tid) = packet.get(2..).and_then(thread_id) {
                    self.tid = tid;
                }
                "OK".to_string()
            }
            _ if packet.starts_with('T') => {
                let tid = thread_id(&packet[1..]).unwrap_or_default();
                if self.task(tid)?.is_some() { "OK".to_string() } else { return Ok(wrong()) }
            }
            _ if packet.starts_with('m') => {
                let Some((address, len)) = pair(&packet[1..]) else { return Ok(wrong()) };
                let mut bytes = vec![0u8; (len as usize).min(PACKET / 2)];
                let n = self.replay.read(&self.program, address, &mut bytes)?;
                if n == 0 && len != 0 {
                    return Ok(self.refuse("the program has nothing there that can be read"));
                }
                hex(&bytes[..n])
            }
            _ if packet.starts_with(['G', 'P', 'M', 'X']) => {
                return Ok(self.refuse("this is a recording: it can be looked at, not changed"));
            }
            _ if packet.starts_with(['Z', 'z']) => return Ok(self.point(packet)),
            _ => String::new(),
        };
        Ok(text.into_bytes())
    }

    fn refuse(&self, why: &str) -> Vec<u8> {
        if self.explains_errors { format!("E.{why}").into_bytes() } else { b"E01".to_vec() }
    }

    /// Z and z: sets or removes a breakpoint or watchpoint.
    fn point(&mut self, packet: &str) -> Vec<u8> {
        let set = packet.starts_with('Z');
        let (place, only_if) = packet[1..].split_once(';').unwrap_or((&packet[1..], ""));
        let place = place.split_once(',').and_then(|(kind, place)| Some((number(kind)?, pair(place)?)));
        match (place, conditions(only_if)) {
            (Some((kind @ (0 | 1), (address, _))), Some(conditions)) => {
                if set {
                    self.breaks.insert((kind, address), conditions);
                } else {
                    self.breaks.remove(&(kind, address));
                }
            }
            (Some((2, (_, len))), _) if len == 0 || len > WATCH => {
                return self.refuse(&format!("a watchpoint covers at most {WATCH} bytes"));
            }
            (Some((2, place)), _) => {
                if set {
                    self.writes.insert(place);
                } else {
                    self.writes.remove(&place);
                }
            }
            // Reads are not looked for.
            _ => return Vec::new(),
        }
        b"OK".to_vec()
    }

    fn thread_name(&self, tid: u32) -> String {
        format!("p{:x}.{tid:x}", self.program.pid)
    }

    fn task(&self, tid: u32) -> Result<Option<Task>> {
        let threads = self.replay.threads(&self.program)?;
        Ok(threads.into_iter().find(|(_, thread)| thread.tid == tid).map(|(task, _)| task))
    }

    fn on_cpu(&self) -> Result<Option<u32>> {
        Ok(self.replay.on_cpu()?.map(|(thread, _)| thread.tid))
    }

    /// The thread gdb is to look at after a stop: `wanted`, or the one it
    /// looked at, or the one on the CPU, as long as the program has it here.
    fn choose_thread(&mut self, wanted: Option<u32>) -> Result<()> {
        let threads = self.replay.threads(&self.program)?;
        let on_cpu = self.on_cpu()?;
        let has = |tid: &u32| threads.iter().any(|(_, thread)| thread.tid == *tid);
        let first = threads.first().map(|(_, thread)| thread.tid);
        let choice = wanted.filter(has).or(Some(self.tid).filter(has)).or(on_cpu.filter(has)).or(first);
        self.tid = choice.context("the program has no threads here")?;
        Ok(())
    }

    /// The stop reply: `why` is what is particular to it.
    fn stopped(&self, why: &str) -> String {
        format!("T05{why}thread:{};", self.thread_name(self.tid))
    }

    fn stops(&self) -> (Vec<Break>, Vec<(u64, u64)>) {
        let breaks = self
            .breaks
            .iter()
            .map(|((_, address), conditions)| Break { address: *address, conditions: conditions.clone() });
        (breaks.collect(), self.writes.iter().copied().collect())
    }

    fn forward(&mut self, step: Option<(u32, std::ops::Range<u64>)>) -> Result<Vec<u8>> {
        let (breaks, writes) = self.stops();
        let stops = Stops { breaks: &breaks, writes: &writes };
        let stepped = step.as_ref().map(|(tid, _)| *tid);
        let stop = self.replay.forward(&self.program, stops, step)?;
        let printed = self.replay.printed();
        if let Some(new) = printed.get(self.shown..).filter(|new| !new.is_empty()) {
            self.say(new)?;
            self.shown = printed.len();
        }
        if stop == Stop::Edge {
            self.say(
                format!("seedvm: here is the program's last instruction: it {}\n", ending(&self.program)).as_bytes(),
            )?;
        }
        self.report(stop, stepped, "end")
    }

    fn backward(&mut self, step: bool) -> Result<Vec<u8>> {
        let (breaks, writes) = self.stops();
        let stops = Stops { breaks: &breaks, writes: &writes };
        let stop = if step {
            self.replay.step_back(&self.program, stops, self.tid)?
        } else {
            self.replay.backward(&self.program, stops)?
        };
        self.report(stop, step.then_some(self.tid), "begin")
    }

    fn report(&mut self, stop: Stop, stepped: Option<u32>, edge: &str) -> Result<Vec<u8>> {
        let (thread, why) = match stop {
            Stop::Step => (stepped, String::new()),
            Stop::Edge => (stepped.or(self.on_cpu()?), format!("replaylog:{edge};")),
            Stop::Break(thread) => {
                let address =
                    self.replay.registers(self.task(thread.tid)?.context("a thread that is there")?)?.regs.rip;
                let software = self.breaks.contains_key(&(0, address));
                (Some(thread.tid), if software { "swbreak:;" } else { "hwbreak:;" }.to_string())
            }
            Stop::Write { address, by } => {
                let own = by.as_ref().filter(|by| by.pid == self.program.pid).map(|by| by.tid);
                if let (None, Some(Thread { pid, comm, .. })) = (own, &by) {
                    self.say(format!("seedvm: another program writes this: {comm} (pid {pid})\n").as_bytes())?;
                }
                (own, format!("watch:{address:x};"))
            }
        };
        self.choose_thread(thread)?;
        Ok(self.stopped(&why).into_bytes())
    }

    /// Has gdb show `text`.
    fn say(&mut self, text: &[u8]) -> Result<()> {
        text.chunks(PACKET / 4).try_for_each(|some| self.link.send(format!("O{}", hex(some)).as_bytes()))
    }

    /// qXfer: a part of a document; none if there is no such document.
    fn document(&mut self, request: &str) -> Result<Option<Vec<u8>>> {
        let mut fields = request.splitn(4, ':');
        let (Some(object), Some("read"), Some(annex), Some(range)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Ok(None);
        };
        let document = match (object, annex) {
            ("features", "target.xml") => target_xml().into_bytes(),
            ("auxv", _) => self.replay.auxv(&self.program)?,
            ("exec-file", _) => self.replay.executable(&self.program)?.into_bytes(),
            ("threads", _) => self.threads_xml()?.into_bytes(),
            _ => return Ok(None),
        };
        Ok(part(&document, range))
    }

    fn threads_xml(&self) -> Result<String> {
        let on_cpu = self.replay.on_cpu()?;
        let mut xml = "<?xml version=\"1.0\"?><threads>".to_string();
        for (_, thread) in self.replay.threads(&self.program)? {
            let place = match &on_cpu {
                Some((current, true)) if current.tid == thread.tid => "running",
                Some((current, false)) if current.tid == thread.tid => "running, in the kernel",
                _ => "not running",
            };
            let name: String = thread.comm.chars().filter(|c| !matches!(c, '<' | '>' | '&' | '"')).collect();
            let id = self.thread_name(thread.tid);
            xml += &format!("<thread id=\"{id}\" core=\"0\" name=\"{name}\">{place}</thread>");
        }
        Ok(xml + "</threads>")
    }

    /// vFile: the guest's files, from its disk.
    fn file(&mut self, request: &str) -> Result<Vec<u8>> {
        let (operation, args) = request.split_once(':').unwrap_or((request, ""));
        let args: Vec<&str> = args.split(',').collect();
        let path = || Some(String::from_utf8_lossy(&unhex(args[0])?).into_owned());
        let failed = |error: &str| Ok(error.as_bytes().to_vec());
        let data = |bytes: &[u8]| Ok([format!("F{:x};", bytes.len()).as_bytes(), &escape(bytes)].concat());
        if operation == "setfs" {
            return failed("F0");
        }
        let open = |fd: &str| number(fd).and_then(|fd| self.files.get(fd as usize)?.as_ref());
        match (operation, args.as_slice()) {
            ("open", [_, flags, _]) => {
                let Some(path) = path() else { return failed(EINVAL) };
                if number(flags) != Some(0) {
                    return failed(EACCES);
                }
                let of_program = path.strip_prefix(&format!("/proc/{}/", self.program.pid));
                let file = if of_program.is_some_and(|name| name.ends_with("maps") && !name.ends_with("smaps")) {
                    Open::Text(self.replay.maps(&self.program)?.into_bytes())
                } else {
                    match self.replay.find(&path, true)? {
                        Some(inode) if inode.is_file() => Open::File(inode),
                        Some(_) => return failed(EACCES),
                        None => return failed(ENOENT),
                    }
                };
                self.files.push(Some(file));
                failed(&format!("F{:x}", self.files.len() - 1))
            }
            ("pread", [fd, len, offset]) => match (open(fd), number(len), number(offset)) {
                (Some(file), Some(len), Some(offset)) => {
                    let len = (len as usize).min(PACKET / 2 - 16);
                    match file {
                        Open::File(inode) => data(&self.replay.read_file(inode, offset, len)?),
                        Open::Text(text) => {
                            let rest = text.get(offset as usize..).unwrap_or_default();
                            data(&rest[..rest.len().min(len)])
                        }
                    }
                }
                (None, ..) => failed(EBADF),
                _ => failed(EINVAL),
            },
            ("fstat", [fd]) => match open(fd) {
                Some(Open::File(inode)) => data(&stat(inode)),
                Some(Open::Text(_)) => failed(EINVAL),
                None => failed(EBADF),
            },
            ("stat" | "lstat", [_]) => match path() {
                Some(path) => match self.replay.find(&path, operation == "stat")? {
                    Some(inode) => data(&stat(&inode)),
                    None => failed(ENOENT),
                },
                None => failed(EINVAL),
            },
            ("close", [fd]) => match number(fd).and_then(|fd| self.files.get_mut(fd as usize)?.take()) {
                Some(_) => failed("F0"),
                None => failed(EBADF),
            },
            ("readlink", [_]) => match path() {
                Some(path) => match self.replay.find(&path, false)? {
                    Some(inode) => match self.replay.link_target(&inode)? {
                        Some(target) => data(target.as_bytes()),
                        None => failed(EINVAL),
                    },
                    None => failed(ENOENT),
                },
                None => failed(EINVAL),
            },
            _ => Ok(Vec::new()),
        }
    }

    /// gdb's `monitor` commands.
    fn monitor(&mut self, command: &str) -> Result<String> {
        Ok(match command {
            "when" => {
                let (branch, vtime) = self.replay.time();
                let on_cpu = self.replay.on_cpu()?.map_or(String::new(), |(Thread { pid, tid, comm }, in_user)| {
                    let place = if in_user { "" } else { ", in the kernel" };
                    format!("; on the CPU: {comm} (pid {pid}, thread {tid}{place})")
                });
                format!(
                    "branch {branch}, virtual time {}.{:09} s{on_cpu}\n",
                    vtime / 1_000_000_000,
                    vtime % 1_000_000_000
                )
            }
            "ps" => programs(&self.replay),
            _ => "monitor when: the branch count and virtual time here, and the thread on the CPU\n\
                  monitor ps: what happened to the run's programs, for --pid and --at\n"
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_framed_and_checked() {
        let input = b"+$qC#b4\x03$bad#00$m10,4#2e".to_vec();
        let mut link = Link { input: &input[..], output: Vec::new(), acks: true };
        assert_eq!(link.receive().unwrap().unwrap(), b"qC");
        assert_eq!(link.receive().unwrap().unwrap(), b"m10,4");
        assert_eq!(link.receive().unwrap(), None);
        link.acks = false;
        link.send(b"OK").unwrap();
        assert_eq!(link.output, b"+-+$OK#9a");
    }

    #[test]
    fn documents_come_in_parts() {
        assert_eq!(part(b"a#b", "0,2").unwrap(), b"ma}\x03");
        assert_eq!(part(b"a#b", "2,2").unwrap(), b"lb");
        assert_eq!(part(b"a#b", "3,2").unwrap(), b"l");
        assert_eq!(part(b"a#b", "9,2").unwrap(), b"l");
    }

    #[test]
    fn it_reads_what_gdb_asks_for() {
        assert_eq!(
            (thread_id("p28.2a"), thread_id("2a"), thread_id("p28.-1"), thread_id("0")),
            (Some(42), Some(42), None, None)
        );
        assert_eq!(resumed("c", 7), Some(None));
        assert_eq!(resumed("s:p1.8;c:p1.-1", 7), Some(Some((8, 0..0))));
        assert_eq!(resumed("r401000,401010:p1.8;c", 7), Some(Some((8, 0x401000..0x401010))));
        assert_eq!(resumed("s", 7), Some(Some((7, 0..0))));
        assert_eq!(resumed("t", 7), None);
        assert_eq!(conditions(""), Some(vec![]));
        assert_eq!(conditions("X2,2701X1,27"), Some(vec![vec![0x27, 1], vec![0x27]]));
        assert_eq!((conditions("X2,27"), conditions("X1,27;")), (None, None));
        assert_eq!(unhex("6869"), Some(b"hi".to_vec()));
        assert_eq!(unhex("686"), None);
        assert_eq!(At::parse("12").unwrap(), At::Branch(12));
        assert_eq!(At::parse("end").unwrap(), At::End);
        assert!(At::parse("x").is_err());
    }

    #[test]
    fn every_register_is_described_and_has_a_value() {
        let mut vector = vec![0u8; 4096];
        vector[160] = 0xaa; // XMM0
        vector[576] = 0xbb; // and its upper half, which counts
        vector[512] = 7;
        vector[4] = 0x80; // ST7 alone holds something
        let known = Registers { regs: Default::default(), orig_rax: 1, fs_base: 2, gs_base: 3, vector: Some(vector) };
        let all = registers(&known);
        for register in &all {
            assert_eq!(value(register).len(), register.bits as usize / 4, "{}", register.name);
        }
        let of = |name: &str| value(all.iter().find(|r| r.name == name).unwrap());
        assert!(of("xmm0").starts_with("aa00") && of("ymm0h").starts_with("bb00"));
        assert_eq!(of("ftag"), "ff3f0000");
        let unknown = Registers { vector: None, ..known };
        let all = registers(&unknown);
        assert_eq!(value(all.iter().find(|r| r.name == "xmm3").unwrap()), "xx".repeat(16));
        assert_eq!(target_xml().matches("<reg ").count(), all.len());
    }
}
