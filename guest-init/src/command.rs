//! Runs the command the VMM asks for in the root filesystem (/dev/vda,
//! ext4), and returns its wait status.
//!
//! The VMM describes the command in /proc/seedvm-run (kernel patch 0009): a
//! sequence of records, each `KIND=VALUE` and a NUL. `arg` records are the
//! arguments in order (the first names the program), `env` records the
//! environment (`KEY=VALUE`), one `workdir` record the working directory,
//! and an optional `user` record (`UID:GID`) whom to run it as. A `stdin`
//! record, if there is one, is the last, and everything after its `=` is what
//! the command reads from its standard input.
//!
//! This init stays PID 1: it mounts the root filesystem and the API
//! filesystems, chroots into it, brings the loopback interface up, runs the
//! command in a child, reaps everything until that child exits, kills what is
//! left, and remounts the root filesystem read-only so that everything
//! written reaches the disk before power-off.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};

pub struct Command {
    argv: Vec<CString>,
    env: Vec<CString>,
    workdir: CString,
    /// The uid and gid to run as; root without.
    user: Option<(libc::uid_t, libc::gid_t)>,
    /// What it reads from its standard input (/dev/null without).
    stdin: Option<Vec<u8>>,
}

/// The command a run description describes.
pub fn parse(description: &[u8]) -> Command {
    let (mut argv, mut env, mut workdir, mut user) = (Vec::new(), Vec::new(), None, None);
    let (mut rest, mut stdin) = (description, None);
    while !rest.is_empty() {
        if let Some(bytes) = rest.strip_prefix(b"stdin=") {
            stdin = Some(bytes.to_vec());
            break;
        }
        let end = rest.iter().position(|b| *b == 0).expect("a run description record ends with a NUL");
        let record = &rest[..end];
        rest = &rest[end + 1..];
        let eq = record.iter().position(|b| *b == b'=').expect("a run description record has no '='");
        let value = CString::new(&record[eq + 1..]).unwrap();
        match &record[..eq] {
            b"arg" => argv.push(value),
            b"env" => env.push(value),
            b"workdir" => workdir = Some(value),
            b"user" => {
                let text = value.to_str().expect("a user record is uid:gid");
                let (uid, gid) = text.split_once(':').expect("a user record is uid:gid");
                user = Some((uid.parse().expect("a numeric uid"), gid.parse().expect("a numeric gid")));
            }
            kind => panic!("unknown run description record {}", String::from_utf8_lossy(kind)),
        }
    }
    assert!(!argv.is_empty(), "the run description has no command");
    Command { argv, env, workdir: workdir.expect("the run description has no workdir"), user, stdin }
}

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

/// How a wait status reads.
pub fn describe(status: libc::c_int) -> String {
    if libc::WIFEXITED(status) {
        format!("status {}", libc::WEXITSTATUS(status))
    } else {
        format!("signal {}", libc::WTERMSIG(status))
    }
}

/// The program `name` names: itself if it has a slash, else the first
/// executable regular file of that name in the command's PATH (a directory
/// of that name is passed over, as a shell does).
fn find_program(name: &CStr, env: &[CString]) -> Option<CString> {
    if name.to_bytes().contains(&b'/') {
        return Some(name.to_owned());
    }
    let path = env.iter().find_map(|e| e.to_bytes().strip_prefix(b"PATH="))?;
    path.split(|b| *b == b':').filter(|dir| !dir.is_empty()).find_map(|dir| {
        let mut candidate = dir.to_vec();
        candidate.push(b'/');
        candidate.extend_from_slice(name.to_bytes());
        let candidate = CString::new(candidate).unwrap();
        // SAFETY: a NUL-terminated path, and a stat buffer that outlives the call.
        let runnable = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            libc::stat(candidate.as_ptr(), &mut st) == 0
                && st.st_mode & libc::S_IFMT == libc::S_IFREG
                && libc::access(candidate.as_ptr(), libc::X_OK) == 0
        };
        runnable.then_some(candidate)
    })
}

