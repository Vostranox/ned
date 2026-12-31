// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rescue: when the core is gone or stuck, the UI saves the user's work itself.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ned_base::{InputSeq, Role, spawn_named};
use ned_display::{BufferIndex, FloatSnap, Key, KeyInput, KeyOrText, MetricsTable, RectPx, Rgba};
use ned_platform::dirs::Dirs;
use ned_platform::fs::rescue_format;

use crate::overlay::{self, Z_RESCUE};

pub const STUCK_AFTER: Duration = Duration::from_secs(2);

/// A quit letter already being typed when the overlay appears is not an answer.
const QUIT_DELAY: Duration = Duration::from_millis(500);

const COLORS: (Rgba, Rgba) = (Rgba::rgb(0xf4, 0xf4, 0xf4), Rgba::rgb(0x5a, 0x16, 0x16));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    Stuck(Key),
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    /// Consume a repeat or a letter typed as the overlay appears.
    Ignore,
    Write,
    Wait,
    /// Quit after trying to keep recovery copies.
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Written {
    pub dir: PathBuf,
    pub files: usize,
    pub failed: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub write: u64,
    pub result: Result<Written, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Progress {
    #[default]
    Idle,
    Writing,
    Done(Written),
    Failed(String),
}

#[derive(Debug, Default)]
pub(crate) struct Rescue {
    fired: Option<(Instant, InputSeq, Key)>,
    shown: Option<Why>,
    progress: Progress,
    writing_version: u64,
    /// A fresh overlay or a new write invalidates earlier results.
    write: u64,
}

impl Rescue {
    pub fn new() -> Rescue {
        Rescue::default()
    }

    pub fn shown(&self) -> Option<Why> {
        self.shown
    }

    /// A second interrupt does not restart the clock or replace the unanswered key.
    pub fn fired(&mut self, seq: InputSeq, key: Key, now: Instant) {
        if self.fired.is_none() {
            self.fired = Some((now, seq, key));
        }
    }

    /// Only continuous work since the interrupt counts as stuck. Returns whether visibility changed.
    pub fn check(&mut self, now: Instant, busy_for: Option<Duration>, answered: InputSeq) -> bool {
        let Some((at, seq, key)) = self.fired else {
            return false;
        };
        let since = now.saturating_duration_since(at);
        let stuck = answered < seq && busy_for.is_some_and(|busy| busy >= since);
        if !stuck {
            self.fired = None;
            if matches!(self.shown, Some(Why::Stuck(_))) {
                self.shown = None;
                return true;
            }
            return false;
        }
        if self.shown.is_none() && since >= STUCK_AFTER {
            self.show(Why::Stuck(key));
            return true;
        }
        false
    }

    pub fn core_gone(&mut self) -> bool {
        self.fired = None;
        match self.shown {
            Some(Why::Gone) => false,
            // The overlay stays up, so it can show the result of a write in progress.
            Some(Why::Stuck(_)) => {
                self.shown = Some(Why::Gone);
                true
            }
            None => {
                self.show(Why::Gone);
                true
            }
        }
    }

    fn show(&mut self, why: Why) {
        self.shown = Some(why);
        self.write += 1;
        self.progress = Progress::Idle;
    }

    pub fn wake_at(&self) -> Option<Instant> {
        match (self.fired, self.shown) {
            (Some((at, ..)), None) => Some(at + STUCK_AFTER),
            _ => None,
        }
    }

    /// `None` lets interrupt keys through to the core.
    pub fn choose(
        &self,
        key: &KeyInput,
        chord: &KeyOrText,
        modified: usize,
        shown_for: Option<Duration>,
    ) -> Option<Choice> {
        let why = self.shown?;
        if key.repeat {
            return Some(Choice::Ignore);
        }
        let KeyOrText::Text(text) = chord else {
            return None;
        };
        match overlay_letter(text, &key.code)? {
            'q' if shown_for.is_none_or(|age| age < QUIT_DELAY) => Some(Choice::Ignore),
            'w' if modified > 0 && self.progress != Progress::Writing => Some(Choice::Write),
            'k' if matches!(why, Why::Stuck(_)) => Some(Choice::Wait),
            'q' => Some(Choice::Quit),
            _ => None,
        }
    }

    pub fn keep_waiting(&mut self, now: Instant) {
        if matches!(self.shown, Some(Why::Stuck(_))) {
            self.shown = None;
            if let Some((at, ..)) = &mut self.fired {
                *at = now;
            }
        }
    }

    pub fn writing(&mut self, version: u64) -> u64 {
        self.writing_version = version;
        self.progress = Progress::Writing;
        self.write += 1;
        self.write
    }

    pub fn copies_written(&self, version: u64) -> bool {
        self.writing_version == version && matches!(&self.progress, Progress::Done(w) if w.failed == 0)
    }

    pub fn writing_copies(&self, version: u64) -> bool {
        self.writing_version == version && self.progress == Progress::Writing
    }

    pub fn written(&mut self, outcome: Outcome) -> bool {
        if outcome.write != self.write {
            return false;
        }
        self.progress = match outcome.result {
            Ok(written) => Progress::Done(written),
            Err(error) => Progress::Failed(error),
        };
        true
    }

    pub fn overlay(&self, modified: usize, size: (u32, u32), metrics: &MetricsTable) -> Option<FloatSnap> {
        let why = self.shown?;
        let lines = self.lines(why, modified);
        let width = lines.iter().map(|l| overlay::cells(l)).max().unwrap_or(0) + 2;
        let rows: Vec<_> = lines
            .iter()
            .map(|line| overlay::text_row(&format!(" {line}"), width, COLORS, metrics))
            .collect();
        let border = 2_u32;
        let w = metrics.col_x(width) + 2 * border;
        let h = u32::try_from(rows.len()).unwrap_or(u32::MAX) * u32::from(metrics.cell_h) + 2 * border;
        let rect = RectPx {
            x: i32::try_from(size.0.saturating_sub(w) / 2).unwrap_or(0),
            y: i32::try_from(size.1.saturating_sub(h) / 3).unwrap_or(0),
            w,
            h,
        };
        Some(overlay::float(Z_RESCUE, rect, rows, 2))
    }

    fn lines(&self, why: Why, modified: usize) -> Vec<String> {
        let name = ned_platform::PRODUCT_NAME;
        let mut lines = vec![
            match why {
                Why::Stuck(key) => format!(
                    "{name}: the editor core has not answered {key} for {} s.",
                    STUCK_AFTER.as_secs()
                ),
                Why::Gone => format!("{name}: the editor core has ended."),
            },
            match modified {
                0 => "No buffer has unsaved changes.".to_owned(),
                1 => "1 buffer has unsaved changes.".to_owned(),
                n => format!("{n} buffers have unsaved changes."),
            },
            String::new(),
        ];
        if modified > 0 {
            lines.push("w  write rescue copies of them".to_owned());
        }
        if matches!(why, Why::Stuck(_)) {
            lines.push("k  keep waiting".to_owned());
        }
        lines.push(format!("q  quit {name} without saving"));
        match &self.progress {
            Progress::Idle => {}
            Progress::Writing => lines.push("Writing rescue copies…".to_owned()),
            Progress::Done(written) => lines.push(written_line(written)),
            Progress::Failed(error) => lines.push(format!("Rescue failed: {error}")),
        }
        lines
    }
}

fn written_line(written: &Written) -> String {
    let copies = |n: usize| if n == 1 { "copy" } else { "copies" };
    let mut line = format!(
        "Wrote {} rescue {} to {}",
        written.files,
        copies(written.files),
        written.dir.display()
    );
    if written.failed > 0 {
        let _ = write!(line, "; {} failed (see MANIFEST)", written.failed);
    }
    line
}

/// Prefer typed ASCII for layouts like AZERTY. Fall back to US key positions for non-Latin layouts.
fn overlay_letter(text: &str, code: &str) -> Option<char> {
    let mut chars = text.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && c.is_ascii_alphabetic()
    {
        return Some(c.to_ascii_lowercase());
    }
    let mut letter = code.strip_prefix("Key")?.chars();
    match (letter.next(), letter.next()) {
        (Some(c), None) if c.is_ascii_uppercase() => Some(c.to_ascii_lowercase()),
        _ => None,
    }
}

/// `-Q` leaves no state for the next start. Explicit copies go to the runtime directory.
fn place(dirs: &Dirs, folder: &str, bare: bool) -> Result<PathBuf, String> {
    match (bare, folder) {
        (false, _) => Ok(dirs.state().join(folder)),
        (true, rescue_format::RESCUE) => Ok(dirs.runtime().join(folder)),
        (true, _) => Err("an editor started with -Q keeps no recovery copies".to_owned()),
    }
}

/// Only thread startup errors return here. `done` receives the write result.
pub(crate) fn write_copies(
    index: Arc<BufferIndex>,
    folder: &'static str,
    bare: bool,
    write: u64,
    done: impl FnOnce(Outcome) + Send + 'static,
) -> io::Result<()> {
    spawn_named("ned-rescue".to_owned(), Role::Io, move || {
        let result = Dirs::from_env()
            .map_err(|err| err.to_string())
            .and_then(|dirs| place(&dirs, folder, bare))
            .and_then(|root| write_all(&root, &index, SystemTime::now()).map_err(|err| err.to_string()));
        match &result {
            Ok(written) => tracing::info!(target: "ned_ui", dir = %written.dir.display(), files = written.files, failed = written.failed, "rescue copies written"),
            Err(error) => tracing::error!(target: "ned_ui", %error, "rescue copies failed"),
        }
        done(Outcome { write, result });
    })
    .map(drop)
}

/// Without a window to show the path, use recovery copies so the next start announces them.
#[expect(
    clippy::disallowed_methods,
    reason = "no event loop runs any more: the calling thread waits for ned-rescue before the process ends"
)]
pub fn write_unasked(index: Arc<BufferIndex>, bare: bool) {
    if index.modified().next().is_none() {
        return;
    }
    tracing::error!(target: "ned_ui", "the core failed with no window to ask in; writing recovery copies");
    let (done, outcome) = crossbeam_channel::bounded(1);
    match write_copies(index, rescue_format::RECOVER, bare, 0, move |written| {
        let _ = done.send(written);
    }) {
        Ok(()) => drop(outcome.recv()),
        Err(err) => tracing::error!(target: "ned_ui", %err, "no recovery copies: ned-rescue did not start"),
    }
}

