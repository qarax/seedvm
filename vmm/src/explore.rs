//! `seedvm explore`: one command run under many seeds (or stall seeds) in
//! parallel, one process per run, each pinned to a CPU of its own, and one
//! JSON document (on stdout) of what every run did, grouped by outcome, with
//! the command line that reproduces each run.
//!
//! Runs boot (`--seeds`, or `--stall-seeds` with a fixed `--seed`) or
//! resume a snapshot (`--snapshot DIR --stall-seeds`). A snapshot is only
//! read: explore saves none (`--snapshot-at` and `--snapshots` are refused),
//! so no run ever reads a snapshot another is still writing.
//!
//! CPUs come from this process's affinity mask: one per physical core first,
//! then the cores' second hyperthreads. Without --jobs, there are as many jobs
//! as physical cores, or as fit in free memory if fewer; an explicit --jobs
//! that does not fit is refused, saying how many would. Each run makes the
//! doctor's checks too, but alone; the sum is checked here, once.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Command as Process, ExitCode, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::report::Json;
use crate::{ERROR_EXIT, doctor, vmm};

/// Options of `seedvm run` and `resume` that explore sets for each run.
const PER_RUN: [&str; 6] = ["--cpu", "--result", "--console", "--stdout", "--stderr", "--log"];
/// Options explore refuses: it keeps each run's result and output, nothing
/// more (reproduce a run with seedvm run for a snapshot or a memory dump).
const REFUSED: [&str; 3] = ["--snapshot-at", "--snapshots", "--memory-dump"];
/// Every verdict a run can end with (vmm::Verdict), success first.
const VERDICTS: [&str; 7] = ["success", "failed", "error", "timeout", "stuck_idle", "idle_timeout", "kernel_panic"];

/// What changes from run to run.
#[derive(Clone, Copy)]
enum Varies {
    Seed,
    StallSeed { gap: u64, max_ns: u64 },
}

