//! What happened around a pause: `--explain BRANCH` makes the run that had a
//! pause at that branch count again, single-steps it from a little before the
//! pause until a little after, and notes every access its programs make to
//! memory. What another thread did, while one was held, to memory the held
//! thread was using is how a pause breaks a program.
//!
//! Stepping changes nothing the guest can see (exact.rs), so this is the same
//! run: its trace is the one it had. Memory is told apart by its
//! guest-physical address, so two processes that share some are seen to,
//! wherever each has it mapped.
//!
//! Three things can go wrong between one thread's accesses and another's:
//! - `interleaved`: the held thread used the memory before the pause and
//!   again after it, and what the other did in between fits neither before
//!   both nor after both (it read, another wrote, it wrote: a lost update);
//! - `stale`: the held thread read it before, and the other changed it;
//! - `reordered`: the held thread came to it only after the other had been
//!   there, and one of them wrote.
//!
//! Only programs' own instructions count, not what the kernel reads and
//! writes for them (a file, a socket). Accesses with LOCK or XCHG are marked:
//! mostly they are locks doing their work. A page that one thread gave back
//! and another got makes conflicts too, of the last kind mostly.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::rc::Rc;

use iced_x86::{
    Decoder, DecoderOptions, FastFormatter, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, OpKind, Register,
};
use kvm_bindings::kvm_regs;

use crate::exact::User;
use crate::introspect::{Place, Task, Thread, View};
use crate::report::Json;

/// Stepping starts this many branches before the pause: what the held thread
/// did in them is what it was in the middle of.
const BEFORE: u64 = 4_000;
/// A pause that has not come this many branches after it was due (none was
/// due, or the guest kept interrupts off) is not waited for.
const LATE: u64 = 20_000;
/// The other threads are stepped for at most this many instructions, some 30
/// seconds of host time; then they run freely until the pause is over.
const DURING: u64 = 3_000_000;
/// The held thread is followed for this many of its own instructions after
/// the pause, or this many of everybody's.
const AFTER_OWN: u64 = 20_000;
const AFTER_ALL: u64 = 300_000;
/// How many conflicts are reported, the likeliest first.
const REPORTED: usize = 10;

/// One instruction's access to memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Access {
    va: u64,
    size: u64,
    read: bool,
    write: bool,
}

fn register(reg: Register, regs: &kvm_regs, user: &User) -> Option<u64> {
    Some(match reg.full_register() {
        Register::RAX => regs.rax,
        Register::RBX => regs.rbx,
        Register::RCX => regs.rcx,
        Register::RDX => regs.rdx,
        Register::RSI => regs.rsi,
        Register::RDI => regs.rdi,
        Register::RSP => regs.rsp,
        Register::RBP => regs.rbp,
        Register::R8 => regs.r8,
        Register::R9 => regs.r9,
        Register::R10 => regs.r10,
        Register::R11 => regs.r11,
        Register::R12 => regs.r12,
        Register::R13 => regs.r13,
        Register::R14 => regs.r14,
        Register::R15 => regs.r15,
        Register::ES | Register::CS | Register::SS | Register::DS => 0,
        Register::FS => user.fs_base,
        Register::GS => user.gs_base,
        // A vector of indexes (a gather): not followed.
        _ => return None,
    })
}

/// The accesses `instruction` is about to make. A repeated string instruction
/// is stepped, and so seen, once for each element.
fn accesses(info: &mut InstructionInfoFactory, i: &Instruction, regs: &kvm_regs, user: &User) -> Vec<Access> {
    let used = info.info(i).used_memory().iter();
    used.filter_map(|m| {
        let (read, write) = match m.access() {
            OpAccess::Read | OpAccess::CondRead => (true, false),
            OpAccess::Write | OpAccess::CondWrite => (false, true),
            OpAccess::ReadWrite | OpAccess::ReadCondWrite => (true, true),
            OpAccess::None | OpAccess::NoMemAccess => return None,
        };
        let va = m.virtual_address(0, |reg, _, _| register(reg, regs, user))?;
        Some(Access { va, size: m.memory_size().size() as u64, read, write })
    })
    .collect()
}

/// Whether the instruction's access to memory is one no other can come into:
/// how locks are made.
fn atomic(i: &Instruction) -> bool {
    i.has_lock_prefix() || (i.mnemonic() == Mnemonic::Xchg && (0..2).any(|n| i.op_kind(n) == OpKind::Memory))
}

