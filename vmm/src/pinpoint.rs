//! `seedvm pinpoint`: which of a failing run's faults decides that it fails.
//!
//! Ending the faults at a branch count (--faults-until) leaves the run exactly
//! as it was up to there. So of a run that fails with all its faults and does
//! not with none, some fault n is the one that decides: with the first n - 1
//! it ends another way, with the first n it fails as before, and the two runs
//! are one and the same until fault n comes. A search between the two ends
//! finds such an n in a few rounds of runs: each keeps a count that fails
//! above one that does not. (There can be several; it finds one.)
//!
//! "Fails as before" is the same verdict and the same status of the command,
//! so another failure on the way does not mislead it.
//!
//! When the fault it finds is a pause, the failing run is made once more to
//! see what the other threads did to the held one meanwhile (explain.rs).

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::report::Json;
use crate::runs::{Job, Options, Outcome, Runs, status_text};

/// The option that ends a run's faults, and the one that explains a pause.
const UNTIL: &str = "--faults-until";
const EXPLAIN: &str = "--explain";

/// Where the search stands: with the faults at the first `passes` points the
/// run ends another way, with those at the first `fails` it fails as it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Search {
    passes: usize,
    fails: usize,
}

impl Search {
    /// Up to `most` counts to try next, in order, evenly between the two; none
    /// when they are next to each other.
    fn next(self, most: usize) -> Vec<usize> {
        let between = self.fails - self.passes - 1;
        let n = between.min(most);
        (1..=n).map(|i| self.passes + i * (between + 1) / (n + 1)).collect()
    }

    /// What `tried` leaves: whether the run failed as before with each count.
    fn narrow(self, tried: &[(usize, bool)]) -> Self {
        let first = tried.iter().position(|(_, fails)| *fails);
        let passed = &tried[..first.unwrap_or(tried.len())];
        Search {
            passes: passed.last().map_or(self.passes, |(count, _)| *count),
            fails: first.map_or(self.fails, |i| tried[i].0),
        }
    }
}

fn faults(result: &Value) -> Result<&Vec<Value>> {
    result["faults"].as_array().context("a result without its faults")
}

fn branch(fault: &Value) -> Result<u64> {
    fault["branch"].as_u64().context("a fault without its branch")
}

