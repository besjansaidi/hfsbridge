fn main() {
    name_data();
    let dir = r"C:\Program Files (x86)\WinFsp";
    println!("cargo:rerun-if-changed=src/bridge.c");
    println!("cargo:rerun-if-changed=src/windows.c");
    println!("cargo:rerun-if-changed=src/tray.c");
    cc::Build::new()
        .include(format!("{dir}/inc"))
        .file("src/bridge.c")
        .file("src/windows.c")
        .file("src/tray.c")
        .flag("/utf-8")
        .define(
            "VERSION",
            format!("\"{}\"", std::env::var("CARGO_PKG_VERSION").unwrap()).as_str(),
        )
        .compile("bridge");
    println!("cargo:rustc-link-search=native={dir}/lib");
    println!("cargo:rustc-link-lib=winfsp-x64");
    println!("cargo:rustc-link-lib=advapi32");
    // WinFsp is found through its registry entry when the first volume is mounted.
    println!("cargo:rustc-link-lib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");
    println!("cargo:rustc-link-arg=/IGNORE:4199");
}
use std::fmt::Write as _;
fn name_data() {
    println!("cargo:rerun-if-changed=vendor/apple-hfs/UCStringCompareData.h");
    println!("cargo:rerun-if-changed=vendor/hfs-ucd32.txt");
    let header = include_str!("vendor/apple-hfs/UCStringCompareData.h");
    let mut result = String::new();
    for (name, tag) in [("gLatinCaseFold", "LATIN"), ("gLowerCaseTable", "FOLD")] {
        let text = header
            .split_once(&format!("{name}[] = {{"))
            .unwrap()
            .1
            .split_once("};")
            .unwrap()
            .0;
        let mut words = Vec::new();
        for line in text.lines() {
            let line = line.split("//").next().unwrap();
            let rest = line
                .rsplit("*/")
                .next()
                .unwrap()
                .split("/*")
                .next()
                .unwrap();
            for entry in rest.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                words.push(u16::from_str_radix(entry.trim_start_matches("0x"), 16).unwrap());
            }
        }
        assert_eq!(words.len() % 256, 0);
        if tag == "LATIN" {
            assert_eq!(words.len(), 256)
        } else {
            assert!(words[..256].iter().all(|&x| x as usize + 255 < words.len()));
        }
        writeln!(result, "const {tag}:&[u16]=&{words:?};").unwrap();
    }
    let mut decomp = Vec::new();
    let mut classes = Vec::new();
    for line in include_str!("vendor/hfs-ucd32.txt").lines() {
        let mut e = line.split_whitespace();
        let kind = e.next().unwrap();
        let cp = u32::from_str_radix(e.next().unwrap(), 16).unwrap();
        if kind == "C" {
            classes.push((cp, e.next().unwrap().parse::<u8>().unwrap()));
        } else {
            let parts: Vec<u32> = e.map(|v| u32::from_str_radix(v, 16).unwrap()).collect();
            assert!((1..=2).contains(&parts.len()));
            decomp.push((cp, parts[0], parts.get(1).copied().unwrap_or(0)));
        }
    }
    writeln!(result, "const CLASSES:&[(u32,u8)]=&{classes:?};").unwrap();
    writeln!(result, "const DECOMP:&[(u32,u32,u32)]=&{decomp:?};").unwrap();
    std::fs::write(
        std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("name_data.rs"),
        result,
    )
    .unwrap();
}
