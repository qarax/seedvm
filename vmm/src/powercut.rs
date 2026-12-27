//! `seedvm powercut`: what a power cut leaves of a program's files, and
//! whether a check finds it whole.
//!
//! One run of the program logs everything done to the disk (disklog.rs). A cut
//! is then a point in that log and a choice of which blocks, of those written
//! since the last flush, the disk had not got to: from the log alone comes the
//! disk it leaves, so the program runs once however many cuts there are. For
//! each, the guest boots from that disk and runs the check, which reads on its
//! standard input what the program had printed by the cut: what it had
//! promised.
//!
//! When a cut fails the check, many of the blocks it lost do not matter.
//! Losing ever fewer (delta debugging) finds a few without which it passes.

use std::collections::{BTreeSet, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::block::{BaseImage, Disk};
use crate::disklog::{Event, Reader};
use crate::explore::parse_seeds;
use crate::report::Json;
use crate::rng::Rng;
use crate::runs::{Job, Options, Outcome, Runs, VERDICTS, status_text};

/// A power cut (`run --after-cut`), as a small JSON file says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    /// The disk log of the run it ends; in the file, relative to the file.
    log: PathBuf,
    /// How many of the log's records had happened.
    at: u64,
    /// The numbers, from 0, of the records whose writes were lost.
    lost: BTreeSet<u64>,
}

/// What is left after a cut, besides the disk.
pub struct Left {
    /// What the program had printed.
    pub output: Vec<u8>,
    /// The time, in seconds since 1970.
    pub epoch: u64,
}

impl Cut {
    pub fn load(path: &Path) -> Result<Cut> {
        let read = || -> Result<Cut> {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
            let log = v["log"].as_str().context("no \"log\"")?;
            let lost = v["lost"].as_array().context("no \"lost\"")?;
            Ok(Cut {
                log: path.parent().unwrap_or(Path::new("")).join(log),
                at: v["at"].as_u64().context("no \"at\"")?,
                lost: lost.iter().map(|n| n.as_u64().context("a lost record is a number")).collect::<Result<_>>()?,
            })
        };
        read().with_context(|| format!("reading the power cut {}", path.display()))
    }

    pub fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("log", Json::str(self.log.display().to_string())),
            ("at", Json::Num(self.at)),
            ("lost", Json::Arr(self.lost.iter().map(|&n| Json::Num(n)).collect())),
        ])
    }

    /// Makes `disk`, on which nothing has been written, what the cut leaves.
    pub fn leave(&self, disk: &mut Disk, image: &BaseImage) -> Result<Left> {
        let log = Reader::open(&self.log)?;
        if log.header.image != *image {
            bail!("the disk log {} is of another disk image", self.log.display());
        }
        let epoch = log.header.epoch;
        let (mut output, mut vtime) = (Vec::new(), 0);
        let (mut records, mut lost) = (0, 0);
        for record in log.take(self.at as usize) {
            let record = record?;
            vtime = record.vtime;
            match record.event {
                Event::Write { .. } if self.lost.contains(&records) => lost += 1,
                Event::Write { index, block, .. } => disk.leave(index, block)?,
                Event::Flush if lost > 0 => {
                    bail!("the cut loses what record {records} of {} flushed", self.log.display())
                }
                Event::Flush => {}
                Event::Output(bytes) => output.extend_from_slice(&bytes),
            }
            records += 1;
        }
        if records != self.at || lost != self.lost.len() {
            bail!(
                "the cut is at record {} and loses {}, but {} has {records} records there, {lost} of them lost writes",
                self.at,
                self.lost.len(),
                self.log.display()
            );
        }
        Ok(Left { output, epoch: epoch + vtime.div_ceil(1_000_000_000) })
    }
}

/// A block written, without what was in it.
struct Written {
    record: u64,
    branch: u64,
    vtime: u64,
    index: u64,
    file: Option<(String, u64)>,
}

