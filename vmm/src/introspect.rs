//! What only the guest's kernel knows: which thread is running, where in user
//! space it was, and which file a page of its memory comes from. The VMM reads
//! it out of the kernel's own structures in guest memory, by the offsets
//! kernel patch 0011 lists. The guest does nothing for it, so looking changes
//! nothing it could see.
//!
//! Everything here is an `Option`: a pointer that leads nowhere (the kernel is
//! in the middle of changing it, or it is not what it seems) gives no answer.

use anyhow::Result;
use vm_memory::GuestMemoryMmap;

use crate::exact::{read_virt, translate, translate_page};
use crate::report::Json;
use crate::symbols;

/// User space ends here (4-level paging).
const USER_END: u64 = 1 << 47;
/// The kernel's TASK_COMM_LEN.
const COMM: usize = 16;
/// The longest path given, and the longest name in it (ext4's NAME_MAX).
const PATH_DEPTH: usize = 64;
const NAME: usize = 256;

/// Whether code at `rip` is a program's: the kernel's is in the upper half.
pub fn in_user(rip: u64) -> bool {
    rip < USER_END
}

/// Where the kernel keeps the pointers everything starts from.
#[derive(Clone, Copy, Debug)]
pub struct Kernel {
    layout: u64,
    current_task: u64,
    stack_top: u64,
    irq_regs: u64,
    vmemmap: u64,
}

/// kernel patch 0011's seedvm_layout, in its order.
#[derive(Clone, Copy, Debug)]
struct Layout {
    task_flags: u64,
    never_held: u64,
    task_pid: u64,
    task_tgid: u64,
    task_comm: u64,
    regs_size: u64,
    regs_ip: u64,
    regs_cs: u64,
    page_size: u64,
    page_mapping: u64,
    page_index: u64,
    mapping_host: u64,
    inode_dentry: u64,
    dentry_alias: u64,
    dentry_parent: u64,
    dentry_name: u64,
}

impl Kernel {
    /// `vmlinux` is the kernel image.
    pub fn new(vmlinux: &[u8]) -> Result<Self> {
        let names = ["seedvm_layout", "current_task", "cpu_current_top_of_stack", "__irq_regs", "vmemmap_base"];
        let found = symbols::lookup(vmlinux, &names)?;
        let [layout, current_task, stack_top, irq_regs, vmemmap] = found.try_into().expect("one address a name");
        Ok(Kernel { layout, current_task, stack_top, irq_regs, vmemmap })
    }

    /// The guest as the page tables at `cr3` show it; none before the kernel
    /// has mapped itself.
    pub fn view<'a>(&self, memory: &'a GuestMemoryMmap, cr3: u64) -> Option<View<'a>> {
        let mut raw = [0u8; 16 * 4];
        if read_virt(memory, cr3, self.layout, &mut raw) != raw.len() {
            return None;
        }
        let mut next = raw.as_chunks::<4>().0.iter().map(|b| u64::from(u32::from_le_bytes(*b)));
        let mut next = || next.next().expect("as many offsets as fields");
        let layout = Layout {
            task_flags: next(),
            never_held: next(),
            task_pid: next(),
            task_tgid: next(),
            task_comm: next(),
            regs_size: next(),
            regs_ip: next(),
            regs_cs: next(),
            page_size: next(),
            page_mapping: next(),
            page_index: next(),
            mapping_host: next(),
            inode_dentry: next(),
            dentry_alias: next(),
            dentry_parent: next(),
            dentry_name: next(),
        };
        Some(View { memory, cr3, kernel: *self, layout })
    }
}

/// A thread, by the address of its task_struct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Task(u64);

/// A thread's name and numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    pid: u32,
    tid: u32,
    comm: String,
}

impl Thread {
    pub fn fields(&self) -> Vec<(&'static str, Json)> {
        vec![
            ("pid", Json::Num(self.pid.into())),
            ("tid", Json::Num(self.tid.into())),
            ("comm", Json::str(self.comm.as_str())),
        ]
    }
}

/// A place in a program's memory: its address, and the file mapped there with
/// the address's offset in it (none for memory that is no file's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub address: u64,
    pub file: Option<(String, u64)>,
}

impl Place {
    pub fn to_json(&self) -> Json {
        Json::Obj(vec![
            ("address", Json::Num(self.address)),
            ("file", Json::opt(self.file.as_ref(), |(path, _)| Json::str(path.as_str()))),
            ("offset", Json::opt(self.file.as_ref(), |(_, offset)| Json::Num(*offset))),
        ])
    }
}

/// The thread a pause holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub task: Task,
    thread: Thread,
    /// Interrupted in user space; else in the kernel, and held as its system
    /// call or fault returns.
    in_user: bool,
    /// Where it goes on in user space.
    at: Place,
}

impl Held {
    pub fn to_json(&self) -> Json {
        let mut fields = self.thread.fields();
        fields.push(("in", Json::str(if self.in_user { "user" } else { "kernel" })));
        fields.push(("at", self.at.to_json()));
        Json::Obj(fields)
    }
}

