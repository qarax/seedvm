//! Runs an unmodified program from the root filesystem: the kernel command
//! line names it (seedvm.workload=NAME), and /seedvm/workloads/NAME.sh on the
//! root filesystem (/dev/vda, ext4) says how to run it.
//!
//! This init stays PID 1: it mounts the root filesystem and the API
//! filesystems, chroots into it, brings the loopback interface up, runs the
//! workload's script in a child, reaps everything until that child exits,
//! kills what is left, and remounts the root filesystem read-only so that
//! everything written reaches the disk before power-off.

use std::ffi::{CStr, CString};
use std::io::Write;

fn check(rc: libc::c_int, what: &str) {
    assert!(rc == 0, "{what}: {}", std::io::Error::last_os_error());
}

fn mount(source: &CStr, target: &CStr, fstype: &CStr, flags: libc::c_ulong) {
    // SAFETY: NUL-terminated strings that outlive the call; no data argument.
    let rc = unsafe { libc::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), flags, std::ptr::null()) };
    check(rc, &format!("mount {} on {}", fstype.to_string_lossy(), target.to_string_lossy()));
}

fn mkdir(path: &CStr) {
    // SAFETY: a NUL-terminated path.
    let rc = unsafe { libc::mkdir(path.as_ptr(), 0o755) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
        check(rc, &format!("mkdir {}", path.to_string_lossy()));
    }
}

/// Sets IFF_UP on lo; the kernel then gives it 127.0.0.1/8.
fn loopback_up() {
    // SAFETY: a socket used only for the two ioctls below, then closed; the
    // ifreq is plain data, NUL-terminated name included.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0, "socket: {}", std::io::Error::last_os_error());
        let mut req: libc::ifreq = std::mem::zeroed();
        for (dst, src) in req.ifr_name.iter_mut().zip(b"lo\0") {
            *dst = *src as libc::c_char;
        }
        check(libc::ioctl(fd, libc::SIOCGIFFLAGS as libc::Ioctl, &mut req), "SIOCGIFFLAGS lo");
        req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        check(libc::ioctl(fd, libc::SIOCSIFFLAGS as libc::Ioctl, &req), "SIOCSIFFLAGS lo");
        libc::close(fd);
    }
}

fn exit_status(status: libc::c_int) -> String {
    if libc::WIFEXITED(status) {
        format!("status {}", libc::WEXITSTATUS(status))
    } else {
        format!("signal {}", libc::WTERMSIG(status))
    }
}

pub fn run(name: &str) {
    println!("seedvm-init: workload {name}");
    mount(c"devtmpfs", c"/dev", c"devtmpfs", 0);
    mount(c"/dev/vda", c"/newroot", c"ext4", 0);
    mount(c"proc", c"/newroot/proc", c"proc", 0);
    mount(c"devtmpfs", c"/newroot/dev", c"devtmpfs", 0);
    mkdir(c"/newroot/dev/shm");
    for dir in [c"/newroot/dev/shm", c"/newroot/tmp", c"/newroot/run"] {
        mount(c"tmpfs", dir, c"tmpfs", libc::MS_NOSUID | libc::MS_NODEV);
    }
    // SAFETY: NUL-terminated paths.
    unsafe {
        check(libc::chroot(c"/newroot".as_ptr()), "chroot /newroot");
        check(libc::chdir(c"/".as_ptr()), "chdir /");
    }
    loopback_up();

    let script = CString::new(format!("/seedvm/workloads/{name}.sh")).unwrap();
    let argv = [c"sh".as_ptr(), script.as_ptr(), std::ptr::null()];
    let envp = [
        c"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".as_ptr(),
        c"HOME=/root".as_ptr(),
        c"LANG=C.UTF-8".as_ptr(),
        std::ptr::null(),
    ];
    std::io::stdout().flush().unwrap();
    // SAFETY: the child only calls async-signal-safe functions before execve.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        // SAFETY: argv and envp are NULL-terminated arrays of NUL-terminated strings.
        unsafe {
            libc::setsid();
            libc::execve(c"/bin/sh".as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
    }
    // PID 1 reaps every orphan until the workload itself exits.
    let status = loop {
        let mut status = 0;
        // SAFETY: waits for any child.
        let reaped = unsafe { libc::waitpid(-1, &mut status, 0) };
        assert!(reaped > 0, "waitpid: {}", std::io::Error::last_os_error());
        if reaped == pid {
            break status;
        }
    };
    println!("seedvm-init: workload {name} exited with {}", exit_status(status));
    // SAFETY: plain syscalls; kill(-1) spares PID 1.
    unsafe {
        libc::kill(-1, libc::SIGKILL);
        let mut s = 0;
        while libc::waitpid(-1, &mut s, 0) > 0 {}
        libc::sync();
        let rc = libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REMOUNT | libc::MS_RDONLY,
            std::ptr::null(),
        );
        check(rc, "remounting / read-only");
    }
}
