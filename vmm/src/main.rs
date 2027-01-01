//! seedvm: a deterministic VMM for a single-vCPU Linux guest on stock KVM.

mod agent;
mod block;
mod boot;
mod cmos;
mod codec;
mod counters;
mod cpuid;
mod disklog;
mod doctor;
mod exact;
mod explain;
mod explore;
mod ext4;
mod gdb;
mod image;
mod introspect;
mod leap;
mod machine;
mod memdiff;
mod msr;
mod net;
mod pause;
mod pic;
mod pinpoint;
mod powercut;
mod replay;
mod report;
mod rng;
mod run;
mod runs;
mod schedule;
mod snapshot;
mod symbols;
mod timer;
mod trace;
mod vmm;
mod vtime;
mod walltime;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::report::Json;
use crate::schedule::{Fault, FaultPlan};

const USAGE: &str = "usage:
  seedvm run [--kernel VMLINUX] [--initramfs CPIO] --seed N [--memory MIB] [--disk IMAGE | --image IMAGE] [--cpu N]
            [--nodes N] [--timer-slack DURATION] [--max-virtual-time DURATION] [--max-idle-time DURATION]
            [--stalls SEED:GAP:MAX] [--pauses SEED:GAP:MAX] [--partitions SEED:GAP:MAX]
            [--faults-until BRANCH] [--explain BRANCH]
            [--probe-gap BRANCHES] [--margin BRANCHES] [--snapshot-at BRANCH,...]... [--snapshots DIR]
            [--log FILE] [--memory-dump FILE] [--end-hashes] [--result FILE] [--console FILE] [--stdout FILE]
            [--stderr FILE] [--append ARGS] [--env KEY=VALUE]... [--workdir DIR] [--disk-log FILE]
            [--after-cut CUT] [-- COMMAND [ARGS...]]
  seedvm resume [--kernel VMLINUX] --snapshot DIR [--disk IMAGE | --image IMAGE] [--cpu N]
            [--max-virtual-time DURATION] [--max-idle-time DURATION]
            [--stalls SEED:GAP:MAX] [--pauses SEED:GAP:MAX] [--partitions SEED:GAP:MAX]
            [--faults-until BRANCH] [--explain BRANCH] [--margin BRANCHES]
            [--snapshot-at BRANCH,...]... [--snapshots DIR] [--log FILE] [--memory-dump FILE] [--end-hashes]
            [--result FILE] [--console FILE] [--stdout FILE] [--stderr FILE]
  seedvm explore (--seeds SEEDS | --stall-seeds SEEDS --stall-gap BRANCHES --stall-max DURATION |
            --pause-seeds SEEDS --pause-gap BRANCHES --pause-max DURATION |
            --partition-seeds SEEDS --partition-gap BRANCHES --partition-max DURATION)
            [--snapshot DIR] [--repeat N] [--jobs N] --out DIR [run options...] [-- COMMAND [ARGS...]]
  seedvm pinpoint [--snapshot DIR] [--jobs N] --out DIR [run options...] [-- COMMAND [ARGS...]]
  seedvm gdb [--at BRANCH | --at end] [--pid PID] [--batch] [--ex GDB_COMMAND]... [--snapshot DIR]
            [run options...] [-- COMMAND [ARGS...]]
  seedvm gdbserver [--at BRANCH | --at end] [--pid PID] [--snapshot DIR] [run options...] [-- COMMAND [ARGS...]]
  seedvm powercut --cut-seeds SEEDS --check SCRIPT [--check-time DURATION] [--jobs N] --out DIR
            [run options...] [-- COMMAND [ARGS...]]
  seedvm image import SOURCE IMAGE [--size MIB] [--add HOST:GUEST]...
  seedvm install-guest VMLINUX INITRAMFS
  seedvm doctor [--kernel VMLINUX] [--initramfs CPIO] [--memory MIB] [--result FILE]
  seedvm index IMAGE
  seedvm diff LOG_A LOG_B
  seedvm memdiff DUMP_A DUMP_B
  seedvm console LOG OUTPUT
  seedvm exits LOG

A DURATION is a number of nanoseconds, or a number with ns, us, ms or s, and so is the
MAX of --stalls, --pauses and --partitions; their GAP is in branches. SEEDS is a list of
numbers and ranges, such as 1..32,40.";

/// The process's exit code for a seedvm error (usage, environment, a
/// determinism violation); run and resume otherwise exit with their
/// verdict's (vmm::Verdict::exit_code).
const ERROR_EXIT: u8 = 2;