/// Eight bytes of guest-physical memory: what accesses are kept by.
type Word = u64;

/// The file that code comes from, and its offset there.
type Source = Option<(Rc<str>, u64)>;

/// A thread's access to a word.
#[derive(Clone, Debug)]
struct Touch {
    /// Which of its bytes, a bit each.
    bytes: u8,
    read: bool,
    write: bool,
    atomic: bool,
    va: u64,
    /// When, in instructions stepped.
    step: u64,
    instruction: Instruction,
    file: Source,
}

impl Touch {
    /// `fields` and what it did, and where in the program.
    fn to_json(&self, mut fields: Vec<(&'static str, Json)>) -> Json {
        let mut text = String::new();
        let mut formatter = FastFormatter::new();
        formatter.options_mut().set_use_hex_prefix(true);
        formatter.format(&self.instruction, &mut text);
        let access = match (self.read, self.write) {
            (true, true) => "read and write",
            (false, _) => "write",
            (true, false) => "read",
        };
        let file = self.file.as_ref().map(|(path, offset)| (path.to_string(), *offset));
        fields.extend([
            ("access", Json::str(access)),
            ("instruction", Json::str(text)),
            ("at", Place { address: self.instruction.ip(), file }.to_json()),
        ]);
        Json::Obj(fields)
    }
}

/// One thread's accesses, by word: for each byte its last one, or its first.
type Touched = HashMap<Word, Vec<Touch>>;

fn keep_last(touched: &mut Touched, word: Word, touch: Touch) {
    let kept = touched.entry(word).or_default();
    kept.retain(|t| t.bytes & !touch.bytes != 0);
    kept.push(touch);
}

fn keep_first(touched: &mut Touched, word: Word, touch: Touch) {
    let kept = touched.entry(word).or_default();
    if touch.bytes & !kept.iter().fold(0, |bytes, t| bytes | t.bytes) != 0 {
        kept.push(touch);
    }
}

/// What the other threads did to a word while one was held: the first read
/// and the first write of each byte, and how many of each there were.
#[derive(Default)]
struct Others {
    reads: Firsts,
    writes: Firsts,
}

#[derive(Default)]
struct Firsts {
    touches: Vec<(Task, Touch)>,
    times: u64,
}

impl Firsts {
    fn note(&mut self, task: Task, touch: &Touch) {
        self.times += 1;
        if touch.bytes & !self.touches.iter().fold(0, |bytes, (_, t)| bytes | t.bytes) != 0 {
            self.touches.push((task, touch.clone()));
        }
    }

    fn of(&self, byte: u8) -> Option<&(Task, Touch)> {
        self.touches.iter().find(|(_, t)| t.bytes & byte != 0)
    }
}

/// What was seen around a pause.
#[derive(Default)]
struct Seen {
    /// The held thread's last accesses before the pause.
    before: Touched,
    others: HashMap<Word, Others>,
    /// The held thread's first accesses after the pause.
    after: Touched,
    /// When it was held, and when it went on, in instructions stepped.
    held_at: u64,
    over_at: u64,
    /// Every instruction of the other threads was seen.
    complete: bool,
}

/// How far it has come.
enum Phase {
    /// The pause is still to come: each thread's last accesses.
    Before(HashMap<Task, Touched>),
    /// The thread is held; the instructions the others have been stepped for.
    During { held: Task, seen: Seen, steps: u64 },
    /// It goes on: the instructions stepped, its own and everybody's.
    After { held: Task, seen: Seen, own: u64, all: u64 },
    /// What came of it.
    Done(Vec<(&'static str, Json)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Kind {
    Interleaved,
    Stale,
    Reordered,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Interleaved => "interleaved",
            Kind::Stale => "stale",
            Kind::Reordered => "reordered",
        }
    }
}

/// What the held thread's accesses to a byte before and after the pause and
/// the others' in between, reads and writes, come to: the kind of conflict,
/// and whether it is with their write (else with their read).
fn judge(before: Option<&Touch>, after: Option<&Touch>, read: bool, written: bool) -> Option<(Kind, bool)> {
    match (before, after) {
        // It takes what they left for what it saw or left itself, or
        // overwrites what it has not seen.
        (Some(b), Some(a)) if written && (a.read || b.read) => Some((Kind::Interleaved, true)),
        // They saw what it was not done with.
        (Some(b), Some(a)) if read && b.write && a.write => Some((Kind::Interleaved, false)),
        (Some(b), None) if written && b.read => Some((Kind::Stale, true)),
        (None, Some(_)) if written => Some((Kind::Reordered, true)),
        (None, Some(a)) if read && a.write => Some((Kind::Reordered, false)),
        _ => None,
    }
}

/// How the other threads' use of a word met the held thread's.
struct Conflict<'a> {
    word: Word,
    kind: Kind,
    before: Option<&'a Touch>,
    after: Option<&'a Touch>,
    by: Task,
    during: &'a Touch,
    /// How many such accesses the others made to the word.
    times: u64,
    /// How close around the pause the held thread's accesses are, in
    /// instructions stepped.
    near: u64,
}