impl Written {
    fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("record", Json::Num(self.record)),
            ("branch", Json::Num(self.branch)),
            ("vtime_ns", Json::Num(self.vtime)),
            ("block", Json::Num(self.index)),
            ("file", Json::opt(self.file.as_ref(), |(path, _)| Json::str(path.as_str()))),
            ("offset", Json::opt(self.file.as_ref(), |(_, offset)| Json::Num(*offset))),
        ])
    }
}

/// A moment the power can go: just after a record.
struct Moment {
    /// The records up to here.
    at: u64,
    branch: u64,
    vtime: u64,
    /// How much the program had printed.
    printed: u64,
    /// The writes since the last flush (of `History::writes`).
    unflushed: Range<usize>,
}

/// What a disk log says happened when.
#[derive(Default)]
struct History {
    writes: Vec<Written>,
    flushes: u64,
    /// After every record the guest caused.
    moments: Vec<Moment>,
    /// Which of them come just after the program printed something: only then
    /// does it promise more than it did before.
    printed: Vec<usize>,
    /// Which come just before a flush, when the most can be lost.
    flushing: Vec<usize>,
}

impl History {
    fn read(log: impl Iterator<Item = Result<crate::disklog::Record>>) -> Result<Self> {
        let mut h = History::default();
        let (mut flushed, mut printed) = (0, 0);
        for (record, r) in (0..).zip(log) {
            let r = r?;
            match r.event {
                Event::Write { index, file, .. } => {
                    h.writes.push(Written { record, branch: r.branch, vtime: r.vtime, index, file });
                }
                Event::Flush => {
                    if flushed < h.writes.len() && !h.moments.is_empty() {
                        h.flushing.push(h.moments.len() - 1);
                    }
                    flushed = h.writes.len();
                    h.flushes += 1;
                }
                Event::Output(bytes) => {
                    printed += bytes.len() as u64;
                    h.printed.push(h.moments.len());
                }
            }
            // What an earlier run left is logged at branch 0.
            if r.branch > 0 {
                let unflushed = flushed..h.writes.len();
                h.moments.push(Moment { at: record + 1, branch: r.branch, vtime: r.vtime, printed, unflushed });
            }
        }
        Ok(h)
    }

    /// The cut of `seed`: its moment, and the writes it loses. A third of the
    /// cuts come just after the program prints, a third just before a flush,
    /// and the rest anywhere; a cut loses few of the unflushed writes or keeps
    /// few, from every one down to one in 64, so that both a write that needed
    /// a flush and two that needed one between them come out.
    fn cut(&self, seed: u64) -> (usize, Vec<usize>) {
        let mut rng = Rng::new(seed);
        let mut pick = |n: usize| (rng.next_u64() % n as u64) as usize;
        let anywhere: Vec<usize> = (0..self.moments.len()).collect();
        let kinds: Vec<&Vec<usize>> =
            [&self.printed, &self.flushing, &anywhere].into_iter().filter(|kind| !kind.is_empty()).collect();
        let kind = kinds[pick(kinds.len())];
        let moment = kind[pick(kind.len())];
        let (few_lost, one_in) = (pick(2) == 0, 1 << pick(7));
        let lost: HashSet<usize> =
            self.moments[moment].unflushed.clone().filter(|_| (pick(one_in) == 0) == few_lost).collect();
        (moment, self.matter(moment, &lost))
    }

    /// Those of `lost` that make a difference at `moment`: a block lost and
    /// then written again, and not lost, is there.
    fn matter(&self, moment: usize, lost: &HashSet<usize>) -> Vec<usize> {
        let mut there = HashSet::new();
        let mut matter: Vec<usize> = Vec::new();
        for i in self.moments[moment].unflushed.clone().rev() {
            if !lost.contains(&i) {
                there.insert(self.writes[i].index);
            } else if !there.contains(&self.writes[i].index) {
                matter.push(i);
            }
        }
        matter.reverse();
        matter
    }
}

/// The search for a small loss that fails the check as a larger one did
/// (ddmin): it is cut into pieces, and each piece alone and the rest without
/// each is tried; when none fails, the pieces get smaller. First it is one
/// piece, and the rest without it no loss at all.
struct Shrink {
    /// The smallest loss so far that fails.
    lost: Vec<usize>,
    pieces: usize,
}