/// Individual copy failures go in the manifest. Only directory or manifest failures abort the session.
fn write_all(root: &Path, index: &BufferIndex, now: SystemTime) -> io::Result<Written> {
    write_session(&rescue_format::Session::create(root, now)?, index)
}

fn write_session(session: &rescue_format::Session, index: &BufferIndex) -> io::Result<Written> {
    let buffers: Vec<_> = index.modified().collect();
    let documents: Vec<_> = buffers
        .iter()
        .map(|buffer| rescue_format::Document {
            buffer: &buffer.name,
            file: buffer.path.as_deref(),
            encoding: buffer.meta.encoding.name(),
            bom: buffer.meta.bom,
            line_break: buffer.meta.eol.line_break(),
            was: buffer.file_meta.map(|meta| meta.encoding.name()),
            // The index does not say what the file held.
            disk: rescue_format::Disk::Unknown,
        })
        .collect();
    let copied = session.write(&documents, || false, &|i, out| {
        let text = buffers[i].draft.as_ref().unwrap_or(&buffers[i].text);
        text.chunks(0..text.len())
            .try_for_each(|chunk| out.write_all(chunk.as_bytes()))
    })?;
    let failed = copied.iter().filter(|copy| copy.is_err()).count();
    Ok(Written {
        dir: session.dir().to_owned(),
        files: copied.len() - failed,
        failed,
    })
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "the tests read the copies back")]
mod tests {
    use ned_base::{BufferId, Version, WireId};
    use ned_display::{BufferSnap, KeyOrText, chord_of};
    use ned_text::{Eol, Text, TextMeta};

