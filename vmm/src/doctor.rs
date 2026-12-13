//! Preflight: `seedvm doctor` checks that this host can run seedvm, and
//! `run` and `resume` make the same checks before they start, so a problem
//! reads the same either way. A failed check says what fixes it.

use std::fmt;
use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;

use kvm_bindings::{KVM_CAP_PMU_CAPABILITY, KVM_PMU_CAP_DISABLE};
use kvm_ioctls::{Cap, Kvm};

use crate::counters::{self, Unavailable};
use crate::cpuid;
use crate::report::Json;
use crate::symbols;

/// Intel family 6 models of the Skylake family (Skylake, Kaby Lake, Coffee
/// Lake, Comet Lake, client parts), whose branch event (counters.rs) seedvm
/// counts virtual time with.
const SUPPORTED_MODELS: [u32; 6] = [0x4e, 0x5e, 0x8e, 0x9e, 0xa5, 0xa6];

/// A function every seedvm guest kernel has (kernel patch 0003), and one the
/// newest patch the VMM relies on adds (0010, the command's output): a kernel
/// without the second was built from older patches.
const KERNEL_SYMBOL: &str = "seedvm_clock_read";
const NEWEST_PATCH_SYMBOL: (&str, &str) = ("seedvm_stdout_write", "0010");

/// Memory a run needs besides guest RAM (the VMM, the disk overlay, buffers).
pub const OVERHEAD: u64 = 256 << 20;

/// The largest XSAVE area seedvm's snapshots hold (KVM_GET_XSAVE's).
const XSAVE_MAX: i32 = 4096;

/// A failed check: what is wrong, and what fixes it.
#[derive(Debug)]
pub struct Problem {
    pub what: String,
    pub fix: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (to fix: {})", self.what, self.fix)
    }
}

impl std::error::Error for Problem {}

fn problem(what: impl Into<String>, fix: impl Into<String>) -> Problem {
    Problem { what: what.into(), fix: fix.into() }
}

/// One check's outcome: what it found, or what is wrong.
pub type Outcome = Result<String, Problem>;

/// What seedvm needs of KVM. VM creation (vmm.rs) checks it too, with the
/// same function, so the doctor cannot pass where a run would fail.
pub fn kvm_capabilities(kvm: &Kvm) -> Result<(), Problem> {
    for (cap, name, since) in [
        (Cap::SyncRegs, "KVM_CAP_SYNC_REGS", "4.17"),
        (Cap::X86UserSpaceMsr, "KVM_CAP_X86_USER_SPACE_MSR", "5.10"),
        (Cap::X86MsrFilter, "KVM_CAP_X86_MSR_FILTER", "5.10"),
    ] {
        if !kvm.check_extension(cap) {
            return Err(problem(format!("KVM lacks {name}"), format!("run a Linux kernel from {since} on")));
        }
    }
    if kvm.check_extension_raw(KVM_CAP_PMU_CAPABILITY.into()) & KVM_PMU_CAP_DISABLE as i32 == 0 {
        return Err(problem(
            "KVM cannot hide the PMU from the guest (KVM_CAP_PMU_CAPABILITY)",
            match hypervisor() {
                // KVM's PMU support is off where the machine has no counters.
                Some(_) => format!(
                    "{HOST_CPU}, which has the host's counters, and keep KVM's PMU support on here (kvm.enable_pmu=1)"
                ),
                None => "run a Linux kernel whose KVM has KVM_CAP_PMU_CAPABILITY, with its PMU support on \
                         (kvm.enable_pmu=1)"
                    .to_string(),
            },
        ));
    }
    let missing = cpuid::missing(kvm)
        .map_err(|e| problem(format!("{e:#}"), "check that KVM works on this host (dmesg | grep -i kvm)"))?;
    if !missing.is_empty() {
        return Err(problem(
            format!("KVM here cannot give the guest seedvm's CPU, which has {}", missing.join(", ")),
            match hypervisor() {
                // A named CPU model offers less than the host has.
                Some(_) => HOST_CPU.to_string(),
                None => "run on an Intel Core processor from Skylake on".to_string(),
            },
        ));
    }
    let xsave = kvm.check_extension_int(Cap::Xsave2);
    if xsave > XSAVE_MAX {
        return Err(problem(
            format!("this CPU's XSAVE area is {xsave} bytes; seedvm's snapshots hold {XSAVE_MAX}"),
            "run on a CPU seedvm supports (see the cpu check)",
        ));
    }
    Ok(())
}