impl Shrink {
    /// What to try next, in order; nothing at the end.
    fn next(&self) -> Vec<Vec<usize>> {
        let (n, pieces) = (self.lost.len(), self.pieces);
        if pieces > n {
            return Vec::new();
        }
        let piece = |i: usize| i * n / pieces..(i + 1) * n / pieces;
        // One piece alone is the whole; of two, each is the rest of the other.
        let alone = (0..pieces).filter(|_| pieces > 1).map(|i| self.lost[piece(i)].to_vec());
        let rests = (0..pieces).filter(|_| pieces != 2).map(|i| {
            let Range { start, end } = piece(i);
            [&self.lost[..start], &self.lost[end..]].concat()
        });
        alone.chain(rests).collect()
    }

    /// Goes on from the first of `next` that failed, if one did.
    fn narrow(&mut self, failed: Option<(usize, Vec<usize>)>) {
        match failed {
            Some((i, lost)) => {
                self.pieces = if i < self.pieces { 2 } else { self.pieces - 1 };
                self.lost = lost;
            }
            None if self.pieces < self.lost.len() => self.pieces = (self.pieces * 2).min(self.lost.len()),
            None => self.pieces = self.lost.len() + 1,
        }
    }
}

/// How many checks the search may take: a failure that needs hundreds of
/// blocks lost would take thousands.
const MOST_TRIES: usize = 256;

/// How long a check may take without --check-time, in virtual time.
const CHECK_TIME: &str = "60s";

/// The run options that are the program's, and not the checks'.
const NOT_FOR_CHECKS: [&str; 7] =
    ["--stalls", "--pauses", "--partitions", "--faults-until", "--explain", "--max-virtual-time", "--after-cut"];

/// The program's run and its log, and the check of the disk it leaves.
const WORKLOAD: &str = "workload";
const DISK_LOG: &str = "disk-log";
const WHOLE: &str = "whole";

/// The checks of the cuts in one run of the program.
struct Checks<'a> {
    history: History,
    runs: Runs<'a>,
    options: Options,
    time: String,
}

/// What the search found.
struct Smallest {
    lost: Vec<usize>,
    /// The check that fails with it.
    name: String,
    /// Whether the search came to its end.
    complete: bool,
}

impl Checks<'_> {
    fn cut_file(&self, name: &str) -> PathBuf {
        self.options.out.join(format!("{name}.json"))
    }

    /// The options of the check named `name`.
    fn own(&self, name: &str) -> Vec<String> {
        let cut = self.cut_file(name).display().to_string();
        vec!["--after-cut".to_string(), cut, "--max-virtual-time".to_string(), self.time.clone()]
    }

    /// Writes the cut named `name`; the run that checks what it leaves.
    fn job(&self, name: &str, moment: usize, lost: &[usize]) -> Result<Job> {
        let cut = Cut {
            log: Path::new(WORKLOAD).join(DISK_LOG),
            at: self.history.moments[moment].at,
            lost: lost.iter().map(|&i| self.history.writes[i].record).collect(),
        };
        let path = self.cut_file(name);
        std::fs::write(&path, cut.to_json().to_json() + "\n").with_context(|| format!("writing {}", path.display()))?;
        Ok(Job { name: name.to_string(), args: self.options.run_args(&self.own(name)) })
    }

    /// The check named `name`, of a cut at `moment`, for the document.
    fn describe(&self, name: &str, moment: usize, outcome: &Outcome) -> Vec<(&'static str, Json)> {
        let m = &self.history.moments[moment];
        let when = vec![
            ("branch", Json::Num(m.branch)),
            ("vtime_ns", Json::Num(m.vtime)),
            ("printed", Json::Num(m.printed)),
            ("unflushed", Json::Num(m.unflushed.len() as u64)),
        ];
        let again = vec![
            ("cut", Json::str(self.cut_file(name).display().to_string())),
            ("reproduce", Json::str(self.options.reproduce(&self.own(name)))),
        ];
        [when, outcome.ended(), self.runs.files(name), again].concat()
    }

    /// Loses less and less at `moment` than the check named `name` did with
    /// `lost`, for as long as it ends as that: as `failed`.
    fn shrink(&self, name: String, moment: usize, lost: Vec<usize>, failed: &Outcome) -> Result<Smallest> {
        let mut smallest = Smallest { lost: Vec::new(), name, complete: true };
        let mut search = Shrink { lost, pieces: 1 };
        let at_once = self.runs.cpus().len();
        let mut tries = 0;
        'search: loop {
            let next = search.next();
            if next.is_empty() {
                break;
            }
            let mut failing = None;
            for (batch, losses) in next.chunks(at_once).enumerate() {
                if tries >= MOST_TRIES {
                    smallest.complete = false;
                    break 'search;
                }
                let names: Vec<String> = (1..=losses.len()).map(|i| format!("smaller-{}", tries + i)).collect();
                tries += losses.len();
                let jobs = names.iter().zip(losses).map(|(name, lost)| self.job(name, moment, lost));
                let outcomes = self.runs.make(&jobs.collect::<Result<Vec<_>>>()?)?;
                if let Some(i) = outcomes.iter().position(|o| failed.same_end(o)) {
                    smallest.name.clone_from(&names[i]);
                    failing = Some((batch * at_once + i, losses[i].clone()));
                    break;
                }
            }
            search.narrow(failing);
        }
        smallest.lost = search.lost;
        Ok(smallest)
    }
}

