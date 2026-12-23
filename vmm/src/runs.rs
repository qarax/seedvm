//! Runs of seedvm as processes of their own, several at once, each pinned to
//! a CPU of its own: what explore and pinpoint share. A run's files go to a
//! directory named for it.
//!
//! CPUs come from this process's affinity mask: one per physical core first,
//! then the cores' second hyperthreads. Without --jobs, there are as many jobs
//! as physical cores, or as fit in free memory if fewer; an explicit --jobs
//! that does not fit is refused, saying how many would. Each run makes the
//! doctor's checks too, but alone; the sum is checked here, once.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Command as Process, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::report::Json;
use crate::{ERROR_EXIT, doctor, vmm};

/// Options of `seedvm run` and `resume` that are set for each run.
const PER_RUN: [&str; 6] = ["--cpu", "--result", "--console", "--stdout", "--stderr", "--log"];
/// Options refused: a run's result and output are kept, nothing more, and no
/// run ever reads a snapshot another is still writing.
const REFUSED: [&str; 4] = ["--snapshot-at", "--snapshots", "--memory-dump", "--disk-log"];
/// Every verdict a run can end with (vmm::Verdict), success first.
pub const VERDICTS: [&str; 7] = ["success", "failed", "error", "timeout", "stuck_idle", "idle_timeout", "kernel_panic"];

/// `arg` as a shell word.
pub fn quote(arg: &str) -> String {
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

/// How a run ended, from its result (or, if it left none, from its exit).
pub struct Outcome {
    pub cpu: usize,
    pub wall_ms: u64,
    pub verdict: &'static str,
    pub exit_code: u64,
    pub status: Json,
    pub trace: Option<String>,
    pub vtime_ns: Option<u64>,
    pub error: Option<String>,
}

impl Outcome {
    /// Whether another run ended as this one: the same verdict, and the same
    /// status of the command.
    pub fn same_end(&self, other: &Outcome) -> bool {
        self.verdict == other.verdict && status_text(&self.status) == status_text(&other.status)
    }

    /// How it ended, for a document.
    pub fn ended(&self) -> Vec<(&'static str, Json)> {
        vec![
            ("verdict", Json::str(self.verdict)),
            ("exit_code", Json::Num(self.exit_code)),
            ("status", self.status.clone()),
        ]
    }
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

pub fn status_text(status: &Json) -> String {
    match status {
        Json::Obj(fields) => fields.iter().map(|(k, v)| format!("{k} {}", v.to_json())).collect::<Vec<_>>().join(", "),
        _ => "none".to_string(),
    }
}

/// What the runs have in common, from a command line: `run`'s options, or with
/// --snapshot `resume`'s, and where and how many at once they go.
pub struct Options {
    /// How seedvm was invoked, for the command lines, and with what.
    program: String,
    pub invocation: String,
    pub snapshot: Option<PathBuf>,
    /// The run options given, passed to every run.
    pass: Vec<String>,
    command: Option<Vec<String>>,
    pub out: PathBuf,
    jobs: Option<usize>,
}

impl Options {
    /// Parses what follows `subcommand`. `own` is given each option and its
    /// value first, and says whether it is one of the subcommand's own.
    pub fn parse(
        program: String,
        subcommand: &str,
        args: Vec<String>,
        mut own: impl FnMut(&str, &str) -> Result<bool>,
    ) -> Result<Self> {
        let words = [program.as_str(), subcommand].into_iter().chain(args.iter().map(String::as_str));
        let invocation = words.map(quote).collect::<Vec<_>>().join(" ");
        let (mut jobs, mut out, mut snapshot, mut command) = (None, None, None, None);
        let mut pass = Vec::new();
        let mut it = args.into_iter();
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--" => {
                    command = Some(it.by_ref().collect::<Vec<_>>());
                    break;
                }
                "--end-hashes" => {
                    pass.push(flag);
                    continue;
                }
                f if !f.starts_with("--") => bail!("unexpected {flag:?}\n{}", crate::USAGE),
                f if PER_RUN.contains(&f) => bail!("{f}: {subcommand} sets it for each run"),
                f if REFUSED.contains(&f) => bail!(
                    "{f}: {subcommand} keeps each run's result and output only; reproduce a run with seedvm run for more"
                ),
                _ => {}
            }
            let value = it.next().with_context(|| format!("{flag} needs a value"))?;
            if own(&flag, &value)? {
                continue;
            }
            match flag.as_str() {
                "--jobs" => match value.parse().context("--jobs")? {
                    0 => bail!("--jobs must be 1 or more"),
                    n => jobs = Some(n),
                },
                "--out" => out = Some(PathBuf::from(value)),
                "--snapshot" => snapshot = Some(PathBuf::from(value)),
                _ => pass.extend([flag, value]),
            }
        }
        let out = out.context("--out DIR is required: each run's result and output go there")?;
        Ok(Options { program, invocation, snapshot, pass, command, out, jobs })
    }

    pub fn mode(&self) -> &'static str {
        if self.snapshot.is_some() { "resume" } else { "run" }
    }

    /// Whether the run options have `flag`.
    pub fn given(&self, flag: &str) -> bool {
        self.pass.iter().any(|a| a == flag)
    }

    /// A run's options after the mode, as `seedvm run` or `resume` takes
    /// them, `own` its own among them: everything but where its files go and
    /// its CPU.
    pub fn run_args(&self, own: &[String]) -> Vec<String> {
        let snapshot = self.snapshot.iter().flat_map(|dir| ["--snapshot".to_string(), dir.display().to_string()]);
        let command = self.command.iter().flat_map(|c| std::iter::once("--".to_string()).chain(c.iter().cloned()));
        snapshot.chain(self.pass.iter().cloned()).chain(own.iter().cloned()).chain(command).collect()
    }

    /// The options of the runs that look at what these left, as `sh -c script`:
    /// the same but for the options in `without`.
    pub fn check(&self, script: &str, without: &[&str]) -> Options {
        let mut pass = Vec::new();
        let mut it = self.pass.iter();
        while let Some(flag) = it.next() {
            let value = (flag != "--end-hashes").then(|| it.next().expect("an option's value"));
            if !without.contains(&flag.as_str()) {
                pass.extend([Some(flag), value].into_iter().flatten().cloned());
            }
        }
        let command = Some(["sh", "-c", script].map(str::to_string).to_vec());
        Options {
            program: self.program.clone(),
            invocation: self.invocation.clone(),
            snapshot: None,
            pass,
            command,
            out: self.out.clone(),
            jobs: self.jobs,
        }
    }

    /// The command line of the run with `own` among its options.
    pub fn reproduce(&self, own: &[String]) -> String {
        self.line(self.mode(), own)
    }

    /// The command line that opens that run in the debugger.
    pub fn debug(&self, own: &[String]) -> String {
        self.line("gdb", own)
    }

    fn line(&self, subcommand: &str, own: &[String]) -> String {
        let args = self.run_args(own);
        let words = [self.program.as_str(), subcommand].into_iter().chain(args.iter().map(String::as_str));
        words.map(quote).collect::<Vec<_>>().join(" ")
    }
}

