//! A run that can be gone through in both directions, for a debugger (gdb.rs).
//!
//! Nothing here runs backwards. A run is deterministic, so to go back is to go
//! on from an earlier point and stop sooner. One pass over the whole run keeps
//! a snapshot in memory every so often; from there on, wherever the guest is
//! wanted, it goes on from the last one before. What it is asked for going
//! back (the last time a thread came to a breakpoint, the last write to an
//! address) is found by going through the stretch before, and the one before
//! that, for as long as there is none.
//!
//! A place in the run is a `Moment`: the guest's branch count and its
//! registers. Between two conditional branches the guest cannot come by the
//! same registers twice, so the two name one place between two instructions,
//! and an exact stop at that branch and single steps from it find the place
//! again. (An instruction count would be simpler, but the CPU's can be off by
//! one.)
//!
//! On the way there the guest runs freely, and debug registers stop it where
//! something may be of interest: they are not the guest's, and it cannot see
//! them. Near the run's own exact stops it is stepped, with the debug
//! registers in other use (exact.rs), so whatever is looked for must be told
//! from the guest's state alone: that is `Scan::see`, which both ways call.

use std::cell::RefCell;
use std::fmt;
use std::io::Write;
use std::ops::Range;
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use kvm_bindings::kvm_regs;
use vm_memory::{Bytes, GuestAddress};

use crate::agent;
use crate::exact::{self, Trap, read_virt};
use crate::ext4::{Ext4, Inode};
use crate::introspect::{self, Absent, Space, Task, Thread, View};
use crate::machine::Outputs;
use crate::snapshot::Kept;
use crate::symbols;
use crate::trace::regs_array;
use crate::vmm::{self, Follow, Now, RunArgs, Running};

/// Branches from one snapshot to the next, until they take too much memory:
/// then every other one goes, and the next are twice as far apart.
const SPACING: u64 = 20_000_000;
const MOST_KEPT: u64 = 1 << 30;
/// Going back step by step goes on from a snapshot this many branches before.
const NEAR: u64 = 20_000;
/// The first stretch gone through for what came last before a place; each one
/// before is four times as long. Most of the time goes to the traps on the way
/// that turn out to be nothing (a breakpoint's condition is false), and what is
/// looked for is often near.
const STRETCH: u64 = 100_000;
/// A thread's last instruction before it enters the kernel is no more branches
/// than this before the kernel's entry point; a step back looks here first.
const WINDOW: u64 = 8;
/// With more to stop at than there are debug registers, how many instructions
/// are stepped before the guest runs freely once for each few of them.
const SHORT: usize = 2_000;

/// A place between two of the guest's instructions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moment {
    pub branch: u64,
    /// Without the flags that depend on how the guest is run.
    regs: [u64; 18],
}

impl Moment {
    fn of(now: &Now) -> Self {
        let mut regs = regs_array(now.regs);
        regs[17] &= !(exact::TF | exact::RF);
        Moment { branch: now.branch, regs }
    }
}

impl fmt::Display for Moment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "branch {}, rip {:#x}", self.branch, self.regs[16])
    }
}

/// Where a program is about to run an instruction. With RF set it runs one
/// again after a fault (or goes on with a string instruction), and was there
/// before.
fn at_instruction(now: &Now) -> bool {
    introspect::in_user(now.regs.rip) && now.regs.rflags & exact::RF == 0
}

/// Whose instructions are looked for.
#[derive(Clone, Copy, Debug)]
struct Who {
    pid: u32,
    /// The program's memory, once it is known: before, its process may have
    /// run another program.
    space: Option<Space>,
    /// One thread of it: its struct may have been another's before.
    thread: Option<(Task, u32)>,
}

impl Who {
    /// Whether it is on the CPU.
    fn runs(&self, view: &View) -> bool {
        view.current().is_some_and(|task| {
            view.pid(task) == Some(self.pid)
                && self.space.is_none_or(|space| view.space(task) == Some(space))
                && self.thread.is_none_or(|(thread, tid)| thread == task && view.tid(task) == Some(tid))
        })
    }

    fn at_instruction(&self, now: &Now) -> bool {
        at_instruction(now) && now.view().is_some_and(|view| self.runs(&view))
    }
}

/// Places in the kernel, by its symbols.
struct Points {
    /// Where a program enters it: by a system call, and by an exception or an
    /// interrupt (which can also interrupt the kernel).
    syscall: u64,
    exception: u64,
    /// The instructions that leave it: SYSRET's (nearly) and IRET.
    leave: [u64; 2],
    start_thread: u64,
    wake_up_new_task: u64,
    do_exit: u64,
}

impl Points {
    fn new(vmlinux: &[u8]) -> Result<Self> {
        let names = [
            "entry_SYSCALL_64",
            "error_entry",
            "entry_SYSRETQ_unsafe_stack",
            "native_irq_return_iret",
            "start_thread",
            "wake_up_new_task",
            "do_exit",
        ];
        let found = symbols::lookup(vmlinux, &names)?;
        let [syscall, exception, sysret, iret, start_thread, wake_up_new_task, do_exit] =
            found.try_into().expect("one address a name");
        Ok(Points { syscall, exception, leave: [sysret, iret], start_thread, wake_up_new_task, do_exit })
    }

