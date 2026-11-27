//! The soak rounds: `seedvm.scale` repetitions of a mix that exercises more
//! of the machine than the boot workload: fork and exec, page-fault churn,
//! FPU and AVX arithmetic, signal delivery and pipes, around CPU-bound work.
//!
//! The CPU-bound stretches here are chunks followed by a clock read, a VM
//! exit; each round ends with preempt.rs, whose loops make no exit at all.

use std::arch::x86_64::{
    __m256d, _mm256_add_pd, _mm256_fmadd_pd, _mm256_loadu_pd, _mm256_mul_pd, _mm256_set1_pd, _mm256_storeu_pd,
};
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use crate::{crunch, monotonic_ns};

/// Iterations of `crunch` between clock reads: about 2 ms of guest work.
const CHUNK: u64 = 500_000;

/// `crunch` in cooperative chunks.
pub fn crunch_chunked(seed: u64, rounds: u64) -> u64 {
    let mut acc = 0u64;
    let mut done = 0;
    while done < rounds {
        let n = CHUNK.min(rounds - done);
        acc = acc.rotate_left(7) ^ crunch(seed ^ done, n);
        done += n;
        monotonic_ns();
    }
    acc
}

fn check(rc: libc::c_int, what: &str) {
    assert!(rc >= 0, "{what}: {}", std::io::Error::last_os_error());
}

fn pipe() -> (libc::c_int, libc::c_int) {
    let mut fds = [0; 2];
    // SAFETY: fds has room for the two descriptors.
    check(unsafe { libc::pipe(fds.as_mut_ptr()) }, "pipe");
    (fds[0], fds[1])
}

fn read_all(fd: libc::c_int) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        // SAFETY: reads into buf, at most its length.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        assert!(n >= 0, "read: {}", std::io::Error::last_os_error());
        if n == 0 {
            return out;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
}

fn write_all(fd: libc::c_int, data: &[u8]) {
    let mut done = 0;
    while done < data.len() {
        // SAFETY: writes from data, at most its remaining length.
        let n = unsafe { libc::write(fd, data[done..].as_ptr().cast(), data.len() - done) };
        assert!(n > 0, "write: {}", std::io::Error::last_os_error());
        done += n as usize;
    }
}

/// fork, exec this binary as a child worker with its stdout on a pipe, and
/// read back what it prints.
fn fork_exec(round: u64) -> u64 {
    let (r, w) = pipe();
    let path = CString::new("/init").unwrap();
    let args =
        [CString::new("init").unwrap(), CString::new("child").unwrap(), CString::new(round.to_string()).unwrap()];
    let argv: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).chain([std::ptr::null()]).collect();
    // SAFETY: the process is single-threaded here; the child only calls
    // async-signal-safe functions before exec.
    let pid = unsafe { libc::fork() };
    check(pid, "fork");
    if pid == 0 {
        // SAFETY: plain syscalls on descriptors we own, then exec or exit.
        unsafe {
            libc::dup2(w, 1);
            libc::close(r);
            libc::close(w);
            libc::execv(path.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        }
    }
    // SAFETY: closing our copy of the write end.
    unsafe { libc::close(w) };
    let out = read_all(r);
    // SAFETY: closing the read end and reaping the child we forked.
    let status = unsafe {
        libc::close(r);
        let mut status = 0;
        check(libc::waitpid(pid, &mut status, 0), "waitpid");
        status
    };
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "child exited with status {status:#x}");
    let text = String::from_utf8(out).unwrap();
    u64::from_str_radix(text.trim(), 16).unwrap()
}

/// The exec'd child: CPU-bound work, answered on stdout.
pub fn child_main(round: u64) {
    println!("{:016x}", crunch_chunked(round ^ 0x5eed, 2_000_000));
}

/// Map, touch every page, sum, unmap: a page fault per page.
fn page_churn(round: u64) -> u64 {
    const LEN: usize = 8 << 20;
    let mut sum = 0u64;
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
            let words = p.cast::<u64>();
            for page in 0..LEN / 4096 {
                words.add(page * 512).write_volatile(round ^ (k << 32) ^ page as u64);
            }
            for page in 0..LEN / 4096 {
                sum = sum.wrapping_mul(31).wrapping_add(words.add(page * 512).read_volatile());
            }
            check(libc::munmap(p, LEN), "munmap");
        }
        monotonic_ns();
    }
    sum
}

/// Scalar libm arithmetic; the bits of the result are printed.
fn fpu(round: u64) -> u64 {
    let mut x = 0.5 + round as f64 * 1e-3;
    for n in 0..400_000u64 {
        x = (x.sin() * 1.7 + x.cos() * 0.3).abs().sqrt() + (n as f64).ln_1p() * 1e-3;
        if n % 50_000 == 0 {
            monotonic_ns();
        }
    }
    x.to_bits()
}