pub struct View<'a> {
    pub memory: &'a GuestMemoryMmap,
    pub cr3: u64,
    kernel: Kernel,
    layout: Layout,
}

impl View<'_> {
    fn u64(&self, va: u64) -> Option<u64> {
        let mut raw = [0u8; 8];
        (read_virt(self.memory, self.cr3, va, &mut raw) == raw.len()).then(|| u64::from_le_bytes(raw))
    }

    fn u32(&self, va: u64) -> Option<u32> {
        let mut raw = [0u8; 4];
        (read_virt(self.memory, self.cr3, va, &mut raw) == raw.len()).then(|| u32::from_le_bytes(raw))
    }

    /// The NUL-ended string at `va`, at most `most` bytes of it.
    fn string(&self, va: u64, most: usize) -> Option<String> {
        let mut raw = vec![0u8; most];
        let n = read_virt(self.memory, self.cr3, va, &mut raw);
        let end = raw[..n].iter().position(|b| *b == 0)?;
        Some(String::from_utf8_lossy(&raw[..end]).into_owned())
    }

    /// The thread on the CPU.
    pub fn current(&self) -> Option<Task> {
        self.u64(self.kernel.current_task).filter(|task| *task != 0).map(Task)
    }

    pub fn thread(&self, Task(task): Task) -> Option<Thread> {
        Some(Thread {
            pid: self.u32(task + self.layout.task_tgid)?,
            tid: self.u32(task + self.layout.task_pid)?,
            comm: self.string(task + self.layout.task_comm, COMM)?,
        })
    }

    /// The thread the interrupt being handled found on the CPU, as the pause
    /// it asks for holds it; none when it is one the guest never holds.
    pub fn interrupted(&self) -> Option<Held> {
        let task = self.current()?;
        if u64::from(self.u32(task.0 + self.layout.task_flags)?) & self.layout.never_held != 0 {
            return None;
        }
        let regs = self.u64(self.kernel.irq_regs)?;
        let in_user = self.u64(regs + self.layout.regs_cs)? & 3 == 3;
        // Interrupted in the kernel, it goes on in user space from the
        // registers it entered the kernel with, at the top of its stack.
        let entry = if in_user { regs } else { self.u64(self.kernel.stack_top)? - self.layout.regs_size };
        let ip = self.u64(entry + self.layout.regs_ip)?;
        Some(Held { task, thread: self.thread(task)?, in_user, at: self.place(ip) })
    }

    /// Which file the page of user space at `va` comes from, by its path in
    /// its own file system.
    pub fn place(&self, va: u64) -> Place {
        Place { address: va, file: in_user(va).then(|| self.file(va)).flatten() }
    }

    fn file(&self, va: u64) -> Option<(String, u64)> {
        self.file_at(translate(self.memory, self.cr3, va)?)
    }

    /// Which file the page of memory at guest-physical address `pa` holds a
    /// part of, by its path in its own file system, and the address's offset
    /// in it.
    pub fn file_at(&self, pa: u64) -> Option<(String, u64)> {
        let l = &self.layout;
        let page = self.u64(self.kernel.vmemmap)? + (pa >> 12) * l.page_size;
        let mapping = self.u64(page + l.page_mapping)?;
        // The low bits mark memory that is no file's (PAGE_MAPPING_FLAGS).
        if mapping == 0 || mapping & 3 != 0 {
            return None;
        }
        let inode = self.u64(mapping + l.mapping_host)?;
        let mut dentry = self.u64(inode + l.inode_dentry)?.checked_sub(l.dentry_alias)?;
        let mut names = Vec::new();
        for _ in 0..PATH_DEPTH {
            let parent = self.u64(dentry + l.dentry_parent)?;
            if parent == dentry {
                // The root of a file system; or of memory that programs
                // share, a file without a directory ("dev/zero", "memfd:x").
                let name = self.string(self.u64(dentry + l.dentry_name)?, NAME)?;
                if name != "/" {
                    names.push(name);
                }
                names.reverse();
                let offset = (self.u64(page + l.page_index)? << 12) + (pa & 0xfff);
                return Some((format!("/{}", names.join("/")), offset));
            }
            names.push(self.string(self.u64(dentry + l.dentry_name)?, NAME)?);
            dentry = parent;
        }
        None
    }

    /// Whether `va` can be read, or with `write` written, as it is mapped: if
    /// not, touching it faults first. Its guest-physical address if so.
    pub fn reach(&self, va: u64, write: bool) -> Option<u64> {
        let (pa, writable) = translate_page(self.memory, self.cr3, va)?;
        (writable || !write).then_some(pa)
    }

    /// Reads `buf` at `va`; how much of it is mapped.
    pub fn read(&self, va: u64, buf: &mut [u8]) -> usize {
        read_virt(self.memory, self.cr3, va, buf)
    }
}