    /// Whether `who` has just entered the kernel.
    fn entered(&self, now: &Now, who: &Who) -> bool {
        let rip = now.regs.rip;
        if rip != self.syscall && rip != self.exception {
            return false;
        }
        let Some(view) = now.view().filter(|view| who.runs(view)) else { return false };
        // error_entry is called from the exception's own stub: above the
        // return address are the error code, RIP and CS.
        let mut cs = [0u8; 8];
        rip == self.syscall || (view.read(now.regs.rsp + 24, &mut cs) == cs.len() && cs[0] & 3 == 3)
    }

    /// Whether `who` will run an instruction of its own next, or leave the
    /// kernel to do so: then only stepping finds where.
    fn close(&self, now: &Now, who: &Who) -> bool {
        (introspect::in_user(now.regs.rip) || self.leave.contains(&now.regs.rip))
            && now.view().is_some_and(|view| who.runs(&view))
    }

    /// What happened to a program where the guest is.
    fn event(&self, now: &Now) -> Option<Event> {
        let rip = now.regs.rip;
        if ![self.start_thread, self.wake_up_new_task, self.do_exit].contains(&rip) {
            return None;
        }
        let view = now.view()?;
        let current = view.current()?;
        let (task, what) = if rip == self.start_thread {
            (current, What::Started(view.executable(view.space(current)?)?))
        } else if rip == self.do_exit {
            (current, What::Ended(now.regs.rdi as u32))
        } else {
            let new = view.task(now.regs.rdi);
            // Not a thread of a program that is there, nor the kernel's own.
            if view.tid(new) != view.pid(new) || view.space(new).is_none() {
                return None;
            }
            (new, What::Created)
        };
        Some(Event { at: Moment::of(now), pid: view.pid(task)?, what })
    }
}

/// Something that happened to a program.
#[derive(Clone, Debug)]
pub struct Event {
    pub at: Moment,
    pub pid: u32,
    pub what: What,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// It was running already where the run begins, at a snapshot: the program
    /// in this file.
    Found(String),
    /// Its process, as a copy of the one that made it.
    Created,
    /// The program in this file, in a process that ran another before.
    Started(String),
    /// One of its threads ended, with this wait status.
    Ended(u32),
}

/// How a scan goes on from where it has seen the guest.
enum Next {
    /// Freely, to the next trap.
    Run,
    /// One instruction.
    Step,
    /// Not at all.
    Stop,
}

/// A stretch of the run to go through.
struct Scan<'a> {
    /// Its last place (none: it goes to the end of the run, or stops itself).
    until: Option<Moment>,
    /// From this branch count on every instruction is seen.
    every_from: Option<u64>,
    /// What stops the guest where it runs freely.
    traps: &'a [Trap],
    /// Whether it begins with a step.
    step: bool,
    /// Sees the guest: wherever it is stepped, and at each trap. Not where the
    /// scan begins.
    see: &'a mut dyn FnMut(&Now) -> Result<Next>,
}

impl Follow for Scan<'_> {
    fn steps_from(&self) -> Option<u64> {
        if self.step {
            return Some(0);
        }
        self.until.map(|until| until.branch).into_iter().chain(self.every_from).min()
    }

    fn traps(&self) -> &[Trap] {
        self.traps
    }

    fn see(&mut self, now: &Now) -> Result<bool> {
        match (self.see)(now)? {
            Next::Stop => return Ok(true),
            Next::Step => self.step = true,
            Next::Run => self.step = false,
        }
        let Some(until) = self.until else { return Ok(false) };
        if now.branch > until.branch {
            bail!("the run did not come by {until} again: it is not deterministic here");
        }
        Ok(Moment::of(now) == until)
    }
}

/// A thread's registers in user space.
pub struct Registers {
    pub regs: kvm_regs,
    pub orig_rax: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    /// The XSAVE area, if the CPU holds its registers.
    pub vector: Option<Vec<u8>>,
}

/// The program that is looked at: what a process runs from one exec to the
/// next, or to its end.
#[derive(Clone, Debug)]
pub struct Program {
    pub pid: u32,
    space: Space,
    /// Its first instruction and its last.
    pub begin: Moment,
    pub end: Moment,
    /// Its wait status, if it ended (a program can also be replaced by
    /// another, or be there when the run ends).
    pub status: Option<u32>,
}

/// A place in the program to stop at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Break {
    pub address: u64,
    /// Only if one of these expressions (agent.rs) is true, or cannot be told;
    /// always if there is none.
    pub conditions: Vec<Vec<u8>>,
}

/// What a breakpoint's condition can look at.
struct Here<'a> {
    now: &'a Now<'a>,
    space: Space,
}