    use super::*;

    fn typed(code: &str, text: &str) -> (KeyInput, KeyOrText) {
        let mut key = KeyInput::spec("a").remove(0);
        key.code = code.into();
        key.text = Some(text.into());
        let chord = KeyOrText::Text(text.into());
        (key, chord)
    }

    fn choose(rescue: &Rescue, code: &str, text: &str) -> Option<Choice> {
        let (key, chord) = typed(code, text);
        rescue.choose(&key, &chord, 1, Some(QUIT_DELAY))
    }

    fn key(spec: &str) -> Key {
        chord_of(&KeyInput::spec(spec)[0], &Default::default())
            .and_then(|chord| chord.key())
            .expect("single key")
    }

    fn stuck() -> Rescue {
        let t0 = Instant::now();
        let mut rescue = Rescue::new();
        rescue.fired(InputSeq(1), key("C-g"), t0);
        rescue.check(t0 + STUCK_AFTER, Some(STUCK_AFTER), InputSeq(0));
        rescue
    }

    #[test]
    fn holding_an_interrupt_across_rescue_never_chooses_for_modified_buffers() {
        for (spec, choice) in [("q", Choice::Quit), ("w", Choice::Write), ("k", Choice::Wait)] {
            let now = Instant::now();
            let mut rescue = Rescue::new();
            let mut press = KeyInput::spec(spec).remove(0);
            let chord = chord_of(&press, &Default::default()).expect("a printable interrupt");
            let modified = 2;
            rescue.fired(InputSeq(1), chord.key().unwrap(), now);
            press.repeat = true;
            rescue.fired(InputSeq(2), chord.key().unwrap(), now + STUCK_AFTER / 2);
            assert!(rescue.check(now + STUCK_AFTER, Some(STUCK_AFTER), InputSeq(0)));
            let ready = Some(QUIT_DELAY);
            assert_eq!(
                rescue.choose(&press, &chord, modified, ready),
                Some(Choice::Ignore),
                "{spec} held"
            );
            press.repeat = false;
            assert_eq!(rescue.choose(&press, &chord, modified, ready), Some(choice));
        }
    }

