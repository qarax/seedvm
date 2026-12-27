//! `seedvm explore`: one command run under many seeds (or fault seeds) in
//! parallel, and one JSON document (on stdout) of what every run did, grouped
//! by outcome, with the command line that reproduces each run.
//!
//! Runs boot (`--seeds`, or `--stall-seeds`, `--pause-seeds` or
//! `--partition-seeds` with a fixed `--seed`) or resume a snapshot
//! (`--snapshot DIR` with a fault's seeds). How they go in parallel is in
//! runs.rs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::ERROR_EXIT;
use crate::report::Json;
use crate::runs::{Job, Options, Runs, VERDICTS, status_text};
use crate::schedule::Fault;

/// What changes from run to run.
#[derive(Clone, Copy)]
enum Varies {
    Seed,
    FaultSeed { fault: Fault, gap: u64, max_ns: u64 },
}

impl Varies {
    /// What its seeds are called in the document.
    fn key(self) -> &'static str {
        match self {
            Varies::Seed => "seed",
            Varies::FaultSeed { fault: Fault::Stall, .. } => "stall_seed",
            Varies::FaultSeed { fault: Fault::Pause, .. } => "pause_seed",
            Varies::FaultSeed { fault: Fault::Partition, .. } => "partition_seed",
        }
    }

    /// The options of the run with `seed`.
    fn options(self, seed: u64) -> Vec<String> {
        match self {
            Varies::Seed => vec!["--seed".to_string(), seed.to_string()],
            Varies::FaultSeed { fault, gap, max_ns } => vec![plan_flag(fault), format!("{seed}:{gap}:{max_ns}")],
        }
    }
}

/// The run option that gives a fault's plan: --stalls, --pauses, --partitions.
fn plan_flag(fault: Fault) -> String {
    format!("--{}s", fault.name())
}

/// Seeds as a list of numbers and inclusive ranges: `1..32,40`.
pub fn parse_seeds(flag: &str, value: &str) -> Result<Vec<u64>> {
    let mut seeds = Vec::new();
    for part in value.split(',') {
        let number = |s: &str| s.parse::<u64>().with_context(|| format!("{flag} {value:?}: {s:?} is not a seed"));
        match part.split_once("..") {
            Some((a, b)) => {
                let (a, b) = (number(a)?, number(b)?);
                if a > b {
                    bail!("{flag} {value:?}: the range {part} is empty");
                }
                seeds.extend(a..=b);
            }
            None => seeds.push(number(part)?),
        }
    }
    let mut sorted = seeds.clone();
    sorted.sort_unstable();
    if sorted.windows(2).any(|w| w[0] == w[1]) {
        bail!("{flag} {value:?} names a seed twice (--repeat runs each seed more than once)");
    }
    Ok(seeds)
}

/// The options that vary one fault's seed: --stall-seeds, --stall-gap and
/// --stall-max, and the same for a pause and a partition.
#[derive(Default)]
struct FaultSeeds {
    seeds: Option<Vec<u64>>,
    gap: Option<u64>,
    max_ns: Option<u64>,
}

