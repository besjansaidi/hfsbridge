//! The big-endian numbers and tree nodes that HFS+ metadata is made of.
use crate::storage::check;
use std::io::{Error, Result};

pub(crate) fn w(b: &[u8], i: usize) -> usize {
    u16::from_be_bytes(b[i..i + 2].try_into().unwrap()) as usize
}
pub(crate) fn n(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
pub(crate) fn put(b: &mut [u8], i: usize, num: u32) {
    b[i..i + 4].copy_from_slice(&num.to_be_bytes())
}
pub(crate) fn short(b: &mut [u8], i: usize, num: usize) {
    b[i..i + 2].copy_from_slice(&u16::try_from(num).unwrap().to_be_bytes())
}
/// The key of a catalog record.
pub(crate) fn key(parent: u32, name: &str) -> Vec<u8> {
    let mut b = vec![0; 8];
    put(&mut b, 2, parent);
    for unit in name.encode_utf16() {
        b.extend(unit.to_be_bytes())
    }
    let len = b.len();
    short(&mut b, 0, len - 2);
    short(&mut b, 6, (len - 8) / 2);
    b
}
/// The records of a node.
pub(crate) fn records(b: &[u8]) -> Result<Vec<Vec<u8>>> {
    check(b.len() >= 512 && ((b[8] == 255 && b[9] == 1) || (b[8] == 0 && b[9] > 1)))?;
    let count = w(b, 10);
    check(14 + (count + 1) * 2 <= b.len())?;
    let mut v = vec![];
    let mut a = 14;
    for j in 1..=count {
        let i = b.len() - 2 * j;
        let end = w(b, i - 2);
        check(w(b, i) == a && end >= a + 10 && end <= b.len() - 2 * (count + 1) && end % 2 == 0)?;
        let k = w(b, a) + 2;
        check(k == 8 + 2 * w(b, a + 6) && a + k + 2 <= end)?;
        v.push(b[a..end].to_vec());
        a = end;
    }
    Ok(v)
}
/// Fill a node with records. An error leaves it unchanged.
pub(crate) fn pack(b: &mut [u8], rows: &[Vec<u8>]) -> Result<()> {
    let len = b.len();
    if 14 + rows.iter().map(Vec::len).sum::<usize>() + 2 * (rows.len() + 1) > len {
        return Err(Error::other("Leaf split required"));
    }
    short(b, 10, rows.len());
    b[14..].fill(0);
    let mut a = 14;
    short(b, len - 2, a);
    for (j, r) in rows.iter().enumerate() {
        b[a..a + r.len()].copy_from_slice(r);
        a += r.len();
        short(b, len - 4 - 2 * j, a);
    }
    check(records(b)? == rows)
}
/// Take the next free block of the allocation map.
pub(crate) fn allocate(bitmap: &mut [u8], total: u32, hint: u32) -> Result<u32> {
    check(hint > 0 && hint < total && bitmap.len() * 8 >= total as usize)?;
    for id in (hint..total - 1).chain(1..hint) {
        let mask = 0x80 >> (id % 8);
        let byte = &mut bitmap[id as usize / 8];
        if *byte & mask == 0 {
            *byte |= mask;
            return Ok(id);
        }
    }
    Err(Error::other("No free allocation block"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leaf_roundtrip() {
        let mut b = vec![0; 512];
        b[8] = 255;
        b[9] = 1;
        let row = |id: u32, name: &str, len| [key(id, name), vec![0; len]].concat();
        let (f, t) = (row(2, "file", 248), row(42, "", 4));
        pack(&mut b, &[f.clone(), t.clone()]).unwrap();
        let orig = b.clone();
        assert!(pack(&mut b, &[f.clone(), f, t]).is_err());
        assert_eq!(orig, b);
    }
    #[test]
    fn msb_order() {
        let mut b = [0xe0, 0xff];
        assert_eq!(allocate(&mut b, 16, 2).unwrap(), 3);
        assert_eq!(b[0], 0xf0);
        assert!(allocate(&mut [0xff; 2], 16, 2).is_err());
    }
}
