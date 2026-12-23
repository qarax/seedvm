//! Reads files out of the guest's disk, for a debugger that wants the program
//! it looks at and its libraries (gdb.rs). The disk is an ext4 file system as
//! mke2fs makes it (image.rs) and the guest's kernel changes it; it is only
//! ever read here, and its journal is not replayed: a file that the guest
//! wrote moments ago may not be there yet.

use anyhow::{Context, Result, bail};

const SUPERBLOCK: u64 = 1024;
const MAGIC: u16 = 0xef53;
const ROOT: u32 = 2;
/// Of the incompatible features: block groups' descriptors are 64 bytes, and
/// not all in one place.
const FEATURE_64BIT: u32 = 0x80;
const FEATURE_META_BG: u32 = 0x10;
/// Inode flags: the file's blocks are in a tree of extents.
const EXTENTS: u32 = 0x8_0000;
const EXTENT_MAGIC: u16 = 0xf30a;
/// An extent longer than this is allocated but not written: it reads as zero.
const WRITTEN: u32 = 0x8000;
const S_IFMT: u16 = 0o170_000;
const S_IFDIR: u16 = 0o040_000;
const S_IFREG: u16 = 0o100_000;
const S_IFLNK: u16 = 0o120_000;
/// A tree of extents has at most this many levels below its root.
const EXTENT_DEPTH: usize = 5;
/// As many symbolic links as the kernel follows in a path.
const LINKS: usize = 40;

/// Reads the disk at an offset.
pub type Read<'a> = dyn FnMut(u64, &mut [u8]) -> Result<()> + 'a;

pub struct Ext4 {
    block: u64,
    inodes_per_group: u32,
    inode_size: u64,
    descriptors: u64,
    descriptor_size: u64,
}

/// A file.
#[derive(Clone, Debug)]
pub struct Inode {
    pub number: u32,
    pub mode: u16,
    pub links: u16,
    pub size: u64,
    pub modified: u32,
    flags: u32,
    /// The root of its tree of extents, or a short symbolic link's target.
    data: [u8; 60],
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(b[at..at + 2].try_into().unwrap())
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

impl Inode {
    pub fn is_file(&self) -> bool {
        self.mode & S_IFMT == S_IFREG
    }
}

impl Ext4 {
    pub fn new(read: &mut Read) -> Result<Self> {
        let mut sb = [0u8; 1024];
        read(SUPERBLOCK, &mut sb)?;
        if u16_at(&sb, 56) != MAGIC {
            bail!("the guest's disk is not an ext4 file system");
        }
        let features = u32_at(&sb, 96);
        if features & FEATURE_META_BG != 0 {
            bail!(
                "the guest's disk has its block groups' descriptors in several places (meta_bg), which is not supported"
            );
        }
        let block = 1024u64 << u32_at(&sb, 24);
        Ok(Ext4 {
            block,
            inodes_per_group: u32_at(&sb, 40),
            inode_size: u16_at(&sb, 88).into(),
            descriptors: (u64::from(u32_at(&sb, 20)) + 1) * block,
            descriptor_size: if features & FEATURE_64BIT != 0 { u16_at(&sb, 254).into() } else { 32 },
        })
    }

    fn inode(&self, read: &mut Read, number: u32) -> Result<Inode> {
        let (group, index) = ((number - 1) / self.inodes_per_group, (number - 1) % self.inodes_per_group);
        let mut descriptor = [0u8; 64];
        let size = self.descriptor_size.min(64) as usize;
        read(self.descriptors + u64::from(group) * self.descriptor_size, &mut descriptor[..size])?;
        let table = u64::from(u32_at(&descriptor, 40)) << 32 | u64::from(u32_at(&descriptor, 8));
        let mut raw = [0u8; 128];
        read(table * self.block + u64::from(index) * self.inode_size, &mut raw)?;
        Ok(Inode {
            number,
            mode: u16_at(&raw, 0),
            links: u16_at(&raw, 26),
            size: u64::from(u32_at(&raw, 108)) << 32 | u64::from(u32_at(&raw, 4)),
            modified: u32_at(&raw, 16),
            flags: u32_at(&raw, 32),
            data: raw[40..100].try_into().unwrap(),
        })
    }