/// Seeds as a list of numbers and inclusive ranges: `1..32,40`.
fn parse_seeds(flag: &str, value: &str) -> Result<Vec<u64>> {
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

/// `arg` as a shell word.
fn quote(arg: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b);
    if !arg.is_empty() && arg.bytes().all(plain) {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// The CPUs runs go on, from (CPU, package, core) triples: one per physical
/// core first, cores in the order of their lowest CPU, then each core's
/// second CPU, and so on. Also returns how many physical cores there are.
fn order_cpus(cpus: &[(usize, u32, u32)]) -> (Vec<usize>, usize) {
    let mut cores: BTreeMap<(u32, u32), Vec<usize>> = BTreeMap::new();
    for &(cpu, package, core) in cpus {
        cores.entry((package, core)).or_default().push(cpu);
    }
    let mut cores: Vec<Vec<usize>> = cores.into_values().collect();
    cores.iter_mut().for_each(|c| c.sort_unstable());
    cores.sort_by_key(|c| c[0]);
    let deepest = cores.iter().map(Vec::len).max().unwrap_or(0);
    let order = (0..deepest).flat_map(|i| cores.iter().filter_map(move |c| c.get(i).copied())).collect();
    (order, cores.len())
}

/// This process's CPUs (its affinity mask) with their package and core.
fn topology() -> Result<Vec<(usize, u32, u32)>> {
    vmm::allowed_cpus()?
        .into_iter()
        .map(|cpu| {
            let read = |what: &str| -> Result<u32> {
                let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/{what}");
                let text = fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
                text.trim().parse().with_context(|| format!("{path} reads {text:?}"))
            };
            Ok((cpu, read("physical_package_id")?, read("core_id")?))
        })
        .collect()
}

fn wait_any() -> Result<(u32, libc::c_int)> {
    loop {
        let mut status = 0;
        // SAFETY: waits for any child of this process; status is a plain int.
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid > 0 {
            return Ok((pid as u32, status));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e).context("waitpid");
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

/// How a run ended, from its result (or, if it left none, from its exit).
struct Outcome {
    cpu: usize,
    wall_ms: u64,
    verdict: &'static str,
    exit_code: u64,
    status: Json,
    trace: Option<String>,
    vtime_ns: Option<u64>,
    error: Option<String>,
}

/// A status object from a run's result: {"exited": N}, {"signaled": N} or null.
fn status_json(v: &Value) -> Result<Json> {
    Ok(match v {
        Value::Null => Json::Null,
        Value::Object(m) if m.len() == 1 => {
            let (key, n) = m.iter().next().expect("one entry");
            let key = match key.as_str() {
                "exited" => "exited",
                "signaled" => "signaled",
                other => bail!("a result's status has {other:?}"),
            };
            Json::Obj(vec![(key, Json::Num(n.as_u64().context("a status that is not a number")?))])
        }
        other => bail!("a result's status is {other}"),
    })
}

fn status_text(status: &Json) -> String {
    match status {
        Json::Obj(fields) => fields.iter().map(|(k, v)| format!("{k} {}", v.to_json())).collect::<Vec<_>>().join(", "),
        _ => "none".to_string(),
    }
}

struct Exploration {
    /// How seedvm was invoked (for the command lines), and its executable.
    program: String,
    exe: PathBuf,
    varies: Varies,
    seeds: Vec<u64>,
    repeat: u64,
    snapshot: Option<PathBuf>,
    /// The run options given, passed to every run.
    pass: Vec<String>,
    command: Option<Vec<String>>,
    out: PathBuf,
}

impl Exploration {
    fn mode(&self) -> &'static str {
        if self.snapshot.is_some() { "resume" } else { "run" }
    }

    fn seed_key(&self) -> &'static str {
        match self.varies {
            Varies::Seed => "seed",
            Varies::StallSeed { .. } => "stall_seed",
        }
    }

    /// A run's options after the mode, as `seedvm run` or `resume` takes
    /// them: everything but where its files go and its CPU.
    fn run_args(&self, seed: u64) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(dir) = &self.snapshot {
            args.extend(["--snapshot".to_string(), dir.display().to_string()]);
        }
        args.extend(self.pass.iter().cloned());
        match self.varies {
            Varies::Seed => args.extend(["--seed".to_string(), seed.to_string()]),
            Varies::StallSeed { gap, max_ns } => {
                args.extend(["--stalls".to_string(), format!("{seed}:{gap}:{max_ns}")])
            }
        }
        if let Some(command) = &self.command {
            args.push("--".to_string());
            args.extend(command.iter().cloned());
        }
        args
    }

    fn reproduce(&self, seed: u64) -> String {
        [self.program.clone(), self.mode().to_string()]
            .into_iter()
            .chain(self.run_args(seed))
            .map(|a| quote(&a))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn file(&self, run: &Run, name: &str) -> PathBuf {
        self.out.join(&run.name).join(name)
    }

    fn spawn(&self, run: &Run, cpu: usize) -> Result<u32> {
        fs::create_dir(self.out.join(&run.name))
            .with_context(|| format!("creating {}", self.out.join(&run.name).display()))?;
        let own = File::create(self.file(run, "seedvm.err"))?;
        let path = |name: &str| self.file(run, name).display().to_string();
        let child = Process::new(&self.exe)
            .arg(self.mode())
            .args(["--cpu", &cpu.to_string(), "--result", &path("result.json"), "--console", &path("console")])
            .args(["--stdout", &path("stdout"), "--stderr", &path("stderr")])
            .args(self.run_args(run.seed))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(own)
            .spawn()
            .with_context(|| format!("starting {}", self.exe.display()))?;
        Ok(child.id())
    }

    /// How `run` ended. Its result is the record; a run that left none (it
    /// was killed, say) is an error with what it said on stderr.
    fn outcome(&self, run: &Run, cpu: usize, wall_ms: u64, wait_status: libc::c_int) -> Result<Outcome> {
        let path = self.file(run, "result.json");
        let Ok(text) = fs::read_to_string(&path) else {
            let said = fs::read_to_string(self.file(run, "seedvm.err")).unwrap_or_default();
            return Ok(Outcome {
                cpu,
                wall_ms,
                verdict: "error",
                exit_code: u64::from(ERROR_EXIT),
                status: Json::Null,
                trace: None,
                vtime_ns: None,
                error: Some(format!("the run left no result (wait status {wait_status:#x}): {}", said.trim())),
            });
        };
        let v: Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        let verdict = v["verdict"].as_str().context("a result without a verdict")?;
        let verdict =
            *VERDICTS.iter().find(|n| **n == verdict).with_context(|| format!("a result's verdict is {verdict:?}"))?;
        Ok(Outcome {
            cpu,
            wall_ms,
            verdict,
            exit_code: v["exit_code"].as_u64().context("a result without an exit code")?,
            status: status_json(&v["status"])?,
            trace: v["trace"].as_str().map(str::to_string),
            vtime_ns: v["vtime_ns"].as_u64(),
            error: v["error"].as_str().map(str::to_string),
        })
    }
}

/// `seedvm explore`: `program` is how seedvm was invoked, `args` what
/// follows "explore".
pub fn explore(program: String, args: Vec<String>) -> Result<ExitCode> {
    let invocation =
        [program.clone(), "explore".to_string()].iter().chain(&args).map(|a| quote(a)).collect::<Vec<_>>().join(" ");
    let (mut seeds, mut stall_seeds, mut gap, mut max_ns) = (None, None, None, None);
    let (mut repeat, mut jobs, mut out, mut snapshot, mut command) = (1u64, None, None, None, None);
    let mut pass: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(flag) = it.next() {
        if flag == "--" {
            command = Some(it.by_ref().collect::<Vec<_>>());
            break;
        }
        let mut value = || it.next().with_context(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--seeds" => seeds = Some(parse_seeds(&flag, &value()?)?),
            "--stall-seeds" => stall_seeds = Some(parse_seeds(&flag, &value()?)?),
            "--stall-gap" => gap = Some(crate::parse_gap(&flag, &value()?)?),
            "--stall-max" => {
                let ns = crate::parse_duration(&flag, &value()?)?;
                if ns == 0 {
                    bail!("--stall-max must be above zero");
                }
                max_ns = Some(ns);
            }
            "--repeat" => {
                repeat = value()?.parse().context("--repeat")?;
                if repeat == 0 {
                    bail!("--repeat must be 1 or more");
                }
            }
            "--jobs" => {
                let n: usize = value()?.parse().context("--jobs")?;
                if n == 0 {
                    bail!("--jobs must be 1 or more");
                }
                jobs = Some(n);
            }
            "--out" => out = Some(PathBuf::from(value()?)),
            "--snapshot" => snapshot = Some(PathBuf::from(value()?)),
            f if PER_RUN.contains(&f) => bail!("{f}: explore sets it for each run"),
            f if REFUSED.contains(&f) => {
                bail!("{f}: explore keeps each run's result and output only; reproduce a run with seedvm run for more")
            }
            "--end-hashes" => pass.push(flag.clone()),
            f if f.starts_with("--") => {
                let v = value()?;
                pass.extend([flag.clone(), v]);
            }
            _ => bail!("unexpected {flag:?}\n{}", crate::USAGE),
        }
    }
    let (varies, seeds) = match (seeds, stall_seeds) {
        (Some(seeds), None) => (Varies::Seed, seeds),
        (None, Some(seeds)) => {
            let (Some(gap), Some(max_ns)) = (gap, max_ns) else {
                bail!("--stall-seeds needs --stall-gap and --stall-max")
            };
            (Varies::StallSeed { gap, max_ns }, seeds)
        }
        _ => bail!("give --seeds (boot seeds) or --stall-seeds (stall seeds)"),
    };
    match (varies, &snapshot) {
        (Varies::Seed, Some(_)) => bail!("a snapshot has its seed: explore one with --stall-seeds"),
        (Varies::Seed, None) if pass.iter().any(|a| a == "--seed") => bail!("--seed: explore sets it from --seeds"),
        (Varies::StallSeed { .. }, _) if pass.iter().any(|a| a == "--stalls") => {
            bail!("--stalls: explore sets it from --stall-seeds, --stall-gap and --stall-max")
        }
        _ => {}
    }
    let out = out.context("--out DIR is required: each run's result and output go there")?;
    let exploration = Exploration {
        program,
        exe: std::env::current_exe().context("finding seedvm's executable")?,
        varies,
        seeds,
        repeat,
        snapshot,
        pass,
        command,
        out,
    };

    // The options, checked once as the first run's (every run's are the same
    // but for the seed), then the doctor's checks.
    let resume = exploration.snapshot.is_some();
    let (first, _) = crate::parse_run(resume, exploration.run_args(exploration.seeds[0]).into_iter())?;
    let (cpus, cores) = order_cpus(&topology()?);
    let guest = match &first.start {
        vmm::Start::Boot { memory, .. } => *memory,
        vmm::Start::Resume { snapshot } => {
            let memory = snapshot.join("memory");
            fs::metadata(&memory).with_context(|| format!("reading {}", memory.display()))?.len()
        }
    };
    let boot = match &first.start {
        vmm::Start::Boot { initramfs, memory, .. } => Some((initramfs.as_path(), *memory)),
        vmm::Start::Resume { .. } => None,
    };
    doctor::require(doctor::checks(&first.kernel, cpus[0], boot))?;

    // How many at once: every job needs its guest and the overhead.
    let need = guest + doctor::OVERHEAD;
    let free = doctor::free_memory()?;
    let fit = usize::try_from(free / need).unwrap_or(usize::MAX);
    let runs = exploration.seeds.len() * exploration.repeat as usize;
    let mib = |b: u64| b >> 20;
    let room = |n: usize| -> anyhow::Error {
        let fix = if fit == 0 {
            "free some memory, or give the guest less with --memory MIB".to_string()
        } else {
            format!("give --jobs {fit} or fewer, or the guest less with --memory MIB")
        };
        anyhow::anyhow!(
            "memory: {n} runs at once of a {} MiB guest need about {} MiB, and {} MiB is free, room for {fit} \
             (to fix: {fix})",
            mib(guest),
            mib(need * n as u64),
            mib(free)
        )
    };
    let jobs = match jobs {
        Some(n) if n > cpus.len() => bail!("--jobs {n}: this process may use {} CPUs (taskset -pc $$)", cpus.len()),
        Some(n) if n > fit => return Err(room(n)),
        Some(n) => n,
        None if fit == 0 => return Err(room(1)),
        None => cores.min(fit),
    }
    .min(runs);

    fs::create_dir_all(&exploration.out).with_context(|| format!("creating {}", exploration.out.display()))?;
    if fs::read_dir(&exploration.out)?.next().is_some() {
        bail!("--out {} is not empty: give a new directory", exploration.out.display());
    }
    let prefix = match varies {
        Varies::Seed => "seed",
        Varies::StallSeed { .. } => "stall-seed",
    };
    let plan: Vec<Run> = exploration
        .seeds
        .iter()
        .flat_map(|&seed| {
            (1..=exploration.repeat).map(move |r| Run {
                seed,
                repeat: r,
                name: if exploration.repeat == 1 {
                    format!("{prefix}-{seed}")
                } else {
                    format!("{prefix}-{seed}-run-{r}")
                },
            })
        })
        .collect();

    // Each job keeps its CPU; a run that ends frees it for the next.
    let mut idle: Vec<usize> = cpus[..jobs].iter().rev().copied().collect();
    let mut next = 0;
    let mut running: HashMap<u32, (usize, usize, Instant)> = HashMap::new();
    let mut outcomes: Vec<Option<Outcome>> = (0..plan.len()).map(|_| None).collect();
    loop {
        while next < plan.len()
            && let Some(cpu) = idle.pop()
        {
            let pid = exploration.spawn(&plan[next], cpu)?;
            running.insert(pid, (next, cpu, Instant::now()));
            next += 1;
        }
        if running.is_empty() {
            break;
        }
        let (pid, status) = wait_any()?;
        let (i, cpu, started) = running.remove(&pid).context("waited for a process explore did not start")?;
        let wall_ms = started.elapsed().as_millis() as u64;
        outcomes[i] = Some(exploration.outcome(&plan[i], cpu, wall_ms, status)?);
        idle.push(cpu);
    }
    let outcomes: Vec<Outcome> = outcomes.into_iter().map(|o| o.expect("every run ended")).collect();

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
    let seed_key = exploration.seed_key();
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
                ("reproduce", Json::str(exploration.reproduce(plan[members[0]].seed))),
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
                ("result", path(exploration.file(run, "result.json"))),
                ("stdout", path(exploration.file(run, "stdout"))),
                ("stderr", path(exploration.file(run, "stderr"))),
                ("console", path(exploration.file(run, "console"))),
                ("seedvm_stderr", path(exploration.file(run, "seedvm.err"))),
                ("reproduce", Json::str(exploration.reproduce(run.seed))),
            ])
        })
        .collect();
    let doc = Json::Obj(vec![
        (
            "explore",
            Json::Obj(vec![
                ("mode", Json::str(exploration.mode())),
                ("varies", Json::str(seed_key)),
                ("seeds", Json::Arr(exploration.seeds.iter().map(|&s| Json::Num(s)).collect())),
                ("repeat", Json::Num(exploration.repeat)),
                ("jobs", Json::Num(jobs as u64)),
                ("cpus", Json::Arr(cpus[..jobs].iter().map(|&c| Json::Num(c as u64)).collect())),
                ("out", Json::str(exploration.out.display().to_string())),
                ("cwd", Json::str(std::env::current_dir()?.display().to_string())),
                ("command", Json::str(invocation)),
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
    fn one_cpu_per_core_comes_before_any_second_hyperthread() {
        // Siblings 0 and 6, 1 and 7, 2 and 8, as on the tested host.
        let cpus: Vec<(usize, u32, u32)> = (0..9).map(|c| (c, 0, (c % 6) as u32)).collect();
        let (order, cores) = order_cpus(&cpus);
        assert_eq!(cores, 6);
        assert_eq!(order, [0, 1, 2, 3, 4, 5, 6, 7, 8]);
        let (order, cores) = order_cpus(&[(8, 0, 2), (2, 0, 2), (3, 0, 3)]);
        assert_eq!((order, cores), (vec![2, 3, 8], 2));
    }

    #[test]
    fn words_are_quoted_for_the_shell() {
        assert_eq!(quote("--seed"), "--seed");
        assert_eq!(quote("out/a.json"), "out/a.json");
        assert_eq!(quote("echo hi"), "'echo hi'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote(""), "''");
    }
}
