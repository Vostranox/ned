// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Link text can hide the actual address. The system opener may execute a file, so
//! visit files in ned and confirm unfamiliar schemes. Check the host before inspecting
//! a path because even a lookup can initiate a connection.

use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};

use ned_base::{CancelToken, Pos, Prio};
use ned_platform::fs::ssh::RemoteName;
use ned_platform::remote::{host, names};
use ned_text::Text;

use crate::command::args::{ArgSpec, ArgValue};
use crate::command::def::{CmdError, CmdResult};
use crate::cx::AsyncCx;
use crate::jobs_ui::open_detached;
use crate::prompt::{self, Asker};

const OPENED: [&str; 4] = ["http", "https", "ftp", "mailto"];

const SHOWN: usize = 300;

/// Scan to real delimiters on both sides of point. Never pass a cut address to an opener.
pub fn url_run(text: &Text, point: Pos, keep: impl Fn(char) -> bool) -> Option<Range<Pos>> {
    const LIMIT: usize = 64 << 10;
    let point = text.floor_char_boundary(point);
    let rope = text.rope();
    let at = rope.byte_to_char(point);
    let mut range = point..point;
    let mut before = rope.chars_at(at);
    let mut markdown = false;
    while let Some(c) = before.prev().filter(|&c| keep(c)) {
        // Adjacent links and linked images can put several destinations in one run.
        if c == '(' && range.start >= 2 && rope.byte(range.start - 2) == b']' {
            markdown = true;
            range.end = range.start;
            break;
        }
        range.start -= c.len_utf8();
        if range.len() > LIMIT {
            return None;
        }
    }
    let mut depth = 0;
    let from = if markdown {
        rope.byte_to_char(range.start)
    } else {
        at
    };
    for c in rope.chars_at(from).take_while(|&c| keep(c)) {
        if markdown {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => break,
                ')' => depth -= 1,
                _ => {}
            }
        }
        range.end += c.len_utf8();
        if range.len() > LIMIT {
            return None;
        }
    }
    ned_text::note_read(range.len());
    (!range.is_empty() && point <= range.end).then_some(range)
}

