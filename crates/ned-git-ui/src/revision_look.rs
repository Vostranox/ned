// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Revision headers follow Zed's commit view and GitHub's commit page.
//! Decorations leave the underlying text intact for copying and navigation.

use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, FrameId, Pos, ViewId};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec, Weight, register_pill};
use ned_core::option::opt;
use ned_core::prompt::annotation::cells;
use ned_core::prompt::echo;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::section::SectionState;
use ned_core::value::{Callback, Handle, Value};
use ned_core::{CmdError, Cx, Editor};
use ned_text::{CursorRel, DecorKind, Decoration, FoldPlaceholder, Reveal, Side, StyledText, Text};
use rustc_hash::FxHasher;

use crate::diff_look;
use crate::log_look::{self, LookFaces};
use crate::revision::{self, Headers};
use crate::status::RefKind;
use crate::status_look::{self, StatusFaces};

ned_core::declare_options! {
    /// Whether a revision's remote-tracking refs at the commit of a local branch of the same name fold
    /// into its pill: `main` then a dimmed `origin codeberg` in
    /// place of `origin/main` and `codeberg/main`; off, each is a pill of its own.
    pub FOLD_REMOTES: bool = "git.fold_remotes", default true, scopes GLOBAL, example false,
        apply changed;
    /// Whether a revision's hash shows short on the author's line, as the log shows it (git's abbreviation),
    /// the pointer over the line and point on it showing it whole in the echo area; off, all forty show
    /// after the refs. `\<git-page>\[git.copy_hash]` copies the whole hash and `\[git.copy_short_hash]` this short one, either way.
    pub SHORT_HASH: bool = "git.short_hash", default true, scopes GLOBAL, example false,
        apply changed;
    /// Whether a revision's diffstat summary reads `6 files  +290 −6`, the count dimmed and a zero left out;
    /// off, git's `6 files changed, 290 insertions(+), 6 deletions(-)`.
    pub COMPACT_STAT: bool = "git.compact_stat", default true, scopes GLOBAL, example false,
        apply changed;
    /// Whether the author's chip on a revision's header lies on a
    /// faint tint of the author's colour, rounded as a pill: off, the initials stand alone in that colour.
    pub CHIP_TINT: bool = "git.chip_tint", default true, scopes GLOBAL, example false,
        apply changed;
}

const CHIPS: usize = crate::log::LANES;

const CHIP_HUES: [&str; CHIPS] = ["niagara2", "green", "yellow", "wisteria", "red", "quartz1"];

pub(crate) const NAMESPACE: &str = "git-revision-look";

/// The width of a header's label, its colon and spaces (`AuthorDate: `).
const LABEL_WIDTH: usize = 12;

const TAG_MARK: &str = "◇ ";

/// Match the labels written by `revision::write_headers`.
const LABELS: [(&str, &str); 8] = [
    ("Author:", ""),
    ("AuthorDate:", "Date"),
    ("Commit:", "Committer"),
    ("CommitDate:", "Committed"),
    ("Parent:", "Parent"),
    ("Contained:", "Contained"),
    ("Follows:", "Follows"),
    ("Precedes:", "Precedes"),
];

/// The author row already shows the age. Keep the date and committer in the underlying text.
const FOLDED: [&str; 3] = ["AuthorDate:", "Commit:", "CommitDate:"];

#[derive(Clone, Copy, Debug)]
struct Chip {
    pill: FaceId,
    initials: FaceId,
}

impl Chip {
    fn text(self, author: &str, tint: bool) -> StyledText {
        let initials = initials(author);
        if tint {
            log_look::pill_text(&initials, self.pill)
        } else {
            StyledText {
                faces: Arc::from([(
                    1..u32::try_from(initials.len() + 1).unwrap_or(u32::MAX),
                    self.initials,
                )]),
                text: Arc::from(format!(" {initials} ")),
            }
        }
    }
}

