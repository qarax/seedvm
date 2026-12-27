//! PID 1 of the seedvm determinism experiment.
//!
//! Exercises what would expose nondeterminism: clocks, the kernel RNG,
//! instructions that read host state, threads contending on a lock, sleeps,
//! scheduling and CPU-bound work, then `seedvm.scale` soak rounds (see
//! soak.rs; seedvm.scale=N on the kernel command line asks for N). Everything
//! it observes goes to the console; then it powers the machine off.
//!
//! Run as `init child N` it is the worker the soak rounds fork and exec.
//! When the VMM gives it a command (/proc/seedvm-run), it runs that in the
//! root filesystem instead (command.rs). Either way it hands the VMM a wait
//! status (/proc/seedvm-status) before powering off.

mod command;
mod nodes;
mod preempt;
mod soak;

use std::arch::asm;
use std::ffi::CStr;
use std::fs;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const THREADS: u64 = 4;
const ROUNDS: u64 = 6;

fn clock(id: libc::clockid_t) -> (i64, i64) {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: ts is a valid timespec to write into.
    let rc = unsafe { libc::clock_gettime(id, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime({id})");
    (ts.tv_sec, ts.tv_nsec)
}

fn print_clocks(label: &str) {
    for (name, id) in [
        ("realtime", libc::CLOCK_REALTIME),
        ("monotonic", libc::CLOCK_MONOTONIC),
        ("monotonic_raw", libc::CLOCK_MONOTONIC_RAW),
        ("boottime", libc::CLOCK_BOOTTIME),
        ("process_cputime", libc::CLOCK_PROCESS_CPUTIME_ID),
    ] {
        let (s, ns) = clock(id);
        println!("clock {label} {name} {s}.{ns:09}");
    }
}

pub(crate) fn monotonic_ns() -> u64 {
    let (s, ns) = clock(libc::CLOCK_MONOTONIC);
    s as u64 * 1_000_000_000 + ns as u64
}

fn mount_proc() {
    let source = c"proc";
    // SAFETY: all strings are NUL-terminated and outlive the call.
    let rc = unsafe { libc::mount(source.as_ptr(), c"/proc".as_ptr(), source.as_ptr(), 0, std::ptr::null()) };
    assert_eq!(rc, 0, "mount /proc: {}", std::io::Error::last_os_error());
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs `probe` in a child process and reports how the child ended. The
/// instructions probed read host state, so the kernel and the VMM must make
/// each of them fault rather than return a value.
fn probe_instruction(name: &str, probe: fn()) {
    // SAFETY: single-threaded at this point; the child only runs `probe` and exits.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        probe();
        // SAFETY: leaving the child without running the parent's destructors.
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    // SAFETY: waiting for the child we just forked.
    let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(rc, pid, "waitpid");
    let outcome = if libc::WIFSIGNALED(status) {
        // SAFETY: strsignal returns a static string for any signal number.
        let sig = unsafe { CStr::from_ptr(libc::strsignal(libc::WTERMSIG(status))) };
        format!("killed by signal {} ({})", libc::WTERMSIG(status), sig.to_string_lossy())
    } else {
        format!("exited {} (the instruction executed)", libc::WEXITSTATUS(status))
    };
    println!("probe {name}: {outcome}");
}

/// RDTSC in user space: the guest kernel emulates it (patch 0005) with
/// virtual time, so two reads differ by the work between them.
fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: reads EDX:EAX.
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    u64::from(hi) << 32 | u64::from(lo)
}

fn probe_rdtscp() {
    // SAFETY: reads EDX:EAX and ECX.
    unsafe { asm!("rdtscp", out("eax") _, out("edx") _, out("ecx") _, options(nomem, nostack)) };
}

fn probe_rdpid() {
    // SAFETY: reads one register.
    unsafe { asm!("rdpid {}", out(reg) _, options(nomem, nostack)) };
}

fn probe_rdrand() {
    // SAFETY: reads one register.
    unsafe { asm!("rdrand {}", out(reg) _, options(nomem, nostack)) };
}

fn probe_rdseed() {
    // SAFETY: reads one register.
    unsafe { asm!("rdseed {}", out(reg) _, options(nomem, nostack)) };
}

/// A deterministic CPU-bound workload: an xorshift chain folded into a sum.
pub(crate) fn crunch(seed: u64, rounds: u64) -> u64 {
    let mut x = seed | 1;
    let mut acc = 0u64;
    for i in 0..rounds {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if x.is_multiple_of(3) {
            acc = acc.wrapping_add(x.rotate_left((i % 64) as u32));
        } else {
            acc ^= x;
        }
    }
    acc
}

fn contend() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let start = monotonic_ns();
    let mut handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let log = Arc::clone(&log);
            thread::spawn(move || {
                let mut contended = 0;
                for round in 0..ROUNDS {
                    {
                        let mut log = match log.try_lock() {
                            Ok(guard) => guard,
                            Err(_) => {
                                contended += 1;
                                log.lock().unwrap()
                            }
                        };
                        let value = crunch(t * 1000 + round, 20_000);
                        // Give the CPU away while holding the lock, so the
                        // others find it taken and block on it.
                        match round % 3 {
                            0 => thread::yield_now(),
                            1 => thread::sleep(Duration::from_micros(300 * (t + 1))),
                            _ => {}
                        }
                        log.push((t, round, monotonic_ns() - start, value));
                    }
                    thread::sleep(Duration::from_micros(500 * (t + 1) * (round % 3 + 1)));
                }
                contended
            })
        })
        .collect();
    // Unlocked CPU-bound work competing with the sleepers for the one CPU.
    handles.push(thread::spawn(|| crunch(7, 2_000_000) & 0xff));
    let results: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for (t, round, at, value) in log.lock().unwrap().iter() {
        println!("lock thread={t} round={round} at_ns={at} value={value:016x}");
    }
    println!(
        "lock contended acquisitions per thread {:?}, cruncher {:#x}",
        &results[..THREADS as usize],
        results[THREADS as usize]
    );
}