/// One run to make.
pub struct Job {
    /// Of its directory.
    pub name: String,
    /// Its options (`Options::run_args`).
    pub args: Vec<String>,
}

/// Where runs with some common options go: each job has a CPU.
pub struct Runs<'a> {
    options: &'a Options,
    exe: PathBuf,
    cpus: Vec<usize>,
    /// How many `make` has made.
    made: Cell<u64>,
}

impl<'a> Runs<'a> {
    /// Checks the options (as those of a run with `own` among its options:
    /// every run's need the same) and the host, and picks how many go at once
    /// of the `most` there can be, and where.
    pub fn prepare(options: &'a Options, own: &[String], most: usize) -> Result<Self> {
        let (first, _) = crate::parse_run(options.snapshot.is_some(), options.run_args(own).into_iter())?;
        let (mut cpus, cores) = order_cpus(&topology()?);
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
        let jobs = match options.jobs {
            Some(n) if n > cpus.len() => {
                bail!("--jobs {n}: this process may use {} CPUs (taskset -pc $$)", cpus.len())
            }
            Some(n) if n > fit => return Err(room(n)),
            Some(n) => n,
            None if fit == 0 => return Err(room(1)),
            None => cores.min(fit),
        };
        cpus.truncate(jobs.min(most));

        fs::create_dir_all(&options.out).with_context(|| format!("creating {}", options.out.display()))?;
        if fs::read_dir(&options.out)?.next().is_some() {
            bail!("--out {} is not empty: give a new directory", options.out.display());
        }
        let exe = std::env::current_exe().context("finding seedvm's executable")?;
        Ok(Runs { options, exe, cpus, made: Cell::new(0) })
    }

    /// The CPU of each job.
    pub fn cpus(&self) -> &[usize] {
        &self.cpus
    }

    /// A file of the run named `run`.
    pub fn file(&self, run: &str, name: &str) -> PathBuf {
        self.options.out.join(run).join(name)
    }