impl agent::Context for Here<'_> {
    fn register(&self, number: u16) -> Option<u64> {
        let r = self.now.regs;
        let flags = r.rflags & !(exact::TF | exact::RF);
        let all = [
            r.rax, r.rbx, r.rcx, r.rdx, r.rsi, r.rdi, r.rbp, r.rsp, r.r8, r.r9, r.r10, r.r11, r.r12, r.r13, r.r14,
            r.r15, r.rip, flags,
        ];
        all.get(usize::from(number)).copied()
    }

    fn read(&self, address: u64, buf: &mut [u8]) -> bool {
        read_virt(self.now.memory, self.space.cr3, address, buf) == buf.len()
    }
}

/// Where a program is to stop, besides the end of its history.
#[derive(Clone, Copy, Default)]
pub struct Stops<'a> {
    /// Before the instructions there.
    pub breaks: &'a [Break],
    /// When these bytes change (address and length), whoever changes them.
    pub writes: &'a [(u64, u64)],
}

/// Why it stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The thread is at a breakpoint.
    Break(Thread),
    /// The bytes at `address` changed: `by` was on the CPU. Going back, they
    /// are about to.
    Write { address: u64, by: Option<Thread> },
    /// The thread took its step.
    Step,
    /// Its history goes no further.
    Edge,
}

/// Tells the places to stop at.
struct Judge<'a> {
    points: &'a Points,
    program: &'a Program,
    breaks: &'a [Break],
    /// Only those whose every change is seen: one that is not would be taken
    /// for the doing of whoever is on the CPU the next time the guest is.
    writes: &'a [(u64, u64)],
    /// Stop once this thread is outside of a range of addresses.
    step: Option<(Who, Range<u64>)>,
    /// What the watched bytes were when last known; none where nothing was
    /// mapped yet.
    bytes: Vec<Option<Vec<u8>>>,
}

impl Judge<'_> {
    /// What there is to stop at here, in the order it came: the write that
    /// brought the guest here, then what is about to run.
    fn stops(&mut self, now: &Now) -> Vec<Stop> {
        let mut found = Vec::new();
        let mut changed = None;
        for ((address, len), known) in self.writes.iter().zip(&mut self.bytes) {
            let mut bytes = vec![0u8; *len as usize];
            if read_virt(now.memory, self.program.space.cr3, *address, &mut bytes) < bytes.len() {
                // Not there (yet, or in the middle of a change): not written.
                continue;
            }
            if known.as_ref().is_some_and(|known| *known != bytes) {
                changed = Some(*address);
            }
            *known = Some(bytes);
        }
        if let Some(address) = changed {
            let by = now.view().and_then(|view| view.thread(view.current()?));
            found.push(Stop::Write { address, by });
        }
        if !at_instruction(now) {
            return found;
        }
        let rip = now.regs.rip;
        let program = Who { pid: self.program.pid, space: Some(self.program.space), thread: None };
        let here = Here { now, space: self.program.space };
        let met = |code: &Vec<u8>| agent::evaluate(code, &here) != Some(0);
        if self.breaks.iter().any(|at| at.address == rip && (at.conditions.is_empty() || at.conditions.iter().any(met)))
            && let Some(view) = now.view()
            && program.runs(&view)
        {
            found.extend(view.current().and_then(|task| view.thread(task)).map(Stop::Break));
        }
        if let Some((who, range)) = &self.step
            && !range.contains(&rip)
            && who.at_instruction(now)
        {
            found.push(Stop::Step);
        }
        found
    }

    fn next(&self, now: &Now) -> Next {
        match &self.step {
            Some((who, _)) if self.points.close(now, who) => Next::Step,
            _ => Next::Run,
        }
    }
}

/// The pieces of `len` bytes at `address` that a debug register can watch each.
fn pieces(address: u64, len: u64) -> Vec<(u64, u64)> {
    let (mut at, end) = (address, address + len);
    let mut pieces = Vec::new();
    while at < end {
        let len = 1 << at.trailing_zeros().min((end - at).ilog2()).min(3);
        pieces.push((at, len));
        at += len;
    }
    pieces
}

/// How a stretch of the run is gone through.
enum Pass {
    /// One instruction after the other.
    Steps,
    /// Freely, stopped by traps: what they stop at.
    Free { traps: Vec<Trap>, writes: Vec<(u64, u64)> },
}

/// The passes it takes to see everything there is to stop at, the traps in
/// `more` included: one for each few debug registers.
fn passes(stops: Stops, more: &[Trap]) -> Vec<Pass> {
    let writes = stops.writes.iter().flat_map(|(address, len)| pieces(*address, *len));
    let writes = writes.map(|(address, len)| Trap::Write { address, len });
    let breaks = stops.breaks.iter().map(|at| Trap::Execute(at.address));
    let traps: Vec<Trap> = breaks.chain(more.iter().copied()).chain(writes).collect();
    let pass = |some: &[Trap]| {
        let write = |trap: &Trap| match *trap {
            Trap::Write { address, len } => Some((address, len)),
            Trap::Execute(_) => None,
        };
        Pass::Free { traps: some.to_vec(), writes: some.iter().filter_map(write).collect() }
    };
    traps.chunks(exact::TRAPS).map(pass).collect()
}