impl<'a> Conflict<'a> {
    /// The likeliest conflict over a byte of `word`, if there is one.
    fn over(word: Word, others: &'a Others, seen: &'a Seen) -> Option<Self> {
        let over_byte = |n: u32| {
            let byte = 1u8 << n;
            let find = |touched: &'a Touched| touched.get(&word)?.iter().find(|t| t.bytes & byte != 0);
            let (before, after) = (find(&seen.before), find(&seen.after));
            let (read, written) = (others.reads.of(byte), others.writes.of(byte));
            let (kind, by_write) = judge(before, after, read.is_some(), written.is_some())?;
            let ((by, during), times) =
                if by_write { (written?, others.writes.times) } else { (read?, others.reads.times) };
            let near = before.map_or(0, |t| seen.held_at - t.step) + after.map_or(0, |t| t.step - seen.over_at);
            Some(Conflict { word, kind, before, after, by: *by, during, times, near })
        };
        (0..8).filter_map(over_byte).min_by_key(Conflict::order)
    }

    fn atomic(&self) -> bool {
        self.during.atomic || self.before.into_iter().chain(self.after).any(|t| t.atomic)
    }

    /// The likeliest to matter comes first: plain accesses before atomic
    /// ones, then by kind, then the closest around the pause.
    fn order(&self) -> (bool, Kind, u64, Word) {
        (self.atomic(), self.kind, self.near, self.word)
    }

    /// The same instructions make the same conflict, whatever the memory.
    fn code(&self) -> (Kind, Option<u64>, u64, Option<u64>) {
        let ip = |t: &Touch| t.instruction.ip();
        (self.kind, self.before.map(ip), ip(self.during), self.after.map(ip))
    }

    fn to_json(&self, threads: &HashMap<Task, Thread>, view: Option<&View<'_>>) -> Json {
        let address = self.before.or(self.after).expect("a conflict is over memory the held thread used").va;
        let memory = view.map_or(Place { address, file: None }, |view| view.place(address));
        let mut by = threads.get(&self.by).map(Thread::fields).unwrap_or_default();
        by.push(("times", Json::Num(self.times)));
        let own = |touch: Option<&Touch>| Json::opt(touch, |t| t.to_json(Vec::new()));
        Json::Obj(vec![
            ("kind", Json::str(self.kind.name())),
            ("atomic", Json::Bool(self.atomic())),
            ("memory", memory.to_json()),
            ("before", own(self.before)),
            ("during", self.during.to_json(by)),
            ("after", own(self.after)),
        ])
    }
}

/// Every conflict, the likeliest first.
fn conflicts(seen: &Seen) -> Vec<Conflict<'_>> {
    let mut found: Vec<Conflict> =
        seen.others.iter().filter_map(|(word, others)| Conflict::over(*word, others, seen)).collect();
    found.sort_by_key(Conflict::order);
    let mut codes = std::collections::HashSet::new();
    found.retain(|c| codes.insert(c.code()));
    found
}

pub struct Explain {
    /// The pause's branch count.
    at: u64,
    phase: Phase,
    /// Instructions stepped so far.
    steps: u64,
    info: InstructionInfoFactory,
    /// By address space and page.
    code: HashMap<(u64, u64), Source>,
    /// The threads that ran while one was held.
    threads: HashMap<Task, Thread>,
}