    fn spawn(&self, job: &Job, cpu: usize) -> Result<u32> {
        let dir = self.options.out.join(&job.name);
        fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let own = File::create(self.file(&job.name, "seedvm.err"))?;
        let path = |name: &str| self.file(&job.name, name).display().to_string();
        let child = Process::new(&self.exe)
            .arg(self.options.mode())
            .args(["--cpu", &cpu.to_string(), "--result", &path("result.json"), "--console", &path("console")])
            .args(["--stdout", &path("stdout"), "--stderr", &path("stderr")])
            .args(&job.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(own)
            .spawn()
            .with_context(|| format!("starting {}", self.exe.display()))?;
        Ok(child.id())
    }

    /// A run's files, for a document.
    pub fn files(&self, run: &str) -> Vec<(&'static str, Json)> {
        let file = |f: &str| Json::str(self.file(run, f).display().to_string());
        vec![
            ("result", file("result.json")),
            ("stdout", file("stdout")),
            ("stderr", file("stderr")),
            ("console", file("console")),
        ]
    }

    /// The result of the run named `run`, if it left one.
    pub fn result(&self, run: &str) -> Result<Option<Value>> {
        let path = self.file(run, "result.json");
        let Ok(text) = fs::read_to_string(&path) else { return Ok(None) };
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display())).map(Some)
    }

    /// How a run ended. Its result is the record; a run that left none (it
    /// was killed, say) is an error with what it said on stderr.
    fn outcome(&self, job: &Job, cpu: usize, wall_ms: u64, wait_status: libc::c_int) -> Result<Outcome> {
        let Some(v) = self.result(&job.name)? else {
            let said = fs::read_to_string(self.file(&job.name, "seedvm.err")).unwrap_or_default();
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

    /// Makes every run, as many at once as there are CPUs; how each ended.
    /// Each job keeps its CPU; a run that ends frees it for the next.
    pub fn run(&self, jobs: &[Job]) -> Result<Vec<Outcome>> {
        let mut idle: Vec<usize> = self.cpus.iter().rev().copied().collect();
        let mut next = 0;
        let mut running: HashMap<u32, (usize, usize, Instant)> = HashMap::new();
        let mut outcomes: Vec<Option<Outcome>> = jobs.iter().map(|_| None).collect();
        loop {
            while next < jobs.len()
                && let Some(cpu) = idle.pop()
            {
                let pid = self.spawn(&jobs[next], cpu)?;
                running.insert(pid, (next, cpu, Instant::now()));
                next += 1;
            }
            if running.is_empty() {
                break;
            }
            let (pid, status) = wait_any()?;
            let (i, cpu, started) = running.remove(&pid).context("waited for a process seedvm did not start")?;
            let wall_ms = started.elapsed().as_millis() as u64;
            outcomes[i] = Some(self.outcome(&jobs[i], cpu, wall_ms, status)?);
            idle.push(cpu);
        }
        Ok(outcomes.into_iter().map(|o| o.expect("every run ended")).collect())
    }

    /// As `run`, for runs that must all get to a verdict: an error of one is
    /// an error.
    pub fn make(&self, jobs: &[Job]) -> Result<Vec<Outcome>> {
        let outcomes = self.run(jobs)?;
        self.made.set(self.made.get() + jobs.len() as u64);
        match jobs.iter().zip(&outcomes).find(|(_, o)| o.verdict == "error") {
            Some((job, o)) => bail!("the run {}: {}", job.name, o.error.as_deref().unwrap_or("failed to run")),
            None => Ok(outcomes),
        }
    }

    pub fn made(&self) -> u64 {
        self.made.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn options_are_sorted_into_the_runs_the_jobs_and_the_subcommands() {
        let args = "--mine 3 --memory 512 --end-hashes --jobs 2 --out o --disk d -- sh -c x";
        let args = args.split(' ').map(str::to_string).collect::<Vec<_>>();
        let mut mine = None;
        let o = Options::parse("seedvm".into(), "explore", args, |flag, value| {
            Ok(flag == "--mine" && mine.replace(value.to_string()).is_none())
        })
        .unwrap();
        assert_eq!((mine.as_deref(), o.jobs, o.mode()), (Some("3"), Some(2), "run"));
        assert!(o.given("--disk") && !o.given("--mine"));
        let own = ["--seed".to_string(), "1".to_string()];
        assert_eq!(o.reproduce(&own), "seedvm run --memory 512 --end-hashes --disk d --seed 1 -- sh -c x");
        assert_eq!(o.debug(&own), "seedvm gdb --memory 512 --end-hashes --disk d --seed 1 -- sh -c x");
        let check = o.check("test -s /a", &["--memory"]);
        assert_eq!(check.reproduce(&own), "seedvm run --end-hashes --disk d --seed 1 -- sh -c 'test -s /a'");
        let parse = |args: &str| {
            let args = args.split(' ').map(str::to_string).collect();
            Options::parse("seedvm".into(), "explore", args, |_, _| Ok(false))
        };
        assert!(parse("--out o --cpu 1").is_err());
        assert!(parse("--out o --snapshots d").is_err());
        assert!(parse("--memory 512").is_err(), "no --out");
        assert!(parse("--out o --jobs 0").is_err());
    }
}