/// `seedvm powercut`: `program` is how seedvm was invoked, `args` what
/// follows "powercut".
pub fn powercut(program: String, args: Vec<String>) -> Result<ExitCode> {
    let (mut seeds, mut script, mut time) = (None, None, CHECK_TIME.to_string());
    let options = Options::parse(program, "powercut", args, |flag, value| {
        match flag {
            "--cut-seeds" => seeds = Some(parse_seeds(flag, value)?),
            "--check" => script = Some(value.to_string()),
            "--check-time" => {
                crate::parse_duration(flag, value)?;
                time = value.to_string();
            }
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let seeds = seeds.context("--cut-seeds SEEDS is required: a power cut for each")?;
    let script = script.context("--check SCRIPT is required: what sh runs after each power cut")?;
    if options.snapshot.is_some() {
        bail!("--snapshot: the log of the disk starts with a run, so powercut needs one from its boot");
    }

    let runs = Runs::prepare(&options, &[], usize::MAX)?;
    let log = runs.file(WORKLOAD, DISK_LOG);
    let args = options.run_args(&["--disk-log".to_string(), log.display().to_string()]);
    let outcomes = runs.make(&[Job { name: WORKLOAD.into(), args }])?;
    let [workload] = outcomes.try_into().unwrap_or_else(|_| unreachable!("one run"));
    let history = History::read(Reader::open(&log)?)?;
    if history.moments.is_empty() {
        bail!("the run wrote nothing to its disk and printed nothing: there is nothing to cut short");
    }

    // First of all the disk as the run left it, with nothing lost.
    let checks = Checks { history, runs, options: options.check(&script, &NOT_FOR_CHECKS), time };
    let end = checks.history.moments.len() - 1;
    let cuts: Vec<(usize, Vec<usize>)> = seeds.iter().map(|&seed| checks.history.cut(seed)).collect();
    let name = |seed: u64| format!("cut-{seed}");
    let mut jobs = vec![checks.job(WHOLE, end, &[])?];
    for (&seed, (moment, lost)) in seeds.iter().zip(&cuts) {
        jobs.push(checks.job(&name(seed), *moment, lost)?);
    }
    let mut outcomes = checks.runs.make(&jobs)?;
    let whole = outcomes.remove(0);
    if whole.verdict != "success" {
        bail!(
            "the check fails without a power cut too, after the whole run (verdict {}, status {}): see {}",
            whole.verdict,
            status_text(&whole.status),
            checks.runs.file(WHOLE, "stderr").display()
        );
    }

    let first = outcomes.iter().position(|o| o.verdict != "success");
    let smallest = match first {
        None => Json::Null,
        Some(i) => {
            let (moment, lost) = &cuts[i];
            let smallest = checks.shrink(name(seeds[i]), *moment, lost.clone(), &outcomes[i])?;
            let lost = smallest.lost.iter().map(|&w| checks.history.writes[w].to_json()).collect();
            let found = vec![
                ("cut_seed", Json::Num(seeds[i])),
                ("complete", Json::Bool(smallest.complete)),
                ("lost", Json::Arr(lost)),
            ];
            Json::Obj([found, checks.describe(&smallest.name, *moment, &outcomes[i])].concat())
        }
    };

    let counts = VERDICTS
        .iter()
        .map(|v| (*v, outcomes.iter().filter(|o| o.verdict == *v).count() as u64))
        .filter(|(_, n)| *n > 0)
        .map(|(v, n)| (v, Json::Num(n)))
        .collect();
    let cuts = seeds.iter().zip(&cuts).zip(&outcomes).map(|((&seed, (moment, lost)), outcome)| {
        let own = vec![("cut_seed", Json::Num(seed)), ("lost", Json::Num(lost.len() as u64))];
        Json::Obj([own, checks.describe(&name(seed), *moment, outcome)].concat())
    });
    let did = vec![
        ("writes", Json::Num(checks.history.writes.len() as u64)),
        ("flushes", Json::Num(checks.history.flushes)),
        ("printed", Json::Num(checks.history.moments[end].printed)),
    ];
    let again = vec![("reproduce", Json::str(options.reproduce(&[])))];
    let doc = Json::Obj(vec![
        (
            "powercut",
            Json::Obj(vec![
                ("check", Json::str(script)),
                ("cut_seeds", Json::Arr(seeds.iter().map(|&s| Json::Num(s)).collect())),
                ("runs", Json::Num(checks.runs.made())),
                ("jobs", Json::Num(checks.runs.cpus().len() as u64)),
                ("out", Json::str(options.out.display().to_string())),
                ("cwd", Json::str(std::env::current_dir()?.display().to_string())),
                ("command", Json::str(options.invocation.as_str())),
            ]),
        ),
        ("workload", Json::Obj([did, workload.ended(), checks.runs.files(WORKLOAD), again].concat())),
        ("counts", Json::Obj(counts)),
        ("smallest", smallest),
        ("cuts", Json::Arr(cuts.collect())),
    ]);
    println!("{}", doc.to_json());
    Ok(if first.is_none() { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{BLOCK, write_index};
    use crate::disklog::{DiskLog, Header, Record};

    fn write(index: u64) -> Event {
        Event::Write { index, block: Box::new([index as u8; BLOCK]), file: None }
    }

    fn history(events: Vec<Event>) -> History {
        let records = events.into_iter().enumerate();
        History::read(records.map(|(i, event)| Ok(Record { branch: i as u64, vtime: 0, event }))).unwrap()
    }

    #[test]
    fn a_cut_loses_only_what_no_flush_kept() {
        let printed = || Event::Output(b"saved\n".to_vec());
        // Record 0 is at branch 0: from before the guest ran.
        let h = history(vec![Event::Flush, write(1), Event::Flush, write(2), write(3), printed(), Event::Flush]);
        assert_eq!((h.writes.len(), h.flushes, h.moments.len()), (3, 3, 6));
        assert_eq!(h.printed.iter().map(|&m| h.moments[m].at).collect::<Vec<_>>(), [6]);
        assert_eq!(h.flushing.iter().map(|&m| h.moments[m].at).collect::<Vec<_>>(), [2, 6]);
        let mut losses = HashSet::new();
        for seed in 0..200 {
            let (moment, lost) = h.cut(seed);
            let flushed = if h.moments[moment].at >= 3 { 1 } else { 0 };
            assert!(lost.iter().all(|&i| i >= flushed && h.writes[i].record < h.moments[moment].at));
            assert_eq!((moment, &lost), (h.cut(seed).0, &h.cut(seed).1));
            losses.insert((h.moments[moment].at, lost));
        }
        for lost in [vec![], vec![1], vec![2], vec![1, 2]] {
            assert!(losses.contains(&(6, lost.clone())), "{lost:?} is never lost");
        }
    }

    #[test]
    fn a_block_written_again_is_not_lost() {
        let h = history(vec![Event::Flush, write(1), write(2), write(1)]);
        let end = h.moments.len() - 1;
        assert_eq!(h.matter(end, &HashSet::from([0, 1])), [1]);
        assert_eq!(h.matter(end, &HashSet::from([0, 2])), [0, 2]);
        assert_eq!(h.matter(end, &HashSet::from([2])), [2]);
    }

    /// The loss the search ends with, when a loss fails that has all of
    /// `needed`, and how many it tried.
    fn shrink(lost: usize, needed: &[usize]) -> (Vec<usize>, usize) {
        let mut search = Shrink { lost: (0..lost).collect(), pieces: 1 };
        let mut tries = 0;
        loop {
            let next = search.next();
            if next.is_empty() {
                return (search.lost, tries);
            }
            let failed = next.iter().position(|l| needed.iter().all(|n| l.contains(n)));
            tries += failed.map_or(next.len(), |i| i + 1);
            search.narrow(failed.map(|i| (i, next[i].clone())));
        }
    }

    #[test]
    fn it_finds_the_blocks_that_matter() {
        assert_eq!(shrink(0, &[]), (vec![], 0));
        assert_eq!(shrink(100, &[]), (vec![], 1));
        for n in [1, 2, 3, 7, 100] {
            for needed in 0..n {
                assert_eq!(shrink(n, &[needed]).0, [needed]);
                assert_eq!(shrink(n, &[needed, n - 1]).0, Vec::from_iter(BTreeSet::from([needed, n - 1])));
            }
            assert_eq!(shrink(n, &Vec::from_iter(0..n)).0, Vec::from_iter(0..n));
        }
        assert!(shrink(1000, &[617]).1 < 30);
    }

    #[test]
    fn a_cut_leaves_what_it_does_not_lose() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../target/test-scratch")
            .join(format!("powercut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base");
        std::fs::write(&base, vec![7u8; 8 * BLOCK]).unwrap();
        write_index(&base).unwrap();
        let (_, image) = Disk::open(&base).unwrap();
        let mut log = DiskLog::create(&dir.join("log"), &Header { image: image.clone(), epoch: 100 }).unwrap();
        log.write(1, Box::new([1; BLOCK]), 0);
        log.flush();
        log.write(2, Box::new([2; BLOCK]), 0);
        log.write(1, Box::new([3; BLOCK]), 0);
        log.output(b"saved\n");
        log.stamp(None, 5, 2_500_000_000).unwrap();
        log.flush();
        log.stamp(None, 6, 9_000_000_000).unwrap();
        log.finish().unwrap();

        let leave = |at: u64, lost: &[u64]| {
            let lost = Json::Arr(lost.iter().map(|&n| Json::Num(n)).collect());
            let cut = Json::Obj(vec![("log", Json::str("log")), ("at", Json::Num(at)), ("lost", lost)]);
            std::fs::write(dir.join("cut.json"), cut.to_json()).unwrap();
            let (mut disk, image) = Disk::open(&base).unwrap();
            let left = Cut::load(&dir.join("cut.json"))?.leave(&mut disk, &image)?;
            let blocks = [1, 2].map(|i| disk.block(i).unwrap()[0]);
            Ok::<_, anyhow::Error>((blocks, left.output, left.epoch))
        };
        assert_eq!(leave(5, &[]).unwrap(), ([3, 2], b"saved\n".to_vec(), 103));
        assert_eq!(leave(4, &[2]).unwrap(), ([3, 7], vec![], 103));
        assert_eq!(leave(5, &[2, 3]).unwrap(), ([1, 7], b"saved\n".to_vec(), 103));
        assert_eq!(leave(0, &[]).unwrap(), ([7, 7], vec![], 100));
        assert!(leave(2, &[0]).is_err(), "it was flushed");
        assert!(leave(3, &[4]).is_err(), "it comes later");
        assert!(leave(5, &[4]).is_err(), "it is no write");
        assert!(leave(7, &[]).is_err(), "the log is shorter");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