impl Explain {
    pub fn new(at: u64) -> Self {
        Explain {
            at,
            phase: Phase::Before(HashMap::new()),
            steps: 0,
            info: InstructionInfoFactory::new(),
            code: HashMap::new(),
            threads: HashMap::new(),
        }
    }

    /// The branch count from which the guest must be stepped, if it must.
    pub fn steps_from(&self) -> Option<u64> {
        match self.phase {
            Phase::Before(_) => Some(self.at.saturating_sub(BEFORE)),
            Phase::During { steps, .. } => (steps < DURING).then_some(0),
            Phase::After { .. } => Some(0),
            Phase::Done(_) => None,
        }
    }

    /// The pause that came at branch count `at` holds `task`, or nobody.
    pub fn held(&mut self, at: u64, task: Option<Task>) {
        if at != self.at {
            return;
        }
        if let Phase::Before(threads) = &mut self.phase {
            self.phase = match task {
                Some(held) => {
                    let before = threads.remove(&held).unwrap_or_default();
                    let seen = Seen { before, held_at: self.steps, ..Seen::default() };
                    Phase::During { held, seen, steps: 0 }
                }
                None => nobody_held(),
            };
        }
    }

    /// A pause that held `task` is over.
    pub fn over(&mut self, task: Task) {
        if let Phase::During { held, seen, steps } = &mut self.phase
            && *held == task
        {
            let seen = Seen { over_at: self.steps, complete: *steps < DURING, ..std::mem::take(seen) };
            self.phase = Phase::After { held: task, seen, own: 0, all: 0 };
        }
    }

    /// An instruction is about to be stepped, a program's or the kernel's, at
    /// branch count `branches`.
    pub fn step(&mut self, branches: u64) {
        self.steps += 1;
        match &mut self.phase {
            Phase::Before(_) if branches > self.at + LATE => self.phase = nobody_held(),
            Phase::During { steps, .. } => *steps += 1,
            Phase::After { seen, all, .. } => {
                *all += 1;
                if *all == AFTER_ALL {
                    let seen = std::mem::take(seen);
                    // Whoever runs now need not have the held thread's memory.
                    self.conclude(&seen, None);
                }
            }
            Phase::Before(_) | Phase::Done(_) => {}
        }
    }

    /// The step is a program's instruction.
    pub fn observe(&mut self, view: &View<'_>, regs: &kvm_regs, user: &User) {
        let Some(task) = view.current() else { return };
        let wanted = match &self.phase {
            Phase::Before(_) | Phase::During { .. } => true,
            Phase::After { held, .. } => *held == task,
            Phase::Done(_) => false,
        };
        if !wanted {
            return;
        }
        let touches = self.touches(view, regs, user);
        match &mut self.phase {
            Phase::Before(threads) => {
                let touched = threads.entry(task).or_default();
                for (word, touch) in touches {
                    keep_last(touched, word, touch);
                }
            }
            Phase::During { seen, .. } => {
                for (word, touch) in touches {
                    let others = seen.others.entry(word).or_default();
                    if touch.read {
                        others.reads.note(task, &touch);
                    }
                    if touch.write {
                        others.writes.note(task, &touch);
                    }
                }
                if let Entry::Vacant(entry) = self.threads.entry(task)
                    && let Some(thread) = view.thread(task)
                {
                    entry.insert(thread);
                }
            }
            Phase::After { seen, own, .. } => {
                for (word, touch) in touches {
                    keep_first(&mut seen.after, word, touch);
                }
                *own += 1;
                if *own == AFTER_OWN {
                    let seen = std::mem::take(seen);
                    self.conclude(&seen, Some(view));
                }
            }
            Phase::Done(_) => unreachable!("nothing is wanted any more"),
        }
    }