impl FaultSeeds {
    /// Takes the option if it is one of this fault's.
    fn take(&mut self, fault: Fault, flag: &str, value: &str) -> Result<bool> {
        let own = flag.strip_prefix("--").and_then(|f| f.strip_prefix(fault.name()));
        match own {
            Some("-seeds") => self.seeds = Some(parse_seeds(flag, value)?),
            Some("-gap") => self.gap = Some(crate::parse_gap(flag, value)?),
            Some("-max") => self.max_ns = Some(crate::parse_longest(flag, fault, value)?),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn given(&self) -> bool {
        self.seeds.is_some() || self.gap.is_some() || self.max_ns.is_some()
    }
}

/// What varies and its seeds, from the options that say so.
fn variation(seeds: Option<Vec<u64>>, faults: [(Fault, FaultSeeds); 3]) -> Result<(Varies, Vec<u64>)> {
    let mut given = faults.into_iter().filter(|(_, f)| f.given());
    match (seeds, given.next(), given.next()) {
        (Some(seeds), None, None) => Ok((Varies::Seed, seeds)),
        (None, Some((fault, FaultSeeds { seeds: Some(seeds), gap: Some(gap), max_ns: Some(max_ns) })), None) => {
            Ok((Varies::FaultSeed { fault, gap, max_ns }, seeds))
        }
        (None, Some((fault, _)), None) => {
            let name = fault.name();
            bail!("give --{name}-seeds, --{name}-gap and --{name}-max together")
        }
        _ => {
            bail!("give --seeds (boot seeds), --stall-seeds, --pause-seeds or --partition-seeds, and one of them only")
        }
    }
}

/// One run of the exploration.
struct Run {
    seed: u64,
    /// 1-based, of --repeat.
    repeat: u64,
    name: String,
}

/// `seedvm explore`: `program` is how seedvm was invoked, `args` what
/// follows "explore".
pub fn explore(program: String, args: Vec<String>) -> Result<ExitCode> {
    let (mut seeds, mut repeat) = (None, 1u64);
    let mut faults = Fault::ALL.map(|fault| (fault, FaultSeeds::default()));
    let options = Options::parse(program, "explore", args, |flag, value| {
        match flag {
            "--seeds" => seeds = Some(parse_seeds(flag, value)?),
            "--repeat" => match value.parse().context("--repeat")? {
                0 => bail!("--repeat must be 1 or more"),
                n => repeat = n,
            },
            _ => {
                for (fault, given) in &mut faults {
                    if given.take(*fault, flag, value)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    let (varies, seeds) = variation(seeds, faults)?;
    match varies {
        Varies::Seed if options.snapshot.is_some() => {
            bail!("a snapshot has its seed: explore one with --stall-seeds, --pause-seeds or --partition-seeds")
        }
        Varies::Seed if options.given("--seed") => bail!("--seed: explore sets it from --seeds"),
        Varies::FaultSeed { fault, .. } if options.given(&plan_flag(fault)) => {
            bail!("{}: explore sets it from --{}-seeds and the options with it", plan_flag(fault), fault.name())
        }
        _ => {}
    }

    let prefix = varies.key().replace('_', "-");
    let plan: Vec<Run> = seeds
        .iter()
        .flat_map(|&seed| {
            let name = |r| if repeat == 1 { format!("{prefix}-{seed}") } else { format!("{prefix}-{seed}-run-{r}") };
            (1..=repeat).map(move |r| Run { seed, repeat: r, name: name(r) }).collect::<Vec<_>>()
        })
        .collect();
    let runs = Runs::prepare(&options, &varies.options(seeds[0]), plan.len())?;
    let job = |run: &Run| Job { name: run.name.clone(), args: options.run_args(&varies.options(run.seed)) };
    let jobs: Vec<Job> = plan.iter().map(job).collect();
    let outcomes = runs.run(&jobs)?;
    let reproduce = |seed: u64| Json::str(options.reproduce(&varies.options(seed)));

    // Seeds whose repeats did not all leave the same trace.
    let mut traces: BTreeMap<u64, Vec<&str>> = BTreeMap::new();
    for (run, o) in plan.iter().zip(&outcomes) {
        if let (Some(t), false) = (&o.trace, o.verdict == "error") {
            traces.entry(run.seed).or_default().push(t);
        }
    }
    let nondeterministic: Vec<u64> =
        traces.into_iter().filter(|(_, t)| t.windows(2).any(|w| w[0] != w[1])).map(|(seed, _)| seed).collect();

    // Groups of runs by outcome (verdict and status), failures first.
    let mut groups: BTreeMap<(bool, u64, String), Vec<usize>> = BTreeMap::new();
    for (i, o) in outcomes.iter().enumerate() {
        groups.entry((o.verdict == "success", o.exit_code, status_text(&o.status))).or_default().push(i);
    }
    let seed_key = varies.key();
    let groups_json = groups
        .values()
        .map(|members| {
            let first = &outcomes[members[0]];
            let mut seeds: Vec<u64> = members.iter().map(|&i| plan[i].seed).collect();
            seeds.dedup();
            Json::Obj(vec![
                ("verdict", Json::str(first.verdict)),
                ("exit_code", Json::Num(first.exit_code)),
                ("status", first.status.clone()),
                ("runs", Json::Num(members.len() as u64)),
                ("seeds", Json::Arr(seeds.iter().map(|&s| Json::Num(s)).collect())),
                ("reproduce", reproduce(plan[members[0]].seed)),
            ])
        })
        .collect::<Vec<_>>();
    let counts = VERDICTS
        .iter()
        .map(|v| (*v, outcomes.iter().filter(|o| o.verdict == *v).count() as u64))
        .filter(|(_, n)| *n > 0)
        .map(|(v, n)| (v, Json::Num(n)))
        .collect();
    let error = outcomes.iter().any(|o| o.verdict == "error");
    let failed = outcomes.iter().any(|o| o.verdict != "success");
    let path = |p: PathBuf| Json::str(p.display().to_string());
    let runs_json = plan
        .iter()
        .zip(outcomes)
        .map(|(run, o)| {
            Json::Obj(vec![
                ("name", Json::str(run.name.as_str())),
                (seed_key, Json::Num(run.seed)),
                ("repeat", Json::Num(run.repeat)),
                ("cpu", Json::Num(o.cpu as u64)),
                ("verdict", Json::str(o.verdict)),
                ("exit_code", Json::Num(o.exit_code)),
                ("status", o.status),
                ("trace", Json::opt(o.trace, Json::str)),
                ("vtime_ns", Json::opt(o.vtime_ns, Json::Num)),
                ("wall_ms", Json::Num(o.wall_ms)),
                ("error", Json::opt(o.error, Json::str)),
                ("result", path(runs.file(&run.name, "result.json"))),
                ("stdout", path(runs.file(&run.name, "stdout"))),
                ("stderr", path(runs.file(&run.name, "stderr"))),
                ("console", path(runs.file(&run.name, "console"))),
                ("seedvm_stderr", path(runs.file(&run.name, "seedvm.err"))),
                ("reproduce", reproduce(run.seed)),
            ])
        })
        .collect();
    let doc = Json::Obj(vec![
        (
            "explore",
            Json::Obj(vec![
                ("mode", Json::str(options.mode())),
                ("varies", Json::str(seed_key)),
                ("seeds", Json::Arr(seeds.iter().map(|&s| Json::Num(s)).collect())),
                ("repeat", Json::Num(repeat)),
                ("jobs", Json::Num(runs.cpus().len() as u64)),
                ("cpus", Json::Arr(runs.cpus().iter().map(|&c| Json::Num(c as u64)).collect())),
                ("out", Json::str(options.out.display().to_string())),
                ("cwd", Json::str(std::env::current_dir()?.display().to_string())),
                ("command", Json::str(options.invocation.as_str())),
            ]),
        ),
        ("counts", Json::Obj(counts)),
        ("nondeterministic", Json::Arr(nondeterministic.iter().map(|&s| Json::Num(s)).collect())),
        ("groups", Json::Arr(groups_json)),
        ("runs", Json::Arr(runs_json)),
    ]);
    println!("{}", doc.to_json());
    Ok(if error || !nondeterministic.is_empty() {
        ExitCode::from(ERROR_EXIT)
    } else if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_are_numbers_and_ranges_once_each() {
        assert_eq!(parse_seeds("--seeds", "1..4,9,11..12").unwrap(), [1, 2, 3, 4, 9, 11, 12]);
        assert_eq!(parse_seeds("--seeds", "7").unwrap(), [7]);
        assert!(parse_seeds("--seeds", "5..2").is_err());
        assert!(parse_seeds("--seeds", "1..3,2").is_err());
        assert!(parse_seeds("--seeds", "x").is_err());
    }

    #[test]
    fn one_thing_varies() {
        let given = |options: &[(&str, &str)]| {
            let mut faults = Fault::ALL.map(|fault| (fault, FaultSeeds::default()));
            for (flag, value) in options {
                assert!(faults.iter_mut().any(|(fault, g)| g.take(*fault, flag, value).unwrap()), "{flag}");
            }
            faults
        };
        let pauses = [("--pause-seeds", "1..3"), ("--pause-gap", "1000"), ("--pause-max", "5ms")];
        let (varies, seeds) = variation(None, given(&pauses)).unwrap();
        assert_eq!((varies.key(), seeds), ("pause_seed", vec![1, 2, 3]));
        assert_eq!(varies.options(2), ["--pauses", "2:1000:5000000"]);
        assert_eq!(variation(Some(vec![4]), given(&[])).unwrap().0.options(4), ["--seed", "4"]);
        assert!(variation(None, given(&[])).is_err());
        assert!(variation(None, given(&pauses[..2])).is_err(), "no maximum");
        assert!(variation(Some(vec![1]), given(&pauses)).is_err(), "two things vary");
        let partitions = [("--partition-seeds", "5"), ("--partition-gap", "2000"), ("--partition-max", "2s")];
        let (varies, seeds) = variation(None, given(&partitions)).unwrap();
        assert_eq!((varies.key(), seeds), ("partition_seed", vec![5]));
        assert_eq!(varies.options(5), ["--partitions", "5:2000:2000000000"]);
        assert!(variation(None, given(&[pauses[0], partitions[0]])).is_err(), "two faults vary");
    }
}
