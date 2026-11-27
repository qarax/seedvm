//! Work that only finishes if the VMM preempts exit-free code exactly: long
//! loops that make no VM exit, run on several threads at once, so the timer
//! interrupt must land in the middle of them.

use std::arch::asm;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use crate::crunch;
use crate::soak::{avx_kernel, phase};

/// Exit-free CPU loops on three threads at once.
fn exit_free_threads(round: u64) -> u64 {
    let handles: Vec<_> = (0..3).map(|t| thread::spawn(move || crunch(round * 3 + t, 3_000_000))).collect();
    handles.into_iter().fold(0, |acc, h| acc.rotate_left(17) ^ h.join().unwrap())
}

/// Four threads incrementing a shared counter without synchronization: a
/// preemption between the load and the store loses updates, so the total
/// depends on exactly where the timer lands.
fn racy_counter() -> u64 {
    // Start at a seed-dependent offset from the timer ticks, so different
    // seeds see different interleavings.
    let mut skew = [0u8; 2];
    // SAFETY: writes at most skew.len() bytes into the buffer.
    assert_eq!(unsafe { libc::getrandom(skew.as_mut_ptr().cast(), 2, 0) }, 2, "getrandom");
    std::hint::black_box(crunch(1, u64::from(u16::from_le_bytes(skew)) * 16));
    let counter = Arc::new(AtomicU64::new(0));
    let start = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|t| {
            let counter = Arc::clone(&counter);
            let start = Arc::clone(&start);
            thread::spawn(move || {
                // All four run at once, so the scheduler interleaves them.
                start.wait();
                // About a fifth of each iteration lies between the load and
                // the store, and the loop spans a few timer ticks.
                let (outside, inside) = std::hint::black_box((7, 1));
                for i in 0..1_000_000u64 {
                    std::hint::black_box(crunch(i ^ t, outside));
                    let v = counter.load(Ordering::Relaxed);
                    std::hint::black_box(crunch(v, inside));
                    counter.store(v + 1, Ordering::Relaxed);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    counter.load(Ordering::Relaxed)
}

/// One thread spins until another sets a flag; on one CPU that needs the
/// spinner to be preempted.
fn spin_until_flag(round: u64) -> (u64, u64) {
    let flag = Arc::new(AtomicBool::new(false));
    let spinner = {
        let flag = Arc::clone(&flag);
        thread::spawn(move || {
            let mut spins = 0u64;
            while !flag.load(Ordering::Acquire) {
                std::hint::spin_loop();
                spins += 1;
            }
            spins
        })
    };
    let setter = {
        let flag = Arc::clone(&flag);
        thread::spawn(move || {
            let v = crunch(round ^ 0xf1a9, 2_000_000);
            flag.store(true, Ordering::Release);
            v
        })
    };
    let v = setter.join().unwrap();
    (spinner.join().unwrap(), v)
}

/// Tight loops of system calls and of page faults, with no VM exit.
fn syscalls_and_faults(round: u64) -> u64 {
    let mut acc = 0u64;
    for _ in 0..100_000 {
        // SAFETY: getpid has no preconditions.
        acc = acc.wrapping_add(unsafe { libc::syscall(libc::SYS_getppid) } as u64);
    }
    const LEN: usize = 4 << 20;
    for k in 0..4u64 {
        // SAFETY: a fresh private anonymous mapping, used only in this block.
        unsafe {
            let p = libc::mmap(
                std::ptr::null_mut(),
                LEN,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            assert!(p != libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
            for page in 0..LEN / 4096 {
                p.cast::<u64>().add(page * 512).write_volatile(round ^ k ^ page as u64);
            }
            acc = acc.wrapping_add(p.cast::<u64>().add(512 * 7).read_volatile());
            assert_eq!(libc::munmap(p, LEN), 0, "munmap");
        }
    }
    acc
}

/// Reads RFLAGS with PUSHF in a tight loop on two threads and asserts the
/// trap flag is never set: the VMM's single-stepping must not show.
fn pushf_readers() -> u64 {
    let handles: Vec<_> = (0..2)
        .map(|_| {
            thread::spawn(|| {
                let mut reads = 0u64;
                for _ in 0..1_000_000 {
                    let flags: u64;
                    // SAFETY: pushes and pops one word of stack.
                    unsafe { asm!("pushfq", "pop {}", out(reg) flags) };
                    assert_eq!(flags & 0x100, 0, "user space saw the trap flag: rflags {flags:#x}");
                    reads += 1;
                }
                reads
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).sum()
}

/// Reloads SS (MOV SS holds a single-step trap past the next instruction)
/// right before PUSHF, and asserts the image never has the trap flag.
fn mov_ss_pushf() -> u64 {
    let mut reads = 0u64;
    for _ in 0..200_000 {
        let flags: u64;
        // SAFETY: reloads SS with its own value, then pushes and pops a word.
        unsafe { asm!("mov {t:e}, ss", "mov ss, {t:e}", "pushfq", "pop {f}", t = out(reg) _, f = out(reg) flags) };
        assert_eq!(flags & 0x100, 0, "PUSHF after MOV SS saw the trap flag: rflags {flags:#x}");
        reads += 1;
    }
    reads
}

/// RDTSC in a loop on two threads: every read is a #GP the guest kernel
/// emulates with virtual time, preempted like any other exception path.
fn rdtsc_readers() -> u64 {
    let handles: Vec<_> = (0..2)
        .map(|_| {
            thread::spawn(|| {
                let mut last = 0u64;
                for _ in 0..20_000 {
                    let (lo, hi): (u32, u32);
                    // SAFETY: reads EDX:EAX.
                    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack)) };
                    let now = u64::from(hi) << 32 | u64::from(lo);
                    assert!(now > last, "RDTSC went from {last} to {now}");
                    last = now;
                }
                last
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).max().unwrap()
}

static TRAPS: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_trap(_: libc::c_int) {
    TRAPS.fetch_add(1, Ordering::Relaxed);
}

/// INT3 in a loop: each is a #BP into the kernel and a SIGTRAP back.
fn breakpoints() -> u64 {
    // SAFETY: installs a handler that only touches an atomic.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_trap as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGTRAP, &sa, std::ptr::null_mut()), 0, "sigaction");
    }
    TRAPS.store(0, Ordering::Relaxed);
    for _ in 0..5_000 {
        // SAFETY: the SIGTRAP handler returns past the INT3.
        unsafe { asm!("int3") };
    }
    TRAPS.load(Ordering::Relaxed)
}

static ALARMS: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_alarm(_: libc::c_int) {
    ALARMS.fetch_add(1, Ordering::Relaxed);
}

fn set_itimer(interval_us: i64) {
    let tv = libc::timeval { tv_sec: 0, tv_usec: interval_us };
    let timer = libc::itimerval { it_interval: tv, it_value: tv };
    // SAFETY: setitimer reads the itimerval.
    assert_eq!(unsafe { libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut()) }, 0, "setitimer");
}

/// A periodic SIGALRM landing in the middle of an exit-free computation.
fn timer_signal(round: u64) -> (u64, u64) {
    // SAFETY: installs a handler that only touches an atomic.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_alarm as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        assert_eq!(libc::sigaction(libc::SIGALRM, &sa, std::ptr::null_mut()), 0, "sigaction");
    }
    ALARMS.store(0, Ordering::Relaxed);
    set_itimer(500);
    let v = crunch(round ^ 0xa1a, 6_000_000);
    set_itimer(0);
    (ALARMS.load(Ordering::Relaxed), v)
}

fn avx_result(seed: u64) -> u64 {
    let mut a = [0f64; 1024];
    let mut b = [0f64; 1024];
    for i in 0..1024 {
        a[i] = (i as f64 + seed as f64).sqrt();
        b[i] = (i as f64 * 0.25).sin();
    }
    // SAFETY: the soak round checked that the CPU has AVX2 and FMA.
    unsafe { avx_kernel(&mut a, &b, 3_000) };
    let scalar = (0..100_000).fold(seed as f64, |x, n| (x * 1.000_001).sin() + (n as f64).sqrt() * 1e-6);
    a.iter().fold(scalar.to_bits(), |acc, v| acc.rotate_left(5) ^ v.to_bits())
}

/// AVX and x87/SSE state live across preemptions: three threads compute
/// what this thread computed alone, and must agree.
fn fpu_across_preemption(round: u64) -> u64 {
    let alone = avx_result(round);
    let handles: Vec<_> = (0..3).map(|_| thread::spawn(move || avx_result(round))).collect();
    for h in handles {
        assert_eq!(h.join().unwrap(), alone, "AVX state was corrupted across a preemption");
    }
    alone
}

pub fn round(round: u64) {
    phase("exit-free-threads");
    let threads = exit_free_threads(round);
    phase("racy-counter");
    let racy = racy_counter();
    phase("spin-until-flag");
    let (spins, flag_work) = spin_until_flag(round);
    phase("syscalls-and-faults");
    let sys = syscalls_and_faults(round);
    phase("pushf-readers");
    let pushf = pushf_readers();
    phase("breakpoints");
    let traps = breakpoints();
    phase("mov-ss");
    let mov_ss = mov_ss_pushf();
    phase("rdtsc");
    let rdtsc = rdtsc_readers();
    phase("timer-signal");
    let (alarms, alarm_work) = timer_signal(round);
    phase("fpu-across-preemption");
    let fpu = fpu_across_preemption(round);
    phase("end");
    println!(
        "preempt {round} threads={threads:016x} racy={racy} spins={spins} flag_work={flag_work:016x} sys={sys:016x} \
         pushf={pushf} mov_ss={mov_ss} rdtsc={rdtsc} traps={traps} alarms={alarms} alarm_work={alarm_work:016x} fpu={fpu:016x}"
    );
}