fn sleeps() {
    for us in [1u64, 10, 100, 1_000, 15_000, 120_000] {
        let before = monotonic_ns();
        thread::sleep(Duration::from_micros(us));
        println!("sleep {us}us took {}ns", monotonic_ns() - before);
    }
}

/// The value of `key=` on the kernel command line.
fn cmdline_value(key: &str) -> Option<String> {
    let cmdline = fs::read_to_string("/proc/cmdline").unwrap();
    cmdline.split_whitespace().find_map(|arg| arg.strip_prefix(key)?.strip_prefix('=')).map(str::to_string)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let [_, mode, round] = args.as_slice() {
        assert_eq!(mode, "child", "unknown arguments {args:?}");
        soak::child_main(round.parse().unwrap());
        return;
    }
    println!("seedvm-init: start");
    mount_proc();
    let description = fs::read("/proc/seedvm-run").unwrap();
    let status = if description.is_empty() {
        experiment();
        0
    } else {
        command::run(&command::parse(&description))
    };
    // After command::run this is the root filesystem's /proc, which it mounted.
    fs::write("/proc/seedvm-status", status.to_string()).unwrap();
    println!("seedvm-init: powering off");
    std::io::stdout().flush().unwrap();
    // SAFETY: plain syscalls; reboot does not return when it succeeds.
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_POWER_OFF);
    }
    panic!("reboot(RB_POWER_OFF): {}", std::io::Error::last_os_error());
}

/// The built-in experiment: seedvm.scale=N on the kernel command line asks
/// for N soak rounds (none without it).
fn experiment() {
    let scale: u64 = cmdline_value("seedvm.scale").map_or(0, |s| s.parse().expect("seedvm.scale must be a number"));
    println!("seedvm-init: scale {scale}");
    print_clocks("start");

    let mut random = [0u8; 32];
    fs::File::open("/dev/urandom").unwrap().read_exact(&mut random).unwrap();
    println!("urandom {}", hex(&random));
    let mut getrandom = [0u8; 16];
    // SAFETY: writes at most getrandom.len() bytes into the buffer.
    let n = unsafe { libc::getrandom(getrandom.as_mut_ptr().cast(), getrandom.len(), 0) };
    assert_eq!(n, getrandom.len() as isize, "getrandom");
    println!("getrandom {}", hex(&getrandom));

    let (first, second) = (rdtsc(), rdtsc());
    println!("rdtsc {first} then {second}");
    probe_instruction("rdtscp", probe_rdtscp);
    probe_instruction("rdpid", probe_rdpid);
    probe_instruction("rdrand", probe_rdrand);
    probe_instruction("rdseed", probe_rdseed);

    let before = monotonic_ns();
    let value = crunch(42, 5_000_000);
    println!("crunch value={value:016x} took {}ns", monotonic_ns() - before);

    sleeps();
    contend();

    for path in ["/proc/interrupts", "/proc/uptime", "/proc/loadavg"] {
        let text = fs::read_to_string(path).unwrap();
        for line in text.lines() {
            println!("{path}: {line}");
        }
    }
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap();
    for line in cpuinfo.lines().filter(|l| l.starts_with("flags") || l.starts_with("cpu MHz")) {
        println!("/proc/cpuinfo: {line}");
    }

    for round in 0..scale {
        soak::round(round);
    }

    print_clocks("end");
}
