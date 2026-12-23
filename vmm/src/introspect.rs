//! What only the guest's kernel knows: which thread is running, where in user
//! space it was, which file a page of its memory comes from, and what a
//! debugger wants of a program: its threads, the registers each has in user
//! space, and its memory. The VMM reads it out of the kernel's own structures
//! in guest memory, by the offsets kernel patch 0011 lists. The guest does
//! nothing for it, so looking changes nothing it could see.
//!
//! Everything here is an `Option`: a pointer that leads nowhere (the kernel is
//! in the middle of changing it, or it is not what it seems) gives no answer.

use anyhow::Result;
use kvm_bindings::kvm_regs;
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
/// Where a walk along one of the kernel's lists gives up: it was caught in the
/// middle of a change.
const LIST: usize = 1 << 16;
/// struct pt_regs, in 64-bit words: R15 to RDI, then ORIG_RAX and what an
/// interrupt saves.
const PT_REGS: usize = 21;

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
    init_task: u64,
    /// The operations of files that are only in memory.
    shmem_ops: u64,
    /// The operations of the mappings the kernel makes itself, the one of them
    /// that is its library for programs, and that library's address.
    special_ops: u64,
    vdso: u64,
    vdso_image: u64,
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
    task_tasks: u64,
    task_mm: u64,
    task_stack: u64,
    stack_size: u64,
    task_fs_base: u64,
    task_gs_base: u64,
    task_signal: u64,
    task_thread_node: u64,
    signal_threads: u64,
    mm_pgd: u64,
    mm_auxv: u64,
    auxv_size: u64,
    mm_exe_file: u64,
    file_dentry: u64,
    mm_maps: u64,
    map_start: u64,
    map_end: u64,
    map_flags: u64,
    map_ops: u64,
    map_page: u64,
    map_file: u64,
    map_special: u64,
    file_mapping: u64,
    mapping_ops: u64,
    mapping_pages: u64,
    node_shift: u64,
    node_slots: u64,
}

/// How many offsets that is.
const LAYOUT: usize = 43;

impl Kernel {
    /// `vmlinux` is the kernel image.
    pub fn new(vmlinux: &[u8]) -> Result<Self> {
        let names = [
            "seedvm_layout",
            "current_task",
            "cpu_current_top_of_stack",
            "__irq_regs",
            "vmemmap_base",
            "init_task",
            "shmem_aops",
            "special_mapping_vmops",
            "vdso_mapping",
            "vdso_image_64",
        ];
        let found = symbols::lookup(vmlinux, &names)?;
        let [layout, current_task, stack_top, irq_regs, vmemmap, init_task, shmem_ops, special_ops, vdso, vdso_image] =
            found.try_into().expect("one address a name");
        Ok(Kernel {
            layout,
            current_task,
            stack_top,
            irq_regs,
            vmemmap,
            init_task,
            shmem_ops,
            special_ops,
            vdso,
            vdso_image,
        })
    }

    /// The guest as the page tables at `cr3` show it; none before the kernel
    /// has mapped itself.
    pub fn view<'a>(&self, memory: &'a GuestMemoryMmap, cr3: u64) -> Option<View<'a>> {
        let mut raw = [0u8; LAYOUT * 4];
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
            task_tasks: next(),
            task_mm: next(),
            task_stack: next(),
            stack_size: next(),
            task_fs_base: next(),
            task_gs_base: next(),
            task_signal: next(),
            task_thread_node: next(),
            signal_threads: next(),
            mm_pgd: next(),
            mm_auxv: next(),
            auxv_size: next(),
            mm_exe_file: next(),
            file_dentry: next(),
            mm_maps: next(),
            map_start: next(),
            map_end: next(),
            map_flags: next(),
            map_ops: next(),
            map_page: next(),
            map_file: next(),
            map_special: next(),
            file_mapping: next(),
            mapping_ops: next(),
            mapping_pages: next(),
            node_shift: next(),
            node_slots: next(),
        };
        Some(View { memory, cr3, kernel: *self, layout })
    }
}