/// What the command prints, on its standard output and error, in order.
#[derive(Clone, Default)]
struct Printed(Rc<RefCell<Vec<u8>>>);

impl Write for Printed {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub struct Replay {
    args: RunArgs,
    points: Points,
    running: Running,
    /// Where it is; none once the run has ended.
    at: Option<Moment>,
    /// In order; the first is the start of the run.
    kept: Vec<(Moment, Kept)>,
    /// One more, a little before where the guest was last looked for going
    /// back: the next look back is likely to be there too.
    near: Option<(Moment, Kept)>,
    printed: Printed,
    /// How much it had printed before this process (a resume's start).
    printed_before: u64,
    /// What happened to programs, in order.
    pub events: Vec<Event>,
}

impl Replay {
    /// Runs the whole run once.
    pub fn new(args: RunArgs) -> Result<Self> {
        let kernel = std::fs::read(&args.kernel).with_context(|| format!("reading {}", args.kernel.display()))?;
        let points = Points::new(&kernel)?;
        let printed = Printed::default();
        let outputs = Outputs {
            console: Box::new(std::io::sink()),
            stdout: Box::new(printed.clone()),
            stderr: Box::new(printed.clone()),
        };
        let mut running = vmm::start(&args, outputs, exact::Pace::Careful)?;
        let at = Moment::of(&running.now()?);
        let events = found(&running.now()?);
        let [_, stdout, stderr] = running.printed();
        let kept = vec![(at, running.keep()?)];
        let mut replay = Replay {
            args,
            points,
            running,
            at: Some(at),
            kept,
            near: None,
            printed,
            printed_before: stdout + stderr,
            events,
        };
        let mut spacing = SPACING;
        let traps = [replay.points.start_thread, replay.points.wake_up_new_task, replay.points.do_exit];
        while let Some(at) = replay.at {
            let mark = at.branch + spacing;
            let mut events = Vec::new();
            let points = &replay.points;
            let mut see = |now: &Now| {
                events.extend(points.event(now));
                Ok(if now.branch >= mark { Next::Stop } else { Next::Run })
            };
            let scan = Scan {
                until: None,
                every_from: Some(mark),
                traps: &traps.map(Trap::Execute),
                step: false,
                see: &mut see,
            };
            replay.at = follow(&mut replay.running, &replay.args, scan)?;
            replay.events.extend(events);
            if let Some(at) = replay.at {
                let kept = replay.running.keep()?;
                replay.kept.push((at, kept));
                let bytes = replay.kept.iter().map(|(_, kept)| kept.bytes()).sum::<Result<u64>>()?;
                if bytes > MOST_KEPT {
                    let mut every_other = [true, false].into_iter().cycle();
                    replay.kept.retain(|_| every_other.next().expect("it cycles"));
                    spacing *= 2;
                }
            }
        }
        Ok(replay)
    }

    fn at(&self) -> Moment {
        self.at.expect("the guest is somewhere in the run")
    }

    fn scan(&mut self, scan: Scan) -> Result<()> {
        let until = scan.until;
        self.at = follow(&mut self.running, &self.args, scan)?;
        match (self.at, until) {
            (None, Some(until)) => bail!("the run ended before it came by {until} again: it is not deterministic"),
            _ => Ok(()),
        }
    }

    /// Takes the guest to the last snapshot before `branch` (the run's start if
    /// none is), or leaves it where it is between the two.
    fn come_before(&mut self, branch: u64) -> Result<()> {
        let snapshots = self.kept.iter().chain(&self.near).filter(|(at, _)| at.branch < branch);
        let (at, kept) = snapshots.max_by_key(|(at, _)| at.branch).unwrap_or(&self.kept[0]);
        if self.at.is_none_or(|here| !(at.branch..branch).contains(&here.branch)) {
            self.running.back_to(kept)?;
            self.at = Some(*at);
        }
        Ok(())
    }

    /// Takes the guest to `moment`.
    fn go_to(&mut self, moment: Moment) -> Result<()> {
        if self.at != Some(moment) {
            self.come_before(moment.branch)?;
        }
        if self.at == Some(moment) {
            return Ok(());
        }
        let see = &mut |_: &Now| Ok(Next::Run);
        self.scan(Scan { until: Some(moment), every_from: None, traps: &[], step: false, see })
    }

    /// Takes the guest to the first place with `branch` branches or more.
    fn reach(&mut self, branch: u64) -> Result<()> {
        self.come_before(branch)?;
        let see = &mut |now: &Now| Ok(if now.branch >= branch { Next::Stop } else { Next::Run });
        self.scan(Scan { until: None, every_from: Some(branch), traps: &[], step: false, see })
    }

    /// Makes going to places just before `branch` quick.
    fn come_near(&mut self, branch: u64) -> Result<()> {
        let from = branch.saturating_sub(NEAR);
        let is_near = |(at, _): &(Moment, Kept)| (from.saturating_sub(NEAR)..branch - WINDOW).contains(&at.branch);
        if !self.kept.iter().chain(&self.near).any(is_near) && from > self.kept[0].0.branch {
            self.reach(from)?;
            self.near = Some((self.at(), self.running.keep()?));
        }
        Ok(())
    }