    /// The accesses the instruction at RIP is about to make, by word; none if
    /// one of them faults, since then the instruction does not run yet.
    fn touches(&mut self, view: &View<'_>, regs: &kvm_regs, user: &User) -> Vec<(Word, Touch)> {
        let mut bytes = [0u8; 15];
        let n = view.read(regs.rip, &mut bytes);
        let instruction = Decoder::with_ip(64, &bytes[..n], regs.rip, DecoderOptions::NONE).decode();
        let accesses = accesses(&mut self.info, &instruction, regs, user);
        if accesses.is_empty() {
            return Vec::new();
        }
        let page = self
            .code
            .entry((user.cr3, regs.rip >> 12))
            .or_insert_with(|| view.place(regs.rip & !0xfff).file.map(|(path, offset)| (path.into(), offset)));
        let file = page.as_ref().map(|(path, offset)| (Rc::clone(path), offset + (regs.rip & 0xfff)));
        let mut touches = Vec::new();
        for a in accesses {
            let end = a.va.saturating_add(a.size);
            let mut va = a.va;
            while va < end {
                // Up to the end of the word, which no page boundary cuts.
                let next = end.min((va | 7) + 1);
                let Some(pa) = view.reach(va, a.write) else { return Vec::new() };
                let touch = Touch {
                    bytes: (va..next).fold(0, |bytes, at| bytes | 1 << (at & 7)),
                    read: a.read,
                    write: a.write,
                    atomic: atomic(&instruction),
                    va,
                    step: self.steps,
                    instruction,
                    file: file.clone(),
                };
                touches.push((pa >> 3, touch));
                va = next;
            }
        }
        touches
    }

    /// Everything has been seen. `view`: as the held thread runs, if it does.
    fn conclude(&mut self, seen: &Seen, view: Option<&View<'_>>) {
        let found = conflicts(seen);
        self.phase = Phase::Done(vec![
            ("held", Json::Bool(true)),
            ("complete", Json::Bool(seen.complete)),
            ("found", Json::Num(found.len() as u64)),
            ("conflicts", Json::Arr(found.iter().take(REPORTED).map(|c| c.to_json(&self.threads, view)).collect())),
        ]);
    }

    /// What it found, for the run's result.
    pub fn report(mut self) -> Json {
        // The run may have ended in the middle.
        match &mut self.phase {
            Phase::Before(_) => self.phase = nobody_held(),
            Phase::During { seen, .. } | Phase::After { seen, .. } => {
                let seen = std::mem::take(seen);
                self.conclude(&seen, None);
            }
            Phase::Done(_) => {}
        }
        let Phase::Done(found) = self.phase else { unreachable!("it was just concluded") };
        let mut fields = vec![("branch", Json::Num(self.at)), ("steps", Json::Num(self.steps))];
        fields.extend(found);
        Json::Obj(fields)
    }
}

