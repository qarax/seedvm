//! Targeted tests of single-stepping hazards, run as init with
//! `rdinit=/hazard TEST` on the kernel command line (seedvm run --append),
//! under dense probe stops (--probe-gap).
//!
//! These do something seedvm does not support, so the run must end with an
//! error from the guest kernel or the VMM, never with "survived":
//!
//!   tf           user space sets the trap flag itself
//!   ptrace-step  a parent single-steps its child with ptrace
//!   watchpoint   a parent sets a hardware watchpoint in its child
//!
//! These seedvm must handle, so the run must end with "survived":
//!
//!   movss        MOV SS (which holds a single-step trap past the next
//!                instruction) before PUSHF, POPF and SYSCALL, in a loop
//!   rdtsc        RDTSC in a loop: each read is a #GP the guest kernel
//!                emulates with virtual time; the values must increase
//!   upgrade      the kernel writes to pages a fork left write-protected, ten
//!                million times: each takes one page fault, never a second
//!                (kernel patch 0013)

use std::arch::asm;

fn set_tf() {
    // SAFETY: sets TF; the next instruction traps.
    unsafe { asm!("pushfq", "orq $0x100, (%rsp)", "popfq", "nop", options(att_syntax)) };
}

/// Forks a child that stops itself under ptrace and then runs `body`; the
/// parent runs `trace` on it and resumes it.
fn traced_child(body: fn(), trace: fn(libc::pid_t)) {
    // SAFETY: single-threaded; the child only calls ptrace/raise and `body`.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork");
    if pid == 0 {
        // SAFETY: plain syscalls in the child.
        unsafe {
            libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0);
            libc::raise(libc::SIGSTOP);
        }
        body();
        // SAFETY: leaving the child.
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    // SAFETY: waiting for and resuming our own traced child.
    unsafe {
        libc::waitpid(pid, &mut status, 0);
        trace(pid);
        libc::waitpid(pid, &mut status, 0);
    }
    println!("hazard: child ended with status {status:#x}");
}

static WATCHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// RDTSC, emulated by the guest kernel; the values must strictly increase.
fn rdtsc_loop() {
    let mut last = 0u64;
    for i in 0..200_000u64 {
        let (lo, hi): (u32, u32);
        // SAFETY: reads EDX:EAX.
        unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack)) };
        let now = u64::from(hi) << 32 | u64::from(lo);
        assert!(now > last, "iteration {i}: RDTSC went from {last} to {now}");
        last = now;
    }
    println!("hazard: rdtsc ended at {last}");
}

/// MOV SS in front of PUSHF, POPF and SYSCALL; the trap flag must never show.
fn mov_ss() {
    for i in 0..2_000_000u64 {
        let flags: u64;
        // SAFETY: reloads SS with its own value, then pushes and pops RFLAGS
        // and makes a getppid system call; rcx and r11 are clobbered by it.
        unsafe {
            asm!(
                "mov {t:e}, ss", "mov ss, {t:e}", "pushfq",
                "mov {t:e}, ss", "mov ss, {t:e}", "popfq",
                "mov {t:e}, ss", "mov ss, {t:e}", "pushfq", "pop {f}",
                "mov {t:e}, ss", "mov ss, {t:e}", "syscall",
                t = out(reg) _, f = out(reg) flags,
                inout("rax") libc::SYS_getppid => _, out("rcx") _, out("r11") _,
            )
        };
        assert_eq!(flags & 0x100, 0, "iteration {i}: PUSHF after MOV SS saw the trap flag: rflags {flags:#x}");
    }
}

/// Page faults this process has taken.
fn faults() -> i64 {
    // SAFETY: rusage is plain data, which getrusage fills in.
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut usage), 0);
        usage.ru_minflt
    }
}

/// A fork whose child has ended leaves this process's pages its own again but
/// write-protected, and the first write to each takes a page fault that makes
/// it writable. The CPU may then still hold the write-protected translation
/// and fault once more. Linux on the i7-8750H itself did for about one write in
/// two million, only of those the kernel makes (here clear_user, for
/// /dev/zero). In a guest it is far rarer: about one in a billion there.
fn upgrade() {
    const PAGES: usize = 2048;
    const ROUNDS: usize = 5000;
    const PAGE: usize = 4096;
    let zero = std::fs::File::open("/dev/zero").expect("opening /dev/zero");
    let fd = std::os::fd::AsRawFd::as_raw_fd(&zero);
    let mut extra = 0;
    // SAFETY: anonymous memory of our own, which only the reads below write to;
    // the child only leaves.
    unsafe {
        let protection = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let pages = libc::mmap(std::ptr::null_mut(), PAGES * PAGE, protection, flags, -1, 0).cast::<u8>();
        assert_ne!(pages.cast(), libc::MAP_FAILED, "mmap");
        pages.write_bytes(1, PAGES * PAGE);
        for _ in 0..ROUNDS {
            let pid = libc::fork();
            assert!(pid >= 0, "fork");
            if pid == 0 {
                libc::_exit(0);
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
            // The first of these makes the stack's page writable again.
            faults();
            let before = faults();
            for page in 0..PAGES {
                assert_eq!(libc::read(fd, pages.add(page * PAGE + 256).cast(), 2048), 2048);
            }
            extra += faults() - before - PAGES as i64;
        }
    }
    println!("hazard: {} writes to write-protected pages, {extra} page faults too many", PAGES * ROUNDS);
    assert_eq!(extra, 0, "a page fault was taken twice");
}

fn main() {
    let test = std::env::args().nth(1).expect("usage: rdinit=/hazard TEST");
    println!("hazard: {test}");
    match test.as_str() {
        "tf" => set_tf(),
        "movss" => mov_ss(),
        "rdtsc" => rdtsc_loop(),
        "upgrade" => upgrade(),
        "ptrace-step" => traced_child(
            || {
                std::hint::black_box(1 + 1);
            },
            // SAFETY: single-steps our own traced child.
            |pid| unsafe {
                libc::ptrace(libc::PTRACE_SINGLESTEP, pid, 0, 0);
            },
        ),
        "watchpoint" => traced_child(
            || WATCHED.store(1, std::sync::atomic::Ordering::Relaxed),
            |pid| {
                let dr = std::mem::offset_of!(libc::user, u_debugreg);
                // SAFETY: writes the traced child's debug registers: DR0 = the
                // watched word, DR7 = L0, write, 8 bytes.
                unsafe {
                    libc::ptrace(libc::PTRACE_POKEUSER, pid, dr, WATCHED.as_ptr() as usize);
                    libc::ptrace(libc::PTRACE_POKEUSER, pid, dr + 7 * 8, 0x1 | (0b01 << 16) | (0b10 << 18));
                    libc::ptrace(libc::PTRACE_CONT, pid, 0, 0);
                }
            },
        ),
        other => panic!("unknown hazard test {other}"),
    }
    println!("hazard: {test} survived");
    // SAFETY: powering off, as init.
    unsafe { libc::reboot(libc::RB_POWER_OFF) };
}
