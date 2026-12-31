// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! macOS `KERN_PROCARGS2` follows XNU's `sysctl_procargsx` in `bsd/kern/kern_sysctl.c`.
//! Native-endian `argc` precedes a NUL-padded executable path.
//! The next `argc` NUL-terminated strings are arguments, followed by `NAME=value` strings.
//! An empty first argument looks like padding. The empty string after the environment
//! separates it from loader strings. A truncated buffer can still yield partial results.

use std::ffi::OsString;

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

const ARGC: usize = 4;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcArgs {
    pub exec_path: OsString,
    pub argv: Vec<OsString>,
    pub env: Vec<OsString>,
}

impl ProcArgs {
    pub fn var(&self, name: &str) -> Option<OsString> {
        self.env.iter().find_map(|entry| {
            let entry = bytes(entry);
            let value = entry.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?;
            Some(os_string(value.to_vec()))
        })
    }
}

pub fn parse(raw: &[u8]) -> Option<ProcArgs> {
    let (argc, rest) = raw.split_first_chunk::<ARGC>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    let end = rest.iter().position(|b| *b == 0)?;
    let exec_path = os_string(rest[..end].to_vec());
    let strings = &rest[end..];
    let start = strings.iter().position(|b| *b != 0).unwrap_or(strings.len());
    let mut words = strings[start..]
        .split_inclusive(|b| *b == 0)
        .map(|word| word.strip_suffix(&[0]).unwrap_or(word));
    let argv: Vec<OsString> = words
        .by_ref()
        .take(argc)
        .map(|word| os_string(word.to_vec()))
        .collect();
    let env = if argv.len() == argc {
        words
            .take_while(|word| !word.is_empty())
            .map(|word| os_string(word.to_vec()))
            .collect()
    } else {
        Vec::new()
    };
    Some(ProcArgs { exec_path, argv, env })
}

#[cfg(unix)]
fn os_string(raw: Vec<u8>) -> OsString {
    OsString::from_vec(raw)
}

#[cfg(not(unix))]
fn os_string(raw: Vec<u8>) -> OsString {
    OsString::from(String::from_utf8_lossy(&raw).into_owned())
}

#[cfg(unix)]
fn bytes(entry: &OsString) -> &[u8] {
    use std::os::unix::ffi::OsStrExt;
    entry.as_bytes()
}

#[cfg(not(unix))]
fn bytes(entry: &OsString) -> &[u8] {
    entry.as_encoded_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(argc: i32, path: &str, pad: usize, argv: &[&[u8]], env: &[&str]) -> Vec<u8> {
        let mut raw = argc.to_ne_bytes().to_vec();
        raw.extend_from_slice(path.as_bytes());
        raw.extend(std::iter::repeat_n(0, 1 + pad));
        for word in argv {
            raw.extend_from_slice(word);
            raw.push(0);
        }
        for entry in env {
            raw.extend_from_slice(entry.as_bytes());
            raw.push(0);
        }
        raw.push(0);
        raw.extend_from_slice(b"ptr_munge=\0executable_path=/bin/zsh\0");
        raw
    }

    fn os(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_buffer_cut_short_yields_what_it_holds() {
        let mut raw = buffer(3, "/bin/sleep", 2, &[b"sleep", b"30"], &[]);
        raw.truncate(ARGC + "/bin/sleep".len() + 3 + "sleep\x0030".len());
        let args = parse(&raw).expect("the path is whole");
        assert_eq!(args.argv, os(&["sleep", "30"]), "{raw:?}");
        raw.push(0);
        assert_eq!(parse(&raw).unwrap().argv, os(&["sleep", "30"]));
        raw.push(0);
        assert_eq!(parse(&raw).unwrap().argv, os(&["sleep", "30", ""]));
        assert!(args.env.is_empty(), "no environment after missing arguments");
        assert_eq!(parse(&raw[..3]), None, "no argc");
        assert_eq!(parse(&raw[..ARGC + 4]), None, "the path is not ended");
        assert_eq!(parse(&(-1_i32).to_ne_bytes()), None);
    }
}