/// --stalls, --pauses or --partitions SEED:GAP:MAX.
fn parse_faults(flag: &str, fault: Fault, value: &str) -> Result<FaultPlan> {
    let parts: Vec<&str> = value.split(':').collect();
    let [seed, gap, max] = parts.as_slice() else { bail!("{flag} takes SEED:GAP:MAX") };
    let seed = seed.parse().with_context(|| format!("{flag}: {seed:?} is not a seed"))?;
    Ok(FaultPlan { seed, mean_gap: parse_gap(flag, gap)?, max_ns: parse_longest(flag, fault, max)? })
}

/// The longest a fault may last, as a fault's plan and explore take it.
fn parse_longest(flag: &str, fault: Fault, value: &str) -> Result<u64> {
    let ns = parse_duration(flag, value)?;
    if ns == 0 || ns > fault.longest() {
        bail!("{flag} {value}: a {} lasts from 1 to {} ns", fault.name(), fault.longest());
    }
    Ok(ns)
}

/// A mean gap in branches, for --probe-gap or a fault (schedule.rs).
fn parse_gap(flag: &str, value: &str) -> Result<u64> {
    let gap = value.parse().with_context(|| format!("{flag}: {value:?} is not a number of branches"))?;
    schedule::check_gap(gap).with_context(|| format!("{flag} {value}"))?;
    Ok(gap)
}

/// --memory MIB, as bytes.
fn parse_memory(value: &str) -> Result<u64> {
    boot::memory_bytes(value.parse().with_context(|| format!("--memory {value:?} is not a number of MiB"))?)
}

/// A duration in nanoseconds: a number, optionally ending in ns, us, ms or s.
fn parse_duration(flag: &str, value: &str) -> Result<u64> {
    let (number, unit) = [("ns", 1), ("us", 1_000), ("ms", 1_000_000), ("s", 1_000_000_000)]
        .into_iter()
        .find_map(|(suffix, unit)| value.strip_suffix(suffix).map(|n| (n, unit)))
        .unwrap_or((value, 1));
    let n: u64 = number.parse().with_context(|| format!("{flag} {value:?} is not a duration"))?;
    n.checked_mul(unit).with_context(|| format!("{flag} {value:?} is too long"))
}

/// Where `seedvm install-guest` puts the guest kernel and initramfs, and
/// where run and resume find them without --kernel and --initramfs:
/// $SEEDVM_HOME, else $XDG_DATA_HOME/seedvm, else ~/.local/share/seedvm.
fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("SEEDVM_HOME") {
        return Ok(dir.into());
    }
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("seedvm"));
    }
    let home = std::env::var_os("HOME").context("neither SEEDVM_HOME nor HOME is set")?;
    Ok(PathBuf::from(home).join(".local/share/seedvm"))
}

const GUEST_FILES: [&str; 2] = ["vmlinux", "initramfs.cpio"];

/// The guest's RAM without --memory.
const DEFAULT_MEMORY_MIB: u64 = 256;

/// Where the guest file `name` (one of GUEST_FILES) is installed; the
/// doctor's checks (doctor.rs) find out whether it is there.
fn installed(name: &str) -> Result<PathBuf> {
    Ok(data_dir()?.join(name))
}

/// `seedvm install-guest`: copies the guest kernel and initramfs into the
/// data directory.
fn install_guest(kernel: &Path, initramfs: &Path) -> Result<()> {
    let dir = data_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    for (source, name) in [kernel, initramfs].into_iter().zip(GUEST_FILES) {
        let (part, target) = (dir.join(format!("{name}.part")), dir.join(name));
        std::fs::copy(source, &part).with_context(|| format!("copying {} to {}", source.display(), part.display()))?;
        std::fs::rename(&part, &target)
            .with_context(|| format!("renaming {} to {}", part.display(), target.display()))?;
        eprintln!("seedvm: installed {}", target.display());
    }
    Ok(())
}

