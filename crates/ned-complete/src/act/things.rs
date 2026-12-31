// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `act.at_point` takes the first target. `act.cycle` follows the same order.
//! A prompt's current candidate is the sole target when present.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{BufferId, PromptId, ViewId};
use ned_core::command::{CmdError, Invocation};
use ned_core::files::visit;
use ned_core::link;
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::{AsyncCx, Editor};
use ned_platform::fs::{EntryId, FileKind, Vfs};
use ned_text::Text;

use crate::session;
use crate::source::Category;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Directory,
    Buffer,
    Command,
    Location,
    Url,
    Identifier,
    Text,
}

impl Kind {
    pub(crate) fn map(self) -> &'static str {
        match self {
            Kind::File => "actions:file",
            Kind::Directory => "actions:dir",
            Kind::Buffer => "actions:buffer",
            Kind::Command => "actions:command",
            Kind::Location => "actions:location",
            Kind::Url => "actions:url",
            Kind::Identifier => "actions:symbol",
            Kind::Text => "actions",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::File => "file",
            Kind::Directory => "directory",
            Kind::Buffer => "buffer",
            Kind::Command => "command",
            Kind::Location => "location",
            Kind::Url => "url",
            Kind::Identifier => "identifier",
            Kind::Text => "text",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Thing {
    pub(crate) kind: Kind,
    pub(crate) text: Arc<str>,
    pub(crate) target: Option<Target>,
    pub(crate) path: Option<PathBuf>,
    pub(super) source: Option<Result<FileSource, CmdError>>,
    pub(crate) bounds: Option<(BufferId, ned_base::Version, Range<usize>)>,
    /// The picker's window and buffer before a preview could borrow the window.
    pub(crate) candidate_origin: Option<(ViewId, BufferId)>,
}

impl Thing {
    fn new(kind: Kind, text: impl Into<Arc<str>>) -> Thing {
        Thing {
            kind,
            text: text.into(),
            target: None,
            path: None,
            source: None,
            bounds: None,
            candidate_origin: None,
        }
    }

    pub(crate) fn shown(&self) -> String {
        match (&self.path, self.kind) {
            (Some(path), Kind::File | Kind::Directory) => visit::abbreviate(path),
            _ => self.text.to_string(),
        }
    }

    pub(crate) fn value(&self) -> Arc<str> {
        match (&self.path, self.kind) {
            (Some(path), Kind::File | Kind::Directory) => Arc::from(ned_platform::path::shown(path)),
            _ => Arc::clone(&self.text),
        }
    }
}

/// Rename and delete act on the entry. Copy reads the file at the end of a link.
#[derive(Clone, Debug)]
pub(super) struct FileSource {
    pub entry: EntryId,
    linked: Option<EntryId>,
}

pub(super) async fn entry_id(vfs: &dyn Vfs, path: &Path) -> std::io::Result<EntryId> {
    vfs.entry_ids(vec![path.to_owned()])
        .await?
        .pop()
        .ok_or(std::io::ErrorKind::NotFound)?
}

impl FileSource {
    async fn read(vfs: &dyn Vfs, path: &Path) -> Result<Self, CmdError> {
        let entry = entry_id(vfs, path)
            .await
            .map_err(|err| CmdError::user(format!("{}: {err}", visit::abbreviate(path))))?;
        let linked = if entry.kind() == FileKind::Symlink
            && let Ok(real) = vfs.canonicalize(path).await
        {
            entry_id(vfs, &real).await.ok()
        } else {
            None
        };
        Ok(Self { entry, linked })
    }

    pub(super) async fn checked_path(
        &self,
        vfs: &dyn Vfs,
        path: &Path,
        copy: bool,
    ) -> std::io::Result<PathBuf> {
        let changed = || std::io::Error::other(ned_platform::fs::REPLACED);
        if entry_id(vfs, path).await? != self.entry {
            return Err(changed());
        }
        if copy && self.entry.kind() == FileKind::Symlink {
            let real = vfs.canonicalize(path).await?;
            let target = entry_id(vfs, &real).await?;
            if self.linked.as_ref() != Some(&target) || target.kind() != FileKind::File {
                return Err(changed());
            }
            return Ok(real);
        }
        Ok(path.to_owned())
    }
}

fn kind_of(category: &Category) -> Kind {
    match category {
        Category::File => Kind::File,
        Category::Directory => Kind::Directory,
        Category::Buffer => Kind::Buffer,
        Category::Command => Kind::Command,
        Category::Location => Kind::Location,
        _ => Kind::Text,
    }
}

fn candidate_thing(ed: &Editor, prompt: PromptId) -> Option<Thing> {
    let picker = session::session_for_prompt(ed, prompt)?;
    let current = picker.resolved(ed, picker.current()?)?;
    let origin = picker.export_context();
    let mut kind = kind_of(picker.category());
    if matches!(current.target, Some(Target::Dir(_))) || current.text.ends_with('/') && kind == Kind::File {
        kind = Kind::Directory;
    }
    let path = match (&current.target, kind) {
        (Some(Target::Buffer(b)), _) => ed
            .buffers
            .get(*b)
            .and_then(|b| b.file.as_ref())
            .map(|f| f.path.clone()),
        (_, Kind::File | Kind::Directory) => Some(crate::pickers::visit::path_of(&current, &origin.dir)),
        _ => None,
    };
    Some(Thing {
        target: current.target,
        path,
        candidate_origin: Some((origin.view, origin.buffer)),
        ..Thing::new(kind, current.text)
    })
}

/// A grep or compiler hit's item covers only `FILE:LINE:`, but the rest of the line counts too.
fn item_things(ed: &Editor, buffer: BufferId, view: ViewId) -> Vec<Thing> {
    let Some(b) = ed.buffers.get(buffer) else {
        return Vec::new();
    };
    let Some(point) = ed.views.get(view).map(|v| v.sels.primary().head) else {
        return Vec::new();
    };
    let key = b.items.at(point).or_else(|| {
        let text = b.text();
        b.items.at(text.line_range(text.line_of(point)).start)
    });
    let Some((key, item)) = key.and_then(|k| Some((k, b.items.get(k)?))) else {
        return Vec::new();
    };
    let Some(target) = &item.target else {
        return Vec::new();
    };
    let range = b.items.range(key).unwrap_or(point..point);
    // The part that takes the mouse is the name in a directory listing line.
    let shows = match &item.mouse {
        Some(name) if !name.is_empty() => range.start + name.start..range.start + name.end,
        _ => range,
    };
    let bounds = Some((buffer, b.version(), shows));
    match target {
        Target::Dir(dir) => vec![Thing {
            path: Some(dir.clone()),
            target: Some(target.clone()),
            bounds,
            ..Thing::new(Kind::Directory, ned_platform::path::shown(dir))
        }],
        Target::Location {
            file: FileRef::Path(path),
            ..
        } => {
            let path = visit::resolve_path(&b.dir, path);
            located(target.clone(), path, bounds)
        }
        _ => vec![Thing {
            target: Some(target.clone()),
            bounds,
            ..Thing::new(Kind::Location, Arc::clone(b.name()))
        }],
    }
}

fn located(
    target: Target,
    path: PathBuf,
    bounds: Option<(BufferId, ned_base::Version, Range<usize>)>,
) -> Vec<Thing> {
    let file = Thing {
        path: Some(path.clone()),
        bounds: bounds.clone(),
        ..Thing::new(Kind::File, ned_platform::path::shown(&path))
    };
    let Some(place) = into_file(Some(&target), &path) else {
        return vec![file];
    };
    let text = match &place {
        Target::Location {
            at: LocPos::LineCol { line, .. } | LocPos::Server { line, .. },
            ..
        } => format!("{}:{line}", visit::abbreviate(&path)),
        _ => visit::abbreviate(&path),
    };
    let line = Thing {
        target: Some(place),
        path: Some(path),
        bounds,
        ..Thing::new(Kind::Location, text)
    };
    vec![line, file]
}

/// Byte zero denotes the file itself, so it gets no separate location action.
pub(crate) fn into_file(target: Option<&Target>, path: &Path) -> Option<Target> {
    match target? {
        Target::Location { at, end, .. } if !matches!(at, LocPos::Byte(0)) => Some(Target::Location {
            file: FileRef::Path(path.to_path_buf()),
            at: *at,
            end: *end,
        }),
        _ => None,
    }
}

/// Parse a compiler or grep location such as `src/a.rs:3:1:`.
pub(crate) fn file_place(word: &str) -> Option<(&str, LocPos)> {
    let word = word.strip_suffix(':').unwrap_or(word);
    let mut parts = word.rsplitn(3, ':');
    let last: u32 = parts.next()?.parse().ok()?;
    let before = parts.next()?;
    let (file, line, col) = match (parts.next(), before.parse::<u32>()) {
        (Some(file), Ok(line)) if !file.is_empty() => (file, line, last.saturating_sub(1)),
        _ => (word.rsplit_once(':')?.0, last, 0),
    };
    let unit = ned_base::ColumnUnit::Byte;
    (!file.is_empty() && line > 0).then_some((file, LocPos::LineCol { line, col, unit }))
}

fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~' | '+' | '@' | ':' | '%' | ',')
}

/// Include RFC 3986 punctuation when scanning for URLs.
fn is_url_char(c: char) -> bool {
    c.is_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c)
}

