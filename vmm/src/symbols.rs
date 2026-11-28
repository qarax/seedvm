//! Addresses of named symbols in the guest's vmlinux, from its ELF symbol
//! table.

use anyhow::{Context, Result, bail};

const SHT_SYMTAB: u32 = 2;
/// The size of an ELF64 section header and of a symbol.
const SECTION_HEADER: usize = 64;
const SYMBOL: usize = 24;

/// `len` bytes of `b` at `off`, or an error if the file is shorter: every
/// offset and size comes from the file.
fn bytes(b: &[u8], off: usize, len: usize) -> Result<&[u8]> {
    off.checked_add(len).and_then(|end| b.get(off..end)).context("the kernel's ELF headers point past its end")
}

fn u16_at(b: &[u8], off: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes(b, off, 2)?.try_into().unwrap()))
}

fn u32_at(b: &[u8], off: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes(b, off, 4)?.try_into().unwrap()))
}

fn u64_at(b: &[u8], off: usize) -> Result<usize> {
    let v = u64::from_le_bytes(bytes(b, off, 8)?.try_into().unwrap());
    usize::try_from(v).context("an ELF offset past the address space")
}

/// The value of each of `names` in `elf` (the vmlinux image), in order; an
/// error names any that is missing, or what is wrong with the file. vmlinux
/// is a 64-bit little-endian ELF file.
pub fn lookup(elf: &[u8], names: &[&str]) -> Result<Vec<u64>> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        bail!("the kernel is not a 64-bit little-endian ELF file");
    }
    let (shoff, shentsize, shnum) =
        (u64_at(elf, 0x28)?, usize::from(u16_at(elf, 0x3a)?), usize::from(u16_at(elf, 0x3c)?));
    if shentsize < SECTION_HEADER {
        bail!("the kernel's ELF section headers are {shentsize} bytes");
    }
    let section = |i: usize| -> Result<&[u8]> {
        if i >= shnum {
            bail!("the kernel's ELF names section {i} of {shnum}");
        }
        bytes(elf, shoff.checked_add(i * shentsize).context("an ELF section header past the address space")?, shentsize)
    };
    let mut symtab = None;
    for i in 0..shnum {
        let s = section(i)?;
        if u32_at(s, 4)? == SHT_SYMTAB {
            symtab = Some(s);
            break;
        }
    }
    let symtab = symtab.context("vmlinux has no symbol table")?;
    let strtab = section(u32_at(symtab, 0x28)? as usize)?;
    let symbols = bytes(elf, u64_at(symtab, 0x18)?, u64_at(symtab, 0x20)?)?;
    let strings = bytes(elf, u64_at(strtab, 0x18)?, u64_at(strtab, 0x20)?)?;
    let mut found = vec![None; names.len()];
    for sym in symbols.as_chunks::<SYMBOL>().0 {
        let name_at = u32_at(sym, 0)? as usize;
        let tail = strings.get(name_at..).context("a symbol name past the string table")?;
        let end = tail.iter().position(|&b| b == 0).context("unterminated symbol name")?;
        if let Some(i) = names.iter().position(|n| n.as_bytes() == &tail[..end]) {
            found[i] = Some(u64::from_le_bytes(sym[8..16].try_into().unwrap()));
        }
    }
    names
        .iter()
        .zip(found)
        .map(|(name, value)| value.with_context(|| format!("the kernel has no symbol {name}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_or_corrupt_file_is_an_error_not_a_panic() {
        // This test binary is an ELF file with a symbol table.
        let elf = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(lookup(&elf, &["main"]).is_ok());
        for cut in [0, 63, 64, 65, 1000, elf.len() / 2, elf.len() - 1] {
            assert!(lookup(&elf[..cut], &["main"]).is_err(), "cut at {cut}");
        }
        for (at, value) in [(0x28, 0xff), (0x3a, 0x01), (0x3c, 0xff), (0x2f, 0x80)] {
            let mut bad = elf.clone();
            bad[at] = value;
            let _ = lookup(&bad, &["main"]);
        }
    }
}