/// `seedvm pinpoint`: `program` is how seedvm was invoked, `args` what
/// follows "pinpoint".
pub fn pinpoint(program: String, args: Vec<String>) -> Result<ExitCode> {
    let options = Options::parse(program, "pinpoint", args, |_, _| Ok(false))?;
    if let Some(own) = [UNTIL, EXPLAIN].into_iter().find(|flag| options.given(flag)) {
        bail!("{own}: pinpoint sets it for its runs");
    }
    let until = |branch: u64| vec![UNTIL.to_string(), branch.to_string()];
    let runs = Runs::prepare(&options, &[], usize::MAX)?;
    let mut made = 0;
    let mut make = |jobs: &[Job]| -> Result<Vec<Outcome>> {
        let outcomes = runs.run(jobs)?;
        made += jobs.len() as u64;
        match jobs.iter().zip(&outcomes).find(|(_, o)| o.verdict == "error") {
            Some((job, o)) => bail!("the run {}: {}", job.name, o.error.as_deref().unwrap_or("failed to run")),
            None => Ok(outcomes),
        }
    };

    let ends = make(&[Job { name: "all".into(), own: vec![] }, Job { name: "none".into(), own: until(0) }])?;
    let [all, none] = ends.try_into().unwrap_or_else(|_| unreachable!("two runs"));
    if all.verdict == "success" {
        bail!("the run succeeds: there is no failure to pinpoint");
    }
    let result = runs.result("all")?.context("the run left no result")?;
    let mut points = faults(&result)?.iter().map(branch).collect::<Result<Vec<u64>>>()?;
    let injected = points.len() as u64;
    // A stall and a pause may come at one point; they end together.
    points.dedup();
    if points.is_empty() {
        bail!("the run has no faults (--pauses, --stalls) that could decide it");
    }

    let as_before = |o: &Outcome| o.verdict == all.verdict && status_text(&o.status) == status_text(&all.status);
    let name = |count: usize| match count {
        0 => "none".to_string(),
        n if n == points.len() => "all".to_string(),
        n => format!("until-{}", points[n - 1]),
    };
    let mut decided = None;
    if !as_before(&none) {
        let mut search = Search { passes: 0, fails: points.len() };
        let mut passed = none;
        loop {
            let counts = search.next(runs.cpus().len());
            if counts.is_empty() {
                break;
            }
            let jobs: Vec<Job> = counts.iter().map(|&n| Job { name: name(n), own: until(points[n - 1]) }).collect();
            let outcomes = make(&jobs)?;
            let tried: Vec<(usize, bool)> = counts.iter().copied().zip(outcomes.iter().map(as_before)).collect();
            search = search.narrow(&tried);
            if let Some(i) = counts.iter().position(|&n| n == search.passes) {
                passed = outcomes.into_iter().nth(i).expect("an outcome for each count");
            }
        }
        decided = Some((search, passed));
    }

    // A run's files, and the command line that makes it again.
    let run = |count: usize, own: &[String]| {
        let file = |f: &str| Json::str(runs.file(&name(count), f).display().to_string());
        vec![
            ("result", file("result.json")),
            ("stdout", file("stdout")),
            ("stderr", file("stderr")),
            ("console", file("console")),
            ("reproduce", Json::str(options.reproduce(own))),
        ]
    };
    let ended = |o: &Outcome| {
        vec![("verdict", Json::str(o.verdict)), ("exit_code", Json::Num(o.exit_code)), ("status", o.status.clone())]
    };
    let (decides, explained, fails, passes) = match &decided {
        None => (Json::Null, Json::Null, Json::Obj([ended(&all), run(0, &until(0))].concat()), Json::Null),
        Some((search, passed)) => {
            let at = points[search.fails - 1];
            let result = runs.result(&name(search.fails))?.context("a run left no result")?;
            let here: Vec<&Value> = faults(&result)?.iter().filter(|f| f["branch"] == at).collect();
            let explained = if here.iter().any(|f| f["held"].is_object()) {
                let own = [until(at), vec![EXPLAIN.to_string(), at.to_string()]].concat();
                make(&[Job { name: "explained".into(), own }])?;
                let explained = runs.result("explained")?.context("a run left no result")?;
                Json::Raw(explained["explain"].to_string())
            } else {
                Json::Null
            };
            (
                Json::Arr(here.into_iter().map(|f| Json::Raw(f.to_string())).collect()),
                explained,
                Json::Obj([ended(&all), run(search.fails, &until(at))].concat()),
                Json::Obj([ended(passed), run(search.passes, &until(at - 1))].concat()),
            )
        }
    };
    let doc = Json::Obj(vec![
        (
            "pinpoint",
            Json::Obj(vec![
                ("mode", Json::str(options.mode())),
                ("faults", Json::Num(injected)),
                ("runs", Json::Num(made)),
                ("jobs", Json::Num(runs.cpus().len() as u64)),
                ("out", Json::str(options.out.display().to_string())),
                ("cwd", Json::str(std::env::current_dir()?.display().to_string())),
                ("command", Json::str(options.invocation.as_str())),
            ]),
        ),
        ("decides", decides),
        ("explain", explained),
        ("fails", fails),
        ("passes", passes),
    ]);
    println!("{}", doc.to_json());
    Ok(if decided.is_some() { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Searches `faults` counts for where `fails` begins, `jobs` at a time;
    /// the count found and how many rounds and runs it took.
    fn search(faults: usize, jobs: usize, fails: impl Fn(usize) -> bool) -> (Search, usize, usize) {
        let mut s = Search { passes: 0, fails: faults };
        let (mut rounds, mut runs) = (0, 0);
        loop {
            let counts = s.next(jobs);
            if counts.is_empty() {
                return (s, rounds, runs);
            }
            assert!(counts.len() <= jobs);
            assert!(counts.windows(2).all(|w| w[0] < w[1]));
            assert!(counts.iter().all(|n| (s.passes + 1..s.fails).contains(n)));
            (rounds, runs) = (rounds + 1, runs + counts.len());
            s = s.narrow(&counts.iter().map(|&n| (n, fails(n))).collect::<Vec<_>>());
        }
    }

    #[test]
    fn it_finds_the_fault_that_decides() {
        for jobs in [1, 2, 6] {
            for faults in [1, 2, 3, 100] {
                for decides in 1..=faults {
                    let (s, ..) = search(faults, jobs, |n| n >= decides);
                    assert_eq!(s, Search { passes: decides - 1, fails: decides });
                }
            }
        }
        assert_eq!(search(1000, 1, |n| n >= 700).1, 10);
        assert_eq!(search(1000, 6, |n| n >= 700).1, 4);
    }

    #[test]
    fn it_finds_one_of_several() {
        // A later fault can make the run pass again, and another fail.
        let fails = |n: usize| (20..30).contains(&n) || n >= 77;
        for jobs in [1, 2, 6] {
            let (s, ..) = search(100, jobs, fails);
            assert_eq!(s.fails, s.passes + 1);
            assert!(fails(s.fails) && !fails(s.passes));
        }
    }
}