    /// Shows `each` the last places before `until`: every one with at most
    /// `window` branches less.
    fn just_before(&mut self, until: Moment, window: u64, mut each: impl FnMut(&Now)) -> Result<()> {
        self.come_near(until.branch)?;
        let from = until.branch.saturating_sub(window);
        self.come_before(from)?;
        if self.at == Some(until) {
            return Ok(());
        }
        if self.at().branch >= from {
            // The run's start; a scan shows only what comes after its own.
            each(&self.running.now()?);
        }
        let see = &mut |now: &Now| {
            if Moment::of(now) != until {
                each(now);
            }
            Ok(Next::Run)
        };
        self.scan(Scan { until: Some(until), every_from: Some(from), traps: &[], step: false, see })
    }

    /// The first instruction of `who` from here on, this one included.
    fn first(&mut self, who: &Who) -> Result<Option<Moment>> {
        let now = self.running.now()?;
        if who.at_instruction(&now) {
            return Ok(self.at);
        }
        let (points, step) = (&self.points, self.points.close(&now, who));
        let traps = points.leave.map(Trap::Execute);
        let see = &mut |now: &Now| {
            Ok(match () {
                () if who.at_instruction(now) => Next::Stop,
                () if points.close(now, who) => Next::Step,
                () => Next::Run,
            })
        };
        let scan = Scan { until: None, every_from: None, traps: &traps, step, see };
        self.at = follow(&mut self.running, &self.args, scan)?;
        Ok(self.at)
    }

    /// The last instruction of `who` before `before` (none: before the end of
    /// the run), but not before branch `since`.
    fn last(&mut self, who: &Who, mut before: Option<Moment>, since: u64) -> Result<Option<Moment>> {
        loop {
            // It was on the CPU until just now,
            if let Some(until) = before {
                let mut last = None;
                self.just_before(until, WINDOW, |now| {
                    if who.at_instruction(now) {
                        last = Some(Moment::of(now));
                    }
                })?;
                if last.is_some() {
                    return Ok(last.filter(|last| last.branch >= since));
                }
            }
            // or it has been in the kernel since it last entered it.
            let traps = [self.points.syscall, self.points.exception].map(Trap::Execute);
            let mut entered = None;
            let mut until = before;
            while entered.is_none() {
                self.come_before(until.map_or(u64::MAX, |until| until.branch))?;
                let from = self.at();
                let points = &self.points;
                let see = &mut |now: &Now| {
                    let here = Moment::of(now);
                    if Some(here) != before && points.entered(now, who) {
                        entered = Some(here);
                    }
                    Ok(Next::Run)
                };
                let scan = Scan { until, every_from: None, traps: &traps, step: false, see };
                self.at = follow(&mut self.running, &self.args, scan)?;
                if entered.is_none() && from.branch <= since {
                    return Ok(None);
                }
                until = Some(from);
            }
            before = entered;
        }
    }

    /// The place one instruction before `moment`, whoever's it is.
    fn before(&mut self, moment: Moment) -> Result<Moment> {
        let mut last = None;
        self.just_before(moment, 1, |now| last = Some(Moment::of(now)))?;
        last.with_context(|| format!("nothing comes before {moment}"))
    }

    /// Finds the last program that process `pid` started before branch `by`
    /// and takes the guest to its first instruction.
    pub fn open(&mut self, pid: u32, by: Option<u64>) -> Result<Program> {
        let events: Vec<Event> = self.events.iter().filter(|e| e.pid == pid).cloned().collect();
        let starts = |e: &Event| matches!(e.what, What::Found(_) | What::Created | What::Started(_));
        let begun =
            events.iter().rposition(|e| starts(e) && by.is_none_or(|by| e.at.branch <= by)).with_context(|| {
                format!("the run has no program {pid}{}", by.map_or(String::new(), |by| format!(" by branch {by}")))
            })?;
        let replaced = events[begun + 1..].iter().find(|e| starts(e));
        let ended = events[begun + 1..].iter().rev().find_map(|e| match e.what {
            What::Ended(status) => Some((e.at, status)),
            What::Found(_) | What::Created | What::Started(_) => None,
        });
        let (until, status) = match (replaced, ended) {
            (Some(next), _) => (Some(next.at), None),
            (None, Some((at, status))) => (Some(at), Some(status)),
            (None, None) => (None, None),
        };
        self.go_to(events[begun].at)?;
        let since = events[begun].at.branch;
        let who = Who { pid, space: None, thread: None };
        let ran_none = || format!("program {pid} ended before it ran an instruction");
        let begin = self.first(&who)?.with_context(ran_none)?;
        let now = self.running.now()?;
        let space = now.view().and_then(|view| view.space(view.current()?)).context("a program without memory")?;
        let end = self.last(&Who { space: Some(space), ..who }, until, since)?.with_context(ran_none)?;
        self.go_to(begin)?;
        Ok(Program { pid, space, begin, end, status })
    }