/// No pause came at the branch count, or it found no thread to hold.
fn nobody_held() -> Phase {
    Phase::Done(vec![("held", Json::Bool(false))])
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: User = User { cr3: 0, fs_base: 0x7000, gs_base: 0 };

    fn decode(bytes: &[u8]) -> Instruction {
        Decoder::with_ip(64, bytes, 0x40_0000, DecoderOptions::NONE).decode()
    }

    fn accesses_of(bytes: &[u8], regs: &kvm_regs) -> Vec<(u64, u64, bool, bool)> {
        let found = accesses(&mut InstructionInfoFactory::new(), &decode(bytes), regs, &USER);
        found.iter().map(|a| (a.va, a.size, a.read, a.write)).collect()
    }

    #[test]
    fn it_knows_what_an_instruction_touches() {
        let regs = kvm_regs { rax: 0x1000, rcx: 2, rsi: 0x2000, rdi: 0x3000, rsp: 0x8000, ..Default::default() };
        assert_eq!(accesses_of(&[0x48, 0x8b, 0x18], &regs), [(0x1000, 8, true, false)]); // mov (%rax),%rbx
        assert_eq!(accesses_of(&[0x89, 0x5c, 0x88, 0x04], &regs), [(0x100c, 4, false, true)]); // mov %ebx,4(%rax,%rcx,4)
        assert_eq!(accesses_of(&[0xff, 0x00], &regs), [(0x1000, 4, true, true)]); // incl (%rax)
        assert_eq!(accesses_of(&[0x64, 0x48, 0x8b, 0x1c, 0x25, 0x10, 0, 0, 0], &regs), [(0x7010, 8, true, false)]); // mov %fs:0x10,%rbx
        assert_eq!(accesses_of(&[0x8b, 0x05, 0x0a, 0, 0, 0], &regs), [(0x40_0010, 4, true, false)]); // mov 10(%rip),%eax
        assert_eq!(accesses_of(&[0x55], &regs), [(0x7ff8, 8, false, true)]); // push %rbp
        assert_eq!(accesses_of(&[0x48, 0x8d, 0x18], &regs), []); // lea (%rax),%rbx
        assert_eq!(accesses_of(&[], &regs), []); // unmapped
        let mut movs = accesses_of(&[0xa4], &regs); // movsb
        movs.sort_unstable();
        assert_eq!(movs, [(0x2000, 1, true, false), (0x3000, 1, false, true)]);
    }

    #[test]
    fn it_knows_an_atomic_access() {
        assert!(atomic(&decode(&[0xf0, 0xff, 0x00]))); // lock incl (%rax)
        assert!(atomic(&decode(&[0x87, 0x18]))); // xchg %ebx,(%rax)
        assert!(!atomic(&decode(&[0x87, 0xd8]))); // xchg %ebx,%eax
        assert!(!atomic(&decode(&[0xff, 0x00]))); // incl (%rax)
    }

    fn touch(bytes: u8, read: bool, write: bool, step: u64) -> Touch {
        let instruction = decode(&[0x90]);
        Touch { bytes, read, write, atomic: false, va: 0, step, instruction, file: None }
    }

    #[test]
    fn it_tells_the_kinds_of_conflict_apart() {
        let (r, w, rw) = (touch(1, true, false, 0), touch(1, false, true, 0), touch(1, true, true, 0));
        let (read, written) = ((true, false), (false, true));
        let j = |b: Option<&Touch>, a: Option<&Touch>, (read, written)| judge(b, a, read, written);
        // A lost update, a value that changed under it, one it lost.
        for (b, a) in [(&r, &w), (&r, &r), (&w, &r), (&rw, &w), (&w, &rw)] {
            assert_eq!(j(Some(b), Some(a), written), Some((Kind::Interleaved, true)));
        }
        assert_eq!(j(Some(&w), Some(&w), read), Some((Kind::Interleaved, false)));
        // As if the other had come after both, or before both.
        for (b, a, other) in [(&w, &w, written), (&r, &w, read), (&w, &r, read), (&r, &r, read)] {
            assert_eq!(j(Some(b), Some(a), other), None);
        }
        assert_eq!(j(Some(&r), None, written), Some((Kind::Stale, true)));
        assert_eq!(j(Some(&w), None, written), None);
        assert_eq!(j(None, Some(&r), written), Some((Kind::Reordered, true)));
        assert_eq!(j(None, Some(&w), read), Some((Kind::Reordered, false)));
        assert_eq!(j(None, Some(&r), read), None);
        assert_eq!(j(None, None, written), None);
    }

    #[test]
    fn each_byte_keeps_its_own_last_and_first_access() {
        let mut last = Touched::new();
        keep_last(&mut last, 1, touch(0x0f, true, false, 1));
        keep_last(&mut last, 1, touch(0xf0, true, false, 2));
        keep_last(&mut last, 1, touch(0x0f, false, true, 3));
        assert_eq!(last[&1].iter().map(|t| t.step).collect::<Vec<_>>(), [2, 3]);
        let mut first = Touched::new();
        keep_first(&mut first, 1, touch(0x0f, true, false, 1));
        keep_first(&mut first, 1, touch(0x03, false, true, 2));
        keep_first(&mut first, 1, touch(0xff, false, true, 3));
        assert_eq!(first[&1].iter().map(|t| t.step).collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn neighbours_in_a_word_do_not_conflict_and_the_closest_conflict_comes_first() {
        let mut seen = Seen { held_at: 100, over_at: 200, ..Seen::default() };
        let mut around = |word: Word, own: u8, other: u8, step: u64| {
            keep_last(&mut seen.before, word, touch(own, true, false, step));
            keep_first(&mut seen.after, word, touch(own, false, true, 300 - step));
            seen.others.entry(word).or_default().writes.note(Task::default(), &touch(other, false, true, 150));
        };
        around(1, 0x0f, 0xf0, 99);
        around(2, 0x0f, 0x3c, 50);
        around(3, 0xff, 0x01, 90);
        let found: Vec<_> = seen.others.iter().filter_map(|(w, o)| Conflict::over(*w, o, &seen)).collect();
        assert_eq!(found.len(), 2);
        // One instruction pair makes one conflict: the closest of them.
        let found = conflicts(&seen);
        assert_eq!(found.iter().map(|c| (c.word, c.near)).collect::<Vec<_>>(), [(3, 20)]);
    }
}