    #[test]
    fn only_quit_waits_for_the_overlay_in_the_receiving_window() {
        let mut rescue = Rescue::new();
        rescue.core_gone();
        let (key, chord) = typed("KeyQ", "q");
        assert_eq!(rescue.choose(&key, &chord, 1, None), Some(Choice::Ignore));
        let early = Some(QUIT_DELAY / 2);
        assert_eq!(rescue.choose(&key, &chord, 1, early), Some(Choice::Ignore));
        assert_eq!(choose(&rescue, "KeyQ", "q"), Some(Choice::Quit));
        let (key, chord) = typed("KeyW", "w");
        assert_eq!(rescue.choose(&key, &chord, 1, early), Some(Choice::Write));
    }

    #[test]
    fn the_overlay_keys_work_in_any_case_and_on_any_layout() {
        let rescue = stuck();
        assert_eq!(
            choose(&rescue, "KeyW", "W"),
            Some(Choice::Write),
            "Shift or Caps Lock"
        );
        assert_eq!(choose(&rescue, "KeyQ", "Q"), Some(Choice::Quit));
        assert_eq!(choose(&rescue, "KeyW", "ц"), Some(Choice::Write), "Russian");
        assert_eq!(choose(&rescue, "KeyQ", "й"), Some(Choice::Quit));
        assert_eq!(choose(&rescue, "KeyK", "κ"), Some(Choice::Wait), "Greek");
        assert_eq!(
            choose(&rescue, "KeyQ", "a"),
            None,
            "AZERTY's a sits where QWERTY has q: its own letter counts"
        );
        assert_eq!(choose(&rescue, "KeyZ", "w"), Some(Choice::Write), "AZERTY's w");
        let (key, _) = typed("KeyW", "w");
        let chord = chord_of(&KeyInput::spec("C-w").remove(0), &Default::default()).unwrap();
        assert_eq!(rescue.choose(&key, &chord, 1, None), None, "a chord is no letter");
    }