/// A thread, by the address of its task_struct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Task(u64);

/// A program's memory: its struct mm_struct, and its page tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    mm: u64,
    pub cr3: u64,
}

/// A part of a program's memory that the kernel maps the same way (struct
/// vm_area_struct).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub start: u64,
    pub end: u64,
    /// VM_READ, VM_WRITE, VM_EXEC and VM_SHARED, from bit 0 on.
    pub flags: u64,
    /// The offset in what it maps.
    pub offset: u64,
    backing: Backing,
}

/// What a mapping maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backing {
    /// Memory of the program's own, which begins as zeros.
    Zeros,
    /// This struct file.
    File(u64),
    /// Something of the kernel's, by its struct vm_special_mapping.
    Special(u64),
}

/// What a program would find in a page of its memory that is not there yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Absent {
    Zeros,
    /// The page at this guest-physical address, which the kernel has.
    Page(u64),
    /// This page of the file at this path in its file system, which the kernel
    /// has not read yet.
    File(String, u64),
}

/// A thread's name and numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thread {
    /// Its program's.
    pub pid: u32,
    pub tid: u32,
    pub comm: String,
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

    /// The thread whose task_struct is at `address`.
    pub fn task(&self, address: u64) -> Task {
        Task(address)
    }

    /// The program `task` is a thread of.
    pub fn pid(&self, Task(task): Task) -> Option<u32> {
        self.u32(task + self.layout.task_tgid)
    }

    pub fn tid(&self, Task(task): Task) -> Option<u32> {
        self.u32(task + self.layout.task_pid)
    }

    /// The first thread of every program, and of the kernel.
    pub fn programs(&self) -> Option<Vec<Task>> {
        let node = self.kernel.init_task + self.layout.task_tasks;
        Some(self.list(node)?.into_iter().map(|node| Task(node - self.layout.task_tasks)).collect())
    }

    /// The threads of the program `task` is one of.
    pub fn threads(&self, Task(task): Task) -> Option<Vec<Task>> {
        let head = self.u64(task + self.layout.task_signal)? + self.layout.signal_threads;
        Some(self.list(head)?.into_iter().map(|node| Task(node - self.layout.task_thread_node)).collect())
    }

    /// The nodes of the list that begins at `head` (a struct list_head).
    fn list(&self, head: u64) -> Option<Vec<u64>> {
        let mut nodes = Vec::new();
        let mut node = self.u64(head)?;
        while node != head {
            if nodes.len() == LIST {
                return None;
            }
            nodes.push(node);
            node = self.u64(node)?;
        }
        Some(nodes)
    }

    /// The registers `task` entered the kernel with, and ORIG_RAX: what it
    /// goes on with in user space, unless the kernel changes them first.
    pub fn saved_regs(&self, Task(task): Task) -> Option<(kvm_regs, u64)> {
        let top = self.u64(task + self.layout.task_stack)? + self.layout.stack_size;
        let mut raw = [0u8; PT_REGS * 8];
        if read_virt(self.memory, self.cr3, top - self.layout.regs_size, &mut raw) != raw.len() {
            return None;
        }
        let mut words = [0u64; PT_REGS];
        for (word, bytes) in words.iter_mut().zip(raw.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        let [r15, r14, r13, r12, rbp, rbx, r11, r10, r9, r8, rax, rcx, rdx, rsi, rdi, orig_rax, rip, _, rflags, rsp, _] =
            words;
        let regs =
            kvm_regs { rax, rbx, rcx, rdx, rsi, rdi, rsp, rbp, r8, r9, r10, r11, r12, r13, r14, r15, rip, rflags };
        Some((regs, orig_rax))
    }

    /// The bases of FS and GS that `task` had when it left the CPU.
    pub fn saved_bases(&self, Task(task): Task) -> Option<(u64, u64)> {
        Some((self.u64(task + self.layout.task_fs_base)?, self.u64(task + self.layout.task_gs_base)?))
    }

    /// The memory of the program `task` is a thread of; none for a thread of
    /// the kernel, and one that has exited.
    pub fn space(&self, Task(task): Task) -> Option<Space> {
        let mm = self.u64(task + self.layout.task_mm).filter(|mm| *mm != 0)?;
        let cr3 = translate(self.memory, self.cr3, self.u64(mm + self.layout.mm_pgd)?)?;
        Some(Space { mm, cr3 })
    }

    /// What the kernel told the program as it started (its auxiliary vector).
    pub fn auxv(&self, space: Space) -> Option<Vec<u8>> {
        let mut raw = vec![0u8; self.layout.auxv_size as usize];
        (read_virt(self.memory, self.cr3, space.mm + self.layout.mm_auxv, &mut raw) == raw.len()).then_some(raw)
    }

    /// The program's file, by its path in its own file system.
    pub fn executable(&self, space: Space) -> Option<String> {
        let file = self.u64(space.mm + self.layout.mm_exe_file).filter(|file| *file != 0)?;
        self.path(self.u64(file + self.layout.file_dentry)?)
    }

    /// What the program has mapped, in order.
    pub fn mappings(&self, space: Space) -> Option<Vec<Mapping>> {
        let mut maps = Vec::new();
        let root = self.u64(space.mm + self.layout.mm_maps)?;
        if root & 3 == 2 {
            self.leaves(root, u64::MAX, 0, &mut maps)?;
        } else if root != 0 {
            // No node: the only mapping.
            maps.push(root);
        }
        maps.into_iter().map(|map| self.mapping(map)).collect()
    }

    fn mapping(&self, map: u64) -> Option<Mapping> {
        let l = &self.layout;
        let ops = self.u64(map + l.map_ops)?;
        let backing = if ops == 0 {
            Backing::Zeros
        } else if ops == self.kernel.special_ops {
            Backing::Special(self.u64(map + l.map_special)?)
        } else {
            Backing::File(self.u64(map + l.map_file)?)
        };
        Some(Mapping {
            start: self.u64(map + l.map_start)?,
            end: self.u64(map + l.map_end)?,
            flags: self.u64(map + l.map_flags)?,
            offset: self.u64(map + l.map_page)? << 12,
            backing,
        })
    }

    /// The entries of the maple tree's node at `node`, whose last index is
    /// `last`, in order. The kernel's own comments (linux/maple_tree.h) describe
    /// it: a node is 256 bytes, a pointer to one has its type in bits 3 to 6,
    /// and its slots are behind a pointer to its parent and the last index of
    /// each slot but the last.
    fn leaves(&self, node: u64, last: u64, depth: usize, found: &mut Vec<u64>) -> Option<()> {
        const DEPTH: usize = 8;
        const LEAF: u64 = 1;
        const RANGE: u64 = 2;
        if depth == DEPTH {
            return None;
        }
        let kind = node >> 3 & 0xf;
        let slots = if kind == LEAF || kind == RANGE { 16 } else { 10 };
        let node = node & !0xff;
        for i in 0..slots {
            let end = if i < slots - 1 { self.u64(node + 8 + i * 8)? } else { last };
            // None behind the last slot in use.
            let end = if end == 0 && i > 0 { last } else { end };
            let entry = self.u64(node + 8 + (slots - 1 + i) * 8)?;
            if kind != LEAF {
                self.leaves(entry, end, depth + 1, found)?;
            } else if entry != 0 {
                found.push(entry);
            }
            if end >= last {
                break;
            }
        }
        Some(())
    }

    /// The name of what `mapping` maps: a file's is its path in its file
    /// system.
    pub fn name(&self, mapping: &Mapping) -> Option<String> {
        match mapping.backing {
            Backing::Zeros => None,
            Backing::File(file) => self.path(self.u64(file + self.layout.file_dentry)?),
            Backing::Special(special) => self.string(self.u64(special)?, NAME),
        }
    }

    /// What the program would find at `va`, whose page is not there; none if
    /// nothing is mapped there.
    pub fn absent(&self, space: Space, va: u64) -> Option<Absent> {
        let mapping = self.mappings(space)?.into_iter().find(|m| (m.start..m.end).contains(&va))?;
        if mapping.flags & 7 == 0 {
            // Not the program's to look at: a guard, say.
            return None;
        }
        let l = &self.layout;
        let index = (va - mapping.start + mapping.offset) >> 12;
        match mapping.backing {
            Backing::Zeros => Some(Absent::Zeros),
            Backing::File(file) => {
                let pages = self.u64(file + l.file_mapping)?;
                if let Some(page) = self.cached(pages, index) {
                    return Some(Absent::Page(page));
                }
                if self.u64(pages + l.mapping_ops)? == self.kernel.shmem_ops {
                    return Some(Absent::Zeros);
                }
                Some(Absent::File(self.name(&mapping)?, index))
            }
            Backing::Special(special) if special == self.kernel.vdso => {
                let image = self.u64(self.kernel.vdso_image)?;
                translate(self.memory, self.cr3, image + (index << 12)).map(Absent::Page)
            }
            // The clock's pages.
            Backing::Special(_) => None,
        }
    }

    /// The guest-physical address of page `index` of a file (struct
    /// address_space), if the kernel has it. Its pages are in an XArray
    /// (linux/xarray.h): a node has 64 slots, and an entry's low bits tell a
    /// pointer (00) from a node or a reference to another slot (10) and from
    /// what is left of a page that is gone (1).
    fn cached(&self, mapping: u64, index: u64) -> Option<u64> {
        let l = &self.layout;
        let mut entry = self.u64(mapping + l.mapping_pages)?;
        let mut above = None;
        while entry & 3 == 2 {
            if entry < 256 {
                // Another slot of the same node: a folio of several pages.
                entry = self.u64(above? + l.node_slots + (entry >> 2) * 8)?;
                continue;
            }
            let node = entry - 2;
            let mut shift = [0u8; 1];
            if self.read(node + l.node_shift, &mut shift) == 0 || (above.is_none() && index >> shift[0] >= 64) {
                return None;
            }
            above = Some(node);
            entry = self.u64(node + l.node_slots + (index >> shift[0] & 63) * 8)?;
        }
        if entry == 0 || entry & 3 != 0 || (above.is_none() && index != 0) {
            return None;
        }
        // The folio's first page, and which of the file's that is.
        let first = (entry - self.u64(self.kernel.vmemmap)?) / l.page_size;
        Some((first + index - self.u64(entry + l.page_index)?) << 12)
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
        let path = self.path(self.u64(inode + l.inode_dentry)?.checked_sub(l.dentry_alias)?)?;
        let offset = (self.u64(page + l.page_index)? << 12) + (pa & 0xfff);
        Some((path, offset))
    }

    /// The path of the struct dentry at `dentry` in its file system.
    fn path(&self, mut dentry: u64) -> Option<String> {
        let l = &self.layout;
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
                return Some(format!("/{}", names.join("/")));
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
        let kernel = Kernel {
            layout: 0x4000,
            current_task: 0x4100,
            stack_top: 0x4108,
            irq_regs: 0x4110,
            vmemmap: 0x4118,
            init_task: 0x30_0000,
            shmem_ops: 0x5555,
            special_ops: 0x6666,
            vdso: 0x40_1500,
            vdso_image: 0x4120,
        };
        // flags, mask, pid, tgid, comm, regs size, ip, cs, then the page's
        // size, mapping and index, host, i_dentry, d_alias, d_parent, d_name;
        // the task's tasks, mm, stack and its size, FS and GS, signal and
        // thread_node, thread_head, pgd, auxv and its size, exe_file, f_path;
        // the mm's maps, a map's start, end, flags, operations, offset, file
        // and data, the file's mapping, its operations and pages, and an
        // XArray node's shift and slots.
        let layout: [u32; LAYOUT] = [
            0, 4, 8, 12, 16, 64, 0, 8, 32, 0, 8, 8, 16, 24, 0, 8, 32, 48, 56, 0x1000, 64, 72, 80, 88, 8, 0, 8, 16, 24,
            8, 32, 0, 8, 16, 24, 32, 40, 48, 16, 16, 24, 0, 8,
        ];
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
    fn it_finds_a_programs_threads_and_memory() {
        let (memory, kernel) = guest();
        let put = |at: u64, v: u64| memory.write_obj(v, GuestAddress(at)).unwrap();
        let view = kernel.view(&memory, CR3).unwrap();
        // The kernel's own first task, this one, and back.
        put(0x30_0000 + 32, TASK + 32);
        put(TASK + 32, 0x30_0000 + 32);
        assert_eq!(view.programs(), Some(vec![Task(TASK)]));
        // Two threads of one program.
        let (signal, second) = (0x31_0000, 0x32_0000);
        put(TASK + 80, signal);
        put(second + 80, signal);
        put(signal + 8, TASK + 88);
        put(TASK + 88, second + 88);
        put(second + 88, signal + 8);
        assert_eq!(view.threads(Task(second)), Some(vec![Task(TASK), Task(second)]));
        assert_eq!(view.pid(Task(TASK)), Some(40));
        assert_eq!(view.space(Task(TASK)), None);
        let (mm, file, dentry) = (0x33_0000, 0x34_0000, 0x35_0000);
        put(TASK + 48, mm);
        put(mm, 0x36_0000);
        put(mm + 8, 0x1234);
        put(mm + 24, file);
        put(file + 8, dentry);
        put(dentry, dentry);
        put(dentry + 8, 0x35_1000);
        memory.write_slice(b"sh\0", GuestAddress(0x35_1000)).unwrap();
        let space = view.space(Task(TASK)).unwrap();
        assert_eq!(space.cr3, 0x36_0000);
        assert_eq!(view.auxv(space).unwrap()[..8], 0x1234u64.to_le_bytes());
        assert_eq!(view.executable(space), Some("/sh".to_string()));
        put(TASK + 64, 7);
        put(TASK + 72, 8);
        assert_eq!(view.saved_bases(Task(TASK)), Some((7, 8)));
        // A list caught in the middle of a change does not end.
        put(second + 88, second + 88);
        assert_eq!(view.threads(Task(TASK)), None);
    }

    #[test]
    fn it_finds_what_is_mapped_and_not_there() {
        let (memory, kernel) = guest();
        let put = |at: u64, v: u64| memory.write_obj(v, GuestAddress(at)).unwrap();
        let view = kernel.view(&memory, CR3).unwrap();
        let space = Space { mm: 0x33_0000, cr3: CR3 };
        let map = |at: u64, fields: [u64; 6]| (0..).zip(fields).for_each(|(i, field)| put(at + i * 8, field));
        let (heap, code, shared, vdso) = (0x40_0000, 0x40_0100, 0x40_0200, 0x40_0280);
        let (file, pages, shmem) = (0x40_1000, 0x40_1100, 0x40_1200);
        map(heap, [0x1000, 0x3000, 3, 0, 1, 0]);
        map(code, [0x8000, 0xc000, 5, 1, 1, file]);
        map(shared, [0x10_0000, 0x10_2000, 11, 1, 0, file + 0x80]);
        assert_eq!(view.mappings(space), Some(vec![]));
        put(space.mm + 32, heap);
        assert_eq!(view.mappings(space).unwrap().len(), 1);
        // A node with two leaves: one full to its end, one with room.
        let (root, first, second) = (0x41_0000, 0x41_0100, 0x41_0200);
        put(space.mm + 32, root | 3 << 3 | 2);
        put(root + 8, 0xffff);
        put(root + 8 + 9 * 8, first | 1 << 3 | 4);
        put(root + 8 + 10 * 8, second | 1 << 3 | 4);
        for (i, (end, entry)) in [(0xfff, 0), (0x2fff, heap), (0x7fff, 0), (0xbfff, code), (0xffff, 0), (0xeee, 0xeee)]
            .into_iter()
            .enumerate()
        {
            put(first + 8 + i as u64 * 8, end);
            put(first + 8 + (15 + i as u64) * 8, entry);
        }
        map(vdso, [0x20_0000, 0x20_2000, 5, 0x6666, 0, 0]);
        put(vdso + 48, 0x40_1500);
        put(0x40_1500, 0x40_1580);
        memory.write_slice(b"[vdso]\0", GuestAddress(0x40_1580)).unwrap();
        put(0x4120, 0x70_0000);
        for (i, (end, entry)) in [(0x10_1fff, shared), (0x1f_ffff, 0), (0x20_1fff, vdso)].into_iter().enumerate() {
            put(second + 8 + i as u64 * 8, end);
            put(second + 8 + (15 + i as u64) * 8, entry);
        }
        let maps = view.mappings(space).unwrap();
        let starts: Vec<u64> = maps.iter().map(|m| m.start).collect();
        assert_eq!(starts, [0x1000, 0x8000, 0x10_0000, 0x20_0000]);
        assert_eq!((view.name(&maps[0]), view.name(&maps[3])), (None, Some("[vdso]".to_string())));
        assert_eq!(view.absent(space, 0x20_1008), Some(Absent::Page(0x70_1000)));

        assert_eq!(view.absent(space, 0x3000), None);
        assert_eq!(view.absent(space, 0x2fff), Some(Absent::Zeros));
        // The file's pages from the second on: that and the third are one
        // folio the kernel has, the fourth was dropped, the fifth never read.
        let (dentry, node) = (0x40_1300, 0x40_1400);
        put(file + 8, dentry);
        put(dentry, dentry);
        put(dentry + 8, 0x40_1380);
        memory.write_slice(b"sh\0", GuestAddress(0x40_1380)).unwrap();
        put(file + 16, pages);
        put(pages + 24, node | 2);
        let folio = 0x60_0000 + 0x123 * 32;
        put(folio + 8, 1);
        for (slot, entry) in [(1, folio), (2, 1 << 2 | 2), (3, 0x77)] {
            put(node + 8 + slot * 8, entry);
        }
        assert_eq!(view.absent(space, 0x8010), Some(Absent::Page(0x12_3000)));
        assert_eq!(view.absent(space, 0x9010), Some(Absent::Page(0x12_4000)));
        assert_eq!(view.absent(space, 0xa010), Some(Absent::File("/sh".to_string(), 3)));
        assert_eq!(view.absent(space, 0xb010), Some(Absent::File("/sh".to_string(), 4)));
        // Shared memory is a file too, with zeros where nothing was written.
        put(file + 0x80 + 16, shmem);
        put(shmem + 16, 0x5555);
        assert_eq!(view.absent(space, 0x10_1000), Some(Absent::Zeros));
        put(shmem + 24, folio);
        put(folio + 8, 0);
        assert_eq!(view.absent(space, 0x10_0000), Some(Absent::Page(0x12_3000)));
        assert_eq!(view.absent(space, 0x10_1000), Some(Absent::Zeros));
    }

    #[test]
    fn it_finds_the_registers_a_thread_goes_on_with() {
        let (memory, mut kernel) = guest();
        // struct pt_regs as it is.
        memory.write_obj(168u32, GuestAddress(0x4000 + 5 * 4)).unwrap();
        kernel.stack_top = 0;
        let view = kernel.view(&memory, CR3).unwrap();
        memory.write_obj(0x37_0000u64, GuestAddress(TASK + 56)).unwrap();
        for i in 0..PT_REGS as u64 {
            memory.write_obj(100 + i, GuestAddress(0x37_1000 - 168 + i * 8)).unwrap();
        }
        let (regs, orig_rax) = view.saved_regs(Task(TASK)).unwrap();
        assert_eq!((regs.r15, regs.rbx, regs.rax, regs.rdi, orig_rax), (100, 105, 110, 114, 115));
        assert_eq!((regs.rip, regs.rflags, regs.rsp), (116, 118, 119));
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