    /// Takes the guest to the first instruction of `program` with `branch`
    /// branches or more, or its last.
    pub fn seek(&mut self, program: &Program, branch: u64) -> Result<()> {
        if branch >= program.end.branch {
            return self.go_to(program.end);
        }
        if branch <= program.begin.branch {
            return self.go_to(program.begin);
        }
        self.reach(branch)?;
        self.first(&Who { pid: program.pid, space: Some(program.space), thread: None })?;
        Ok(())
    }

    /// The thread `tid` of the program, if it has it here.
    fn thread(&self, program: &Program, tid: u32) -> Result<Option<Who>> {
        let task = self.threads(program)?.into_iter().find(|(_, thread)| thread.tid == tid);
        Ok(task.map(|(task, _)| Who { pid: program.pid, space: Some(program.space), thread: Some((task, tid)) }))
    }

    /// Goes on to where the program stops first; `step` stops it too, once
    /// that thread has left the range of addresses (an empty one: at its next
    /// instruction).
    pub fn forward(&mut self, program: &Program, stops: Stops, step: Option<(u32, Range<u64>)>) -> Result<Stop> {
        if self.at() == program.end {
            return Ok(Stop::Edge);
        }
        let step = match step {
            Some((tid, range)) => {
                let who =
                    self.thread(program, tid)?.with_context(|| format!("the program has no thread {tid} here"))?;
                Some((who, range))
            }
            None => None,
        };
        let leave = self.points.leave.map(Trap::Execute);
        let passes = passes(stops, if step.is_some() { &leave } else { &[] });
        if passes.len() > 1 {
            // Most of a debugger's steps are over a few instructions.
            let mut left = SHORT;
            let found = self.judged(program, stops, step.clone(), program.end, &Pass::Steps, |_, found| {
                left -= 1;
                !found.is_empty() || left == 0
            })?;
            if !found.is_empty() || self.at() == program.end {
                return Ok(found.into_iter().next().unwrap_or(Stop::Edge));
            }
        }
        // Each pass goes only as far as the one before.
        let from = self.at();
        let mut first = (program.end, Stop::Edge);
        for pass in &passes {
            self.go_to(from)?;
            let found = self.judged(program, stops, step.clone(), first.0, pass, |_, found| !found.is_empty())?;
            if let Some(stop) = found.into_iter().next() {
                first = (self.at(), stop);
            }
        }
        self.go_to(first.0)?;
        Ok(first.1)
    }

    /// Goes back to where the program stopped last.
    pub fn backward(&mut self, program: &Program, stops: Stops) -> Result<Stop> {
        let here = self.at();
        let (mut until, mut stretch) = (here, STRETCH);
        while until != program.begin {
            let from = until.branch.saturating_sub(stretch);
            if from <= program.begin.branch {
                self.go_to(program.begin)?;
            } else {
                self.reach(from)?;
            }
            let from = self.at();
            if let Some(stop) = self.back_to_stop(program, stops, from, until, here)? {
                return Ok(stop);
            }
            until = from;
            stretch = (stretch * 4).min(SPACING);
        }
        self.go_to(program.begin)?;
        Ok(Stop::Edge)
    }

    /// Goes back to the thread's last instruction before this place, or to what
    /// there is to stop at on the way; stays here if the thread has run none.
    pub fn step_back(&mut self, program: &Program, stops: Stops, tid: u32) -> Result<Stop> {
        let here = self.at();
        if here == program.begin {
            return Ok(Stop::Edge);
        }
        let who = self.thread(program, tid)?.with_context(|| format!("the program has no thread {tid} here"))?;
        let Some(last) = self.last(&who, Some(here), program.begin.branch)? else {
            self.go_to(here)?;
            return Ok(Stop::Edge);
        };
        if let Some(stop) = self.back_to_stop(program, stops, last, here, here)? {
            return Ok(stop);
        }
        self.go_to(last)?;
        Ok(Stop::Step)
    }

    /// Goes to the last of what there is to stop at after `from` and up to
    /// `until`, coming back from `here`; none if there is nothing.
    fn back_to_stop(
        &mut self,
        program: &Program,
        stops: Stops,
        from: Moment,
        until: Moment,
        here: Moment,
    ) -> Result<Option<Stop>> {
        let mut last: Option<(Moment, Stop)> = None;
        for pass in &passes(stops, &[]) {
            // Each pass goes only from the last stop on.
            self.go_to(last.as_ref().map_or(from, |(at, _)| *at))?;
            self.judged(program, stops, None, until, pass, |at, found| {
                // What is about to run here is no way back; what brought the
                // guest here is.
                let back = |stop: &&Stop| at != here || matches!(stop, Stop::Write { .. });
                if let Some(stop) = found.iter().rfind(back) {
                    last = Some((at, stop.clone()));
                }
                false
            })?;
        }
        let Some((at, stop)) = last else { return Ok(None) };
        let to = if let Stop::Write { .. } = stop { self.before(at)? } else { at };
        self.go_to(to)?;
        Ok(Some(stop))
    }