    /// The disk's block that holds the file's block `index`; none where the
    /// file has a hole.
    fn map(&self, read: &mut Read, inode: &Inode, index: u32) -> Result<Option<u64>> {
        if inode.flags & EXTENTS == 0 {
            bail!("inode {} does not keep its blocks in extents, which is not supported", inode.number);
        }
        let mut node = inode.data.to_vec();
        for _ in 0..=EXTENT_DEPTH {
            if u16_at(&node, 0) != EXTENT_MAGIC {
                break;
            }
            let (entries, depth) = (usize::from(u16_at(&node, 2)), u16_at(&node, 6));
            // The last entry that begins at the block or before it.
            let mut entries = node[12..].as_chunks::<12>().0.iter().take(entries);
            let Some(entry) = entries.rfind(|entry| u32_at(*entry, 0) <= index) else { return Ok(None) };
            if depth == 0 {
                let (first, len) = (u32_at(entry, 0), u32::from(u16_at(entry, 4)));
                let start = u64::from(u16_at(entry, 6)) << 32 | u64::from(u32_at(entry, 8));
                return Ok((len <= WRITTEN && index - first < len).then(|| start + u64::from(index - first)));
            }
            let child = u64::from(u16_at(entry, 8)) << 32 | u64::from(u32_at(entry, 4));
            node = vec![0; self.block as usize];
            read(child * self.block, &mut node)?;
        }
        bail!("inode {} has a damaged extent tree", inode.number)
    }

    /// Reads at most `len` bytes of a file at `offset`: fewer at its end.
    pub fn read(&self, read: &mut Read, inode: &Inode, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0u8; inode.size.saturating_sub(offset).min(len as u64) as usize];
        let mut done = 0;
        while done < bytes.len() {
            let at = offset + done as u64;
            let within = at % self.block;
            let n = ((self.block - within) as usize).min(bytes.len() - done);
            if let Some(block) = self.map(read, inode, (at / self.block) as u32)? {
                read(block * self.block + within, &mut bytes[done..done + n])?;
            }
            done += n;
        }
        Ok(bytes)
    }

    /// Where a symbolic link leads.
    pub fn target(&self, read: &mut Read, inode: &Inode) -> Result<Option<String>> {
        if inode.mode & S_IFMT != S_IFLNK {
            return Ok(None);
        }
        let target = match inode.data.get(..inode.size as usize) {
            Some(short) if inode.flags & EXTENTS == 0 => short.to_vec(),
            _ => self.read(read, inode, 0, inode.size as usize)?,
        };
        Ok(Some(String::from_utf8_lossy(&target).into_owned()))
    }

    fn entry(&self, read: &mut Read, directory: &Inode, name: &str) -> Result<Option<u32>> {
        let list = self.read(read, directory, 0, directory.size as usize)?;
        let mut at = 0;
        while at + 8 <= list.len() {
            let (inode, len) = (u32_at(&list, at), usize::from(u16_at(&list, at + 4)));
            let name_len = usize::from(list[at + 6]);
            if inode != 0 && list.get(at + 8..at + 8 + name_len) == Some(name.as_bytes()) {
                return Ok(Some(inode));
            }
            if len < 8 {
                bail!("directory inode {} is damaged", directory.number);
            }
            at += len;
        }
        Ok(None)
    }