#[target_feature(enable = "avx2,fma")]
pub(crate) fn avx_kernel(a: &mut [f64; 1024], b: &[f64; 1024], steps: u64) {
    let scale = _mm256_set1_pd(0.999_999_7);
    let bias = _mm256_set1_pd(1e-9);
    for _ in 0..steps {
        for i in (0..1024).step_by(4) {
            // SAFETY: i + 4 <= 1024, inside both arrays.
            unsafe {
                let va: __m256d = _mm256_loadu_pd(a.as_ptr().add(i));
                let vb = _mm256_loadu_pd(b.as_ptr().add(i));
                let r = _mm256_add_pd(_mm256_fmadd_pd(va, scale, _mm256_mul_pd(vb, bias)), bias);
                _mm256_storeu_pd(a.as_mut_ptr().add(i), r);
            }
        }
    }
}

/// AVX2 and FMA arithmetic, in cooperative chunks.
fn avx(round: u64) -> u64 {
    assert!(is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma"), "the guest CPU lacks AVX2 or FMA");
    let mut a = [0f64; 1024];
    let mut b = [0f64; 1024];
    for i in 0..1024 {
        a[i] = (i as f64 + round as f64).sqrt();
        b[i] = (i as f64 * 0.5).cos();
    }
    for _ in 0..40 {
        // SAFETY: the CPU has AVX2 and FMA (checked above).
        unsafe { avx_kernel(&mut a, &b, 500) };
        monotonic_ns();
    }
    a.iter().fold(0u64, |acc, v| acc.rotate_left(3) ^ v.to_bits())
}

static SIGNALS: AtomicU64 = AtomicU64::new(0);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::Relaxed);
}

/// Signals raised synchronously and sent from another thread while this one
/// computes; the count that arrived is printed.
fn signals(round: u64) -> (u64, u64) {
    // SAFETY: installs a handler that only touches an atomic.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        check(libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut()), "sigaction");
    }
    SIGNALS.store(0, Ordering::Relaxed);
    for _ in 0..1000 {
        // SAFETY: raising a handled signal.
        check(unsafe { libc::raise(libc::SIGUSR1) }, "raise");
    }
    // SAFETY: pthread_self has no preconditions.
    let me = unsafe { libc::pthread_self() } as usize;
    let sender = thread::spawn(move || {
        for _ in 0..200 {
            // SAFETY: the target thread is alive until this one is joined.
            unsafe { libc::pthread_kill(me as libc::pthread_t, libc::SIGUSR1) };
            thread::sleep(Duration::from_micros(50));
        }
    });
    let work = crunch_chunked(round, 2_000_000);
    sender.join().unwrap();
    (SIGNALS.load(Ordering::Relaxed), work)
}

/// Two threads bouncing a counter through two pipes.
fn pipes(round: u64) -> u64 {
    let (a_r, a_w) = pipe();
    let (b_r, b_w) = pipe();
    let echo = thread::spawn(move || {
        let mut buf = [0u8; 8];
        for _ in 0..2000 {
            // SAFETY: reads exactly 8 bytes into buf (pipes deliver writes of 8 atomically).
            let n = unsafe { libc::read(a_r, buf.as_mut_ptr().cast(), 8) };
            assert_eq!(n, 8);
            let v = u64::from_le_bytes(buf).wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            write_all(b_w, &v.to_le_bytes());
        }
    });
    let mut v = round;
    let mut buf = [0u8; 8];
    for _ in 0..2000 {
        write_all(a_w, &v.to_le_bytes());
        // SAFETY: as above.
        let n = unsafe { libc::read(b_r, buf.as_mut_ptr().cast(), 8) };
        assert_eq!(n, 8);
        v = u64::from_le_bytes(buf);
    }
    echo.join().unwrap();
    for fd in [a_r, a_w, b_r, b_w] {
        // SAFETY: closing descriptors this function opened.
        unsafe { libc::close(fd) };
    }
    v
}

/// Announces a phase on the console, so a run can be stopped inside it.
pub fn phase(name: &str) {
    println!("phase {name}");
}

pub fn round(round: u64) {
    let start = monotonic_ns();
    phase("fork-exec");
    let child = fork_exec(round);
    phase("page-churn");
    let pages = page_churn(round);
    phase("fpu");
    let fpu = fpu(round);
    phase("avx");
    let avx = avx(round);
    phase("signals");
    let (signals, work) = signals(round);
    phase("pipes");
    let pipes = pipes(round);
    phase("crunch");
    let work2 = crunch_chunked(round ^ 0xabcd, 30_000_000);
    println!(
        "soak {round} child={child:016x} pages={pages:016x} fpu={fpu:016x} avx={avx:016x} signals={signals} \
         work={work:016x} pipes={pipes:016x} crunch={work2:016x} took={}ns",
        monotonic_ns() - start
    );
    crate::preempt::round(round);
}
