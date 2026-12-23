use std::{
    env,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

fn main() {
    build_zuci_table();
    build_pinyin_table();
}

fn build_zuci_table() {
    println!("cargo:rerun-if-changed=data/zuci.txt");

    let input = fs::read_to_string("data/zuci.txt").expect("read data/zuci.txt");
    let mut entries: Vec<(char, &str, &str)> = Vec::with_capacity(6_000);

    for (lineno, line) in input.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let Some(ch) = fields.next().and_then(|value| {
            let mut chars = value.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Some(ch),
                _ => None,
            }
        }) else {
            panic!("data/zuci.txt:{}: invalid character column", lineno + 1);
        };
        let first = fields.next().map(str::trim).unwrap_or("");
        let second = fields.next().map(str::trim).unwrap_or("");
        if !first.is_empty() || !second.is_empty() {
            entries.push((ch, first, second));
        }
    }

    entries.sort_unstable_by_key(|&(ch, _, _)| ch);
    for pair in entries.windows(2) {
        assert_ne!(
            pair[0].0, pair[1].0,
            "data/zuci.txt: duplicate entry for '{}'",
            pair[0].0
        );
    }

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");
    let dest = Path::new(&out_dir).join("zuci_table.rs");
    let mut out = BufWriter::new(File::create(dest).expect("create zuci_table.rs"));

    writeln!(out, "static ZUCI_TABLE: &[(char, [&str; 2])] = &[").unwrap();
    for (ch, first, second) in entries {
        writeln!(out, "    ({ch:?}, [{first:?}, {second:?}]),").unwrap();
    }
    writeln!(out, "];").unwrap();
}

fn build_pinyin_table() {
    println!("cargo:rerun-if-changed=data/pinyin.tsv");

    let input = fs::read_to_string("data/pinyin.tsv").expect("read data/pinyin.tsv");
    let mut entries: Vec<(char, &str)> = Vec::with_capacity(50_000);

    for (lineno, line) in input.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let ch = fields.next().and_then(|value| {
            let mut chars = value.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => Some(ch),
                _ => None,
            }
        });
        let pinyin = fields.next().map(str::trim).unwrap_or("");
        assert!(
            ch.is_some() && !pinyin.is_empty() && fields.next().is_none(),
            "data/pinyin.tsv:{}: expected 'char\\tpinyin'",
            lineno + 1
        );
        entries.push((ch.unwrap(), pinyin));
    }

    entries.sort_unstable_by_key(|&(ch, _)| ch);
    for pair in entries.windows(2) {
        assert_ne!(
            pair[0].0, pair[1].0,
            "data/pinyin.tsv: duplicate entry for '{}'",
            pair[0].0
        );
    }

    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");
    let dest = Path::new(&out_dir).join("pinyin_table.rs");
    let mut out = BufWriter::new(File::create(dest).expect("create pinyin_table.rs"));

    writeln!(out, "static PINYIN_TABLE: &[(char, &str)] = &[").unwrap();
    for (ch, pinyin) in entries {
        writeln!(out, "    ({ch:?}, {pinyin:?}),").unwrap();
    }
    writeln!(out, "];").unwrap();
}