#[cfg(test)]
mod tests {
    use vm_memory::{Bytes, GuestAddress};

    use super::*;

    const CR3: u64 = 0x1000;
    const TASK: u64 = 0x20_0000;

    /// A guest whose first 2 MiB pages map to themselves and a layout with
    /// every structure's fields 8 bytes apart.
    fn guest() -> (GuestMemoryMmap, Kernel) {
        let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(0), 16 << 20)]).unwrap();
        let put = |at: u64, v: u64| memory.write_obj(v, GuestAddress(at)).unwrap();
        put(CR3, 0x2000 | 7);
        put(0x2000, 0x3000 | 7);
        for i in 0..8u64 {
            put(0x3000 + i * 8, (i << 21) | 0x80 | if i == 7 { 5 } else { 7 });
        }
        let kernel =
            Kernel { layout: 0x4000, current_task: 0x4100, stack_top: 0x4108, irq_regs: 0x4110, vmemmap: 0x4118 };
        // flags, mask, pid, tgid, comm, regs size, ip, cs, then the page's
        // size, mapping and index, host, i_dentry, d_alias, d_parent, d_name.
        let layout: [u32; 16] = [0, 4, 8, 12, 16, 64, 0, 8, 32, 0, 8, 8, 16, 24, 0, 8];
        for (i, v) in layout.iter().enumerate() {
            memory.write_obj(*v, GuestAddress(0x4000 + i as u64 * 4)).unwrap();
        }
        put(0x4100, TASK);
        put(0x4108, 0x5000);
        put(0x4110, 0x4800);
        put(0x4118, 0x60_0000);
        put(TASK + 8, 41 | 40 << 32); // pid (the thread), tgid
        memory.write_slice(b"python3\0", GuestAddress(TASK + 16)).unwrap();
        (memory, kernel)
    }

    #[test]
    fn it_names_the_thread_and_where_it_goes_on() {
        let (memory, kernel) = guest();
        let put = |at: u64, v: u64| memory.write_obj(v, GuestAddress(at)).unwrap();
        let view = kernel.view(&memory, CR3).unwrap();
        put(0x4800, 0x40_0123); // interrupted there,
        put(0x4808, 0x33); // in user space
        let held = view.interrupted().unwrap();
        assert_eq!((held.thread.pid, held.thread.tid, held.thread.comm.as_str()), (40, 41, "python3"));
        assert!(held.in_user);
        assert_eq!(held.at, Place { address: 0x40_0123, file: None });
        put(0x4808, 0x10); // in the kernel: the registers at the stack's top
        put(0x5000 - 64, 0x40_0456);
        let held = view.interrupted().unwrap();
        assert!(!held.in_user);
        assert_eq!(held.at.address, 0x40_0456);
        put(TASK, 4); // a thread the guest never holds
        assert_eq!(view.interrupted(), None);
    }

    #[test]
    fn it_finds_the_file_a_page_comes_from() {
        let (memory, kernel) = guest();
        let put = |at: u64, v: u64| memory.write_obj(v, GuestAddress(at)).unwrap();
        let view = kernel.view(&memory, CR3).unwrap();
        let (page, mapping, inode) = (0x60_0000 + 0x401 * 32, 0x80_0000, 0x80_1000);
        let (root, usr, lib) = (0x80_2000, 0x80_3000, 0x80_4000);
        put(page, mapping);
        put(page + 8, 3); // the file's fourth page
        put(mapping + 8, inode);
        put(inode + 16, lib + 24);
        for (dentry, parent, name, text) in
            [(root, root, 0x80_5000, "/\0"), (usr, root, 0x80_5100, "usr\0"), (lib, usr, 0x80_5200, "lib.so\0")]
        {
            put(dentry, parent);
            put(dentry + 8, name);
            memory.write_slice(text.as_bytes(), GuestAddress(name)).unwrap();
        }
        assert_eq!(view.place(0x40_1234).file, Some(("/usr/lib.so".to_string(), 0x3234)));
        put(lib, lib); // no directory's
        assert_eq!(view.place(0x40_1234).file, Some(("/lib.so".to_string(), 0x3234)));
        put(page, mapping | 1); // a program's own memory
        assert_eq!(view.place(0x40_1234).file, None);
        put(page, 0xffff_0000_0000); // leads nowhere
        assert_eq!(view.place(0x40_1234).file, None);
        assert_eq!(view.place(u64::MAX).file, None);
    }

    #[test]
    fn a_write_through_a_read_only_mapping_does_not_reach_memory() {
        let (memory, kernel) = guest();
        let view = kernel.view(&memory, CR3).unwrap();
        assert_eq!((view.reach(0x20_0010, false), view.reach(0x20_0010, true)), (Some(0x20_0010), Some(0x20_0010)));
        assert_eq!((view.reach(0xe0_0010, false), view.reach(0xe0_0010, true)), (Some(0xe0_0010), None));
        assert_eq!(view.reach(0x4000_0000, false), None);
    }
}