/// Runs `command`; returns its wait status.
pub fn run(command: &Command) -> libc::c_int {
    println!("seedvm-init: command {}", command.argv.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" "));
    mount(c"devtmpfs", c"/dev", c"devtmpfs", 0);
    mount(c"/dev/vda", c"/newroot", c"ext4", 0);
    // An image need not have its mount points (one built FROM scratch has
    // none); they are made in the disk overlay, as the guest's own writes.
    for dir in [c"/newroot/proc", c"/newroot/dev", c"/newroot/tmp", c"/newroot/run"] {
        mkdir(dir);
    }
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

    let status = spawn_and_reap(command);
    println!("seedvm-init: command exited with {}", describe(status));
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
    status
}

/// A file in memory that holds `bytes`, to be read from its start.
fn memory_file(bytes: &[u8]) -> File {
    // SAFETY: a NUL-terminated name; the new descriptor is the File's alone.
    let mut file = unsafe {
        let fd = libc::memfd_create(c"stdin".as_ptr(), libc::MFD_CLOEXEC);
        assert!(fd >= 0, "memfd_create: {}", std::io::Error::last_os_error());
        File::from_raw_fd(fd)
    };
    file.write_all(bytes).unwrap();
    file.rewind().unwrap();
    file
}

/// Starts the command in a child and reaps every process until that child
/// exits; returns its wait status. The child's standard input is what the
/// description says, or /dev/null, its output and error go to the VMM (/proc/seedvm-stdout and -stderr,
/// kernel patch 0010). Failing to start, it says why on its standard error
/// and exits with 127 (no working directory, no such program) or 126 (the
/// program cannot be executed), as a shell does.
fn spawn_and_reap(command: &Command) -> libc::c_int {
    let argv: Vec<*const libc::c_char> = command.argv.iter().map(|a| a.as_ptr()).chain([std::ptr::null()]).collect();
    let envp: Vec<*const libc::c_char> = command.env.iter().map(|e| e.as_ptr()).chain([std::ptr::null()]).collect();
    let stdin = match &command.stdin {
        Some(bytes) => memory_file(bytes),
        None => File::open("/dev/null").unwrap(),
    };
    std::io::stdout().flush().unwrap();
    // SAFETY: the child only calls async-signal-safe functions before execve.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        fn fail(what: &[u8], code: libc::c_int) -> ! {
            let message = [b"seedvm-init: ".as_slice(), what, b"\n"].concat();
            // SAFETY: writes the message and exits the child.
            unsafe {
                libc::write(2, message.as_ptr().cast(), message.len());
                libc::_exit(code)
            }
        }
        // SAFETY: NUL-terminated paths; the descriptors become 0, 1, 2.
        unsafe {
            libc::setsid();
            assert!(libc::dup2(stdin.as_raw_fd(), 0) == 0, "the standard input");
            for (fd, path) in [(1, c"/proc/seedvm-stdout"), (2, c"/proc/seedvm-stderr")] {
                let opened = libc::open(path.as_ptr(), libc::O_WRONLY);
                assert!(opened >= 0 && libc::dup2(opened, fd) == fd, "opening {}", path.to_string_lossy());
                libc::close(opened);
            }
            if libc::chdir(command.workdir.as_ptr()) != 0 {
                fail(&[b"cannot enter the working directory ", command.workdir.as_bytes()].concat(), 127);
            }
            if let Some((uid, gid)) = command.user
                && (libc::setgroups(0, std::ptr::null()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0)
            {
                fail(format!("cannot become user {uid}:{gid}").as_bytes(), 126);
            }
        }
        let Some(program) = find_program(&command.argv[0], &command.env) else {
            fail(&[command.argv[0].as_bytes(), b": not found"].concat(), 127);
        };
        // SAFETY: NUL-terminated strings and NULL-terminated arrays of them.
        unsafe { libc::execve(program.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
        // As a shell says: no such program is 127, one that cannot run 126.
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            fail(&[program.to_bytes(), b": not found"].concat(), 127);
        }
        fail(&[b"cannot execute ", program.to_bytes()].concat(), 126);
    }
    // PID 1 reaps every orphan until the command itself exits.
    loop {
        let mut status = 0;
        // SAFETY: waits for any child.
        let reaped = unsafe { libc::waitpid(-1, &mut status, 0) };
        assert!(reaped > 0, "waitpid: {}", std::io::Error::last_os_error());
        if reaped == pid {
            return status;
        }
    }
}
