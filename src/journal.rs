//! The journal of a volume: whether it is in order and empty, and reading a volume
//! whose journal a Mac has not finished.
//! The checksum covers the 44 bytes of the header in TN1150, not the later field after it.
use crate::storage::{check, Disk};
use std::io::{Error, Result};

fn checksum(h: &[u8; 512]) -> u32 {
    let mut sum = 0u32;
    for (i, &byte) in h[..44].iter().enumerate() {
        let value = if (36..40).contains(&i) {
            0
        } else {
            byte as u32
        };
        sum = sum.wrapping_shl(8) ^ sum.wrapping_add(value);
    }
    !sum
}
const DAMAGED: &str = "The journal of this drive is damaged. Repair the drive on a Mac first";
pub const NOT_EJECTED: &str =
    "The drive was not ejected on the Mac. Connect it there once and eject it";
/// A view of a volume that a Mac did not close properly. What its journal holds is
/// applied in memory, by the rules of macOS. Nothing is written.
pub fn replayed(d: Disk) -> Result<Disk> {
    let mut h = vec![0; 512];
    d.read(1024, &mut h)?;
    let word = |b: &[u8], i: usize| u32::from_be_bytes(b[i..i + 4].try_into().unwrap());
    let flags = word(&h, 4);
    let bs = word(&h, 40) as u64;
    if h[..4] != *b"H+\0\x04" || h[8..12] != *b"HFSJ" || flags & 0x2800 != 0x2000 {
        return Ok(d);
    }
    check((512..=1 << 20).contains(&bs) && bs.is_power_of_two() && word(&h, 12) > 0)?;
    let mut jib = [0; 512];
    d.read(word(&h, 12) as u64 * bs, &mut jib)?;
    check(jib[..4] == [0, 0, 0, 1])?;
    let base = u64::from_be_bytes(jib[36..44].try_into().unwrap());
    let size = u64::from_be_bytes(jib[44..52].try_into().unwrap());
    check(base >= bs && base % 512 == 0 && base < d.size && size <= d.size - base)?;
    let mut head = [0; 512];
    d.read(base, &mut head)?;
    let clean = match validate(&head, size) {
        Ok(_) => true,
        Err(e) if e.to_string() == NOT_EJECTED => false,
        Err(e) => return Err(e),
    };
    if clean && flags & 0x100 != 0 {
        return Ok(d);
    }
    let little = head[0] == b'x';
    let u16at = |b: &[u8], i: usize| {
        let v = b[i..i + 2].try_into().unwrap();
        if little {
            u16::from_le_bytes(v)
        } else {
            u16::from_be_bytes(v)
        }
    };
    let u32at = |b: &[u8], i: usize| {
        let v = b[i..i + 4].try_into().unwrap();
        if little {
            u32::from_le_bytes(v)
        } else {
            u32::from_be_bytes(v)
        }
    };
    let u64at = |b: &[u8], i: usize| {
        let v = b[i..i + 8].try_into().unwrap();
        if little {
            u64::from_le_bytes(v)
        } else {
            u64::from_be_bytes(v)
        }
    };
    let unit = u32at(&head, 40) as u64;
    let list_size = u32at(&head, 32) as u64;
    let ring = size - unit;
    check(list_size >= 32 && list_size % unit == 0 && list_size <= ring && ring <= 1 << 30)?;
    let next = |at: u64, len: u64| unit + (at - unit + len) % ring;
    let fetch = |at: u64, len: u64| -> Result<Vec<u8>> {
        let mut out = vec![0; len as usize];
        let first = len.min(size - at);
        d.read(base + at, &mut out[..first as usize])?;
        if first < len {
            d.read(base + unit, &mut out[first as usize..])?;
        }
        Ok(out)
    };
    let sum = |b: &[u8]| {
        !b.iter().fold(0u32, |sum, b| {
            sum.wrapping_shl(8) ^ sum.wrapping_add(*b as u32)
        })
    };
    let mut pages = std::collections::BTreeMap::<u64, Vec<u8>>::new();
    let (mut at, stop) = (u64at(&head, 8), u64at(&head, 16));
    let (mut beyond, mut last, mut used) = (false, None::<u32>, 0u64);
    // One transaction. None if there is no valid one at this place.
    #[allow(clippy::type_complexity)]
    let transaction =
        |at: u64, last: Option<u32>| -> Result<Option<(u32, u64, Vec<(u64, Vec<u8>)>)>> {
            let mut list = fetch(at, list_size)?;
            let expected = u32at(&list, 8);
            list[8..12].fill(0);
            let sequence = u32at(&list, 28);
            let count = u16at(&list, 2) as u64;
            let total = u32at(&list, 4) as u64;
            if sum(&list[..32]) != expected
                || last.is_some_and(|l| sequence != l && sequence != l.wrapping_add(1))
                || !(1..=list_size / 16 - 1).contains(&count)
                || !(list_size..=ring).contains(&total)
            {
                return Ok(None);
            }
            let mut data = next(at, list_size);
            let mut writes = Vec::new();
            for i in 1..count as usize {
                let p = 16 + 16 * i;
                let (sector, len) = (u64at(&list, p), u32at(&list, p + 8) as u64);
                if len == 0 || len % 512 != 0 || len > total {
                    return Ok(None);
                }
                let block = fetch(data, len)?;
                data = next(data, len);
                if u32at(&list, 12) & 1 != 0 && sum(&block) != u32at(&list, p + 12) {
                    return Ok(None);
                }
                // Blocks freed again before the transaction was complete.
                if sector == u64::MAX {
                    continue;
                }
                let pos = sector
                    .checked_mul(unit)
                    .filter(|p| *p <= d.size && len <= d.size - p);
                let Some(pos) = pos else {
                    return Ok(None);
                };
                writes.push((pos, block));
            }
            if data != next(at, total) {
                return Ok(None);
            }
            Ok(Some((sequence, next(at, total), writes)))
        };
    loop {
        beyond |= at == stop;
        // Complete transactions can follow the end that the header knows.
        let Some((sequence, end, writes)) = transaction(at, last)? else {
            check(beyond)?;
            break;
        };
        if beyond && last.is_none() {
            // An empty journal. What lies behind it is history.
            break;
        }
        used += if end > at { end - at } else { end + ring - at };
        if used > ring {
            check(beyond)?;
            break;
        }
        for (pos, block) in writes {
            for (i, sector) in block.chunks(512).enumerate() {
                pages.insert(pos + i as u64 * 512, sector.to_vec());
            }
        }
        last = Some(sequence);
        at = end;
    }
    // The view is a closed volume with an empty journal.
    let end = head[16..24].to_vec();
    head[8..16].copy_from_slice(&end);
    let seal = checksum(&head);
    let seal = if little {
        seal.to_le_bytes()
    } else {
        seal.to_be_bytes()
    };
    head[36..40].copy_from_slice(&seal);
    pages.insert(base, head.to_vec());
    let mut top = pages.get(&1024).cloned().unwrap_or(h);
    let flags = (word(&top, 4) | 0x100).to_be_bytes();
    top[4..8].copy_from_slice(&flags);
    pages.insert(1024, top);
    d.preview(pages)
}
fn validate(h: &[u8; 512], len: u64) -> Result<u64> {
    let little = match &h[..8] {
        b"xLNJ\x78\x56\x34\x12" => true,
        b"JNLx\x12\x34\x56\x78" => false,
        _ => return Err(Error::other(DAMAGED)),
    };
    let u32at = |i: usize| {
        let b = h[i..i + 4].try_into().unwrap();
        if little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        }
    };
    let u64at = |i: usize| {
        let b = h[i..i + 8].try_into().unwrap();
        if little {
            u64::from_le_bytes(b)
        } else {
            u64::from_be_bytes(b)
        }
    };
    if u32at(36) != checksum(h) {
        return Err(Error::other(DAMAGED));
    }
    let sector = u32at(40) as u64;
    let start = u64at(8);
    check(
        (512..=4096).contains(&sector)
            && sector.is_power_of_two()
            && len == u64at(24)
            && len > sector
            && len % sector == 0
            && start >= sector
            && start <= len
            && start % sector == 0,
    )?;
    if start != u64at(16) {
        return Err(Error::other(NOT_EJECTED));
    }
    Ok(start)
}
pub fn inspect(d: &Disk, jib: u32, bs: u64) -> Result<()> {
    check(jib > 0)?;
    let mut b = [0; 512];
    d.read(jib as u64 * bs, &mut b)?;
    if b[..4] != [0, 0, 0, 1] {
        return Err(Error::other(
            "This drive has never been opened on a Mac. Connect it there once",
        ));
    }
    let pos = u64::from_be_bytes(b[36..44].try_into().unwrap());
    let len = u64::from_be_bytes(b[44..52].try_into().unwrap());
    check(pos >= bs && pos % 512 == 0 && pos < d.size && len <= d.size - pos)?;
    d.read(pos, &mut b)?;
    let start = validate(&b, len)?;
    eprintln!("Journal checksum OK, {len} bytes, empty at {start}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn header() -> [u8; 512] {
        let mut h = [0; 512];
        h[..8].copy_from_slice(b"xLNJ\x78\x56\x34\x12");
        for (i, n) in [(8, 6581760u64), (16, 6581760), (24, 83886080)] {
            h[i..i + 8].copy_from_slice(&n.to_le_bytes());
        }
        h[32..36].copy_from_slice(&98304u32.to_le_bytes());
        h[36..40].copy_from_slice(&0x08949263u32.to_le_bytes());
        h[40..44].copy_from_slice(&512u32.to_le_bytes());
        h
    }
    #[test]
    fn measured_header() {
        assert_eq!(validate(&header(), 83886080).unwrap(), 6581760);
    }
    #[test]
    fn rejects_damage() {
        let mut h = header();
        h[33] ^= 1;
        assert!(validate(&h, 83886080).is_err());
    }
    #[test]
    fn rejects_pending() {
        let mut h = header();
        h[17] ^= 2;
        let sum = checksum(&h);
        h[36..40].copy_from_slice(&sum.to_le_bytes());
        assert!(validate(&h, 83886080)
            .unwrap_err()
            .to_string()
            .contains("not ejected"));
    }
}