/// The run's arguments, and where its result goes.
fn parse_run(resume: bool, mut args: impl Iterator<Item = String>) -> Result<(vmm::RunArgs, Option<PathBuf>)> {
    let (mut kernel, mut initramfs, mut seed, mut snapshot, mut image) = (None, None, None, None, None);
    let (mut probe_gap, mut append, mut memory) = (None, String::new(), DEFAULT_MEMORY_MIB << 20);
    let (mut timer_slack, mut result, mut env, mut workdir, mut command) =
        (timer::DEFAULT_SLACK, None, Vec::new(), None, None);
    let (mut after, mut disk_log, mut nodes) = (None, None, None);
    let mut run = vmm::RunArgs {
        start: vmm::Start::Resume { snapshot: PathBuf::new() },
        kernel: PathBuf::new(),
        disk: None,
        cpu: vmm::current_cpu()?,
        margin: exact::MARGIN,
        log: None,
        memory_dump: None,
        snapshot_at: Vec::new(),
        snapshots: None,
        faults: Vec::new(),
        faults_until: None,
        explain: None,
        end_hashes: false,
        max_virtual_time: None,
        max_idle_time: vmm::DEFAULT_MAX_IDLE_TIME,
        console: None,
        stdout: None,
        stderr: None,
    };
    while let Some(flag) = args.next() {
        if flag == "--" && !resume {
            command = Some(args.by_ref().collect::<Vec<_>>());
            break;
        }
        let mut value = || args.next().with_context(|| format!("{flag} needs a value"));
        match (resume, flag.as_str()) {
            (_, "--kernel") => kernel = Some(PathBuf::from(value()?)),
            (_, "--disk") => run.disk = Some(PathBuf::from(value()?)),
            (_, "--image") => image = Some(PathBuf::from(value()?)),
            (false, "--memory") => memory = parse_memory(&value()?)?,
            (_, "--cpu") => run.cpu = value()?.parse().context("--cpu")?,
            (_, "--margin") => {
                run.margin = value()?.parse().context("--margin")?;
                if !(1..=exact::WIDE_MARGIN).contains(&run.margin) {
                    bail!("--margin is from 1 to {} branches", exact::WIDE_MARGIN);
                }
            }
            (_, "--log") => run.log = Some(PathBuf::from(value()?)),
            (_, "--memory-dump") => run.memory_dump = Some(PathBuf::from(value()?)),
            (_, "--snapshots") => run.snapshots = Some(PathBuf::from(value()?)),
            (_, "--stalls") => run.faults.push((Fault::Stall, parse_faults(&flag, Fault::Stall, &value()?)?)),
            (_, "--pauses") => run.faults.push((Fault::Pause, parse_faults(&flag, Fault::Pause, &value()?)?)),
            (_, "--partitions") => {
                run.faults.push((Fault::Partition, parse_faults(&flag, Fault::Partition, &value()?)?))
            }
            (_, "--faults-until") => run.faults_until = Some(value()?.parse().context("--faults-until")?),
            (_, "--explain") => run.explain = Some(value()?.parse().context("--explain")?),
            (_, "--end-hashes") => run.end_hashes = true,
            (_, "--max-virtual-time") => run.max_virtual_time = Some(parse_duration(&flag, &value()?)?),
            (_, "--max-idle-time") => run.max_idle_time = parse_duration(&flag, &value()?)?,
            (_, "--result") => result = Some(PathBuf::from(value()?)),
            (_, "--console") => run.console = Some(PathBuf::from(value()?)),
            (_, "--stdout") => run.stdout = Some(PathBuf::from(value()?)),
            (_, "--stderr") => run.stderr = Some(PathBuf::from(value()?)),
            (false, "--initramfs") => initramfs = Some(PathBuf::from(value()?)),
            (false, "--seed") => seed = Some(value()?.parse().context("--seed")?),
            (false, "--append") => append = value()?,
            (false, "--probe-gap") => probe_gap = Some(parse_gap("--probe-gap", &value()?)?),
            (false, "--env") => env.push(value()?),
            (false, "--workdir") => workdir = Some(value()?),
            (false, "--nodes") => nodes = Some(value()?.parse::<u8>().context("--nodes")?),
            (false, "--timer-slack") => {
                timer_slack = parse_duration(&flag, &value()?)?;
                timer::check_slack(timer_slack).context("--timer-slack")?;
            }
            (false, "--after-cut") => after = Some(powercut::Cut::load(value()?.as_ref())?),
            (false, "--disk-log") => disk_log = Some(PathBuf::from(value()?)),
            (true, "--disk-log") => bail!("{flag}: a log starts with the run, so a resume cannot have one"),
            (true, "--timer-slack" | "--env" | "--workdir" | "--nodes" | "--") => {
                bail!("{flag} belongs to the run: a resume continues with its snapshot's")
            }
            // The lists of several add up: one argument holds at most 128 KiB.
            (_, "--snapshot-at") => {
                for at in value()?.split(',') {
                    run.snapshot_at.push(at.parse().context("--snapshot-at")?);
                }
            }
            (true, "--snapshot") => snapshot = Some(PathBuf::from(value()?)),
            _ => bail!("unknown option {flag}\n{USAGE}"),
        }
    }
    run.kernel = kernel.map_or_else(|| installed(GUEST_FILES[0]), Ok)?;
    if let Some(image) = &image {
        if run.disk.is_some() {
            bail!("--image is the disk too: give --image or --disk, not both");
        }
        run.disk = Some(image.clone());
    }
    run.start = if resume {
        vmm::Start::Resume { snapshot: snapshot.context("--snapshot is required")? }
    } else {
        // An image (--image) brings its own command, environment, working
        // directory and user; a bare disk (--disk) brings none.
        let config = image.as_deref().map(image::Config::load).transpose()?;
        let command = match (command, config) {
            (None, None) if !env.is_empty() || workdir.is_some() => {
                bail!("--env and --workdir need a command (-- COMMAND) or an image (--image)")
            }
            (None, None) => None,
            (Some(argv), None) => {
                if run.disk.is_none() {
                    bail!("a command runs in a root image: give one with --disk or --image");
                }
                let workdir = workdir.unwrap_or_else(|| "/".to_string());
                Some(run::Command::new(argv, &run::default_env(), &env, workdir, None)?)
            }
            (argv, Some(config)) => {
                let argv = match argv {
                    Some(argv) => argv,
                    None => [config.entrypoint, config.cmd].concat(),
                };
                if argv.is_empty() {
                    bail!("the image has no command of its own (no entrypoint or cmd): give one after --");
                }
                let workdir = workdir.or(config.workdir).unwrap_or_else(|| "/".to_string());
                Some(run::Command::new(argv, &config.env, &env, workdir, config.user)?)
            }
        };
        let command = match (command, nodes) {
            (command, None) => command,
            (Some(command), Some(nodes)) => Some(command.with_nodes(nodes).context("--nodes")?),
            (None, Some(_)) => bail!("--nodes needs a command to run in them (-- COMMAND) or an image (--image)"),
        };
        vmm::Start::Boot {
            initramfs: initramfs.map_or_else(|| installed(GUEST_FILES[1]), Ok)?,
            seed: seed.context("--seed is required")?,
            append,
            probe_gap,
            memory,
            timer_slack,
            command,
            after,
            disk_log,
        }
    };
    Ok((run, result))
}

