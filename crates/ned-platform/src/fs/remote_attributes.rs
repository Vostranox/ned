// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The connection's file attribute protocol. Paths and link targets travel as bytes. Only the
//! last-resort POSIX source reads long-listing columns, and never takes a filename from them.

use super::ssh::{RemoteName, after_sentinel, error_of_words, login_line, unexpected};
use super::vfs::{EntryId, FileId, FileKind, Owner, Special, Stat};
use crate::remote::names::host_path_of_bytes;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub home: PathBuf,
    /// `uname -s`
    pub system: String,
    pub(super) tools: FileTools,
    pub attributes: AttributeSource,
    /// Identifies the outer SSH transport or WSL distribution instance.
    pub(super) session: Option<String>,
    /// Supplies major and minor device numbers, which find cannot print.
    pub(super) devices: Option<AttributeSource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileTools {
    pub(super) mv_t: bool,
    pub(super) ln_t: bool,
    pub(super) cp_t: bool,
    pub(super) readlink_f: bool,
    pub(super) cmp: bool,
    pub(super) sync_file: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttributeSource {
    Find,
    StatPrintf,
    /// Use whole-second mtimes for tools such as BusyBox `stat`.
    StatC,
    Bsd,
    Ls,
}

const FIND: &str = "%y %m %s %T@ %U %G %n %D %i";
const PRINTF: &str = "%f %s %.9Y %u %g %h %d %i %t %T";
const STAT_C: &str = "%f %s %Y %u %g %h %d %i %t %T";
const BSD: &str = "%Xp %z %Fm %u %g %l %d %i %XHr %XLr";
// Tools that support TIME_STYLE give epoch seconds. POSIX tools ignore it and give a C-locale UTC date.
const LS: &str = "LS_BLOCK_SIZE=1 TZ=UTC0 TIME_STYLE=+%s.%N ls -ldn";

impl AttributeSource {
    const ORDER: [Self; 5] = [Self::Find, Self::StatPrintf, Self::StatC, Self::Bsd, Self::Ls];

    /// Also sent before the attributes of a saved file.
    pub fn label(self) -> &'static str {
        match self {
            Self::Find => "find -printf",
            Self::StatPrintf => "stat --printf",
            Self::StatC => "stat -c",
            Self::Bsd => "stat -f",
            Self::Ls => "ls -ln",
        }
    }

    fn format(self) -> &'static str {
        match self {
            Self::Find => FIND,
            Self::StatPrintf => PRINTF,
            Self::StatC => STAT_C,
            Self::Bsd => BSD,
            Self::Ls => "",
        }
    }

    /// `paths` must already be shell-quoted.
    fn command(self, follow: bool, paths: &str, fmt: &str) -> String {
        let flag = if follow { " -L" } else { "" };
        match self {
            Self::Find => format!(
                r#"find {} {paths} -maxdepth 0 -printf "{fmt}""#,
                if follow { "-H" } else { "-P" }
            ),
            Self::Ls => format!("{LS}{flag} -- {paths}"),
            _ => {
                let option = match self {
                    Self::StatPrintf => "--printf",
                    Self::StatC => "-c",
                    _ => "-f",
                };
                format!(r#"stat{flag} {option} "{fmt}" -- {paths}"#)
            }
        }
    }

    /// A rename keeps these fields, including device, inode, size and modification time.
    pub(super) fn move_stamp(self) -> io::Result<String> {
        if self == Self::Ls {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no file identity for a move between hosts",
            ));
        }
        Ok(self.command(false, r#""$file""#, self.format()))
    }

    fn probe_command(self) -> String {
        if self == Self::Find {
            format!(r#"find -H / -mindepth 0 -maxdepth 0 -ignore_readdir_race -printf "{FIND}""#)
        } else {
            self.command(true, "/", self.format())
        }
    }

    fn size_command(self) -> String {
        let fmt = if self == Self::Bsd { "%z" } else { "%s" };
        let cmd = self.command(true, r#""$1""#, fmt);
        if self == Self::Ls {
            format!(r#"row=$({cmd}) || return 1; set -f; set -- $row; printf "%s" "$5""#)
        } else {
            cmd
        }
    }

    fn kind_helper(self, follow: bool) -> String {
        let (format, file, dir, link) = match self {
            Self::Find => ("%y", "f", "d", "l"),
            Self::StatPrintf | Self::StatC => ("%f", "8???", "4???", "[aA]???"),
            Self::Bsd => ("%Xp", "8???", "4???", "[aA]???"),
            Self::Ls => ("", "-*", "d*", "l*"),
        };
        let kind = self.command(follow, r#""$1""#, format);
        format!(
            r#"nkind() {{ k=$({kind}) || return 1; case "$k" in {file}) printf f;; {dir}) printf d;; {link}) printf l;; "") fail "empty file attributes";; *) printf o;; esac; }}; "#
        )
    }

    /// `nid` prints kind, device:inode (inode alone for `ls`), then birth time or `c` followed by ctime.
    /// Inodes can be reused. Without a birth time, `nid` uses ctime and treats a change as a new entry.
    fn id_helper(self) -> String {
        const PRINT: &str = r#"printf "%s %s %s" "$k" "$id" "$at"; }; "#;
        // Missing birth times can appear as the epoch in either local time or UTC.
        const FIELDS: &str = concat!(
            r#"set -f; set -- $row; set +f; k=$1; id=$2; at=c$3; "#,
            r#"case $4 in 1969-*|1970-*) ;; [1-9]*) shift 3; at=$*;; esac; "#,
        );
        const KIND: &str = r#"case $k in 8*) k=f;; 4*) k=d;; [aA]*) k=l;; *) k=o;; esac; "#;
        let (fields, made, kind) = match self {
            Self::Ls => {
                // The times are the last words before the name.
                return format!(
                    concat!(
                        r#"nid() {{ row=$({} -ic -- "$1") || return 1; row=${{row%%" $1"*}}; set -f; set -- $row; set +f; "#,
                        r#"id=$1; case $2 in -*) k=f;; d*) k=d;; l*) k=l;; *) k=o;; esac; shift 6; at=c$*; {}"#
                    ),
                    LS, PRINT
                );
            }
            Self::Find => ("%y %D:%i %C@", "%B@", ""),
            Self::StatPrintf => ("%f %d:%i %.9Z", "%w", KIND),
            Self::StatC => ("%f %d:%i %Z", "%w", KIND),
            Self::Bsd => ("%Xp %d:%i %Fc", "%FB", KIND),
        };
        let row = |format: &str| self.command(false, r#""$1""#, format);
        let (made, plain) = (row(&format!("{fields} {made}")), row(fields));
        format!(r#"nid() {{ row=$({made} 2>/dev/null) || row=$({plain}) || return 1; {FIELDS}{kind}{PRINT}"#)
    }

    pub(super) fn read_helpers(self) -> String {
        let kind = self.kind_helper(true);
        let size = self.size_command();
        format!(
            r#"{kind}nfile() {{ [ -e "$1" ] && [ "$(nkind "$1")" = f ]; }}; ndir() {{ [ -e "$1" ] && [ "$(nkind "$1")" = d ]; }}; nsize() {{ {size}; }}; "#
        )
    }

    /// For symlinks, `nfacts` describes the link itself.
    /// `nfacts` sets kind xk, mode xm, owner xu, group xg, links xn, size xz, dev:ino xid
    /// and xs for sticky, world-writable directories. The mtime is raw in xr and rounded down
    /// to [`time_steps`] in xt for `Revision::words`. Missing IDs and times are empty.
    fn facts_helper(self) -> String {
        let row = self.command(false, r#""$1""#, self.format());
        let fields = match self {
            Self::Find => concat!(
                r#"xk=$1; xm=$2; xz=$3; nstamp "$4"; xu=$5; xg=$6; xn=$7; xid=$8:$9; "#,
                r#"xs=$(( (0$2 & 01002) == 01002 ))"#,
            ),
            Self::Ls => concat!(
                r#"xk=o; case $1 in -*) xk=f;; d*) xk=d;; l*) xk=l;; esac; "#,
                r#"xm=${1%[.+@]}; xn=$2; xu=$3; xg=$4; xz=$5; xid=; "#,
                // Ignore dates from `ls` without TIME_STYLE.
                r#"xt=; xr=; case $6 in *[0-9].[0-9]*) nstamp "$6";; esac; "#,
                r#"xs=0; case $1 in ????????w[tT]*) xs=1;; esac"#,
            ),
            _ => concat!(
                r#"xk=o; case $1 in 8???) xk=f;; 4???) xk=d;; [aA]???) xk=l;; esac; "#,
                r#"xm=$(( 0x$1 & 07777 )); xz=$2; nstamp "$3"; xu=$4; xg=$5; xn=$6; xid=$7:$8; "#,
                r#"xs=$(( (0x$1 & 01002) == 01002 ))"#,
            ),
        };
        // Pad whole seconds and trim fractions to the same 100 ns steps as `time_steps`.
        let stamp = concat!(
            r#"nstamp() { xr=$1; case $1 in *.*) xt=${1#*.};; *) xt=;; esac; xt=${xt}0000000; "#,
            r#"xt=${1%%.*}.${xt%"${xt#???????}"}00; }; "#,
        );
        format!(r#"{stamp}nfacts() {{ row=$({row}) || return 1; set -f; set -- $row; set +f; {fields}; }}; "#)
    }

    /// Check access on the host so the kernel accounts for ACLs, groups and read-only mounts.
    pub(super) fn file_helpers(self) -> String {
        let path = r#""$1""#;
        let (mode, dev) = match self {
            Self::Find => ("%m", "%D"),
            Self::Bsd => ("%Mp%Lp", "%d"),
            _ => ("%a", "%d"),
        };
        let size = self.size_command();
        let mut mode = self.command(true, path, mode);
        let mut dev = self.command(false, path, dev);
        if self == Self::Ls {
            // Preserve set-ID and sticky bits when translating `ls` permissions for symbolic chmod.
            mode = format!(r#"row=$({mode}) || exit 1; printf "%s\n" "$row""#);
            mode.push_str(concat!(
                r#" | awk "NR==1 { m=\$1; if (length(m)<10) exit 1; "#,
                r#"for (i=0; i<3; i++) { p=substr(m,2+3*i,3); x=p; "#,
                r#"gsub(/[-ST]/,\"\",x); gsub(/[st]/,\"x&\",x); "#,
                r#"if (p~/S/) x=x \"s\"; if (p~/T/) x=x \"t\"; "#,
                r#"if (i) printf \",\"; printf \"%s=%s\",substr(\"ugo\",i+1,1),x } }""#,
            ));
            dev = "return 1".to_owned(); // No st_dev in ls. A cross-device installation also works on one device.
        }
        let meta = self.command(true, path, self.format());
        let emit = if self == Self::Ls {
            r#""@$(date -u +%s 2>/dev/null) $row""#
        } else {
            "$row"
        };
        let kind = self.kind_helper(false);
        let facts = self.facts_helper();
        let mut helpers = format!(
            r#"{kind}{facts}nsize() {{ {size}; }}; nexists() {{ nkind "$1" >/dev/null; }}; ndev() {{ {dev}; }}; nbits() {{ {mode}; }}; nmode() {{ m=$(nbits "$1") && chmod -- "$m" "$2"; }}; nstat() {{ row=$({meta}) || return 1; set -f; printf "%s\0" "{}" {emit}; }}; "#,
            self.label()
        );
        let sizes = match self {
            Self::Find => r#"find "$1" -type f -printf "%s\n""#.to_owned(),
            Self::Ls => format!(
                r#"find "$1" -type f -exec sh -c "set -f; for p do row=\$({LS} -- \"\$p\") || exit 1; set -- \$row; echo \"\$5\"; done" sh {{}} +"#
            ),
            _ => {
                let fmt = match self {
                    Self::Bsd => "%z",
                    Self::StatPrintf => r"%s\n",
                    _ => "%s",
                };
                let stat = self.command(false, "{}", fmt);
                format!(r#"find "$1" -type f -exec {stat} +"#)
            }
        };
        // Start at zero for empty trees and preserve the traversal's exit status on partial failure.
        let _ = write!(
            helpers,
            r#"nbytes() {{ kind=$(nkind "$1") || return 1; case $kind in f) nsize "$1";; d) echo 0; {sizes};; *) echo 0;; esac; }}; "#
        );
        helpers
    }
}

pub(super) static PROBE: LazyLock<String> = LazyLock::new(|| {
    let mut script = String::from(r#"printf "%s\0" "$HOME"; uname -s || exit 1; printf "\0"; "#);
    // Empty operands cannot name a file. A tool that accepts the options reaches path lookup.
    script.push_str(concat!(
        r#"target_flag() { msg=$("$@" -- "" "" 2>&1); case $msg in *"No such file or directory"*) printf 1;; *) printf 0;; esac; }; "#,
        r#"target_flag mv -nT; target_flag ln -T; target_flag cp -T; "#,
        r#"if readlink -fn / >/dev/null 2>&1; then printf 1; else printf 0; fi; "#,
        r#"if cmp -s /dev/null - </dev/null >/dev/null 2>&1; then printf 1; else printf 0; fi; "#,
        // Even a version check can flush the whole host with BSD or minimal BusyBox sync.
        r#"if perl -MIO::Handle -MEnglish -e "exit(IO::Handle->can(q(sync)) ? 0 : 1)" >/dev/null 2>&1; then printf 1; else printf 0; fi; printf "\0"; "#,
    ));
    for source in AttributeSource::ORDER {
        let cmd = source.probe_command();
        let _ = write!(script, r#"{cmd} 2>&1; printf "\0%s\0" "$?"; "#);
    }
    script
});

impl Probe {
    /// On Linux, `stat` can report a birth time where GNU `find` cannot.
    pub(super) fn id_helper(&self) -> String {
        self.devices
            .filter(|source| *source != AttributeSource::Ls)
            .unwrap_or(self.attributes)
            .id_helper()
    }

    pub(super) fn id_worker(&self) -> String {
        format!(
            r#"{}for p do if id=$(nid "$p" 2>/dev/null); then printf 'm\0%s\0' "$id"; else id=$(nid "$p" 2>&1); printf 'e\0%s\0' "$id"; fi; done"#,
            self.id_helper()
        )
    }

    pub(super) fn read(host: &str, stdout: &[u8]) -> io::Result<Self> {
        let body = after_sentinel(stdout).ok_or_else(|| unexpected(host))?;
        let mut fields = body.split(|b| *b == 0);
        // The token goes inside a double-quoted shell word.
        let session = fields.next().and_then(|raw| {
            (!raw.is_empty()
                && raw
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b".:%_ []-".contains(b)))
            .then(|| String::from_utf8_lossy(raw).into_owned())
        });
        let home = host_path_of_bytes(fields.next().ok_or_else(|| unexpected(host))?);
        let system = std::str::from_utf8(fields.next().unwrap_or_default())
            .unwrap_or_default()
            .trim_end();
        if !crate::path::is_posix_absolute(&home) || system.is_empty() {
            return Err(unexpected(host));
        }
        let Some([mv_t, ln_t, cp_t, readlink_f, cmp, sync_file]) = fields.next() else {
            return Err(unexpected(host));
        };
        let tools = FileTools {
            mv_t: *mv_t == b'1',
            ln_t: *ln_t == b'1',
            cp_t: *cp_t == b'1',
            readlink_f: *readlink_f == b'1',
            cmp: *cmp == b'1',
            sync_file: *sync_file == b'1',
        };
        let mut attributes = None;
        let mut devices = None;
        let mut failures = Vec::new();
        for source in AttributeSource::ORDER {
            let reply = String::from_utf8_lossy(fields.next().ok_or_else(|| unexpected(host))?);
            let rc = fields.next().ok_or_else(|| unexpected(host))?;
            if rc == b"0"
                && source
                    .parse_text(&reply, 0)
                    .is_some_and(|s| s.kind == FileKind::Dir)
            {
                attributes.get_or_insert(source);
                if source != AttributeSource::Find {
                    devices = Some(source);
                    break;
                }
            } else {
                failures.push(format!(
                    "{} (exit {}): {}",
                    source.probe_command(),
                    String::from_utf8_lossy(rc),
                    reply.lines().next().unwrap_or("empty response")
                ));
            }
        }
        let attributes = attributes.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{host}: no usable file attribute source: {}", failures.join("; ")),
            )
        })?;
        Ok(Self {
            home,
            session,
            system: system.to_owned(),
            attributes,
            devices,
            tools,
        })
    }
}

#[derive(Clone, Debug)]
pub(super) struct Record {
    pub(super) name: PathBuf,
    pub(super) stat: Stat,
    pub(super) link_target: Option<PathBuf>,
}

/// Windows `SystemTime` has 100 ns precision.
pub(super) fn time_steps(at: SystemTime) -> SystemTime {
    let past = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos() % 100);
    at - Duration::from_nanos(past.into())
}

/// `None` means invalid or unrepresentable. `Some(None)` means negative or zero.
fn timestamp(text: &str) -> Option<Option<SystemTime>> {
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    let secs = whole.parse::<i64>().ok()?;
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let nanos = frac
        .bytes()
        .take(9)
        .chain(std::iter::repeat(b'0'))
        .take(9)
        .fold(0u32, |n, b| n * 10 + u32::from(b - b'0'));
    if whole.starts_with('-') || (secs == 0 && nanos == 0) {
        return Some(None);
    }
    Some(Some(UNIX_EPOCH.checked_add(Duration::new(secs as u64, nanos))?))
}

fn kind(letter: u8, major: u64, minor: u64) -> Option<(FileKind, Option<Special>)> {
    Some(match letter {
        b'f' | b'-' => (FileKind::File, None),
        b'd' => (FileKind::Dir, None),
        b'l' => (FileKind::Symlink, None),
        b'c' => (FileKind::Other, Some(Special::Char { major, minor })),
        b'b' => (FileKind::Other, Some(Special::Block { major, minor })),
        b's' => (FileKind::Other, Some(Special::Socket)),
        b'p' => (FileKind::Other, Some(Special::Fifo)),
        b'?' | b'D' => (FileKind::Other, None),
        _ => return None,
    })
}

/// Device numbers are local to a host.
fn file_id(dev: &str, ino: &str, salt: u64) -> Option<FileId> {
    Some(FileId {
        dev: dev.parse::<u64>().ok()? ^ salt,
        ino: ino.parse().ok()?,
    })
}

impl AttributeSource {
    pub(super) fn parse_text(self, text: &str, salt: u64) -> Option<Stat> {
        if self == Self::Ls {
            return parse_ls(text);
        }
        self.parse_fields(&text.split_ascii_whitespace().collect::<Vec<_>>(), salt)
    }

    fn parse_fields(self, fields: &[&str], salt: u64) -> Option<Stat> {
        let (kind, special, mode, fields) = match *fields {
            [letter, mode, ref rest @ ..] if self == Self::Find => {
                let (kind, special) = kind(*letter.as_bytes().first()?, 0, 0)?;
                (kind, special, u32::from_str_radix(mode, 8).ok()?, rest)
            }
            [raw, ref rest @ .., major, minor] => {
                let raw = u32::from_str_radix(raw, 16).ok()?;
                let letter = match raw >> 12 {
                    1 => b'p',
                    2 => b'c',
                    4 => b'd',
                    6 => b'b',
                    8 => b'f',
                    10 => b'l',
                    12 => b's',
                    _ => b'?',
                };
                let (kind, special) = kind(
                    letter,
                    u64::from_str_radix(major, 16).ok()?,
                    u64::from_str_radix(minor, 16).ok()?,
                )?;
                (kind, special, raw & 0o7777, rest)
            }
            _ => return None,
        };
        let [size, time, uid, gid, nlink, dev, ino] = fields else {
            return None;
        };
        Some(Stat {
            kind,
            special,
            mode,
            len: size.parse().ok()?,
            mtime: timestamp(time)?,
            owner: Owner::Unix {
                uid: uid.parse().ok()?,
                gid: gid.parse().ok()?,
            },
            nlink: nlink.parse().ok()?,
            id: Some(file_id(dev, ino, salt)?),
            entry_time: None,
            windows: None,
        })
    }
}

fn parse_ls(text: &str) -> Option<Stat> {
    let mut cols = text.split_ascii_whitespace();
    let first = cols.next()?;
    // Infer a missing year against the host clock.
    let (permissions, now) = if let Some(seconds) = first.strip_prefix('@') {
        (
            cols.next()?,
            seconds
                .parse()
                .ok()
                .and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs))),
        )
    } else {
        (first, None)
    };
    let mode = crate::fs::vfs::parse_permissions(permissions.get(1..10)?)?;
    let nlink = cols.next()?.parse().ok()?;
    let owner = Owner::Unix {
        uid: cols.next()?.parse().ok()?,
        gid: cols.next()?.parse().ok()?,
    };
    let size = cols.next()?;
    let letter = *permissions.as_bytes().first()?;
    let (len, major, minor) = if matches!(letter, b'c' | b'b') {
        let (major, minor) = size.split_once(',')?;
        (
            0,
            major.parse().ok()?,
            if minor.is_empty() { cols.next()? } else { minor }.parse().ok()?,
        )
    } else {
        (size.parse().ok()?, 0, 0)
    };
    let (kind, special) = kind(letter, major, minor)?;
    let first = cols.next()?;
    let mtime = if let Some(time) = timestamp(first) {
        time
    } else {
        posix_date(
            first,
            cols.next()?,
            cols.next()?,
            now.unwrap_or_else(SystemTime::now),
        )?
    };
    Some(Stat {
        mode,
        nlink,
        owner,
        kind,
        special,
        len,
        mtime,
        ..Stat::default()
    })
}

/// POSIX ls prints the year for old files and the hour and minute for recent ones.
fn posix_date(month: &str, day: &str, last: &str, now: SystemTime) -> Option<Option<SystemTime>> {
    use crate::time::{civil_from_days, days_from_civil};
    const FUTURE_TOLERANCE_SECS: i64 = 3600;
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.iter().position(|m| *m == month)? as i64 + 1;
    let day: i64 = day.parse().ok()?;
    let now = i64::try_from(now.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?;
    let (mut year, clock) = if let Some((h, m)) = last.split_once(':') {
        let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
        if !(0..24).contains(&h) || !(0..60).contains(&m) {
            return None;
        }
        (civil_from_days(now / 86400).0, Some(h * 3600 + m * 60))
    } else {
        (last.parse().ok()?, None)
    };
    if !(1..=9999).contains(&year) || !(1..=31).contains(&day) {
        return None;
    }
    let seconds = |y| days_from_civil(y, month, day) * 86400 + clock.unwrap_or(0);
    if clock.is_some() && seconds(year) > now.saturating_add(FUTURE_TOLERANCE_SECS) {
        year -= 1;
    }
    let secs = seconds(year);
    if civil_from_days(secs.div_euclid(86400)) != (year, month, day) {
        return None;
    }
    Some((secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(secs as u64)))
}

pub(super) fn saved_stat(out: &[u8], salt: u64) -> Option<Stat> {
    let mut fields = out.strip_suffix(&[0])?.split(|b| *b == 0);
    let label = fields.next()?;
    let source = AttributeSource::ORDER
        .into_iter()
        .find(|s| s.label().as_bytes() == label)?;
    if source == AttributeSource::Ls {
        return parse_ls(&String::from_utf8_lossy(fields.next()?));
    }
    let fields = fields
        .map(std::str::from_utf8)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    source.parse_fields(&fields, salt)
}

pub(super) fn entry_ids(out: &[u8], count: usize, salt: u64) -> Option<Vec<io::Result<EntryId>>> {
    let mut fields = out.strip_suffix(&[0])?.split(|b| *b == 0);
    let mut ids = Vec::with_capacity(count);
    while let Some(tag) = fields.next() {
        let text = String::from_utf8_lossy(fields.next()?);
        ids.push(match tag {
            b"m" => {
                let place = text.split_ascii_whitespace().nth(1)?;
                // ls gives only the inode. Its listings have no file id either.
                let id = match place.split_once(':') {
                    Some((dev, ino)) => Some(file_id(dev, ino, salt)?),
                    None => None,
                };
                Ok(EntryId::on_host(&text, id)?)
            }
            b"e" => Err(error_of_words(&text)),
            _ => return None,
        });
    }
    (ids.len() == count).then_some(ids)
}

/// Keep NUL-terminated paths in order because ID and checksum replies omit the names.
pub(super) const BATCH: &str = r#"exec xargs -0 sh -c "$1" sh"#;

/// A new session can have a different home, so retain the original names.
#[derive(Clone, Copy)]
pub(super) enum Query<'a> {
    Directory(&'a RemoteName),
    Paths {
        resolve: &'a (dyn Fn(&Path) -> Vec<PathBuf> + Sync),
        follow: bool,
    },
}

impl Query<'_> {
    pub(super) fn follow(self) -> bool {
        matches!(self, Self::Paths { follow: true, .. })
    }

    pub(super) fn line(self, source: AttributeSource, home: &Path) -> String {
        match self {
            Self::Directory(dir) => {
                // Some shells omit errno from cd's error. The trailing /. asks the selected
                // source to look up a directory, including when an ancestor denies access.
                let check = source.command(true, r#""$1/.""#, source.format());
                let mut script = format!(
                    r#"cd -- "$1" 2>/dev/null || {{ {check} >/dev/null || exit 1; fail "Permission denied"; }}; [ -r . ] && [ -x . ] || fail "Permission denied"; "#
                );
                let worker = if source == AttributeSource::Find {
                    script.push_str(
                        r#"exec find -H . -mindepth 1 -maxdepth 1 -ignore_readdir_race -printf "$2""#,
                    );
                    find_record("%f")
                } else {
                    script.push_str(concat!(
                        r#"for p in ./* ./.?*; do case "$p" in ./..) continue;; esac; "#,
                        r#"if [ -e "$p" ] || [ -L "$p" ]; then printf "%s\0" "$p"; fi; "#,
                        r#"done | xargs -0 sh -c "$2" sh"#,
                    ));
                    source.worker(false)
                };
                login_line(&script, &[dir.host_path(home).as_os_str(), OsStr::new(&worker)])
            }
            Self::Paths { follow, .. } => login_line(BATCH, &[OsStr::new(&source.worker(follow))]),
        }
    }
}

fn find_record(name: &str) -> String {
    format!(r#"m\0{name}\0{}\0%l\0"#, FIND.replace(' ', r"\0"))
}

impl AttributeSource {
    /// This is an argv element to sh, so filenames are never interpolated into shell code.
    fn worker(self, follow: bool) -> String {
        const FAILURE: &str = r#"printf 'e\0%s\0%s\0' "${p#./}" "$row""#;
        if self == Self::Find {
            let cmd = self.command(follow, r#""$@""#, &find_record("%p"));
            let check = self.command(follow, r#""$p""#, "");
            return format!(
                r#"[ "$#" -gt 0 ] || exit 0
                exec 3>&1
                errors=$({cmd} 2>&1 >&3) && exit 0
                if printf '%s\n' "$errors" | awk '/: No such file or directory$/ {{next}} {{exit 1}}'; then
                    row="No such file or directory"; for p do {FAILURE}; done
                    exit 0
                fi
                for p do
                    row=$({check} 2>&1) || {FAILURE}
                done"#
            );
        }

        let one = self.command(follow, r#""$p""#, self.format());
        let link = if follow {
            String::new()
        } else {
            // BSD readlink only adds a newline if the target lacks one. Ask for the raw
            // bytes and protect trailing newlines from command substitution with a dot.
            let symlink = if self == Self::Ls { "l*" } else { "[aA]???" };
            format!(
                r#"case "${{row%% *}}" in {symlink})
                if target=$(readlink -n -- "$p" 2>&1 && printf .); then target=${{target%.}};
                else row=${{target:-"cannot read symbolic link target"}}; if diag=$({one} 2>&1); then :; else row=$diag; fi;
                    {FAILURE}; return 0; fi;; esac;"#
            )
        };
        let fields = if self == Self::Ls {
            r#"printf '@%s %s\0' "$nwhen" "$row""#
        } else {
            r#"printf '%s\0' $row"#
        };
        let mut script = format!(
            r#"[ "$#" -gt 0 ] || exit 0
            set -f
            emit() {{ target=; {link} printf 'm\0%s\0' "${{p#./}}"; {fields}; printf '%s\0' "$target"; }}
"#
        );
        if self == Self::Ls {
            script.push_str("nwhen=$(date -u +%s 2>/dev/null) || nwhen=; ");
        } else {
            // Only numeric fields are safe to split by line. `stat -c` and `-f` already add a newline.
            let fmt = if self == Self::StatPrintf {
                format!("{}\\n", self.format())
            } else {
                self.format().to_owned()
            };
            let batch = self.command(follow, r#""$@""#, &fmt);
            let _ = writeln!(
                script,
                r#"if rows=$({batch} 2>/dev/null); then
                printf '%s\n' "$rows" | for p do IFS= read -r row && emit || exit 1; done
                exit $?
            fi"#
            );
        }
        let _ = write!(
            script,
            r#"for p do if row=$({one} 2>&1); then emit || exit 1; else {FAILURE}; fi; done"#
        );
        script
    }
}

pub(super) struct Reply {
    pub(super) entries: Vec<Record>,
    pub(super) errors: HashMap<OsString, String>,
}

impl Reply {
    pub(super) fn parse(bytes: &[u8], source: AttributeSource, salt: u64) -> Option<Self> {
        let mut reply = Self {
            entries: Vec::new(),
            errors: HashMap::new(),
        };
        if bytes.is_empty() {
            return Some(reply);
        }
        let mut fields = bytes.strip_suffix(&[0])?.split(|b| *b == 0);
        while let Some(tag) = fields.next() {
            let name = host_path_of_bytes(fields.next()?);
            if tag == b"e" {
                reply.errors.insert(
                    name.into_os_string(),
                    String::from_utf8_lossy(fields.next()?).into_owned(),
                );
                continue;
            }
            if tag != b"m" {
                return None;
            }
            let stat = if source == AttributeSource::Ls {
                parse_ls(&String::from_utf8_lossy(fields.next()?))?
            } else {
                let count = if source == AttributeSource::Find { 9 } else { 10 };
                let mut numbers = [""; 10];
                for field in &mut numbers[..count] {
                    *field = std::str::from_utf8(fields.next()?).ok()?;
                }
                source.parse_fields(&numbers[..count], salt)?
            };
            let target = fields.next()?;
            let link_target =
                (stat.kind == FileKind::Symlink && !target.is_empty()).then(|| host_path_of_bytes(target));
            reply.entries.push(Record {
                name,
                stat,
                link_target,
            });
        }
        // For ENOENT-only failures, the worker marks the whole batch missing, including successes.
        if source == AttributeSource::Find && !reply.errors.is_empty() {
            for record in &reply.entries {
                reply.errors.remove(record.name.as_os_str());
            }
        }
        Some(reply)
    }

    pub(super) fn answers(self, paths: &[PathBuf], follow: bool) -> Vec<io::Result<Record>> {
        // OsStr compares the actual operand bytes, so "file" and "file/" keep separate answers.
        let entries: HashMap<_, _> = self
            .entries
            .into_iter()
            .map(|r| (r.name.as_os_str().to_owned(), r))
            .collect();
        paths
            .iter()
            .map(|path| {
                if let Some(record) = entries.get(path.as_os_str()) {
                    if follow && record.stat.kind == FileKind::Symlink {
                        return Err(io::Error::from(io::ErrorKind::NotFound));
                    }
                    return Ok(record.clone());
                }
                Err(self.errors.get(path.as_os_str()).map_or_else(
                    || io::Error::new(io::ErrorKind::InvalidData, "missing remote file attribute record"),
                    |why| error_of_words(why),
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_incomplete_attribute_record_fails_the_request() {
        for (source, data) in [
            (AttributeSource::Find, &b"m\0name\0f\x00644\0"[..]),
            (AttributeSource::StatPrintf, &b"m\0name\x0081a4\0x\0"[..]),
            (AttributeSource::Ls, &b"m\0name\0not a listing\0\0"[..]),
        ] {
            assert!(Reply::parse(data, source, 0).is_none());
        }
    }
}
