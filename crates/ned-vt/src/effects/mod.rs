// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! libghostty calls back synchronously and supplies its own replies to version, size and colour queries.
//! Record effects during a feed and send replies afterward in request order.
//! libghostty stores OSC 133 marks in rows without raising events, so scan for
//! them before parsing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::backend::ScreenPoint;

// These limits and the clipboard policy follow herdr (Apache-2.0, docs/legal/THIRD_PARTY.d/editor-ports.md).
/// Title and notification limits count characters. Clipboard and scanner limits count bytes.
pub const TITLE_LIMIT: usize = 256;

pub const BODY_LIMIT: usize = 4096;

/// The largest clipboard write accepted in bytes (OSC 52).
pub const CLIPBOARD_LIMIT: usize = 192 * 1024;

/// What a feed asked for, in arrival order within each kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Effects {
    /// Bytes for the PTY: replies to queries and mode reports, in request order.
    pub replies: Vec<u8>,
    pub title: Option<String>,
    /// Keep all reports until the caller can validate paths and choose the newest valid one.
    pub cwds: Vec<String>,
    pub bells: u32,
    /// The caller decides whether to allow each OSC 52 write.
    /// Only a single `text/plain` item for the standard clipboard qualifies.
    pub clipboard: Vec<String>,
    pub notifications: Vec<Notification>,
    pub progress: Option<Progress>,
    pub prompts: Vec<PromptMark>,
}

impl Effects {
    pub fn is_empty(&self) -> bool {
        self.replies.is_empty()
            && self.title.is_none()
            && self.cwds.is_empty()
            && self.bells == 0
            && self.clipboard.is_empty()
            && self.notifications.is_empty()
            && self.progress.is_none()
            && self.prompts.is_empty()
    }

    pub fn clear(&mut self) {
        self.replies.clear();
        self.title = None;
        self.cwds.clear();
        self.bells = 0;
        self.clipboard.clear();
        self.notifications.clear();
        self.progress = None;
        self.prompts.clear();
    }

