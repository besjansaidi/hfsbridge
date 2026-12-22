//! File names: how HFS+ sorts and compares them, and stand-ins for characters that
//! Windows does not allow. The tables come from vendor/, see the README there. HFS+ compares UTF-16 code units, including surrogate pairs.
include!(concat!(env!("OUT_DIR"), "/name_data.rs"));
pub fn fold_units(units: impl IntoIterator<Item = u16>) -> Vec<u16> {
    units
        .into_iter()
        .filter_map(|u| {
            let v = if u < 256 {
                LATIN[u as usize]
            } else {
                let offset = FOLD[(u >> 8) as usize];
                if offset == 0 {
                    u
                } else {
                    FOLD[offset as usize + (u & 255) as usize]
                }
            };
            (v != 0).then_some(v)
        })
        .collect()
}
fn class(c: u32) -> u8 {
    CLASSES
        .binary_search_by_key(&c, |v| v.0)
        .map(|i| CLASSES[i].1)
        .unwrap_or(0)
}
fn expand(c: u32, out: &mut Vec<u32>) {
    if (0xac00..0xd7a4).contains(&c) {
        let s = c - 0xac00;
        out.push(0x1100 + s / 588);
        out.push(0x1161 + s % 588 / 28);
        if s % 28 != 0 {
            out.push(0x11a7 + s % 28)
        }
    } else if let Ok(i) = DECOMP.binary_search_by_key(&c, |v| v.0) {
        let (_, a, b) = DECOMP[i];
        expand(a, out);
        if b != 0 {
            expand(b, out)
        }
    } else {
        out.push(c)
    }
}
pub fn decompose(s: &str) -> String {
    if s.is_ascii() {
        return s.into();
    }
    let mut buf = Vec::new();
    for c in s.chars() {
        expand(c as u32, &mut buf)
    }
    let mut i = 0;
    while i < buf.len() {
        if class(buf[i]) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i < buf.len() && class(buf[i]) != 0 {
            i += 1
        }
        buf[start..i].sort_by_key(|&v| class(v));
    }
    buf.into_iter()
        .map(|u| char::from_u32(u).unwrap())
        .collect()
}
pub fn key(s: &str) -> Vec<u16> {
    fold_units(decompose(s).encode_utf16())
}
pub fn display(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let composed: String = s.nfc().collect();
    if decompose(&composed) == decompose(s) {
        composed
    } else {
        s.into()
    }
}
// Characters Windows forbids, in the private-use range that Services for Macintosh
// defined and macOS itself uses on Windows shares. The slash of a Finder name is
// stored as a slash on disk.
const FORBIDDEN: [(char, char); 8] = [
    ('"', '\u{f020}'),
    ('*', '\u{f021}'),
    ('/', '\u{f022}'),
    ('<', '\u{f023}'),
    ('>', '\u{f024}'),
    ('?', '\u{f025}'),
    ('\\', '\u{f026}'),
    ('|', '\u{f027}'),
];
/// The name Windows sees for a name on disk.
/// Files that macOS keeps for itself in the top folder of a drive.
pub fn system(name: &str) -> bool {
    [
        ".journal",
        ".journal_info_block",
        ".fseventsd",
        ".Spotlight-V100",
        ".Trashes",
        ".TemporaryItems",
        ".DocumentRevisions-V100",
        ".PKInstallSandboxManager",
        ".hotfiles.btree",
        ".vol",
    ]
    .iter()
    .any(|s| s.eq_ignore_ascii_case(name))
}
pub fn to_windows(disk: &str) -> String {
    let mut out: String = display(disk)
        .chars()
        .map(|c| match c {
            '\u{1}'..='\u{1f}' => char::from_u32(0xf000 + c as u32).unwrap(),
            _ => FORBIDDEN.iter().find(|p| p.0 == c).map_or(c, |p| p.1),
        })
        .collect();
    if let Some(end) = match out.chars().last() {
        Some(' ') => Some('\u{f028}'),
        Some('.') => Some('\u{f029}'),
        _ => None,
    } {
        out.pop();
        out.push(end);
    }
    out
}
/// The name to store on disk for a name from Windows.
pub fn from_windows(name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| match c {
            '\u{f001}'..='\u{f01f}' => char::from_u32(c as u32 - 0xf000).unwrap(),
            '\u{f028}' => ' ',
            '\u{f029}' => '.',
            _ => FORBIDDEN.iter().find(|p| p.1 == c).map_or(c, |p| p.0),
        })
        .collect();
    decompose(&plain)
}
#[test]
fn windows_names() {
    for disk in [
        "a/b?.txt",
        "\"<>|*\\",
        "ends. ",
        "ends..",
        "Icon\r",
        "Gru\u{308}n",
        " x",
    ] {
        let shown = to_windows(disk);
        assert!(!shown.ends_with(['.', ' ']) && !shown.contains(['/', '\\', '?', '\r']));
        assert_eq!(from_windows(&shown), disk);
    }
    assert_eq!(to_windows("plain.txt"), "plain.txt");
}
#[test]
fn hfs_names() {
    assert_eq!(key("Gr\u{fc}n"), key("GRU\u{308}N"));
    assert_eq!(key("\0"), vec![65535]);
    assert_eq!(key("a\u{200c}b"), key("ab"));
    assert_ne!(key("\u{212b}"), key("\u{c5}"));
    assert_eq!(decompose("\u{f900}\u{2f800}"), "\u{f900}\u{2f800}");
    assert_eq!(decompose("\u{ac01}"), "\u{1100}\u{1161}\u{11a8}");
    assert_eq!(decompose("\u{c1}\u{327}"), "A\u{327}\u{301}");
    assert_eq!(decompose("\u{1f600}"), "\u{1f600}");
}