    /// The file at `path`, through symbolic links; with `last` unset, not
    /// through one that is itself what the path names.
    pub fn find(&self, read: &mut Read, path: &str, last: bool) -> Result<Option<Inode>> {
        let names =
            |path: &str| path.split('/').rev().filter(|n| !n.is_empty()).map(str::to_string).collect::<Vec<_>>();
        let mut left = names(path);
        let mut above = vec![self.inode(read, ROOT)?];
        let mut links = 0;
        while let Some(name) = left.pop() {
            let here = above.last().expect("the root at least");
            match name.as_str() {
                "." => continue,
                ".." => {
                    if above.len() > 1 {
                        above.pop();
                    }
                    continue;
                }
                _ if here.mode & S_IFMT != S_IFDIR => return Ok(None),
                _ => {}
            }
            let Some(number) = self.entry(read, here, &name)? else { return Ok(None) };
            let inode = self.inode(read, number)?;
            match self.target(read, &inode)? {
                Some(target) if last || !left.is_empty() => {
                    links += 1;
                    if links > LINKS {
                        return Ok(None);
                    }
                    if target.starts_with('/') {
                        above.truncate(1);
                    }
                    left.extend(names(&target));
                }
                _ => above.push(inode),
            }
        }
        above.pop().context("the root at least").map(Some)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::os::unix::fs::{FileExt, symlink};
    use std::path::Path;
    use std::process::Command;

    use super::*;

    /// An image of a tree with a big file, a sparse one, links and a directory
    /// of many files.
    fn image(name: &str) -> File {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/test-scratch");
        let tree = dir.join(format!("ext4-{name}-{}", std::process::id()));
        let image = tree.with_extension("img");
        fs::create_dir_all(tree.join("usr/lib/many")).unwrap();
        fs::write(tree.join("usr/lib/big"), big()).unwrap();
        let sparse = File::create(tree.join("sparse")).unwrap();
        sparse.set_len(1 << 20).unwrap();
        sparse.write_all_at(b"middle", 300_000).unwrap();
        drop(sparse);
        for i in 0..400 {
            fs::write(tree.join(format!("usr/lib/many/a-file-with-a-long-name-{i}")), i.to_string()).unwrap();
        }
        symlink("usr/lib", tree.join("lib")).unwrap();
        symlink("/lib/big", tree.join("usr/absolute")).unwrap();
        symlink("../lib/./big", tree.join("usr/relative")).unwrap();
        symlink("loop", tree.join("loop")).unwrap();
        symlink(format!("/{}usr/lib/big", "./".repeat(40)), tree.join("long")).unwrap();
        let made = Command::new("mke2fs")
            .args(["-q", "-F", "-t", "ext4", "-d"])
            .args([&tree, &image])
            .arg("16M")
            .status()
            .expect("mke2fs (e2fsprogs), which seedvm image import needs too");
        assert!(made.success());
        let file = File::open(&image).unwrap();
        fs::remove_dir_all(tree).unwrap();
        fs::remove_file(image).unwrap();
        file
    }

    fn big() -> Vec<u8> {
        (0..1_500_000u32).flat_map(|i| i.to_le_bytes()).take(5_000_001).collect()
    }

    #[test]
    fn it_reads_files_through_links() {
        let image = image("links");
        let read = &mut |at: u64, buf: &mut [u8]| Ok(image.read_exact_at(buf, at)?);
        let fs = Ext4::new(read).unwrap();
        for path in ["/usr/lib/big", "lib/big", "/usr/absolute", "/usr/relative", "/long", "/../usr//lib/big"] {
            let inode = fs.find(read, path, true).unwrap().unwrap_or_else(|| panic!("{path} is not there"));
            assert!(inode.is_file());
            assert_eq!(inode.size, 5_000_001);
            assert!(fs.read(read, &inode, 0, usize::MAX).unwrap() == big(), "{path} reads differently");
            assert!(fs.read(read, &inode, 4_999_000, 5000).unwrap() == big()[4_999_000..]);
            assert_eq!(fs.read(read, &inode, 6_000_000, 10).unwrap(), Vec::<u8>::new());
        }
        for path in ["/usr/lib/bigger", "/loop", "/usr/lib/big/x", "/lib/many/a-file"] {
            assert!(fs.find(read, path, true).unwrap().is_none(), "{path}");
        }
        let link = fs.find(read, "/usr/absolute", false).unwrap().unwrap();
        assert_eq!(fs.target(read, &link).unwrap(), Some("/lib/big".to_string()));
        let root = fs.find(read, "/", true).unwrap().unwrap();
        assert_eq!(fs.target(read, &root).unwrap(), None);
    }

    #[test]
    fn it_reads_holes_and_big_directories() {
        let image = image("holes");
        let read = &mut |at: u64, buf: &mut [u8]| Ok(image.read_exact_at(buf, at)?);
        let fs = Ext4::new(read).unwrap();
        let sparse = fs.find(read, "/sparse", true).unwrap().unwrap();
        let bytes = fs.read(read, &sparse, 0, usize::MAX).unwrap();
        assert_eq!((bytes.len(), &bytes[300_000..300_006]), (1 << 20, &b"middle"[..]));
        assert_eq!(bytes.iter().filter(|b| **b != 0).count(), 6);
        for i in [0, 399] {
            let file = fs.find(read, &format!("/lib/many/a-file-with-a-long-name-{i}"), true).unwrap().unwrap();
            assert_eq!(fs.read(read, &file, 0, 100).unwrap(), i.to_string().into_bytes());
        }
    }

    #[test]
    fn another_file_system_is_refused() {
        let read = &mut |_: u64, buf: &mut [u8]| {
            buf.fill(7);
            Ok(())
        };
        assert!(Ext4::new(read).is_err());
    }
}