fn is_symbol_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The run around byte `at`, excluding sentence-ending punctuation.
pub(crate) fn around(text: &str, at: usize, keep: fn(char) -> bool) -> Option<Range<usize>> {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let start = text[..at]
        .char_indices()
        .rev()
        .take_while(|(_, c)| keep(*c))
        .last()
        .map_or(at, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .find(|(_, c)| !keep(*c))
        .map_or(text.len(), |(i, _)| at + i);
    let kept = text[start..end].trim_end_matches([':', ',', '.', ';', '!', '?', '\'']);
    (!kept.is_empty()).then(|| start..start + kept.len())
}

/// Keep balanced parentheses in URLs but strip surrounding link punctuation.
pub(crate) fn url_in(word: &str) -> Option<(Range<usize>, String)> {
    let is_scheme_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let (start, schemed) = match word.find("://") {
        Some(sep) => {
            let run = word[..sep].trim_end_matches(is_scheme_char).len();
            let letter = word[run..sep].find(|c: char| c.is_ascii_alphabetic())?;
            (run + letter, true)
        }
        None => {
            let at = word
                .match_indices("www.")
                .map(|(i, _)| i)
                .find(|&i| !word[..i].ends_with(|c: char| c.is_ascii_alphanumeric()))?;
            (at, false)
        }
    };
    let url = link::trim_url(&word[start..]);
    let range = start..start + url.len();
    if schemed {
        url.split_once("://")
            .is_some_and(|(_, rest)| !rest.is_empty())
            .then(|| (range, url.to_owned()))
    } else {
        (url.len() > 4).then(|| (range, format!("http://{url}")))
    }
}

struct NearPoint {
    buffer: BufferId,
    version: ned_base::Version,
    dir: PathBuf,
    text: Text,
    at: usize,
}

impl NearPoint {
    fn of(ed: &Editor, buffer: BufferId, view: ViewId) -> Option<NearPoint> {
        let b = ed.buffers.get(buffer)?;
        let point = ed.views.get(view)?.sels.primary().head;
        let text = b.text();
        Some(NearPoint {
            buffer,
            version: b.version(),
            dir: b.dir.clone(),
            text: text.clone(),
            at: text.floor_char_boundary(point),
        })
    }

    fn word(&self, keep: fn(char) -> bool) -> Option<Range<usize>> {
        const CONTEXT_BYTES: usize = 1024;
        let from = self
            .text
            .floor_char_boundary(self.at.saturating_sub(CONTEXT_BYTES));
        let to = self.text.floor_char_boundary(self.at + CONTEXT_BYTES);
        let window = self.text.slice(from..to).to_cow();
        let range = around(&window, self.at - from, keep)?;
        Some(from + range.start..from + range.end)
    }

    fn identifier(&self) -> Option<Thing> {
        let range = self.word(is_symbol_char)?;
        let name = self.text.slice(range.clone()).to_cow();
        Some(Thing {
            bounds: Some((self.buffer, self.version, range)),
            ..Thing::new(Kind::Identifier, name.as_ref())
        })
    }

    fn url(&self) -> Option<(String, Range<usize>)> {
        let word = link::url_run(&self.text, self.at, is_url_char)?;
        let (range, url) = url_in(&self.text.slice(word.clone()).to_cow())?;
        let range = word.start + range.start..word.start + range.end;
        (range.start <= self.at && self.at <= range.end).then_some((url, range))
    }
}

pub(crate) async fn things_of(core: &AsyncCx, inv: &Invocation) -> Result<Vec<Thing>, CmdError> {
    let expected = super::wait_for(core, inv, |_| session::WaitFor::Selection).await?;
    inv.cancel.check()?;
    let targets = core.update(|cx| {
        if let Some((id, revision)) = expected {
            if session::of_invocation(cx.editor(), inv) != Some(id) {
                return Err(CmdError::Cancelled);
            }
            let ready = session::with_session(cx, id, |cx, s| s.ready_for_action(cx, revision, false));
            if ready != Some(true) {
                return Err(CmdError::Cancelled);
            }
        }
        let ed = cx.editor();
        ed.flush(inv.buffer);
        Ok(targets_at(ed, inv.buffer, inv.view, session::prompt_of(ed, inv)))
    })??;
    core.update(|cx| cx.gate().keep_until_prompt(inv.id))?;
    let things = crate::pickers::working(
        core,
        inv,
        ("act.at_point", "Target"),
        "Checking target",
        ned_core::command::cancellable(&inv.cancel, targets.for_action(core.services().vfs.as_ref())),
    )
    .await?;
    core.update(|cx| cx.gate().asks_nothing(inv.id))?;
    if things.is_empty() {
        return Err(CmdError::user("Nothing to act on here"));
    }
    Ok(things)
}

/// The selected candidate or text at point, saved while the VFS checks whether a path exists.
pub(crate) struct Targets {
    things: Vec<Thing>,
    near: Option<NearPoint>,
}

pub(crate) fn targets_at(ed: &Editor, buffer: BufferId, view: ViewId, prompt: Option<PromptId>) -> Targets {
    if let Some(candidate) = prompt.and_then(|id| candidate_thing(ed, id)) {
        return Targets {
            things: vec![candidate],
            near: None,
        };
    }
    Targets {
        things: item_things(ed, buffer, view),
        near: NearPoint::of(ed, buffer, view),
    }
}

impl Targets {
    async fn for_action(self, vfs: &dyn Vfs) -> Vec<Thing> {
        let mut things = self.resolve(vfs).await;
        // Keep lookup errors for file operations. Other actions can still use the name.
        for thing in &mut things {
            if matches!(thing.kind, Kind::File | Kind::Directory)
                && let Some(path) = &thing.path
            {
                thing.source = Some(FileSource::read(vfs, path).await);
            }
        }
        things
    }

    /// An identifier can also name a file. Its symbol actions need no filesystem check.
    pub(crate) fn known_states(&self) -> Vec<&'static str> {
        if self.things.is_empty()
            && let Some(identifier) = self.near.as_ref().and_then(NearPoint::identifier)
        {
            return super::target_states(&[identifier]);
        }
        super::target_states(&self.things)
    }

    pub(crate) async fn resolve(self, vfs: &dyn Vfs) -> Vec<Thing> {
        let Self { mut things, near } = self;
        let Some(near) = near else { return things };
        if things.is_empty() {
            things = in_text(vfs, &near).await;
        }
        if let Some(identifier) = near.identifier()
            && !things.iter().any(|t| t.text == identifier.text)
        {
            things.push(identifier);
        }
        things
    }
}