/// The hypervisor this machine is a guest of, by the signature it leaves in
/// CPUID ("KVMKVMKVM", "Microsoft Hv"): what a failed check's fix depends
/// on, since in a VM it is the VM's definition that must change.
fn hypervisor() -> Option<String> {
    const HYPERVISOR: u32 = 1 << 31;
    if std::arch::x86_64::__cpuid(1).ecx & HYPERVISOR == 0 {
        return None;
    }
    let leaf = std::arch::x86_64::__cpuid(0x4000_0000);
    let signature: Vec<u8> = [leaf.ebx, leaf.ecx, leaf.edx].iter().flat_map(|r| r.to_le_bytes()).collect();
    Some(String::from_utf8_lossy(&signature).trim_end_matches('\0').to_string())
}

/// How a VM gets what seedvm needs of its host: the host's own CPU, which
/// brings VT-x and the counters with it.
const HOST_CPU: &str =
    "give the VM its host's CPU (QEMU: -cpu host; libvirt and KubeVirt: the CPU model host-passthrough)";

fn kvm() -> Outcome {
    let kvm = Kvm::new().map_err(|e| match (e.errno(), hypervisor()) {
        (libc::ENOENT | libc::ENXIO | libc::ENODEV, None) => problem(
            "/dev/kvm does not exist",
            "enable virtualization (VT-x) in the firmware and load KVM: sudo modprobe kvm_intel",
        ),
        (libc::ENOENT | libc::ENXIO | libc::ENODEV, Some(hypervisor)) => problem(
            format!("/dev/kvm does not exist in this VM ({hypervisor})"),
            format!(
                "{HOST_CPU}, on a host whose KVM runs nested guests (/sys/module/kvm_intel/parameters/nested \
                 reads Y there), and load KVM here: sudo modprobe kvm_intel"
            ),
        ),
        (libc::EACCES | libc::EPERM, _) => problem(
            "cannot open /dev/kvm: permission denied",
            "join the kvm group (sudo usermod -aG kvm $USER) and log in again",
        ),
        _ => problem(format!("cannot open /dev/kvm: {e}"), "check that KVM works on this host (dmesg | grep -i kvm)"),
    })?;
    kvm_capabilities(&kvm)?;
    Ok(format!("/dev/kvm opens, KVM API version {}, with what seedvm needs", kvm.get_api_version()))
}

/// The family and model in CPUID leaf 1's EAX, the extended family and
/// model folded in as the vendors define.
fn family_model(eax: u32) -> (u32, u32) {
    let base_family = (eax >> 8) & 0xf;
    let family = if base_family == 0xf { base_family + ((eax >> 20) & 0xff) } else { base_family };
    let base_model = (eax >> 4) & 0xf;
    let model = if base_family == 6 || base_family == 0xf { base_model | ((eax >> 16) & 0xf) << 4 } else { base_model };
    (family, model)
}

/// The CPU model, and that the run may go on `run_on` (--cpu, or the CPU
/// this process is on).
fn cpu(run_on: usize) -> Outcome {
    let (vendor, eax) = (std::arch::x86_64::__cpuid(0), std::arch::x86_64::__cpuid(1).eax);
    let vendor: Vec<u8> = [vendor.ebx, vendor.edx, vendor.ecx].iter().flat_map(|r| r.to_le_bytes()).collect();
    let vendor = String::from_utf8_lossy(&vendor).into_owned();
    let (family, model) = family_model(eax);
    let hypervisor = hypervisor();
    let found = match &hypervisor {
        Some(hypervisor) => format!("{vendor} family {family} model {model:#x}, in a VM ({hypervisor})"),
        None => format!("{vendor} family {family} model {model:#x}"),
    };
    if vendor != "GenuineIntel" || family != 6 || !SUPPORTED_MODELS.contains(&model) {
        let supported = "an Intel CPU of the Skylake family (Skylake, Kaby Lake, Coffee Lake, Comet Lake); \
                         other CPUs are not supported yet";
        return Err(problem(
            format!("this CPU ({found}) is not one seedvm supports"),
            match hypervisor {
                Some(_) => format!("{HOST_CPU}, on a host with {supported}"),
                None => format!("run on {supported}"),
            },
        ));
    }
    let allowed = crate::vmm::allowed_cpus()
        .map_err(|e| problem(format!("{e:#}"), "check this process's CPU affinity (taskset -pc $$)"))?;
    if !allowed.contains(&run_on) {
        return Err(problem(
            format!("this process may not run on CPU {run_on}"),
            "give --cpu a CPU it may use (taskset -pc $$ lists them), or leave --cpu out",
        ));
    }
    Ok(format!("{found}; the run goes on CPU {run_on}"))
}