fn initials(author: &str) -> String {
    let words: Vec<&str> = author.split_whitespace().collect();
    let letters: Vec<char> = match words.as_slice() {
        [] => Vec::new(),
        [one] => one.chars().take(2).collect(),
        [first, .., last] => [first, last].iter().filter_map(|w| w.chars().next()).collect(),
    };
    letters.into_iter().flat_map(char::to_uppercase).collect()
}

/// The chip colour of `author`, the same in every revision and every run.
fn chip_of(author: &str) -> usize {
    let mut h = FxHasher::default();
    author.hash(&mut h);
    (h.finish() % CHIPS as u64) as usize
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct RevisionFaces {
    local: FaceId,
    remote: FaceId,
    tag: FaceId,
    head: FaceId,
    hash: FaceId,
    title: FaceId,
    chips: [Chip; CHIPS],
}

impl RevisionFaces {
    fn register(reg: &mut Registrar<'_>) -> RevisionFaces {
        let mut pill = |name: &str, fg: &str| register_pill(reg, name, fg, "tint-quartz1-25", false);
        let (local, remote, tag, hash) = (
            pill("git-revision-ref-local", "niagara2"),
            pill("git-revision-ref-remote", "green"),
            pill("git-revision-ref-tag", "wisteria"),
            pill("git-revision-hash", "quartz1"),
        );
        let chips = std::array::from_fn(|i| {
            let hue = CHIP_HUES[i];
            let name = format!("git-author-chip-{}", i + 1);
            Chip {
                pill: register_pill(reg, &name, hue, &format!("tint-{hue}-12"), false),
                initials: reg.face(
                    &format!("git-author-{}", i + 1),
                    FaceSpec {
                        fg: Some(ColorRef::Palette(Arc::from(hue))),
                        ..FaceSpec::default()
                    },
                ),
            }
        });
        RevisionFaces {
            local,
            remote,
            tag,
            hash,
            head: register_pill(reg, "git-revision-ref-head", "niagara2", "tint-quartz1-38", false),
            title: reg.face(
                "git-revision-title",
                FaceSpec {
                    fg: Some(ColorRef::Palette(Arc::from("fg0"))),
                    weight: Some(Weight(700)),
                    ..FaceSpec::default()
                },
            ),
            chips,
        }
    }

    fn chip(&self, author: &str, tint: bool) -> StyledText {
        self.chips[chip_of(author)].text(author, tint)
    }

    fn pill(&self, kind: RefKind) -> FaceId {
        match kind {
            RefKind::Head => self.head,
            RefKind::Local => self.local,
            RefKind::Remote => self.remote,
            RefKind::Tag => self.tag,
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let faces = RevisionFaces::register(reg);
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::CommandPost,
        priority: 0,
        scope: Scope::ModeNamed(Arc::from(revision::REVISION_MODE)),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(on_command_post)),
        owner: reg.unit(),
    });
    Ok(())
}

pub(crate) fn draws(ed: &Editor, b: BufferId) -> bool {
    let mode = ed.reg.modes.id(revision::REVISION_MODE);
    ed.buffers.get(b).is_some_and(|buffer| Some(buffer.major) == mode)
}

fn changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    redraw_all(cx);
    Ok(Value::Nil)
}

pub(crate) fn redraw_all(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let mode = ed.reg.modes.id(revision::REVISION_MODE);
    let revisions: Vec<BufferId> = ed
        .buffers
        .iter()
        .filter(|(_, buffer)| Some(buffer.major) == mode)
        .map(|(b, _)| b)
        .collect();
    diff_look::invalidate(ed);
    for b in revisions {
        diff_look::redraw(cx, b);
    }
}

#[derive(Clone, Copy, Debug)]
struct Switches {
    tint: bool,
    fold_remotes: bool,
    short_hash: bool,
    compact_stat: bool,
}