/// Try the whole path first because `:123` can be part of a file name.
async fn in_text(vfs: &dyn Vfs, near: &NearPoint) -> Vec<Thing> {
    if let Some((url, range)) = near.url() {
        return vec![Thing {
            bounds: Some((near.buffer, near.version, range)),
            ..Thing::new(Kind::Url, url)
        }];
    }
    let Some(range) = near.word(is_path_char) else {
        return Vec::new();
    };
    let word = near.text.slice(range.clone()).to_cow();
    let bounds = Some((near.buffer, near.version, range));
    let path = visit::resolve_in_text(&near.dir, Path::new(&*word));
    if let Ok(stat) = vfs.stat(&path).await {
        let kind = if stat.kind == FileKind::Dir {
            Kind::Directory
        } else {
            Kind::File
        };
        return vec![Thing {
            path: Some(path.clone()),
            bounds,
            ..Thing::new(kind, ned_platform::path::shown(&path))
        }];
    }
    match file_place(&word) {
        Some((file, at)) => {
            let path = visit::resolve_in_text(&near.dir, Path::new(file));
            if vfs.stat(&path).await.is_err() {
                return Vec::new();
            }
            let target = Target::Location {
                file: FileRef::Path(path.clone()),
                at,
                end: None,
            };
            located(target, path, bounds)
        }
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(clippy::disallowed_methods, reason = "the test owns its Tokio runtime")]
    #[tokio::test]
    async fn paths_in_host_text_do_not_offer_the_local_root() {
        let vfs = ned_platform::fs::LocalVfs::new(ned_base::CpuPool::new(ned_base::PoolConfig::small()));
        for word in ["/", "/:3"] {
            let near = NearPoint {
                version: Default::default(),
                buffer: BufferId::default(),
                dir: "/ssh:h:/src".into(),
                text: word.into(),
                at: 0,
            };
            assert!(in_text(&vfs, &near).await.is_empty());
        }
    }

    #[test]
    fn hits_in_text_name_their_file_and_line() {
        let line_col = |line, col| LocPos::LineCol {
            line,
            col,
            unit: ned_base::ColumnUnit::Byte,
        };
        let place = |w: &str| file_place(w).map(|(f, at)| (f.to_owned(), format!("{at:?}")));
        let expect = |f: &str, at: LocPos| Some((f.to_owned(), format!("{at:?}")));
        assert_eq!(place("src/a.rs:3:1:"), expect("src/a.rs", line_col(3, 0)));
        assert_eq!(place("123:4"), expect("123", line_col(4, 0)));
        assert_eq!(place("123:4:2"), expect("123", line_col(4, 1)));
        assert_eq!(place("a.lua:12:"), expect("a.lua", line_col(12, 0)));
        assert_eq!(place("a.lua:12"), expect("a.lua", line_col(12, 0)));
        assert_eq!(place("c:/x.rs:2:5"), expect("c:/x.rs", line_col(2, 4)));
        assert_eq!(place("a.lua"), None);
        assert_eq!(place(":3"), None);
    }

    fn check_url_at_both_ends(line: &str, url: &str) {
        let start = line.find(url).expect("destination");
        let end = start + url.len();
        let mut near = NearPoint {
            version: Default::default(),
            buffer: BufferId::default(),
            dir: PathBuf::new(),
            text: Text::from(line),
            at: start,
        };
        for at in [start, end] {
            near.at = at;
            assert_eq!(near.url(), Some((url.to_owned(), start..end)));
        }
    }

    #[test]
    fn long_url_actions_keep_the_entire_address_and_its_buffer_range() {
        let url = format!("https://example.org/{}?signature=abc", "x".repeat(1500));
        check_url_at_both_ends(&format!("see ({url})."), &url);
    }

    #[test]
    fn actions_use_only_the_markdown_destination_at_point() {
        let image = format!("https://img.example/{}", "a".repeat(5000));
        let site = "https://site.example/?next=https://docs.example/Rust_(language)";
        for line in [
            format!("[![badge]({image})]({site})"),
            format!("[one]({image})[two]({site})"),
        ] {
            check_url_at_both_ends(&line, &image);
            check_url_at_both_ends(&line, site);
        }
    }

    #[test]
    fn urls_leave_out_what_comes_around_them() {
        let url = |word| url_in(word).map(|(range, url)| (&word[range], url));
        let found = |word: &'static str| Some((word, word.to_owned()));
        assert_eq!(
            url("[x](https://a.b/c)"),
            found("https://a.b/c"),
            "a Markdown link"
        );
        assert_eq!(url("(https://x.org/a)"), found("https://x.org/a"));
        assert_eq!(url("'https://x.org'"), found("https://x.org"));
        assert_eq!(
            url("https://x.org/a)"),
            found("https://x.org/a"),
            "(see https://x.org/a)"
        );
        assert_eq!(
            url("(https://en.wikipedia.org/wiki/Rust_(language))."),
            found("https://en.wikipedia.org/wiki/Rust_(language)")
        );
        assert_eq!(url("[www.gnu.org]").map(|(at, _)| at), Some("www.gnu.org"));
        let text = "see <https://x.org/p>.";
        let url = around(text, 10, is_url_char).and_then(|r| url_in(&text[r]));
        assert_eq!(
            url.map(|(_, url)| url).as_deref(),
            Some("https://x.org/p"),
            "the angle brackets around it left out"
        );
    }
}