/// Counting the guest's branches and reading the count from user space: the
/// open decides, whatever kernel.perf_event_paranoid says (root and
/// CAP_PERFMON pass it).
fn counter() -> Outcome {
    counters::check_user_read().map_err(|e| match e {
        Unavailable::Denied(e) => problem(
            format!("{e:#}"),
            "sudo sysctl -w kernel.perf_event_paranoid=1, or give seedvm CAP_PERFMON \
             (sudo setcap cap_perfmon=ep PATH_TO_SEEDVM)",
        ),
        Unavailable::Open(e) => problem(
            format!("{e:#}"),
            match hypervisor() {
                Some(_) => format!(
                    "{HOST_CPU}, which has the host's counters when the host's KVM has its PMU support on \
                     (kvm.enable_pmu=1 there), with no other program in this VM holding them"
                ),
                None => "have no other program hold the CPU's counters".to_string(),
            },
        ),
        Unavailable::UserRead(e) => {
            problem(format!("{e:#}"), "echo 1 | sudo tee /sys/bus/event_source/devices/cpu/rdpmc")
        }
    })?;
    Ok("the guest's branches count, and the count reads from user space (RDPMC)".to_string())
}

/// The fix for a guest file that is missing or wrong.
const INSTALL: &str = "build the guest (kernel/build.sh, scripts/mkinitramfs.sh) and install it \
     (seedvm install-guest out/vmlinux out/initramfs.cpio), or name the files with --kernel and --initramfs";