    /// Goes on, at most to `until`, and shows `enough` each place it sees with
    /// what there is to stop at. It says where to stop; what there was at the
    /// last place.
    fn judged(
        &mut self,
        program: &Program,
        stops: Stops,
        step: Option<(Who, Range<u64>)>,
        until: Moment,
        pass: &Pass,
        mut enough: impl FnMut(Moment, &[Stop]) -> bool,
    ) -> Result<Vec<Stop>> {
        let (traps, writes) = match pass {
            Pass::Steps => (&[][..], stops.writes),
            Pass::Free { traps, writes } => (&traps[..], &writes[..]),
        };
        let mut bytes = Vec::new();
        for (address, len) in writes {
            let mut now = vec![0u8; *len as usize];
            bytes.push((self.read(program, *address, &mut now)? == now.len()).then_some(now));
        }
        let mut judge = Judge { points: &self.points, program, breaks: stops.breaks, writes, step, bytes };
        let pace = |judge: &Judge, now: &Now| match pass {
            Pass::Steps => Next::Step,
            Pass::Free { .. } => judge.next(now),
        };
        let step = matches!(pace(&judge, &self.running.now()?), Next::Step);
        let mut last = Vec::new();
        let see = &mut |now: &Now| {
            last = judge.stops(now);
            Ok(if enough(Moment::of(now), &last) { Next::Stop } else { pace(&judge, now) })
        };
        let scan = Scan { until: Some(until), every_from: None, traps, step, see };
        self.at = follow(&mut self.running, &self.args, scan)?;
        Ok(last)
    }

    /// The program's threads here, the first it had first.
    pub fn threads(&self, program: &Program) -> Result<Vec<(Task, Thread)>> {
        let now = self.running.now()?;
        let view = now.view().context("the kernel is not there yet")?;
        let programs = view.programs().unwrap_or_default();
        let first = programs.into_iter().find(|task| view.pid(*task) == Some(program.pid));
        let tasks = first.and_then(|task| view.threads(task)).unwrap_or_default();
        Ok(tasks.into_iter().filter_map(|task| Some((task, view.thread(task)?))).collect())
    }

    /// The thread on the CPU, and whether it is in user space.
    pub fn on_cpu(&self) -> Result<Option<(Thread, bool)>> {
        let now = self.running.now()?;
        let thread = now.view().and_then(|view| view.thread(view.current()?));
        Ok(thread.map(|thread| (thread, introspect::in_user(now.regs.rip))))
    }

    /// A thread's registers in user space: if it is in the kernel, those it
    /// entered it with.
    pub fn registers(&self, task: Task) -> Result<Registers> {
        let now = self.running.now()?;
        let view = now.view().context("the kernel is not there yet")?;
        let vcpu = self.running.vcpu();
        let on_cpu = view.current() == Some(task);
        if on_cpu && introspect::in_user(now.regs.rip) {
            let sregs = vcpu.get_sregs().context("KVM_GET_SREGS")?;
            let xsave = vcpu.get_xsave().context("KVM_GET_XSAVE")?;
            let mut regs = *now.regs;
            regs.rflags &= !(exact::TF | exact::RF);
            return Ok(Registers {
                regs,
                orig_rax: u64::MAX,
                fs_base: sregs.fs.base,
                gs_base: sregs.gs.base,
                vector: Some(xsave.region.iter().flat_map(|word| word.to_le_bytes()).collect()),
            });
        }
        let (regs, orig_rax) = view.saved_regs(task).context("a thread without a stack")?;
        let (fs_base, gs_base) = if on_cpu {
            // The kernel leaves FS alone, and swaps GS with its own.
            (vcpu.get_sregs().context("KVM_GET_SREGS")?.fs.base, vmm::kernel_gs_base(vcpu)?)
        } else {
            view.saved_bases(task).context("a thread without its bases")?
        };
        Ok(Registers { regs, orig_rax, fs_base, gs_base, vector: None })
    }

    /// Reads the program's memory; how much of it is there. What is mapped but
    /// was not used yet is what the program would find.
    pub fn read(&mut self, program: &Program, address: u64, buf: &mut [u8]) -> Result<usize> {
        let mut done = 0;
        loop {
            let now = self.running.now()?;
            done += read_virt(now.memory, program.space.cr3, address + done as u64, &mut buf[done..]);
            if done == buf.len() {
                return Ok(done);
            }
            let at = address + done as u64;
            let within = at & 0xfff;
            let len = (0x1000 - within as usize).min(buf.len() - done);
            let part = &mut buf[done..done + len];
            match now.view().and_then(|view| view.absent(program.space, at)) {
                None => return Ok(done),
                Some(Absent::Zeros) => part.fill(0),
                Some(Absent::Page(page)) => {
                    now.memory.read_slice(part, GuestAddress(page + within)).context("reading guest memory")?;
                }
                Some(Absent::File(path, page)) => {
                    let Some(inode) = self.find(&path, true)? else { return Ok(done) };
                    let bytes = self.read_file(&inode, (page << 12) + within, len)?;
                    part[..bytes.len()].copy_from_slice(&bytes);
                    part[bytes.len()..].fill(0);
                }
            }
            done += len;
        }
    }