/// `seedvm run` and `seedvm resume`: the JSON result to `--result` (on an
/// error too), and the verdict's exit code.
fn run_or_resume(resume: bool, args: impl Iterator<Item = String>) -> Result<ExitCode> {
    let (run, result) = parse_run(resume, args)?;
    let write_result = |doc: &Json| -> Result<()> {
        match &result {
            Some(path) => {
                std::fs::write(path, doc.to_json() + "\n").with_context(|| format!("writing {}", path.display()))
            }
            None => Ok(()),
        }
    };
    // The doctor's checks first, so what they find reads the same here.
    let boot = match &run.start {
        vmm::Start::Boot { initramfs, memory, .. } => Some((initramfs.as_path(), *memory)),
        vmm::Start::Resume { .. } => None,
    };
    match doctor::require(doctor::checks(&run.kernel, run.cpu, boot)).and_then(|()| vmm::run(&run)) {
        Ok(finished) => {
            write_result(&finished.report)?;
            Ok(ExitCode::from(finished.verdict.exit_code()))
        }
        Err(e) => {
            write_result(&Json::Obj(vec![
                ("verdict", Json::str("error")),
                ("exit_code", Json::Num(ERROR_EXIT.into())),
                ("error", Json::str(format!("{e:#}"))),
            ]))?;
            Err(e)
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some(command @ ("run" | "resume")) => run_or_resume(command == "resume", args),
        Some("explore") => {
            // How seedvm was invoked, for the command lines explore writes.
            let program = std::env::args().next().unwrap_or_else(|| "seedvm".to_string());
            explore::explore(program, args.collect())
        }
        Some("pinpoint") => {
            let program = std::env::args().next().unwrap_or_else(|| "seedvm".to_string());
            pinpoint::pinpoint(program, args.collect())
        }
        Some("powercut") => {
            let program = std::env::args().next().unwrap_or_else(|| "seedvm".to_string());
            powercut::powercut(program, args.collect())
        }
        Some("gdb") => gdb::gdb(args.collect()),
        Some("gdbserver") => gdb::gdbserver(args.collect()),
        Some("image") => {
            let (Some(verb), Some(source), Some(target)) = (args.next(), args.next(), args.next()) else {
                bail!("{USAGE}")
            };
            if verb != "import" {
                bail!("{USAGE}");
            }
            let (mut size, mut adds) = (None, Vec::new());
            while let Some(flag) = args.next() {
                let mut value = || args.next().with_context(|| format!("{flag} needs a value"));
                match flag.as_str() {
                    "--size" => size = Some(value()?.parse().context("--size")?),
                    "--add" => adds.push(image::Add::parse(&value()?)?),
                    _ => bail!("unknown option {flag}\n{USAGE}"),
                }
            }
            image::import(source.as_ref(), target.as_ref(), size, &adds)?;
            eprintln!("seedvm: wrote {target}, {target}.index and {target}.config");
            Ok(ExitCode::SUCCESS)
        }
        Some("doctor") => {
            let (mut kernel, mut initramfs, mut memory, mut result) = (None, None, DEFAULT_MEMORY_MIB << 20, None);
            while let Some(flag) = args.next() {
                let mut value = || args.next().with_context(|| format!("{flag} needs a value"));
                match flag.as_str() {
                    "--kernel" => kernel = Some(PathBuf::from(value()?)),
                    "--initramfs" => initramfs = Some(PathBuf::from(value()?)),
                    "--memory" => memory = parse_memory(&value()?)?,
                    "--result" => result = Some(PathBuf::from(value()?)),
                    _ => bail!("unknown option {flag}\n{USAGE}"),
                }
            }
            let kernel = kernel.map_or_else(|| installed(GUEST_FILES[0]), Ok)?;
            let initramfs = initramfs.map_or_else(|| installed(GUEST_FILES[1]), Ok)?;
            let checks = doctor::checks(&kernel, vmm::current_cpu()?, Some((&initramfs, memory)));
            for (name, outcome) in &checks {
                match outcome {
                    Ok(found) => println!("ok    {name}: {found}"),
                    Err(p) => println!("FAIL  {name}: {}\n      to fix: {}", p.what, p.fix),
                }
            }
            if let Some(path) = &result {
                let doc = doctor::report(&checks).to_json() + "\n";
                std::fs::write(path, doc).with_context(|| format!("writing {}", path.display()))?;
            }
            Ok(if checks.iter().all(|(_, o)| o.is_ok()) { ExitCode::SUCCESS } else { ExitCode::from(ERROR_EXIT) })
        }
        Some("install-guest") => {
            let (Some(kernel), Some(initramfs), None) = (args.next(), args.next(), args.next()) else {
                bail!("{USAGE}")
            };
            install_guest(kernel.as_ref(), initramfs.as_ref())?;
            Ok(ExitCode::SUCCESS)
        }
        Some("index") => {
            let (Some(image), None) = (args.next(), args.next()) else { bail!("{USAGE}") };
            let index = block::write_index(image.as_ref())?;
            eprintln!("seedvm: wrote {}", index.display());
            Ok(ExitCode::SUCCESS)
        }
        Some("diff") => {
            let (Some(a), Some(b), None) = (args.next(), args.next(), args.next()) else { bail!("{USAGE}") };
            let same = trace::diff(a.as_ref(), b.as_ref())?;
            Ok(if same { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Some("memdiff") => {
            let (Some(a), Some(b), None) = (args.next(), args.next(), args.next()) else { bail!("{USAGE}") };
            let same = memdiff::memdiff(a.as_ref(), b.as_ref())?;
            Ok(if same { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Some("console") => {
            let (Some(log), Some(output), None) = (args.next(), args.next(), args.next()) else { bail!("{USAGE}") };
            trace::console(log.as_ref(), output.as_ref(), &mut std::io::stdout().lock())?;
            Ok(ExitCode::SUCCESS)
        }
        Some("exits") => {
            let (Some(log), None) = (args.next(), args.next()) else { bail!("{USAGE}") };
            trace::exits(log.as_ref())?;
            Ok(ExitCode::SUCCESS)
        }
        _ => bail!("{USAGE}"),
    }
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("seedvm: error: {e:#}");
            ExitCode::from(ERROR_EXIT)
        }
    }
}