/// A file mapped read-only. The kernel check maps the kernel rather than
/// reading it: the symbol lookup touches only its headers and symbol table,
/// and reading all of it cost a run about 3 ms (measured).
struct Mapped {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mapped {
    fn open(path: &Path) -> std::io::Result<Self> {
        let file = fs::File::open(path)?;
        let len = usize::try_from(file.metadata()?.len()).expect("a 64-bit host");
        if len == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the file is empty"));
        }
        // SAFETY: maps `len` bytes of an open file read-only and private;
        // the result is checked, and Drop unmaps it.
        let ptr =
            unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Mapped { ptr, len })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is `len` readable bytes and lives as long as self.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: unmaps what open mapped; nothing borrows it past self.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

fn kernel(path: &Path) -> Outcome {
    let elf = Mapped::open(path)
        .map_err(|e| problem(format!("cannot read the guest kernel {}: {e}", path.display()), INSTALL))?;
    let elf = elf.bytes();
    let not_ours =
        |e: anyhow::Error| problem(format!("{} is not a seedvm guest kernel ({e:#})", path.display()), INSTALL);
    symbols::lookup(elf, &[KERNEL_SYMBOL]).map_err(not_ours)?;
    let (symbol, patch) = NEWEST_PATCH_SYMBOL;
    symbols::lookup(elf, &[symbol]).map_err(|_| {
        problem(format!("the guest kernel {} was built without patch {patch}", path.display()), INSTALL)
    })?;
    Ok(format!("{}, with patches to {patch}", path.display()))
}

fn initramfs(path: &Path) -> Outcome {
    let mut magic = [0u8; 6];
    let read = fs::File::open(path).and_then(|f| std::os::unix::fs::FileExt::read_exact_at(&f, &mut magic, 0));
    read.map_err(|e| problem(format!("cannot read the guest initramfs {}: {e}", path.display()), INSTALL))?;
    if &magic != b"070701" {
        return Err(problem(format!("{} is not an initramfs (a newc cpio archive)", path.display()), INSTALL));
    }
    Ok(path.display().to_string())
}

/// The least headroom on the way from the cgroup v2 group `group` (as
/// /proc/self/cgroup names it) up to `root`: each limited group's
/// memory.max less what it holds that cannot be reclaimed, which is
/// memory.current less its file pages (memory.stat's active_file and
/// inactive_file; the page cache of an image read is reclaimable). None
/// when no group on the way is limited.
fn cgroup_headroom(root: &Path, group: &str) -> Option<u64> {
    let number = |dir: &Path, name: &str| fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
    let mut dir = root.join(group.trim_start_matches('/'));
    let mut least: Option<u64> = None;
    loop {
        // memory.max reads "max" in a group without a limit.
        if let (Some(max), Some(current)) = (number(&dir, "memory.max"), number(&dir, "memory.current")) {
            let stat = fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
            let file: u64 = stat
                .lines()
                .filter_map(|l| l.split_once(' '))
                .filter(|(key, _)| matches!(*key, "active_file" | "inactive_file"))
                .filter_map(|(_, v)| v.parse::<u64>().ok())
                .sum();
            let headroom = max.saturating_sub(current.saturating_sub(file));
            least = Some(least.map_or(headroom, |l| l.min(headroom)));
        }
        if dir == root || !dir.pop() {
            return least;
        }
    }
}

/// Bytes free for this process: MemAvailable, or less under cgroup limits.
pub fn free_memory() -> Result<u64, Problem> {
    let meminfo = fs::read_to_string("/proc/meminfo")
        .map_err(|e| problem(format!("cannot read /proc/meminfo: {e}"), "mount /proc"))?;
    let available = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .ok_or_else(|| problem("/proc/meminfo has no MemAvailable", "run a Linux kernel from 3.14 on"))?
        * 1024;
    // A host without cgroup v2 has no "0::" line, and no group limits.
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let headroom = cgroup
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .and_then(|g| cgroup_headroom(Path::new("/sys/fs/cgroup"), g));
    Ok(headroom.map_or(available, |h| h.min(available)))
}

fn memory(guest: u64) -> Outcome {
    let free = free_memory()?;
    let need = guest + OVERHEAD;
    let found = format!("{} MiB free; a {} MiB guest needs about {} MiB", free >> 20, guest >> 20, need >> 20);
    if free < need {
        return Err(problem(found, "free some memory, or give the guest less with --memory MIB"));
    }
    Ok(found)
}

/// Every check, in order: the host's, with the CPU the run goes on, the
/// guest kernel and (for a boot) the initramfs a run would use, and (for a
/// boot) free memory for a guest of `guest_memory` bytes.
pub fn checks(kernel_path: &Path, run_on: usize, boot: Option<(&Path, u64)>) -> Vec<(&'static str, Outcome)> {
    let mut all = vec![("kvm", kvm()), ("cpu", cpu(run_on)), ("counter", counter()), ("kernel", kernel(kernel_path))];
    if let Some((initramfs_path, guest_memory)) = boot {
        all.push(("initramfs", initramfs(initramfs_path)));
        all.push(("memory", memory(guest_memory)));
    }
    all
}

/// The first failed check, as an error.
pub fn require(checks: Vec<(&'static str, Outcome)>) -> anyhow::Result<()> {
    match checks.into_iter().find_map(|(name, outcome)| outcome.err().map(|p| (name, p))) {
        Some((name, p)) => anyhow::bail!("{name}: {p}"),
        None => Ok(()),
    }
}

/// The checks as the doctor's result.
pub fn report(checks: &[(&'static str, Outcome)]) -> Json {
    let items = checks
        .iter()
        .map(|(name, outcome)| {
            let (ok, detail, fix) = match outcome {
                Ok(found) => (true, found.clone(), Json::Null),
                Err(p) => (false, p.what.clone(), Json::str(p.fix.clone())),
            };
            Json::Obj(vec![
                ("name", Json::str(*name)),
                ("ok", Json::Bool(ok)),
                ("detail", Json::str(detail)),
                ("fix", fix),
            ])
        })
        .collect();
    Json::Obj(vec![("ok", Json::Bool(checks.iter().all(|(_, o)| o.is_ok()))), ("checks", Json::Arr(items))])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch cgroup tree: `groups` are (path, memory.max, memory.current,
    /// file pages), "max" for no limit.
    fn tree(groups: &[(&str, &str, u64, u64)]) -> std::path::PathBuf {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../target/test-scratch/cgroup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, max, current, file) in groups {
            let dir = root.join(path);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("memory.max"), format!("{max}\n")).unwrap();
            fs::write(dir.join("memory.current"), format!("{current}\n")).unwrap();
            let stat =
                format!("anon 1\nfile {file}\nactive_file {}\ninactive_file {}\nshmem 0\n", file / 4, file - file / 4);
            fs::write(dir.join("memory.stat"), stat).unwrap();
        }
        root
    }

    #[test]
    fn the_extended_family_and_model_count() {
        assert_eq!(family_model(0x0009_06ea), (6, 0x9e)); // i7-8750H
        assert_eq!(family_model(0x00a2_0f10), (0x19, 0x21)); // a Zen 3 Ryzen
        assert_eq!(family_model(0x0000_0f41), (0xf, 0x4)); // a Pentium 4
    }

    #[test]
    fn headroom_counts_page_cache_as_free_and_takes_the_tightest_group() {
        const M: u64 = 1 << 20;
        let root = tree(&[
            ("user.slice", &(4096 * M).to_string(), 3000 * M, 0),
            ("user.slice/limited.slice", &(1024 * M).to_string(), 900 * M, 600 * M),
            ("user.slice/limited.slice/run.scope", "max", 900 * M, 600 * M),
        ]);
        // The slice: 1024 MiB less the 300 MiB that is not page cache.
        assert_eq!(cgroup_headroom(&root, "/user.slice/limited.slice/run.scope"), Some(724 * M));
        // Above it, the user slice is the tighter: 4096 - 3000.
        let root2 = tree(&[("a", &(4096 * M).to_string(), 4000 * M, 0), ("a/b", "max", 10 * M, 0)]);
        assert_eq!(cgroup_headroom(&root2, "/a/b"), Some(96 * M));
        assert_eq!(cgroup_headroom(&root2, "/"), None);
        fs::remove_dir_all(&root2).unwrap();
    }
}
