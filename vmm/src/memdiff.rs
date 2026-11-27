//! `seedvm memdiff`: which 4 KiB pages two guest memory dumps disagree on,
//! and whether each difference is confined to the accessed and dirty bits of
//! 64-bit page-table entries (bits 5 and 6), which the CPU's page walker sets
//! on its own.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};

const PAGE: usize = 4096;
const ACCESSED_DIRTY: u64 = 0x60;

/// Returns whether the dumps are identical.
pub fn memdiff(a: &Path, b: &Path) -> Result<bool> {
    let open = |p: &Path| -> Result<(BufReader<File>, u64)> {
        let f = File::open(p).with_context(|| format!("opening {}", p.display()))?;
        let len = f.metadata()?.len();
        Ok((BufReader::new(f), len))
    };
    let ((mut ra, la), (mut rb, lb)) = (open(a)?, open(b)?);
    if la != lb {
        bail!("the dumps differ in size: {la} and {lb} bytes");
    }
    let (mut pa, mut pb) = (vec![0u8; PAGE], vec![0u8; PAGE]);
    let mut differing = 0u64;
    for pfn in 0..la / PAGE as u64 {
        ra.read_exact(&mut pa)?;
        rb.read_exact(&mut pb)?;
        if pa == pb {
            continue;
        }
        differing += 1;
        let words: Vec<(usize, u64, u64)> = pa
            .chunks(8)
            .zip(pb.chunks(8))
            .enumerate()
            .map(|(i, (x, y))| {
                (i * 8, u64::from_le_bytes(x.try_into().unwrap()), u64::from_le_bytes(y.try_into().unwrap()))
            })
            .filter(|(_, x, y)| x != y)
            .collect();
        let only_ad = words.iter().all(|(_, x, y)| (x ^ y) & !ACCESSED_DIRTY == 0);
        println!(
            "page {pfn:#x} (gpa {:#x}): {} differing words{}",
            pfn * PAGE as u64,
            words.len(),
            if only_ad { ", all only in the accessed/dirty bits of a page-table entry" } else { "" }
        );
        for (offset, x, y) in words.iter().take(8) {
            println!("  +{offset:#05x}: {x:#018x} vs {y:#018x} (xor {:#x})", x ^ y);
        }
    }
    println!("{differing} of {} pages differ", la / PAGE as u64);
    Ok(differing == 0)
}