    /// Moves `later`'s effects after these: lists append, last values win.
    pub fn append(&mut self, later: &mut Effects) {
        self.replies.append(&mut later.replies);
        if later.title.is_some() {
            self.title = later.title.take();
        }
        self.cwds.append(&mut later.cwds);
        self.bells = self.bells.saturating_add(std::mem::take(&mut later.bells));
        self.clipboard.append(&mut later.clipboard);
        self.notifications.append(&mut later.notifications);
        if later.progress.is_some() {
            self.progress = later.progress.take();
        }
        self.prompts.append(&mut later.prompts);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Progress {
    pub state: ProgressState,
    pub percent: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellCommand {
    /// Command line reported by the shell or read from the grid between input and output, when available.
    pub line: Option<Arc<str>>,
    /// Directory reported at the start, in the shell's OSC 7 spelling.
    pub cwd: Option<Arc<str>>,
    /// When execution was observed to start. End-only shell marks cannot time a command.
    pub started: Option<Instant>,
    /// A command may finish without reporting a status. Keep that status unknown.
    pub finished: Option<(Instant, Option<i32>)>,
}

/// A command and its surviving primary-screen boundaries, resolved at read time.
#[derive(Clone, Debug)]
pub struct CommandBlock {
    pub command: ShellCommand,
    pub prompt: Option<ScreenPoint>,
    pub input: Option<ScreenPoint>,
    pub output: std::ops::Range<ScreenPoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PromptMark {
    pub kind: PromptKind,
    /// Most recent command number at this mark, zero before the first command.
    pub command: u64,
    /// Primary-screen cursor just after the mark, resolved at the end of the feed.
    /// Track it before the next change. Alternate-screen and pruned marks have no position.
    pub at: Option<ScreenPoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PromptKind {
    /// `A`: a prompt starts.
    PromptStart,
    /// `B`: the prompt ends and the command line starts.
    CommandStart,
    /// `C`: execution and output start.
    OutputStart,
    /// `D[;status]`: the command finished.
    CommandEnd { exit: Option<i32> },
}

/// A local URI host can still name a network share. Callers must check locality and existence.
/// Decode percent escapes only for `file` URIs.
/// fish sends the machine's hostname. OSC 9;9 and OSC 1337 can send bare absolute paths.
pub fn parse_cwd(raw: &str, hostname: &str) -> Option<PathBuf> {
    let (rest, percent_encoded) = if let Some(rest) = raw.strip_prefix("file://") {
        (rest, true)
    } else if let Some(rest) = raw.strip_prefix("kitty-shell-cwd://") {
        (rest, false)
    } else {
        return (raw.starts_with('/') || Path::new(raw).is_absolute()).then(|| PathBuf::from(raw));
    };
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    let local =
        host.is_empty() || host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case(hostname);
    if !local {
        return None;
    }
    let path = &rest[slash..];
    let path = if percent_encoded {
        String::from_utf8(percent_decode(path.as_bytes())).ok()?
    } else {
        path.to_owned()
    };
    Some(drive_path(path))
}

/// PowerShell and cmd prefix drive and UNC paths with a slash in URIs.
fn drive_path(path: String) -> PathBuf {
    match path.strip_prefix('/') {
        Some(rest) if !rest.starts_with('/') && Path::new(rest).is_absolute() => PathBuf::from(rest),
        _ => PathBuf::from(path),
    }
}

/// `%XX` sequences decoded; malformed ones are kept as they are.
fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some((&first, tail)) = rest.split_first() {
        let decoded = match (first, tail) {
            (b'%', [hi, lo, ..]) => hex_digit(*hi).zip(hex_digit(*lo)).map(|(h, l)| h << 4 | l),
            _ => None,
        };
        match decoded {
            Some(byte) => {
                out.push(byte);
                rest = &tail[2..];
            }
            None => {
                out.push(first);
                rest = tail;
            }
        }
    }
    out
}

fn hex_digit(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).and_then(|d| u8::try_from(d).ok())
}

/// Control characters could move the cursor of whatever displays the text.
pub fn sanitize(text: &str, limit: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(limit).collect()
}

const OSC_BODY_LIMIT: usize = 4096;

/// Enough parameters for home, erase and DEC mode changes. Longer CSI sequences still go to the VT.
const CSI_PARAM_LIMIT: usize = 64;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    /// Inside DCS, SOS, PM or APC, where printable bytes are string data.
    String,
    Csi,
    Body,
    BodyEscape,
    Skip,
    SkipEscape,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedMark {
    /// Byte offset just past the mark.
    /// Count from the start of the chunk containing the terminator, even for a split mark.
    pub end: usize,
    pub kind: PromptKind,
    /// A continuation prompt belongs to the current command.
    pub secondary: bool,
    /// Command line supplied by the shell on its output mark.
    pub command: Option<Arc<str>>,
    /// Bash may echo a history expansion before its output mark.
    pub bash: bool,
}

/// Where a trailing erase or cursor move can start a repaint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Repaint {
    #[default]
    Unchanged,
    Drawn,
    Always,
    AtHome,
    AtLeftMargin,
}

/// Scan across feed boundaries. Skip large clipboard and image payloads with `memchr`.
#[derive(Clone, Debug, Default)]
pub struct OutputScanner {
    pub(crate) repaint: Repaint,
    pub(crate) sync_begin: bool,
    /// A resize ended synchronized output before the program finished drawing.
    pub(crate) interrupted_update: bool,
    /// A final short run of UTF-8 bytes may still be waiting for the rest of its character.
    pub(crate) check_utf8: bool,
    state: ScanState,
    body: Vec<u8>,
}

impl OutputScanner {
    pub fn scan(&mut self, chunk: &[u8], marks: &mut Vec<ScannedMark>) {
        self.repaint = Repaint::Unchanged;
        self.sync_begin = false;
        self.check_utf8 = false;
        let mut at = 0;
        while at < chunk.len() {
            let next = match self.state {
                ScanState::Ground => memchr::memchr(ESC, &chunk[at..]),
                ScanState::Skip => skip_to_terminator(&chunk[at..]),
                ScanState::String => memchr::memchr3(ESC, CAN, SUB, &chunk[at..]),
                _ => Some(0),
            };
            if self.repaint != Repaint::Drawn && self.state == ScanState::Ground {
                let ground = &chunk[at..at + next.unwrap_or(chunk.len() - at)];
                if let Some(first) = ground.iter().position(|&b| b >= b' ' && b != 0x7f) {
                    let text = &ground[first..];
                    if next.is_none() && text.len() < 4 && text.iter().all(|b| !b.is_ascii()) {
                        self.check_utf8 = true;
                    } else {
                        self.repaint = Repaint::Drawn;
                    }
                }
            }
            let Some(offset) = next else {
                return;
            };
            at += offset;
            if let Some((kind, secondary)) = self.step(chunk[at]) {
                let command = (kind == PromptKind::OutputStart && self.body.len() <= OSC_BODY_LIMIT)
                    .then(|| {
                        self.body
                            .split(|b| *b == b';')
                            .find_map(|s| s.strip_prefix(b"cmdline_url="))
                    })
                    .flatten()
                    .and_then(|s| String::from_utf8(percent_decode(s)).ok())
                    .filter(|s| !s.is_empty())
                    .map(Arc::from);
                marks.push(ScannedMark {
                    end: at + 1,
                    kind,
                    secondary,
                    command,
                    bash: self.body.split(|b| *b == b';').nth(2) == Some(&b"bash"[..]),
                });
            }
            at += 1;
        }
    }

    fn step(&mut self, byte: u8) -> Option<(PromptKind, bool)> {
        use ScanState::{Body, BodyEscape, Csi, Escape, EscapeIntermediate, Ground, Skip, SkipEscape};
        match (self.state, byte) {
            (Body | Skip, BEL) | (BodyEscape | SkipEscape, b'\\') => return self.finish(),
            (Body, ESC) => self.state = BodyEscape,
            (Skip, ESC) => self.state = SkipEscape,
            (_, ESC) => self.state = Escape,
            (_, CAN | SUB) => self.state = Ground,
            // An ESC inside an OSC can also introduce a new sequence.
            (Escape | BodyEscape | SkipEscape, b']') => {
                self.body.clear();
                self.state = Body;
            }
            (Escape | BodyEscape | SkipEscape, b'[') => {
                self.body.clear();
                self.state = Csi;
            }
            (Escape | EscapeIntermediate, 0x20..=0x2f) => self.state = EscapeIntermediate,
            (Escape, b'P' | b'X' | b'^' | b'_') => self.state = ScanState::String,
            // A full reset.
            (Escape, b'c') => {
                self.interrupted_update = false;
                self.state = Ground;
            }
            (Csi, 0x40..=0x7e) => {
                self.end_csi(byte);
                self.state = Ground;
            }
            (Csi, 0x20..=0x3f) => {
                if self.body.len() < CSI_PARAM_LIMIT {
                    self.body.push(byte);
                }
            }
            (Csi | Skip, _) => {}
            (Body, _) => {
                self.body.push(byte);
                if !could_be_mark(&self.body) {
                    self.state = Skip;
                }
            }
            _ => self.state = Ground,
        }
        None
    }

    fn end_csi(&mut self, final_byte: u8) {
        if self.body.len() == CSI_PARAM_LIMIT {
            return;
        }
        let params = self.body.as_slice();
        match final_byte {
            b'H' | b'f' if cursor_home(params) => self.repaint = Repaint::Always,
            b'J' | b'K' => {
                let mode = params.strip_prefix(b"?").unwrap_or(params);
                let mode = &mode[mode.iter().take_while(|&&b| b == b'0').count()..];
                if final_byte == b'J' && mode == b"2" && !params.starts_with(b"?") {
                    self.interrupted_update = false;
                }
                self.repaint = match (final_byte, mode) {
                    (b'J', b"2" | b"3") | (b'K', b"2") => Repaint::Always,
                    (b'J', b"") => Repaint::AtHome,
                    (b'K', b"") => Repaint::AtLeftMargin,
                    _ => Repaint::Drawn,
                };
            }
            b'b' => self.repaint = Repaint::Drawn, // REP draws the preceding character.
            b'h' | b'l' => {
                if let Some(modes) = params.strip_prefix(b"?")
                    && modes.split(|&b| b == b';').any(|mode| mode == b"2026")
                {
                    if final_byte == b'h' {
                        self.sync_begin = true;
                    } else {
                        self.interrupted_update = false;
                    }
                    self.repaint = Repaint::Drawn;
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self) -> Option<(PromptKind, bool)> {
        let was_body = matches!(self.state, ScanState::Body | ScanState::BodyEscape);
        self.state = ScanState::Ground;
        if !was_body && self.body.starts_with(b"133;C;") && self.body.len() > OSC_BODY_LIMIT {
            // fish includes the command in this mark. Even when the label is too long,
            // execution has begun and another command's result must be cleared.
            return Some((PromptKind::OutputStart, false));
        }
        was_body.then(|| parse_mark(&self.body)).flatten()
    }
}

/// CUP and HVP default each coordinate to one, including a coordinate sent as zero.
fn cursor_home(params: &[u8]) -> bool {
    let mut coordinates = params.split(|&b| b == b';');
    let first_cell = |coord: &[u8]| {
        let significant = coord.iter().position(|&b| b != b'0').unwrap_or(coord.len());
        matches!(&coord[significant..], b"" | b"1")
    };
    coordinates.by_ref().take(2).all(first_cell) && coordinates.next().is_none()
}

fn skip_to_terminator(bytes: &[u8]) -> Option<usize> {
    let first = memchr::memchr3(BEL, ESC, CAN, bytes);
    let before = first.map_or(bytes, |end| &bytes[..end]);
    memchr::memchr(SUB, before).or(first)
}

fn could_be_mark(body: &[u8]) -> bool {
    const PREFIX: &[u8] = b"133;";
    let common = body.len().min(PREFIX.len());
    body[..common] == PREFIX[..common] && body.len() <= OSC_BODY_LIMIT
}

fn parse_mark(body: &[u8]) -> Option<(PromptKind, bool)> {
    let rest = body.strip_prefix(b"133;")?;
    let (&kind, params) = rest.split_first()?;
    if !params.is_empty() && !params.starts_with(b";") {
        return None;
    }
    let kind = match kind {
        b'A' | b'P' if params.split(|&b| b == b';').any(|p| matches!(p, b"k=s" | b"k=c")) => {
            return Some((PromptKind::PromptStart, true));
        }
        b'A' => PromptKind::PromptStart,
        b'B' => PromptKind::CommandStart,
        b'C' => PromptKind::OutputStart,
        b'D' => {
            let status = params
                .strip_prefix(b";")
                .and_then(|p| p.split(|b| *b == b';').next());
            let exit = status
                .and_then(|s| std::str::from_utf8(s).ok())
                .and_then(|s| s.parse().ok());
            PromptKind::CommandEnd { exit }
        }
        _ => return None,
    };
    Some((kind, false))
}

#[cfg(feature = "ghostty")]
pub(crate) use callbacks::{CallbackState, install};

#[cfg(feature = "ghostty")]
mod callbacks;

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(chunks: &[&[u8]]) -> Vec<(usize, usize, PromptKind)> {
        let mut scanner = OutputScanner::default();
        let mut found = Vec::new();
        for (n, chunk) in chunks.iter().enumerate() {
            let mut marks = Vec::new();
            scanner.scan(chunk, &mut marks);
            found.extend(marks.into_iter().map(|m| (n, m.end, m.kind)));
        }
        found
    }

    #[test]
    fn a_mark_split_across_feeds_ends_in_the_later_one() {
        let found = marks(&[b"x\x1b]13", b"3;D;0", b"\x1b", b"\\tail"]);
        assert_eq!(found, [(3, 1, PromptKind::CommandEnd { exit: Some(0) })]);
    }

    #[test]
    fn an_escape_inside_an_osc_starts_over() {
        let found = marks(&[b"\x1b]133;A\x1b]133;B\x07\x1b]133;C\x18\x1b]133;D\x07"]);
        assert_eq!(
            found.iter().map(|m| m.2).collect::<Vec<_>>(),
            [PromptKind::CommandStart, PromptKind::CommandEnd { exit: None }]
        );
    }

    #[test]
    fn overlong_bodies_are_skipped() {
        let mut stream = b"\x1b]133;D;".to_vec();
        stream.extend(std::iter::repeat_n(b'1', OSC_BODY_LIMIT));
        stream.extend(b"\x07\x1b]133;A\x07");
        let found = marks(&[&stream]);
        assert_eq!(
            found.iter().map(|m| m.2).collect::<Vec<_>>(),
            [PromptKind::PromptStart]
        );
    }

    #[test]
    fn long_skipped_sequences_end_at_any_terminator() {
        let payload = "A".repeat(100_000);
        for end in ["\x07", "\x1b\\", "\x18", "\x1a"] {
            let stream = format!("\x1b]1337;File=:{payload}{end}\x1b]52;c;{payload}\x07\x1b]133;C\x07");
            let found = marks(&[stream.as_bytes()]);
            assert_eq!(
                found,
                [(0, stream.len(), PromptKind::OutputStart)],
                "ended by {end:?}"
            );
        }
    }

    #[test]
    fn working_directories_on_this_machine_are_accepted() {
        let host = "pc";
        assert_eq!(
            parse_cwd("file:///tmp/a%20b", host),
            Some(PathBuf::from("/tmp/a b"))
        );
        assert_eq!(
            parse_cwd("file://pc/home/me", host),
            Some(PathBuf::from("/home/me"))
        );
        assert_eq!(parse_cwd("file://localhost/x", host), Some(PathBuf::from("/x")));
        assert_eq!(
            parse_cwd("kitty-shell-cwd://PC/a%b", host),
            Some(PathBuf::from("/a%b"))
        );
        assert_eq!(parse_cwd("/srv/data", host), Some(PathBuf::from("/srv/data")));
        assert_eq!(parse_cwd("file://elsewhere/x", host), None);
        assert_eq!(parse_cwd("relative/dir", host), None);
        assert_eq!(parse_cwd("file://pc", host), None);
        assert_eq!(parse_cwd("file:///bad%zz", host), Some(PathBuf::from("/bad%zz")));
        for (raw, windows) in [
            (r"kitty-shell-cwd:///C:\Users\me", r"C:\Users\me"),
            ("file:///C:/Program%20Files", "C:/Program Files"),
            (r"kitty-shell-cwd:///\\server\share", r"\\server\share"),
        ] {
            let want = if Path::new(windows).is_absolute() {
                PathBuf::from(windows)
            } else {
                PathBuf::from(format!("/{windows}"))
            };
            assert_eq!(parse_cwd(raw, host), Some(want), "{raw}");
        }
        assert_eq!(
            parse_cwd(r"C:\Users\me", host).is_some(),
            Path::new(r"C:\Users\me").is_absolute(),
            "OSC 9;9's bare drive path"
        );
    }

    #[test]
    fn titles_lose_control_characters_and_length() {
        assert_eq!(sanitize("a\x1b[31mb\u{9b}c", 10), "a[31mbc");
        assert_eq!(sanitize(&"x".repeat(300), TITLE_LIMIT).len(), TITLE_LIMIT);
    }
}