    #[test]
    fn only_the_latest_of_overlapping_writes_counts_whichever_ends_first() {
        let written = |dir: &str| Written {
            dir: PathBuf::from(dir),
            files: 1,
            failed: 0,
        };
        for latest_first in [false, true] {
            // The core can fail with no window left while an earlier rescue is still writing.
            let mut rescue = stuck();
            let older = rescue.writing(1);
            let newer = rescue.writing(2);
            let mut outcomes = vec![
                (older, written("/state/rescue/older")),
                (newer, written("/state/rescue/newer")),
            ];
            if latest_first {
                outcomes.reverse();
            }
            let accepted: Vec<bool> = outcomes
                .into_iter()
                .map(|(write, written)| {
                    rescue.written(Outcome {
                        write,
                        result: Ok(written),
                    })
                })
                .collect();
            assert_eq!(
                accepted,
                if latest_first {
                    [true, false]
                } else {
                    [false, true]
                },
                "only the newer write's outcome ends the process"
            );
            assert!(rescue.copies_written(2));
            let float = rescue
                .overlay(1, (1280, 800), &MetricsTable::default())
                .expect("shown");
            assert!(float.rows.iter().any(|r| r.text.contains("/state/rescue/newer")));
        }
        let mut rescue = stuck();
        let older = rescue.writing(1);
        assert!(rescue.writing_copies(1));
        assert!(!rescue.writing_copies(2));
        assert_eq!(choose(&rescue, "KeyQ", "q"), Some(Choice::Quit));
        rescue.writing(2);
        rescue.written(Outcome {
            write: older,
            result: Ok(written("/state/rescue/older")),
        });
        assert!(
            !rescue.copies_written(2),
            "the older copies do not hold the newer index"
        );
    }

    fn snap(name: &str, text: &str, modified: bool) -> Arc<BufferSnap> {
        Arc::new(BufferSnap {
            id: BufferId::from_wire((1 << 32) | 1).unwrap(),
            name: Arc::from(name),
            path: Some(Arc::from(Path::new("/project/src/a b.rs"))),
            canonical: None,
            former: Vec::new(),
            quotes: Vec::new(),
            external: false,
            loading: false,
            text: Text::from(text),
            draft: None,
            version: Version(1),
            modified,
            mode: Arc::from("text"),
            meta: TextMeta::default(),
            file_meta: None,
        })
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ned-rescue-{name}-{}", std::process::id()))
    }