/// Strip surrounding punctuation while keeping balanced brackets in the address.
pub fn trim_url(url: &str) -> &str {
    // Count once even when a long run of closing brackets follows the address.
    let excess = |close: char, open: char| {
        url.matches(close)
            .count()
            .saturating_sub(url.matches(open).count())
    };
    let mut parens = excess(')', '(');
    let mut brackets = excess(']', '[');
    url.trim_end_matches(|c| {
        match c {
            ')' if parens > 0 => parens -= 1,
            ']' if brackets > 0 => brackets -= 1,
            _ => return matches!(c, ':' | ',' | '.' | ';' | '!' | '?' | '\'' | '"' | '}'),
        }
        true
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Web,
    /// A file, relative to the writer's directory unless absolute.
    File(PathBuf),
    Application,
    Refused(&'static str),
}

/// A link's file paths belong to the machine that produced the text.
#[derive(Clone, Debug, Default)]
pub struct Writer {
    name: Option<String>,
    /// The prefix of its remote names (`/ssh:h:`), unless it is this machine.
    prefix: Option<String>,
}

impl Writer {
    /// The machine `dir` is on. This machine's name counts only once it was read ([`Writer::learn`]).
    pub fn of(dir: &Path) -> Writer {
        match RemoteName::parse(dir).map(|name| name.prefix()) {
            Some(prefix) => Writer {
                name: host::node_of(&prefix),
                prefix: Some(prefix),
            },
            None => Writer {
                name: ned_platform::host_name_read().map(str::to_owned),
                prefix: None,
            },
        }
    }

    pub async fn learn(core: &AsyncCx, dir: &Path) -> Writer {
        if ned_platform::host_name_read().is_none() {
            // Without a name, a URI still names this machine with no host or `localhost`.
            let _read = core
                .services()
                .cpu
                .run(Prio::Interactive, CancelToken::detached(), |_| {
                    ned_platform::host_name();
                })
                .await;
        }
        Writer::of(dir)
    }

    /// Classify without looking up the path so the caller can check the host first.
    pub fn destination(&self, address: &str) -> Destination {
        if address.is_empty() || address.contains(char::is_control) {
            return Destination::Refused("it is no address");
        }
        match scheme(address) {
            None => {
                let path = PathBuf::from(address);
                Destination::File(match &self.prefix {
                    Some(prefix) => names::remote_name(prefix, &path),
                    None => path,
                })
            }
            Some(scheme) if scheme.eq_ignore_ascii_case("file") => self.file(address),
            Some(scheme) if OPENED.iter().any(|s| s.eq_ignore_ascii_case(scheme)) => Destination::Web,
            Some(_) => Destination::Application,
        }
    }

    fn file(&self, uri: &str) -> Destination {
        const ELSEWHERE: Destination = Destination::Refused("the file is on another machine");
        let Some((host, path)) = names::split_file_uri(uri) else {
            return Destination::Refused("it names no file");
        };
        if let Some(prefix) = &self.prefix {
            return names::reported_dir(prefix, uri, self.name.as_deref())
                .map_or(ELSEWHERE, Destination::File);
        }
        if host.is_empty()
            || self
                .name
                .as_ref()
                .is_some_and(|name| name.eq_ignore_ascii_case(&host))
        {
            return Destination::File(path);
        }
        // Windows reads another host's URI as its network share.
        if ned_platform::RUNNING_ON_WINDOWS && ned_platform::path::is_posix_absolute(&path) {
            return Destination::File(PathBuf::from(format!("//{host}{}", path.display())));
        }
        ELSEWHERE
    }
}

/// The scheme of `address`. A single letter before the colon is a drive.
pub fn scheme(address: &str) -> Option<&str> {
    let (scheme, _) = address.split_once(':')?;
    let valid = scheme.len() > 1
        && scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b));
    valid.then_some(scheme)
}

pub async fn open_address(
    core: &AsyncCx,
    writer: &Writer,
    opener: &[OsString],
    address: &str,
    cwd: PathBuf,
    owner: &'static str,
) -> CmdResult {
    match writer.destination(address) {
        Destination::Web => {}
        Destination::Application => {
            let with = opener.first().map(|p| p.to_string_lossy()).unwrap_or_default();
            agreed(core, format!("Open ‘{}’ with {with}? ", shown(address))).await?;
        }
        Destination::File(_) => return Err(refused(address, "it names a file")),
        Destination::Refused(why) => return Err(refused(address, why)),
    }
    open_detached(core, opener, OsStr::new(address), cwd, owner).await
}

/// Trust the local machine and hosts of the writer's working directories.
pub async fn check_host(core: &AsyncCx, path: &Path, dirs: &[&Path]) -> CmdResult {
    if dirs.iter().any(|dir| names::stays_on_host(path, dir)) {
        return Ok(());
    }
    let name = shown(&ned_platform::path::shown(path));
    agreed(core, format!("Open ‘{name}’, which may be on another machine? ")).await
}

async fn agreed(core: &AsyncCx, question: String) -> CmdResult {
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    let asker = Asker::for_task(core, cancel)?.ok_or_else(|| CmdError::user("No window to ask in"))?;
    let spec = ArgSpec::YesNo {
        prompt: question.into(),
    };
    match prompt::ask(core, asker, &spec, None).await? {
        ArgValue::Bool(true) => Ok(()),
        _ => Err(CmdError::user("Not opened")),
    }
}

fn refused(address: &str, why: &str) -> CmdError {
    CmdError::UserLiteral(format!("Not opened: ‘{}’ ({why})", shown(address)).into())
}

/// Control and formatting characters that can hide or reorder untrusted text.
pub fn hidden_control(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
}

/// Escape characters that would hide or reorder the displayed address.
fn shown(address: &str) -> String {
    let mut out = String::new();
    let count = address.chars().count();
    for (i, c) in address.chars().enumerate() {
        if count > SHOWN && i == SHOWN / 2 {
            out.push('…');
        }
        if count > SHOWN && (SHOWN / 2..count - SHOWN / 2).contains(&i) {
            continue;
        }
        if hidden_control(c) || c.is_whitespace() && c != ' ' {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here() -> Writer {
        Writer {
            name: Some("box".to_owned()),
            prefix: None,
        }
    }

    #[test]
    fn only_web_and_mail_addresses_go_to_the_opener() {
        for address in [
            "https://example.org/a?b",
            "HTTP://example.org",
            "ftp://example.org/x",
            "mailto:me@example.org",
        ] {
            assert_eq!(here().destination(address), Destination::Web, "{address}");
        }
        for address in [
            "vscode://file/x",
            "ms-settings:about",
            "x-man-page://ls",
            "setup.bat:x",
        ] {
            assert_eq!(here().destination(address), Destination::Application, "{address}");
        }
        for file in [
            "tools/setup.command",
            r"tools\setup.bat",
            r"C:\tools\setup.exe",
            r"\\server\share\x.exe",
            "/usr/bin/true",
            "-aCalculator",
            "a file:x",
        ] {
            assert_eq!(
                here().destination(file),
                Destination::File(PathBuf::from(file)),
                "{file}"
            );
        }
        for nothing in ["", "https://example.org/\n--flag", "file:relative", "file:"] {
            assert!(
                matches!(here().destination(nothing), Destination::Refused(_)),
                "{nothing:?}"
            );
        }
    }

    #[test]
    fn a_file_uri_in_any_spelling_names_a_file_of_the_writers_machine() {
        let file = |path: &str| Destination::File(PathBuf::from(path));
        for uri in [
            "file:///srv/a%20b",
            "FILE:///srv/a%20b",
            "file:/srv/a%20b",
            "file://localhost/srv/a%20b",
            "file://BOX/srv/a%20b",
            "file:///srv/a%20b#12",
        ] {
            assert_eq!(here().destination(uri), file("/srv/a b"), "{uri}");
        }
        let elsewhere = here().destination("file://server/share/x.exe");
        if ned_platform::RUNNING_ON_WINDOWS {
            assert_eq!(elsewhere, file("//server/share/x.exe"));
        } else {
            assert!(matches!(elsewhere, Destination::Refused(_)));
        }

        let remote = Writer {
            name: Some("box".to_owned()),
            prefix: Some("/ssh:me@box:".to_owned()),
        };
        for uri in ["file:///srv/x", "file://box/srv/x", "/srv/x"] {
            assert_eq!(remote.destination(uri), file("/ssh:me@box:/srv/x"), "{uri}");
        }
        assert_eq!(remote.destination("src/x"), file("src/x"));
        assert!(matches!(
            remote.destination("file://other/srv/x"),
            Destination::Refused(_)
        ));
    }
}