impl Switches {
    fn of(ed: &Editor, b: BufferId) -> Switches {
        let on = |option| opt(ed, option, b, ViewId::default());
        Switches {
            tint: on(CHIP_TINT),
            fold_remotes: on(FOLD_REMOTES),
            short_hash: on(SHORT_HASH),
            compact_stat: on(COMPACT_STAT),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Pass {
    status: StatusFaces,
    look: LookFaces,
    faces: RevisionFaces,
    stat: (FaceId, FaceId),
    switches: Switches,
    headers: Option<Arc<Headers>>,
    now: i64,
    /// The window's width in cells; 0 when unknown.
    cols: usize,
    card: Range<Pos>,
    headers_end: Pos,
    title: Option<Pos>,
    banded: Vec<Range<Pos>>,
    decos: Vec<Decoration>,
}

impl Pass {
    pub(crate) fn of(ed: &Editor, b: BufferId, now: i64, cols: usize) -> Option<Pass> {
        if !draws(ed, b) {
            return None;
        }
        let status = ed.ext.get::<StatusFaces>().copied()?;
        let look = ed.ext.get::<LookFaces>().copied()?;
        let faces = ed.ext.get::<RevisionFaces>().copied()?;
        let stat = ed.ext.get::<diff_look::LookFaces>()?;
        let stat = (stat.stat_added, stat.stat_removed);
        let buffer = ed.buffers.get(b)?;
        let state = buffer.ext.get::<SectionState>()?;
        let table = state.table();
        let range_of = |ty: &str| {
            table.get(0)?.children.iter().find_map(|&n| {
                let node = table.get(n)?;
                (&*node.ty == ty)
                    .then(|| buffer.items.range(state.item_of(n)?))
                    .flatten()
            })
        };
        // A patch can precede its card. Paint the file rows and replace any
        // decorations mapped from the previous card even then.
        let headers = range_of("headers").unwrap_or_default();
        let message = range_of("commit-message");
        let end = message.as_ref().map_or(headers.end, |message| message.end);
        let text = buffer.text();
        // The section's last line is the empty one between it and what follows.
        let last = text.line_of(end.saturating_sub(1).max(headers.start));
        let card = headers.start..text.line_range(last).start.max(headers.start);
        Some(Pass {
            status,
            look,
            faces,
            stat,
            switches: Switches::of(ed, b),
            headers: revision::shown_headers(ed, b),
            now,
            cols,
            card,
            headers_end: headers.end,
            title: message.map(|message| message.start),
            banded: Vec::new(),
            decos: Vec::new(),
        })
    }

    /// Supply the card's lines in order.
    pub(crate) fn line(&mut self, text: &Text, line: u32) {
        let range = text.line_range(line);
        if !(self.card.start <= range.start && range.start < self.card.end) {
            return;
        }
        let content = text.slice(range.clone()).to_cow();
        let header = range.start < self.headers_end;
        // The short hash stands on the author's line, so a refs row of the hash alone folds away too.
        let hash_alone = range.start == self.card.start
            && self.switches.short_hash
            && self
                .headers
                .as_ref()
                .is_some_and(|headers| content == headers.oid());
        if hash_alone || header && FOLDED.iter().any(|label| content.starts_with(label)) {
            let next = text.line_range(line + 1).start.max(range.end);
            self.decos.push(status_look::decoration(
                range.start..next,
                DecorKind::Fold {
                    placeholder: FoldPlaceholder::None,
                    reveal: Reveal::OnSearch,
                },
                0,
            ));
            return;
        }
        self.decos.push(status_look::decoration(
            range.clone(),
            DecorKind::LineBand {
                face: self.status.band,
            },
            status_look::BAND_PRIORITY,
        ));
        self.banded.push(range.clone());
        if range.start == self.card.start {
            self.refs(range.start, &content);
            return;
        }
        if Some(range.start) == self.title {
            self.decos.push(highlight(range, self.faces.title));
            return;
        }
        let Some(&(label, shown)) = LABELS
            .iter()
            .find(|(label, _)| header && content.starts_with(label))
        else {
            return;
        };
        if label == "Author:" {
            self.author(range, &content);
            return;
        }
        let value = (range.start + LABEL_WIDTH).min(range.end);
        let shown = StyledText::plain(&format!("{shown:<LABEL_WIDTH$}"), Some(self.status.label));
        self.decos.push(status_look::conceal(range.start..value, shown));
        let (pill, mark, all) = match label {
            "Parent:" => (self.faces.hash, "", false),
            "Contained:" => (self.faces.local, "", true),
            _ => (self.faces.tag, TAG_MARK, false),
        };
        let words = words(&content, LABEL_WIDTH).take(if all { usize::MAX } else { 1 });
        for (at, word) in words {
            let at = value + (at - LABEL_WIDTH);
            pill_over(at..at + word.len(), pill, mark, None, &mut |d| self.decos.push(d));
        }
    }

    fn author(&mut self, range: Range<Pos>, content: &str) {
        let value = (range.start + LABEL_WIDTH).min(range.end);
        let author = &content[LABEL_WIDTH.min(content.len())..];
        let name = author.split(" <").next().unwrap_or(author);
        let mut chip = self.faces.chip(name, self.switches.tint);
        chip.text = Arc::from(format!("{:<LABEL_WIDTH$}", chip.text));
        self.decos.push(status_look::conceal(range.start..value, chip));
        self.decos
            .push(highlight(value..value + name.len(), self.look.age));
        let Some(mail) = author.find(" <") else {
            return;
        };
        let mail = value + mail..range.end;
        match &self.headers {
            Some(headers) => {
                let mut shown = format!("  {}", crate::log::age(headers.author_time, self.now, false));
                if self.switches.short_hash {
                    shown.push_str(&format!("  {}", headers.short()));
                }
                let shown = StyledText::plain(&shown, Some(self.look.age));
                self.decos.push(status_look::conceal(mail, shown));
            }
            None => self.decos.push(highlight(mail, self.look.age)),
        }
    }

    fn refs(&mut self, start: Pos, content: &str) {
        let Some(headers) = self.headers.clone() else {
            return;
        };
        let mut placed = Vec::new();
        let mut at = 0;
        for (name, kind) in revision::labels(&headers.refs) {
            if !content[at..].starts_with(&name) {
                return;
            }
            let len = name.len();
            placed.push((at..at + len, name, kind));
            at += len + 1;
        }
        let hash = at.min(content.len())..content.len();
        let (shown, folded) = fold_remotes(&placed, self.switches.fold_remotes);
        let short = self.switches.short_hash;
        let room = match self.cols {
            0 => usize::MAX,
            cols if short => cols,
            cols => cols.saturating_sub(hash.len() + 1),
        };
        let widths: Vec<usize> = shown.iter().map(|s| s.cells(&content[s.at.clone()])).collect();
        let fits = fitting(&widths, room);
        let cut = shown.get(fits).map(|first| first.at.start..hash.start);
        let (age, faces) = (self.look.age, self.faces);
        let mut f = |d: Decoration| self.decos.push(d);
        for remote in folded {
            if !cut.as_ref().is_some_and(|cut| cut.contains(&remote.start)) {
                let end = (remote.end + 1).min(hash.start);
                f(conceal(start + remote.start..start + end, None));
            }
        }
        for shown in &shown[..fits] {
            let mark = if shown.kind == RefKind::Tag { TAG_MARK } else { "" };
            let remotes = (!shown.remotes.is_empty()).then(|| {
                let names: String = shown.remotes.iter().map(|r| format!(" {r}")).collect();
                StyledText::plain(&names, Some(age))
            });
            let range = start + shown.at.start..start + shown.at.end;
            pill_over(range, faces.pill(shown.kind), mark, remotes, &mut f);
        }
        if let Some(cut) = cut {
            let more = StyledText::plain(&format!("+{} ", shown.len() - fits), Some(age));
            f(conceal(start + cut.start..start + cut.end, Some(more)));
        }
        let hash = start + hash.start..start + hash.end;
        if short {
            f(conceal(hash, None));
        } else {
            f(highlight(hash, age));
        }
    }

    pub(crate) fn file_row(&mut self, text: &Text, line: u32) {
        self.status.file_row(text, line, false, &mut self.decos);
    }

    pub(crate) fn stat_row(&mut self, text: &Text, line: u32) {
        if !self.switches.compact_stat {
            return;
        }
        let range = text.line_range(line);
        let Some((files, added, removed)) = parse_summary(&text.slice(range.clone()).to_cow()) else {
            return;
        };
        let mut shown = format!("{files} file{}", if files == 1 { "" } else { "s" });
        let mut faces = vec![(0..byte(shown.len()), self.look.age)];
        let mut gap = "  ";
        for (n, sign, face) in [(added, "+", self.stat.0), (removed, "\u{2212}", self.stat.1)] {
            if n > 0 {
                shown.push_str(gap);
                gap = " ";
                let from = byte(shown.len());
                shown.push_str(&format!("{sign}{n}"));
                faces.push((from..byte(shown.len()), face));
            }
        }
        let shown = StyledText {
            text: Arc::from(shown),
            faces: Arc::from(faces),
        };
        self.decos.push(status_look::conceal(range, shown));
    }

    /// Apply the band after collecting the virtual text that needs its background.
    pub(crate) fn finish(mut self) -> Vec<Decoration> {
        status_look::underlay_band(&self.banded, self.status.band, &[], &mut self.decos);
        self.decos
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ShownRef {
    at: Range<usize>,
    kind: RefKind,
    remotes: Vec<String>,
}

impl ShownRef {
    /// Include both pill margins, folded remotes and the trailing space.
    fn cells(&self, name: &str) -> usize {
        let mark = if self.kind == RefKind::Tag {
            cells(TAG_MARK)
        } else {
            0
        };
        let remotes: usize = self.remotes.iter().map(|r| 1 + cells(r)).sum();
        2 + mark + cells(name) + remotes + 1
    }
}

/// Return visible refs and the byte ranges to hide where remotes folded into a local branch.
/// All refs on this row point to the same commit, so a matching branch name suffices.
fn fold_remotes(
    placed: &[(Range<usize>, String, RefKind)],
    fold: bool,
) -> (Vec<ShownRef>, Vec<Range<usize>>) {
    let local = |name: &str| {
        placed
            .iter()
            .position(|(_, local, kind)| matches!(kind, RefKind::Head | RefKind::Local) && local == name)
    };
    let mut shown = Vec::new();
    // Where each ref of the row is among the shown ones.
    let mut index = vec![None; placed.len()];
    let mut into: Vec<(usize, &str)> = Vec::new();
    let mut folded = Vec::new();
    for (i, (at, name, kind)) in placed.iter().enumerate() {
        let target = name
            .split_once('/')
            .filter(|_| fold && *kind == RefKind::Remote)
            .and_then(|(remote, branch)| Some((local(branch)?, remote)));
        match target {
            Some(target) => {
                into.push(target);
                folded.push(at.clone());
            }
            None => {
                index[i] = Some(shown.len());
                shown.push(ShownRef {
                    at: at.clone(),
                    kind: *kind,
                    remotes: Vec::new(),
                });
            }
        }
    }
    for (local, remote) in into {
        if let Some(i) = index[local] {
            shown[i].remotes.push(remote.to_owned());
        }
    }
    (shown, folded)
}

/// Reserve space for `+N ` only if the refs overflow.
fn fitting(widths: &[usize], room: usize) -> usize {
    if widths.iter().sum::<usize>() <= room {
        return widths.len();
    }
    let mut used = 0;
    for (i, width) in widths.iter().enumerate() {
        let more = format!("+{} ", widths.len() - i - 1).len();
        if used + width + more > room {
            return i;
        }
        used += width;
    }
    widths.len()
}

/// Returns file, insertion and deletion counts.
fn parse_summary(line: &str) -> Option<(usize, u32, u32)> {
    let mut parts = line.split(", ");
    let files = parts.next()?.strip_suffix(" changed")?;
    let files: usize = files.split(' ').next()?.parse().ok()?;
    let (mut added, mut removed) = (0, 0);
    for part in parts {
        let (n, what) = part.split_once(' ')?;
        let n: u32 = n.parse().ok()?;
        match what {
            "insertion(+)" | "insertions(+)" => added = n,
            "deletion(-)" | "deletions(-)" => removed = n,
            _ => return None,
        }
    }
    Some((files, added, removed))
}

fn pill_over(
    range: Range<Pos>,
    pill: FaceId,
    mark: &str,
    after: Option<StyledText>,
    f: &mut dyn FnMut(Decoration),
) {
    let inline = |anchor: Pos, text: StyledText| {
        log_look::decoration(
            anchor..anchor,
            DecorKind::Inline {
                text,
                side: Side::Before,
                cursor: CursorRel::AfterText,
            },
        )
    };
    let mut trail = String::from(" ");
    let mut faces = vec![(0..1, pill)];
    if let Some(after) = after {
        faces.extend(
            after
                .faces
                .iter()
                .map(|(r, face)| (r.start + 1..r.end + 1, *face)),
        );
        trail.push_str(&after.text);
    }
    let trail = StyledText {
        text: Arc::from(trail),
        faces: Arc::from(faces),
    };
    f(inline(
        range.start,
        StyledText::plain(&format!(" {mark}"), Some(pill)),
    ));
    f(inline(range.end, trail));
    f(log_look::decoration(range, DecorKind::Highlight { face: pill }));
}

fn conceal(range: Range<Pos>, replacement: Option<StyledText>) -> Decoration {
    Decoration {
        evaporate: true,
        ..status_look::decoration(range, DecorKind::Conceal { replacement }, 0)
    }
}

fn byte(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn highlight(range: Range<Pos>, face: FaceId) -> Decoration {
    diff_look::highlight(range, face, 10)
}

fn words(line: &str, from: usize) -> impl Iterator<Item = (usize, &str)> {
    let rest = line.get(from..).unwrap_or_default();
    rest.split(' ')
        .scan(from, |at, word| {
            let start = *at;
            *at += word.len() + 1;
            Some((start, word))
        })
        .filter(|(_, word)| !word.is_empty())
}

#[derive(Debug, Default)]
struct HashEcho {
    point: Option<String>,
    pointer: Option<String>,
}

/// Stop at the first blank line so `Author:` in the message can't trigger the hash echo.
fn hash_at(ed: &Editor, b: BufferId, pos: Pos) -> Option<String> {
    if !draws(ed, b) || !opt(ed, SHORT_HASH, b, ViewId::default()) {
        return None;
    }
    let headers = revision::shown_headers(ed, b)?;
    let text = ed.buffers.get(b)?.text();
    let author = (0..text.line_count())
        .map(|line| text.slice(text.line_range(line)).to_cow())
        .take_while(|row| !row.is_empty())
        .position(|row| row.starts_with("Author:"))?;
    (text.line_of(pos) as usize == author).then(|| headers.oid().to_owned())
}

fn echo_hash(
    ed: &mut Editor,
    b: BufferId,
    frame: Option<FrameId>,
    hash: Option<String>,
    shown: fn(&mut HashEcho) -> &mut Option<String>,
) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let last = std::mem::replace(shown(buffer.ext.get_or_default::<HashEcho>()), hash.clone());
    if let (Some(frame), Some(hash)) = (frame, hash)
        && last.as_ref() != Some(&hash)
    {
        echo::flash(ed, frame, &hash);
    }
}

pub(crate) fn on_hover(cx: &mut Cx<'_>, b: BufferId, over: Option<(ViewId, Pos)>) {
    let ed = cx.editor();
    let hash = over.and_then(|(_, pos)| hash_at(ed, b, pos));
    let frame = over
        .and_then(|(view, _)| ned_core::view::ops::locate(ed, view))
        .map(|at| at.frame);
    echo_hash(ed, b, frame, hash, |echo| &mut echo.pointer);
}

fn on_command_post(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(&Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let Some((frame, head)) = ed.focused_frame().and_then(|frame| {
        let view = ed
            .views
            .get(ed.focused_view(frame)?)
            .filter(|view| view.buffer == b)?;
        Some((frame, view.sels.primary().head))
    }) else {
        return Ok(Value::Nil);
    };
    let hash = hash_at(ed, b, head);
    echo_hash(ed, b, Some(frame), hash, |echo| &mut echo.point);
    Ok(Value::Nil)
}