    #[test]
    fn rescue_writes_unsent_drafts_and_skips_unedited_history() {
        let root = scratch("drafts");
        let prompt = |draft: &str, modified| {
            Arc::new(BufferSnap {
                draft: Some(Text::from(draft)),
                path: None,
                ..(*snap("prompt", "sent", modified)).clone()
            })
        };
        let index = BufferIndex {
            version: 1,
            entries: Box::new([prompt("", true), prompt("draft\n\nedited", false)]),
        };
        let copies = write_all(&root, &index, SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!((copies.files, copies.failed), (1, 0));
        assert_eq!(
            std::fs::read_to_string(copies.dir.join("01-prompt")).unwrap(),
            "draft\n\nedited"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copies_of_the_modified_buffers_and_a_manifest_are_written() {
        let root = scratch("copies");
        let crlf = Arc::new(BufferSnap {
            meta: TextMeta {
                eol: Eol::CrLf,
                bom: true,
                ..TextMeta::default()
            },
            file_meta: Some(TextMeta::default()),
            ..(*snap("dos.txt", "a\nb\n", false)).clone()
        });
        let index = BufferIndex {
            version: 1,
            entries: Box::new([
                snap("a b.rs", "fn main() {}\n", true),
                snap("scratch", "saved", false),
                snap("../x/y", "日本語\n", true),
                crlf,
            ]),
        };
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_760_000_000);
        let first = write_all(&root, &index, now).unwrap();
        let second = write_all(&root, &index, now).unwrap();
        assert_ne!(
            first.dir, second.dir,
            "a second write in the same second gets its own directory"
        );
        assert_eq!((first.files, first.failed), (3, 0));
        let read = |name: &str| std::fs::read_to_string(first.dir.join(name)).unwrap();
        assert_eq!(read("01-a b.rs"), "fn main() {}\n");
        assert_eq!(read("02-.._x_y"), "日本語\n");
        let manifest = read("MANIFEST");
        assert!(
            manifest.contains("01-a b.rs\ta b.rs\t/project/src/a b.rs\tUTF-8\t-\tLF\t-\t-\n"),
            "{manifest}"
        );
        assert!(
            manifest.contains("03-dos.txt\tdos.txt\t/project/src/a b.rs\tUTF-8\tbom\tCRLF\tUTF-8\t-\n"),
            "the buffer's encoding, BOM and line ending: {manifest}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_editor_without_state_leaves_no_copy_for_a_later_start() {
        let dirs = Dirs::under(&scratch("place"), "ned-test-rescue").expect("isolated directories");
        for folder in [rescue_format::RECOVER, rescue_format::RESCUE] {
            assert_eq!(place(&dirs, folder, false), Ok(dirs.state().join(folder)));
        }
        let refused = place(&dirs, rescue_format::RECOVER, true).expect_err("nobody asked for these");
        assert!(refused.contains("-Q keeps no recovery copies"), "{refused}");
        let asked = place(&dirs, rescue_format::RESCUE, true).expect("`w` on the overlay");
        assert!(
            asked.starts_with(dirs.runtime()) && !asked.starts_with(dirs.state()),
            "{asked:?}"
        );
    }

    #[test]
    fn only_complete_copies_of_the_current_index_allow_skipping_a_final_rescue() {
        let root = scratch("partial");
        let index = BufferIndex {
            version: 7,
            entries: Box::new([snap("a", "old", true), snap("b", "next", true)]),
        };
        let session = rescue_format::Session::create(&root, SystemTime::UNIX_EPOCH).unwrap();
        for name in ["01-a.part", "01-buffer.part"] {
            std::fs::create_dir(session.dir().join(name)).unwrap();
        }
        let written = write_session(&session, &index).unwrap();
        assert_eq!((written.files, written.failed), (1, 1));
        let manifest = std::fs::read_to_string(written.dir.join("MANIFEST")).unwrap();
        assert!(
            manifest.contains("\ta\t") && manifest.contains("02-b\tb\t"),
            "{manifest}"
        );
        assert_eq!(std::fs::read_to_string(written.dir.join("02-b")).unwrap(), "next");
        let mut rescue = stuck();
        let write = rescue.writing(index.version);
        rescue.written(Outcome {
            write,
            result: Ok(written),
        });
        assert!(!rescue.copies_written(index.version));
        let write = rescue.writing(index.version);
        rescue.written(Outcome {
            write,
            result: Ok(write_all(&root, &index, SystemTime::UNIX_EPOCH).unwrap()),
        });
        assert!(rescue.copies_written(index.version));
        assert!(!rescue.copies_written(index.version + 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_buffer_that_cannot_be_copied_does_not_stop_the_others() {
        let root = scratch("long");
        // With the `NN-` prefix this name would exceed 255 bytes. The copy's name is truncated.
        let long = "n".repeat(253);
        let odd = "two\tparts\nand a line";
        let index = BufferIndex {
            version: 1,
            entries: Box::new([
                snap("main.rs", "fn main() {}\n", true),
                snap(&long, "long\n", true),
                snap("notes.txt", "notes\n", true),
                snap(odd, "odd\n", true),
            ]),
        };
        let written = write_all(&root, &index, SystemTime::UNIX_EPOCH).unwrap();
        assert_eq!((written.files, written.failed), (4, 0), "{written:?}");
        let copy = format!("02-{}", "n".repeat(rescue_format::NAME_MAX));
        let read = |name: &str| std::fs::read_to_string(written.dir.join(name)).unwrap();
        assert_eq!(read(&copy), "long\n", "the name is cut");
        assert_eq!(read("03-notes.txt"), "notes\n");
        let manifest = read("MANIFEST");
        assert!(
            manifest.contains(&format!("{copy}\t{long}\t")),
            "the buffer keeps its name: {manifest}"
        );
        assert!(
            manifest.contains("04-two_parts_and a line\ttwo\\tparts\\nand a line\t"),
            "tabs and newlines are escaped: {manifest}"
        );
        assert_eq!(manifest.lines().count(), 5);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
