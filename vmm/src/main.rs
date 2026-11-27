//! seedvm: a deterministic VMM for a single-vCPU Linux guest on stock KVM.

mod block;
mod boot;
mod cmos;
mod codec;
mod counters;
mod cpuid;
mod exact;
mod machine;
mod memdiff;
mod msr;
mod pic;
mod rng;
mod schedule;
mod snapshot;
mod symbols;
mod timer;
mod trace;
mod vmm;
mod vtime;
mod walltime;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::schedule::StallPlan;

const USAGE: &str = "usage:
  seedvm run --kernel VMLINUX --initramfs CPIO --seed N [--memory MIB] [--disk IMAGE] [--cpu N]
            [--timer-slack NS] [--probe-gap BRANCHES] [--snapshot-at BRANCH,...] [--snapshots DIR]
            [--stalls SEED:GAP:MAX_NS] [--log FILE] [--memory-dump FILE] [--end-hashes] [--append ARGS]
  seedvm resume --kernel VMLINUX --snapshot DIR [--disk IMAGE] [--cpu N] [--snapshot-at BRANCH,...]
            [--snapshots DIR] [--stalls SEED:GAP:MAX_NS] [--log FILE] [--memory-dump FILE] [--end-hashes]
  seedvm index IMAGE
  seedvm diff LOG_A LOG_B
  seedvm memdiff DUMP_A DUMP_B
  seedvm console LOG OUTPUT
  seedvm exits LOG";

fn parse_stalls(value: &str) -> Result<StallPlan> {
    let parts: Vec<&str> = value.split(':').collect();
    let [seed, gap, max] = parts.as_slice() else { bail!("--stalls takes SEED:GAP:MAX_NS") };
    let plan = StallPlan { seed: seed.parse()?, mean_gap: gap.parse()?, max_ns: max.parse()? };
    if plan.mean_gap == 0 || plan.max_ns == 0 {
        bail!("--stalls needs a gap and a maximum above zero");
    }
    Ok(plan)
}

fn parse_run(resume: bool, mut args: impl Iterator<Item = String>) -> Result<vmm::RunArgs> {
    let (mut kernel, mut initramfs, mut seed, mut snapshot) = (None, None, None, None);
    let (mut probe_gap, mut append, mut memory_mib) = (None, String::new(), 256u64);
    let mut timer_slack = timer::DEFAULT_SLACK;
    let mut run = vmm::RunArgs {
        start: vmm::Start::Resume { snapshot: PathBuf::new() },
        kernel: PathBuf::new(),
        disk: None,
        cpu: 2,
        log: None,
        memory_dump: None,
        snapshot_at: Vec::new(),
        snapshots: None,
        stalls: None,
        end_hashes: false,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().with_context(|| format!("{flag} needs a value"));
        match (resume, flag.as_str()) {
            (_, "--kernel") => kernel = Some(PathBuf::from(value()?)),
            (_, "--disk") => run.disk = Some(PathBuf::from(value()?)),
            (false, "--memory") => memory_mib = value()?.parse().context("--memory")?,
            (_, "--cpu") => run.cpu = value()?.parse().context("--cpu")?,
            (_, "--log") => run.log = Some(PathBuf::from(value()?)),
            (_, "--memory-dump") => run.memory_dump = Some(PathBuf::from(value()?)),
            (_, "--snapshots") => run.snapshots = Some(PathBuf::from(value()?)),
            (_, "--stalls") => run.stalls = Some(parse_stalls(&value()?)?),
            (_, "--end-hashes") => run.end_hashes = true,
            (false, "--initramfs") => initramfs = Some(PathBuf::from(value()?)),
            (false, "--seed") => seed = Some(value()?.parse().context("--seed")?),
            (false, "--append") => append = value()?,
            (false, "--probe-gap") => probe_gap = Some(value()?.parse().context("--probe-gap")?),
            (false, "--timer-slack") => {
                timer_slack = value()?.parse().context("--timer-slack")?;
                if timer_slack > timer::MAX_SLACK {
                    bail!("--timer-slack is at most {} ns", timer::MAX_SLACK);
                }
            }
            (true, "--timer-slack") => {
                bail!("--timer-slack belongs to the run: a resume continues with its snapshot's")
            }
            (_, "--snapshot-at") => {
                run.snapshot_at =
                    value()?.split(',').map(|b| b.parse().context("--snapshot-at")).collect::<Result<Vec<u64>>>()?
            }
            (true, "--snapshot") => snapshot = Some(PathBuf::from(value()?)),
            _ => bail!("unknown option {flag}\n{USAGE}"),
        }
    }
    run.kernel = kernel.context("--kernel is required")?;
    run.start = if resume {
        vmm::Start::Resume { snapshot: snapshot.context("--snapshot is required")? }
    } else {
        vmm::Start::Boot {
            initramfs: initramfs.context("--initramfs is required")?,
            seed: seed.context("--seed is required")?,
            append,
            probe_gap,
            memory: memory_mib << 20,
            timer_slack,
        }
    };
    Ok(run)
}

fn real_main() -> Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some(command @ ("run" | "resume")) => {
            let s = vmm::run(&parse_run(command == "resume", args)?)?;
            let hashes = match &s.hashes {
                Some(h) => format!(
                    "memory={} disk={} ",
                    blake3::Hash::from(h.memory).to_hex(),
                    h.disk.map_or("none".to_string(), |d| d.to_hex().to_string())
                ),
                None => String::new(),
            };
            let written = match s.disk_written {
                Some((flushed, pending)) => format!("disk_flushed={flushed} disk_unflushed={pending} "),
                None => String::new(),
            };
            eprintln!(
                "seedvm: exits={} host_exits={} trace={} trace_without_stops={} branches={} instructions={} vtime_ns={} \
                 skipped_ns={} timer_slack_ns={} {hashes}{written}console_from={} wall_ms={} {}",
                s.exits,
                s.host_exits,
                blake3::Hash::from(s.trace).to_hex(),
                blake3::Hash::from(s.trace_without_stops).to_hex(),
                s.branches,
                s.instructions,
                s.vtime,
                s.skipped,
                s.timer_slack,
                s.console_from,
                s.wall.as_millis(),
                s.host
            );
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
            trace::console(log.as_ref(), output.as_ref())?;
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
            ExitCode::from(2)
        }
    }
}
