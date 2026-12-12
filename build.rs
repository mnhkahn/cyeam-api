use std::{
    env,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

fn main() {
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
