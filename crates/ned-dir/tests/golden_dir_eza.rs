// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compare listings with the eza recordings from `scripts/record.py` (see `PROVENANCE.toml`).
//! Name order uses `--group-directories-first` and date order uses `--sort=age`.
//! `-aalg` includes dot entries and `-alg` omits them. Both use `--color=never --no-quotes`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test reads its oracle files on its own thread, not on the core"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_dir::listing::{Entry, Listed, Sort};
use ned_dir::listing_format::{LsEntry, Now, Stamp};
use ned_platform::fs::FileType;
use ned_platform::time::Zone;
use serde_json::Value;

fn oracle() -> PathBuf {
    std::env::var_os("NED_EZA_ORACLE").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/dir/eza"),
        PathBuf::from,
    )
}

const CASES: [&str; 5] = ["sample", "names", "sizes", "modes", "dates"];

fn kind(letter: &str) -> FileType {
    match letter {
        "-" => FileType::Regular,
        "d" => FileType::Dir,
        "l" => FileType::Symlink,
        "p" => FileType::Fifo,
        "s" => FileType::Socket,
        "c" => FileType::Char,
        "b" => FileType::Block,
        _ => FileType::Unknown,
    }
}

fn number(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or_else(|| panic!("{key} in {v}"))
}

fn pair(v: &Value, key: &str) -> (u64, u64) {
    let p = v[key].as_array().expect("a pair");
    (p[0].as_u64().expect("a number"), p[1].as_u64().expect("a number"))
}

fn entry(v: &Value) -> Entry {
    let name = v["name"].as_str().expect("a name").to_owned();
    let kind = kind(v["type"].as_str().expect("a type"));
    let (secs, nanos) = pair(v, "mtime");
    Entry {
        key: Arc::from(name.as_str()),
        path: PathBuf::from(&name),
        id: None,
        entry_time: None,
        ls: LsEntry {
            name,
            kind,
            mode: u32::try_from(number(v, "mode")).expect("a mode"),
            owner: v["user"].as_str().map(str::to_owned),
            uid: Some(u32::try_from(number(v, "uid")).expect("a uid")),
            group: v["group"].as_str().map(str::to_owned),
            gid: Some(u32::try_from(number(v, "gid")).expect("a gid")),
            size: number(v, "size"),
            rdev: kind.is_device().then(|| pair(v, "rdev")),
            mtime: Some(Stamp {
                secs: i64::try_from(secs).expect("seconds"),
                nanos: u32::try_from(nanos).expect("nanoseconds"),
            }),
            link: v["link"].as_str().map(str::to_owned),
            windows: None,
        },
        is_dir: v["is_dir"].as_bool().expect("is_dir"),
        broken: v["broken"].as_bool().expect("broken"),
        depth: 0,
    }
}

fn formatted(name: &str, sort: Sort, dots: bool) -> String {
    let record: Value =
        serde_json::from_slice(&std::fs::read(oracle().join(format!("{name}.json"))).expect("the case"))
            .expect("JSON");
    let zone = Zone::posix(record["tz"].as_str().expect("a zone")).expect("a POSIX rule");
    let (secs, nanos) = pair(&record, "now");
    let now = Now {
        now: Stamp {
            secs: i64::try_from(secs).expect("seconds"),
            nanos: u32::try_from(nanos).expect("nanoseconds"),
        },
        zone: &zone,
        windows_zone: None,
    };
    let entries = record["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(entry)
        .filter(|e| dots || !e.is_dots())
        .collect();
    Listed::new(entries, sort, now)
        .entries
        .iter()
        .map(|(_, line)| format!("{}\n", line.text))
        .collect()
}

fn printed(name: &str, suffix: &str) -> String {
    let raw = std::fs::read(oracle().join(format!("{name}.{suffix}"))).expect("the listing");
    String::from_utf8(raw).expect("UTF-8")
}

#[test]
fn listings_are_byte_identical_to_eza() {
    for name in CASES {
        for (sort, dots, suffix) in [
            (Sort::Name, true, "eza"),
            (Sort::Date, true, "date.eza"),
            (Sort::Name, false, "A.eza"),
            (Sort::Date, false, "A.date.eza"),
        ] {
            assert_eq!(
                formatted(name, sort, dots),
                printed(name, suffix),
                "{name}.{suffix}"
            );
        }
    }
}