    /// The program's mappings, as /proc/PID/maps lists them.
    pub fn maps(&self, program: &Program) -> Result<String> {
        let now = self.running.now()?;
        let view = now.view().context("the kernel is not there yet")?;
        let line = |m: &introspect::Mapping| {
            let flag = |bit: u64, name: char| if m.flags & bit != 0 { name } else { '-' };
            let (r, w, x) = (flag(1, 'r'), flag(2, 'w'), flag(4, 'x'));
            let shared = if m.flags & 8 != 0 { 's' } else { 'p' };
            let name = view.name(m).unwrap_or_default();
            format!("{:08x}-{:08x} {r}{w}{x}{shared} {:08x} 00:00 0 {name}\n", m.start, m.end, m.offset)
        };
        Ok(view.mappings(program.space).unwrap_or_default().iter().map(line).collect())
    }

    pub fn auxv(&self, program: &Program) -> Result<Vec<u8>> {
        let now = self.running.now()?;
        now.view().and_then(|view| view.auxv(program.space)).context("a program without an auxiliary vector")
    }

    pub fn executable(&self, program: &Program) -> Result<String> {
        let now = self.running.now()?;
        now.view().and_then(|view| view.executable(program.space)).context("a program without a file")
    }

    /// The file at `path` on the guest's disk (ext4.rs).
    pub fn find(&mut self, path: &str, last: bool) -> Result<Option<Inode>> {
        let Some(disk) = self.running.disk() else { return Ok(None) };
        let read = &mut |at: u64, buf: &mut [u8]| disk.read_at(at, buf);
        Ext4::new(read)?.find(read, path, last)
    }

    /// Reads a file that `find` found.
    pub fn read_file(&mut self, inode: &Inode, offset: u64, len: usize) -> Result<Vec<u8>> {
        let disk = self.running.disk().context("a file without a disk")?;
        let read = &mut |at: u64, buf: &mut [u8]| disk.read_at(at, buf);
        Ext4::new(read)?.read(read, inode, offset, len)
    }

    /// Where the symbolic link that `find` found leads; none if it is none.
    pub fn link_target(&mut self, inode: &Inode) -> Result<Option<String>> {
        let disk = self.running.disk().context("a file without a disk")?;
        let read = &mut |at: u64, buf: &mut [u8]| disk.read_at(at, buf);
        Ext4::new(read)?.target(read, inode)
    }

    /// The branch count and virtual time here.
    pub fn time(&self) -> (u64, u64) {
        (self.at().branch, self.running.vtime())
    }

    /// What the command has printed before this place, since the run's start.
    pub fn printed(&self) -> Vec<u8> {
        let [_, stdout, stderr] = self.running.printed();
        self.printed.0.borrow()[..(stdout + stderr - self.printed_before) as usize].to_vec()
    }
}

/// The programs that are running here.
fn found(now: &Now) -> Vec<Event> {
    let Some(view) = now.view() else { return Vec::new() };
    let program = |task| {
        let what = What::Found(view.executable(view.space(task)?)?);
        Some(Event { at: Moment::of(now), pid: view.pid(task)?, what })
    };
    view.programs().unwrap_or_default().into_iter().filter_map(program).collect()
}

/// Goes through a stretch of the run; where the guest is then.
fn follow(running: &mut Running, args: &RunArgs, mut scan: Scan) -> Result<Option<Moment>> {
    match running.go(args, Some(&mut scan))? {
        Some(_) => Ok(None),
        None => Ok(Some(Moment::of(&running.now()?))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_watch_is_split_into_what_debug_registers_can_cover() {
        assert_eq!(pieces(0x1000, 8), [(0x1000, 8)]);
        assert_eq!(pieces(0x1004, 8), [(0x1004, 4), (0x1008, 4)]);
        assert_eq!(pieces(0x1001, 7), [(0x1001, 1), (0x1002, 2), (0x1004, 4)]);
        assert_eq!(pieces(0x1000, 17), [(0x1000, 8), (0x1008, 8), (0x1010, 1)]);
        for address in 0..16 {
            for len in 1..40 {
                let mut at = address;
                for (start, len) in pieces(address, len) {
                    assert!(start == at && len <= 8 && start % len == 0);
                    at += len;
                }
                assert_eq!(at, address + len);
            }
        }
    }

    #[test]
    fn a_pass_judges_the_writes_it_traps() {
        let breaks: Vec<Break> = (0..3).map(|address| Break { address, conditions: vec![] }).collect();
        let stops = Stops { breaks: &breaks, writes: &[(0x1000, 16)] };
        assert_eq!(passes(Stops::default(), &[]).len(), 0);
        let all = passes(stops, &[Trap::Execute(9)]);
        let traps = |pass: &Pass| match pass {
            Pass::Free { traps, writes } => (traps.len(), writes.clone()),
            Pass::Steps => unreachable!("only a free pass has traps"),
        };
        assert_eq!(all.iter().map(traps).collect::<Vec<_>>(), [(4, vec![]), (2, vec![(0x1000, 8), (0x1008, 8)])]);
    }
}
