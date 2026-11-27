//! Addresses of named symbols in the guest's vmlinux, from its ELF symbol
//! table.

use std::path::Path;

use anyhow::{Context, Result, bail};

const SHT_SYMTAB: u32 = 2;

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

/// The value of each of `names`, in order; an error names any that is
/// missing. vmlinux is a 64-bit little-endian ELF file.
pub fn lookup(vmlinux: &Path, names: &[&str]) -> Result<Vec<u64>> {
    let elf = std::fs::read(vmlinux).with_context(|| format!("reading {}", vmlinux.display()))?;
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        bail!("{} is not a 64-bit little-endian ELF file", vmlinux.display());
    }
    let (shoff, shentsize, shnum) =
        (u64_at(&elf, 0x28) as usize, u16_at(&elf, 0x3a) as usize, u16_at(&elf, 0x3c) as usize);
    let section = |i: usize| -> &[u8] { &elf[shoff + i * shentsize..shoff + (i + 1) * shentsize] };
    let symtab = (0..shnum).map(section).find(|s| u32_at(s, 4) == SHT_SYMTAB).context("vmlinux has no symbol table")?;
    let strtab = section(u32_at(symtab, 0x28) as usize);
    let (sym_off, sym_size) = (u64_at(symtab, 0x18) as usize, u64_at(symtab, 0x20) as usize);
    let (str_off, str_size) = (u64_at(strtab, 0x18) as usize, u64_at(strtab, 0x20) as usize);
    let strings = &elf[str_off..str_off + str_size];
    let mut found = vec![None; names.len()];
    for sym in elf[sym_off..sym_off + sym_size].as_chunks::<24>().0 {
        let name_at = u32_at(sym, 0) as usize;
        let end = strings[name_at..].iter().position(|&b| b == 0).context("unterminated symbol name")?;
        let name = &strings[name_at..name_at + end];
        if let Some(i) = names.iter().position(|n| n.as_bytes() == name) {
            found[i] = Some(u64_at(sym, 8));
        }
    }
    names
        .iter()
        .zip(found)
        .map(|(name, value)| value.with_context(|| format!("{} has no symbol {name}", vmlinux.display())))
        .collect()
}
