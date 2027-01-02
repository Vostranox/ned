// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `git-commit-message` handles `COMMIT_EDITMSG`, `MERGE_MSG`, `TAG_EDITMSG` and other git message files.
//! The mode takes precedence over `gitcommit` but inherits its syntax.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, FaceId, Pos};
use ned_core::buffer::{Buffer, BufferFlags};
use ned_core::command::Args;
use ned_core::command::StaticPlace;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::edit_session::{self, MESSAGE_FILES, SCISSORS, git_template_prefix};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::face::{ColorRef, FaceSpec};
use ned_core::files::visit::VISITED;
use ned_core::keymap::describe::KeyNames;
use ned_core::list::target;
use ned_core::mode::{Detect, ModeDef};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, TaskScope};
use ned_git::RepoHandle;
use ned_git::cli::version::GitVersion;
use ned_text::{
    Anchor, DecorKind, DecorScope, Decoration, FoldPlaceholder, Gravity, Reveal, StyledText, Text,
};
use rustc_hash::FxHashMap;

use crate::sections::{PreviewEnd, mode_def};
use crate::{SyncRun, diff_buffer, sections};

pub const MESSAGE_MODE: &str = "git-commit-message";

const NAMESPACE: &str = "git-commit";

const DIFF_NAMESPACE: &str = "git-commit-diff";

pub const SUMMARY_MAX: usize = 68;

const RING_SIZE: usize = 32;

#[derive(Clone, Copy, Debug)]
struct MessageFaces {
    summary: FaceId,
    overlong: FaceId,
    second_line: FaceId,
    trailer_token: FaceId,
    trailer_value: FaceId,
    comment: FaceId,
}

#[derive(Debug, Default)]
struct Ring {
    /// Older messages last.
    messages: VecDeque<Arc<str>>,
    /// Keep the last draft here so the kill hook can recover it after the buffer is gone.
    drafts: FxHashMap<BufferId, Arc<str>>,
}

impl Ring {
    fn keep(&mut self, message: Arc<str>) {
        if message.trim().is_empty() || self.messages.front() == Some(&message) {
            return;
        }
        self.messages.push_front(message);
        self.messages.truncate(RING_SIZE);
    }
}

/// Like `git-commit-save-message`, keep the message of a commit undone by reset.
pub(crate) fn save_message(ed: &mut Editor, message: &str) {
    ed.ext
        .get_or_default::<Ring>()
        .keep(Arc::from(message.trim_end()));
}

#[derive(Debug)]
struct RingPos {
    at: usize,
    own: Arc<str>,
    end: Anchor,
}

/// Includes comments between message lines but excludes trailing comments and the scissors section.
pub fn message_range(text: &Text) -> Range<Pos> {
    message_parts(text, Some(git_template_prefix(text).as_deref().unwrap_or("#"))).0
}

/// The template belongs to the visit. Saving the draft changes the file sync base.
struct CommentPrefix(Option<String>);

fn prefix_of(buffer: &Buffer) -> Option<&str> {
    buffer.ext.get::<CommentPrefix>()?.0.as_deref()
}

async fn message_repo(core: &AsyncCx, b: BufferId) -> Result<RepoHandle, CmdError> {
    let dir = core
        .read(|r| r.editor().buffers.get(b).map(|b| b.dir.clone()))?
        .ok_or_else(|| CmdError::user("No buffer"))?;
    // Git's directory, where the message lies, need not lead to the work tree.
    match core.update(|cx| crate::sections::open_with_git_dir(cx, &dir))? {
        Some(repo) => Ok(repo),
        None => crate::sections::repo(core, &dir).await,
    }
}

async fn configured_prefix(repo: &RepoHandle, template: &Text) -> Option<String> {
    // Since Git 2.45 these are aliases. The last setting wins across both names.
    let args = ["config", "-z", "--get-regexp", r"^core\.comment(char|string)$"];
    let out = repo
        .run(
            ned_git::cli::Invocation::read(args),
            ned_base::CancelToken::detached(),
        )
        .await
        .ok()?;
    if !out.success() && out.code() != Some(1) {
        return None;
    }
    let strings = repo
        .cached_git_version()
        .is_some_and(|v| v >= GitVersion::new(2, 45, 0));
    let settings = String::from_utf8_lossy(&out.stdout);
    let prefix = settings
        .rsplit('\0')
        .find_map(|entry| {
            let (key, value) = entry.split_once('\n')?;
            (strings || key == "core.commentchar").then_some(value)
        })
        .unwrap_or("#");
    if !prefix.eq_ignore_ascii_case("auto") {
        return Some(prefix.to_owned());
    }
    "#;@!$%^&|:"
        .chars()
        .find(|&c| {
            !(0..template.line_count())
                .any(|n| template.slice(template.line_range(n)).to_cow().starts_with(c))
        })
        .map(|c| c.to_string())
}

fn init_prefix(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if buffer.flags.contains(BufferFlags::LOADING) || buffer.ext.get::<CommentPrefix>().is_some() {
        return;
    }
    if let Some(prefix) = git_template_prefix(buffer.text()) {
        buffer.ext.insert(CommentPrefix(Some(prefix)));
        return;
    }
    // With commit.status=false even the first line may be absent. Until the
    // configuration arrives, treat all typed lines as part of the draft.
    let template = buffer.text().clone();
    buffer.ext.insert(CommentPrefix(None));
    cx.spawn(TaskScope::Detached, "git message prefix", move |core| {
        Box::pin(async move {
            let Ok(repo) = message_repo(&core, b).await else {
                return;
            };
            let Some(prefix) = configured_prefix(&repo, &template).await else {
                return;
            };
            let _ = core.update(|cx| {
                if let Some(buffer) = cx.editor().buffers.get_mut(b)
                    && let Some(comments) = buffer.ext.get_mut::<CommentPrefix>()
                {
                    comments.0 = Some(prefix);
                    refresh(cx.editor(), b);
                }
            });
        })
    });
}

/// Scan the commented file list once for both the message and the optional verbose diff.
fn message_parts(text: &Text, prefix: Option<&str>) -> (Range<Pos>, Option<Range<Pos>>) {
    let (mut end, mut at) = (0, 0);
    let mut scissors = None;
    let mut line = String::new();
    for part in text.chunks(0..text.len()).flat_map(|s| s.split_inclusive('\n')) {
        line.push_str(part);
        at += part.len();
        if !part.ends_with('\n') && at < text.len() {
            continue;
        }
        if let Some(start) = scissors {
            if line.starts_with("diff --") {
                return (0..end, Some(start..text.len()));
            }
        } else if let Some(comment) = prefix.and_then(|p| line.strip_prefix(p)) {
            if comment.trim_end_matches(['\r', '\n']) == &SCISSORS[1..] {
                // commit.cleanup=scissors can put the file list here without a patch.
                scissors = Some(at);
            }
        } else if !line.trim().is_empty() {
            end = at;
        }
        line.clear();
    }
    (0..end, None)
}

fn message_of(text: &Text, range: Range<Pos>, prefix: Option<&str>) -> Arc<str> {
    let written = text.slice(range).to_cow();
    let mut message = String::with_capacity(written.len());
    for line in written
        .split_inclusive('\n')
        .filter(|line| !prefix.is_some_and(|p| line.starts_with(p)))
    {
        // The blank lines around a comment taken out become one, as git makes them.
        if line.trim().is_empty() && message.ends_with("\n\n") {
            continue;
        }
        message.push_str(line);
    }
    Arc::from(message.trim_end())
}

fn fontify(text: &Text, faces: &MessageFaces, message: Range<Pos>, prefix: Option<&str>) -> Vec<Decoration> {
    let mut decos = Vec::new();
    if text.is_empty() {
        return decos;
    }
    let first = text.line_range(0);
    let summary = text.slice(first.clone()).to_cow();
    if !prefix.is_some_and(|p| summary.starts_with(p)) {
        let cut = summary
            .char_indices()
            .nth(SUMMARY_MAX)
            .map_or(summary.len(), |(i, _)| i);
        if cut > 0 {
            decos.push(Decoration::highlight(
                first.start..first.start + cut,
                faces.summary,
            ));
        }
        if cut < summary.len() {
            decos.push(Decoration::highlight(
                first.start + cut..first.end,
                faces.overlong,
            ));
        }
    }
    if text.line_count() > 1 {
        let second = text.line_range(1);
        let line = text.slice(second.clone()).to_cow();
        if !line.trim().is_empty() && !prefix.is_some_and(|p| line.starts_with(p)) {
            decos.push(Decoration::highlight(second, faces.second_line));
        }
    }
    // A summary like `fix: typo` can look like a trailer.
    let first = text.line_of(message.start).max(1);
    for line in first..text.line_of(message.end.saturating_sub(1)) + 1 {
        let range = text.line_range(line);
        let content = text.slice(range.clone()).to_cow();
        if let Some(colon) = trailer_colon(&content) {
            decos.push(Decoration::highlight(
                range.start..range.start + colon,
                faces.trailer_token,
            ));
            decos.push(Decoration::highlight(
                range.start + colon + 2..range.end,
                faces.trailer_value,
            ));
        }
    }
    decos
}

/// git-commit's known pseudo-headers (`git-commit-known-pseudo-headers`).
const PSEUDO_HEADERS: [&str; 10] = [
    "Signed-off-by",
    "Acked-by",
    "Modified-by",
    "Cc",
    "Suggested-by",
    "Reported-by",
    "Tested-by",
    "Reviewed-by",
    "Co-authored-by",
    "Co-developed-by",
];

/// An unknown trailer token needs a `Name <mail>` value.
fn trailer_colon(line: &str) -> Option<usize> {
    let colon = line.find(": ")?;
    let (token, value) = (&line[..colon], &line[colon + 2..]);
    let token_ok = token.starts_with(|c: char| c.is_ascii_alphabetic())
        && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let known = PSEUDO_HEADERS.iter().any(|h| h.eq_ignore_ascii_case(token)) && !value.trim().is_empty();
    let ident = value
        .split_once(" <")
        .is_some_and(|(name, mail)| !name.trim().is_empty() && mail.len() > 1 && mail.ends_with('>'));
    (token_ok && (known || ident)).then_some(colon)
}

/// Git accepts a final paragraph of trailers with arbitrary values. A Git-generated
/// trailer also allows prose if at least a quarter of the lines are trailers.
fn trailers<'a>(message: &'a str, prefix: Option<&str>) -> &'a str {
    let stripped = message.trim_ascii_end();
    let mut start = stripped.len();
    for line in stripped.split_inclusive('\n').rev() {
        if line.trim_ascii().is_empty() {
            break;
        }
        start -= line.len();
    }
    if start == 0 {
        return ""; // The first paragraph is the subject.
    }
    let (mut count, mut other) = (0, 0);
    let (mut generated, mut continuation) = (false, false);
    for line in stripped[start..].lines() {
        if prefix.is_some_and(|p| line.starts_with(p)) {
            continuation = false;
            continue;
        }
        if continuation && line.starts_with([' ', '\t']) {
            continue;
        }
        let git = line.starts_with("Signed-off-by: ") || line.starts_with("(cherry picked from commit ");
        generated |= git;
        continuation = git
            || line.split_once(':').is_some_and(|(key, _)| {
                let key = key.trim_end_matches([' ', '\t']);
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if continuation {
            count += 1;
        } else {
            other += 1;
        }
    }
    if count > 0 && (other == 0 || generated && count * 3 >= other) {
        &message[start..]
    } else {
        ""
    }
}

fn diff_fold(range: Range<Pos>, faces: &MessageFaces, toggle: &str) -> Decoration {
    Decoration {
        range,
        kind: DecorKind::Fold {
            placeholder: FoldPlaceholder::Row(StyledText::plain(
                &format!("# (the diff: {toggle} shows it)"),
                Some(faces.comment),
            )),
            reveal: Reveal::Never,
        },
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Right),
        evaporate: true,
        data: None,
    }
}

fn refresh(ed: &mut Editor, b: BufferId) -> Option<Range<Pos>> {
    let ns = ed.reg.namespaces.id(NAMESPACE)?;
    let faces = ed.ext.get::<MessageFaces>().copied()?;
    ed.flush(b);
    let buffer = ed.buffers.get_mut(b)?;
    let text = buffer.text();
    let prefix = prefix_of(buffer);
    let (message, diff) = message_parts(text, prefix);
    let highlights = fontify(text, &faces, message.clone(), prefix);
    let draft = message_of(text, message, prefix);
    buffer.derived().decor.replace(ns, None, highlights);
    ed.ext.get_or_default::<Ring>().drafts.insert(b, draft);
    diff
}

fn setup(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    init_prefix(cx, *b);
    // A hidden template can still lose its opening window. Leave it clean until file.visited.
    if cx.editor().view_showing(*b).is_some() {
        space_comments(cx, *b)?;
    }
    let ed = cx.editor();
    let diff = refresh(ed, *b);
    set_diff_fold(ed, *b, diff);
    Ok(Value::Nil)
}

fn visited(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        init_prefix(cx, *b);
        space_comments(cx, *b)?;
    }
    changed(cx, args)
}

/// Mode setup can run on the first chunk of a large diff. Defer edits until `file.visited`.
fn space_comments(cx: &mut Cx<'_>, b: BufferId) -> Result<(), CmdError> {
    cx.editor().flush(b);
    let Some(at) = cx
        .editor()
        .buffers
        .get(b)
        .filter(|buffer| !buffer.flags.contains(BufferFlags::LOADING))
        .and_then(|buffer| blank_before_comments(buffer.text(), prefix_of(buffer)?))
    else {
        return Ok(());
    };
    cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(|e| CmdError::user(e.to_string()))?
        .insert(at, "\n")
        .map_err(|e| CmdError::user(e.to_string()))?;
    Ok(())
}

/// Git's message cleanup removes the trailing blank along with the comments.
fn blank_before_comments(text: &Text, prefix: &str) -> Option<usize> {
    if text.line_count() < 2 {
        return None;
    }
    let second = text.line_range(1);
    let starts_comment = text.slice(second).to_cow().starts_with(prefix);
    starts_comment.then(|| text.line_range(0).end)
}

/// The verbose diff can arrive after setup. Fold it unless the user already opened it.
fn changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        let ed = cx.editor();
        let diff = refresh(ed, *b);
        let shown = ed
            .buffers
            .get(*b)
            .is_some_and(|buffer| buffer.ext.get::<DiffShown>().is_some());
        if diff.is_some() && !shown && !diff_folded(ed, *b) {
            set_diff_fold(ed, *b, diff);
        }
    }
    Ok(Value::Nil)
}

#[derive(Debug)]
struct DiffShown;

/// Keep cancelled drafts as well as finished messages.
fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
        hide_diff(cx.editor(), *b, PreviewEnd::MessageClosed);
        let ring = cx.editor().ext.get_or_default::<Ring>();
        if let Some(draft) = ring.drafts.remove(b) {
            ring.keep(draft);
        }
    }
    Ok(Value::Nil)
}

fn set_diff_fold(ed: &mut Editor, b: BufferId, diff: Option<Range<Pos>>) {
    let (Some(ns), Some(faces)) = (
        ed.reg.namespaces.id(DIFF_NAMESPACE),
        ed.ext.get::<MessageFaces>().copied(),
    ) else {
        return;
    };
    ed.flush(b);
    let toggle = KeyNames::new(ed, b).key("git.commit_toggle_diff");
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let fold = diff.map(|range| diff_fold(range, &faces, &toggle));
    buffer
        .derived()
        .decor
        .replace(ns, None, fold.into_iter().collect());
}

fn diff_folded(ed: &mut Editor, b: BufferId) -> bool {
    let Some(ns) = ed.reg.namespaces.id(DIFF_NAMESPACE) else {
        return false;
    };
    ed.flush(b);
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return false;
    };
    let len = buffer.text().len();
    let filter = ned_text::DecorFilter {
        namespaces: Some(vec![ns]),
        ..ned_text::DecorFilter::default()
    };
    buffer.derived().decor.query(0..len, &filter).next().is_some()
}

fn toggle_inline(ed: &mut Editor, b: BufferId) -> bool {
    ed.flush(b);
    let Some(diff) = ed
        .buffers
        .get(b)
        .and_then(|buffer| message_parts(buffer.text(), prefix_of(buffer)).1)
    else {
        return false;
    };
    let folded = diff_folded(ed, b);
    set_diff_fold(ed, b, (!folded).then_some(diff));
    if let Some(buffer) = ed.buffers.get_mut(b) {
        if folded {
            buffer.ext.insert(DiffShown);
        } else {
            buffer.ext.remove::<DiffShown>();
        }
    }
    true
}

/// A second press or killing the message can interrupt parent discovery.
#[derive(Default)]
struct DiffReads(FxHashMap<BufferId, CancelToken>);

fn hide_diff(ed: &mut Editor, b: BufferId, reason: PreviewEnd) -> bool {
    if let Some(read) = ed.ext.get_or_default::<DiffReads>().0.remove(&b)
        && !read.is_cancelled()
    {
        read.cancel();
        return true;
    }
    sections::dismiss_preview(ed, b, reason)
}

fn ended(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(b) = args.first().and_then(Value::as_buffer) {
        hide_diff(cx.editor(), b, PreviewEnd::MessageClosed);
    }
    Ok(Value::Nil)
}

async fn toggle_diff(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let b = inv.buffer;
    let handled = core.update(|cx| {
        let ed = cx.editor();
        hide_diff(ed, b, PreviewEnd::Toggle) || toggle_inline(ed, b)
    })?;
    if handled {
        return Ok(());
    }
    let _input = core.open_lane();
    let args = diff_buffer::diff_default(&core)?;
    let activity = RunningActivity::begin(&core, "git.preview", "Reading Git diff".to_owned())?;
    core.update(|cx| {
        cx.editor()
            .ext
            .get_or_default::<DiffReads>()
            .0
            .insert(b, inv.cancel.clone());
    })?;
    let read = activity
        .wait(
            &inv,
            Box::pin(async {
                let repo = message_repo(&core, b).await?;
                let pending = core.read(|r| edit_session::git_commit(r.editor(), b).cloned())?;
                let query = diff_buffer::pending_query(&repo, pending, &inv.cancel).await?;
                Ok::<_, CmdError>((repo, query))
            }),
        )
        .await;
    core.update(|cx| {
        let ed = cx.editor();
        let reads = &mut ed.ext.get_or_default::<DiffReads>().0;
        if !reads.get(&b).is_some_and(|read| read.same(&inv.cancel)) {
            return Ok(());
        }
        reads.remove(&b);
        let (repo, query) = read??;
        if target::selected_window(ed) != Some(inv.view) || ned_core::view::buffer_of(ed, inv.view)? != b {
            return Ok(());
        }
        diff_buffer::preview_commit(cx, b, &repo, query, args)
    })?
}

fn cycle(cx: &mut Cx<'_>, inv: &Invocation, older: bool) -> CmdResult {
    let ed = cx.editor();
    let b = inv.buffer;
    ed.flush(b);
    let buffer = ed.buffers.get(b).ok_or(CmdError::Cancelled)?;
    let pos = buffer.ext.get::<RingPos>();
    let messages = &ed.ext.get_or_default::<Ring>().messages;
    let next = match (pos.map(|p| p.at), older) {
        (None, true) => Some(0),
        (Some(at), true) => Some((at + 1).min(messages.len().saturating_sub(1))),
        (None, false) => return Ok(()),
        (Some(0), false) => None,
        (Some(at), false) => Some(at - 1),
    };
    // A recalled subject can start with this template's comment prefix.
    let (end, own) = match pos {
        Some(p) => (
            buffer.anchors().pos(p.end.id()).ok_or(CmdError::Cancelled)?,
            Arc::clone(&p.own),
        ),
        None => {
            let range = message_parts(buffer.text(), prefix_of(buffer)).0;
            (range.end, Arc::from(buffer.text().slice(range).to_cow().as_ref()))
        }
    };
    let recalled = match next {
        Some(i) => {
            let msg = messages
                .get(i)
                .ok_or_else(|| CmdError::user("The message ring is empty"))?;
            Some(format!("{msg}\n"))
        }
        None => None,
    };
    cx.edit(b)
        .map_err(|err| CmdError::user(err.to_string()))?
        .replace(0..end, recalled.as_deref().unwrap_or(&own))
        .map_err(|err| CmdError::user(err.to_string()))?;
    let ed = cx.editor();
    ed.flush(b);
    let buffer = ed.buffers.get_mut(b).ok_or(CmdError::Cancelled)?;
    if let (Some(at), Some(message)) = (next, recalled) {
        let end = buffer.derived().anchors.hold(message.len(), Gravity::Left);
        buffer.ext.insert(RingPos { at, own, end });
    } else {
        buffer.ext.remove::<RingPos>();
    }
    Ok(())
}

fn previous_message(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    cycle(cx, inv, true)
}

fn next_message(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    cycle(cx, inv, false)
}

async fn signoff(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = message_repo(&core, inv.buffer).await?;
    let out = repo
        .run(
            ned_git::cli::Invocation::read(["var", "GIT_COMMITTER_IDENT"]),
            ned_base::CancelToken::detached(),
        )
        .await
        .and_then(|out| out.checked("var"))
        .map_err(crate::sections::git_error)?;
    let ident = String::from_utf8_lossy(&out.stdout);
    let who = ident.rsplitn(3, ' ').nth(2).unwrap_or("").to_owned();
    core.update(|cx| {
        cx.editor().flush(inv.buffer);
        let buffer = cx
            .editor()
            .buffers
            .get(inv.buffer)
            .ok_or_else(|| CmdError::user("No buffer"))?;
        let text = buffer.text();
        let prefix = prefix_of(buffer);
        let (range, _) = message_parts(text, prefix);
        let trailer = format!("Signed-off-by: {who}");
        let message = text.slice(range.clone()).to_cow();
        let block = trailers(&message, prefix);
        if block.lines().any(|line| line.trim_end() == trailer) {
            return Ok(());
        }
        let gap = if message.is_empty() {
            "\n\n"
        } else if block.is_empty() {
            reference_gap(&message)
        } else if message.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        cx.edit(inv.buffer)
            .map_err(|err| CmdError::user(err.to_string()))?
            .insert(range.end, &format!("{gap}{trailer}\n"))
            .map_err(|err| CmdError::user(err.to_string()))
    })?
}

async fn insert_revision(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let (repo, rev) = core
        .read(|r| crate::sections::copied_revision(r.editor()))?
        .ok_or_else(|| {
            CmdError::user(
                "No revision copied: \\<git-page>\\[git.copy_section_value] or \\[git.copy_hash] on a commit in a \
                 git buffer copies one",
            )
        })?;
    let out = repo
        .run(
            ned_git::cli::Invocation::read(["show", "-s", "--format=%h%x00%H%x00%s", &*rev]),
            inv.cancel.clone(),
        )
        .await
        .and_then(|out| out.checked("show"))
        .map_err(crate::sections::git_error)?;
    let shown = String::from_utf8_lossy(&out.stdout);
    let mut fields = shown.trim_end_matches('\n').splitn(3, '\0');
    let (Some(short), Some(full)) = (fields.next(), fields.next()) else {
        return Err(CmdError::user(format!("{rev} is not a commit")));
    };
    let subject = fields.next().unwrap_or_default();
    core.update(|cx| {
        let ed = cx.editor();
        if ned_core::kill::destination(ed, &inv).is_err() {
            return Ok(());
        }
        ed.flush(inv.buffer);
        let point = ed.views[inv.view].sels.primary().head;
        let buffer = ed.buffers.get(inv.buffer).ok_or(CmdError::Cancelled)?;
        let text = buffer.text();
        let mut end = message_parts(text, prefix_of(buffer)).0.end;
        if point > end
            && text
                .get_slice(end..point)
                .is_some_and(|s| s.to_cow().trim().is_empty())
        {
            end = point;
        }
        let message = text.slice(0..end).to_cow();
        let n = next_reference(&message);
        let block = trailers(&message, prefix_of(buffer));
        end -= block.len();
        let here = format!("[{n}: {short}] ");
        let mut entry = format!("{n}: {full}\n   {subject}\n");
        if !block.is_empty() {
            entry.push('\n');
        }
        let tail = format!("{}{entry}", reference_gap(&message[..end]));
        let mut tx = cx
            .edit(inv.buffer)
            .map_err(|err| CmdError::user(err.to_string()))?;
        // The later position first, so the earlier one stays where it was.
        let (edited, after) = match point.cmp(&end) {
            Ordering::Less => (
                tx.insert(end, &tail).and_then(|()| tx.insert(point, &here)),
                point + here.len(),
            ),
            Ordering::Equal => (
                tx.insert(point, &format!("{here}\n\n{entry}")),
                point + here.len(),
            ),
            Ordering::Greater => (
                tx.insert(point, &here).and_then(|()| tx.insert(end, &tail)),
                point + tail.len() + here.len(),
            ),
        };
        edited.map_err(|err| CmdError::user(err.to_string()))?;
        crate::sections::inserted_revision(cx.editor(), &rev);
        // Flush first so selection mapping can't move point past the reference.
        cx.editor().flush(inv.buffer);
        if let Some(view) = cx.editor().views.get_mut(inv.view) {
            let primary = view.sels.primary_index();
            view.sels.set(primary, ned_text::Selection::at(after));
        }
        Ok(())
    })?
}

/// Both `[N]` and `[N: abbrev]` reserve a reference number.
fn next_reference(message: &str) -> usize {
    message
        .split('[')
        .skip(1)
        .filter_map(|after| {
            let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let rest = &after[digits..];
            (digits > 0 && (rest.starts_with(']') || rest.starts_with(':')))
                .then(|| after[..digits].parse::<usize>().ok())
                .flatten()
        })
        .max()
        .map_or(1, |n| n.saturating_add(1))
}

fn reference_gap(message: &str) -> &'static str {
    if message.is_empty() || message.ends_with("\n\n") {
        ""
    } else if message.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    }
}

type Hook = fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError>;

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let fg = |colour: &str| FaceSpec {
        fg: Some(ColorRef::Palette(Arc::from(colour))),
        ..FaceSpec::default()
    };
    let mut face = |name: &str, spec: FaceSpec| match reg.editor().reg.faces.id(name) {
        Some(id) => id,
        None => reg.face(name, spec),
    };
    let faces = MessageFaces {
        summary: face("git-commit-summary", fg("fg")),
        overlong: face("git-commit-overlong-summary", fg("cyan")),
        second_line: face("git-commit-nonempty-second-line", fg("red")),
        trailer_token: face("git-commit-trailer-token", fg("yellow")),
        trailer_value: face("git-commit-trailer-value", fg("green")),
        comment: face("git-commit-comment", fg("fg-dim")),
    };
    reg.extension(faces);
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    ned_core::decor::namespace(reg.editor(), DIFF_NAMESPACE);
    let ed = reg.editor();
    let parent = ned_core::mode::named(ed, "gitcommit")
        .or_else(|| ned_core::mode::named(ed, "text"))
        .ok_or_else(|| RegisterError::Invalid(Arc::from("neither gitcommit nor text is defined")))?;
    let language = ned_core::syntax::languages::mode_language(ed, parent);
    let normal = ed.reg.states.id("normal");
    let owner = reg.unit();
    reg.mode(ModeDef {
        lighter: Some(Arc::from("Commit")),
        language,
        initial_state: normal,
        detect: Detect {
            files: MESSAGE_FILES.map(Arc::from).to_vec(),
            ..Detect::default()
        },
        setup: Some(Callback::Rust(Rc::new(setup))),
        ..mode_def(MESSAGE_MODE, parent, owner, "A commit message being edited.")
    })?;
    let scope = Scope::ModeNamed(Arc::from(MESSAGE_MODE));
    let handlers: [(EventKind, Hook); 4] = [
        (EventKind::BufferChanged, changed),
        (EventKind::BufferKilled, killed),
        (EventKind::Feature(Arc::from(edit_session::ENDED)), ended),
        (EventKind::Feature(Arc::from(VISITED)), visited),
    ];
    for (kind, run) in handlers {
        reg.on(Subscription {
            id: Default::default(),
            kind,
            priority: 0,
            scope: scope.clone(),
            once: false,
            is_async: false,
            callback: Callback::Rust(Rc::new(run)),
            owner: reg.unit(),
        });
    }
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["git-commit-message"]),
        "git.commit_toggle_diff",
        "In a commit message (`git.commit`), show or hide the changes to be committed. \
         Show Git's inline diff if present, or use another window without moving point.",
        Handler::Async(|core, inv, args| Box::pin(toggle_diff(core, inv, args))),
    ))?;
    let sync: [(&str, &str, SyncRun); 2] = [
        (
            "git.commit_previous_message",
            "In a commit message (`git.commit`), recall an older message. Use `git.commit_next_message` \
             to return to your draft.",
            previous_message,
        ),
        (
            "git.commit_next_message",
            "After `git.commit_previous_message`, recall a newer message. Going past the newest message \
             restores the draft you were editing before you started recalling messages.",
            next_message,
        ),
    ];
    for (name, doc, run) in sync {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["git-commit-message"]),
            name,
            doc,
            Handler::Sync(run),
        ))?;
    }
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["git-commit-message"]),
        "git.commit_signoff",
        "In a commit message (`git.commit`): add a Signed-off-by trailer with the committer's identity.",
        Handler::Async(|core, inv, args| Box::pin(signoff(core, inv, args))),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["git-commit-message"]),
        "git.commit_insert_revision",
        "In a commit message (`git.commit`): refer to the revision a git buffer's `\\<git-page>\\[git.copy_section_value]`, `\\[git.copy_hash]` or `\\[git.copy_short_hash]` \
         copied last, as `[N: abbrev]` at point and `N: HASH` with its subject after the message.\n\n\
         A stack of revisions: each copy of a commit pushes it, each insertion takes the newest off. `N` \
         is one past the highest `[N]` or `[N:` in the message, so the references count up.",
        Handler::Async(|core, inv, args| Box::pin(insert_revision(core, inv, args))),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recall(text: &Text) -> Arc<str> {
        let prefix = git_template_prefix(text);
        message_of(text, message_range(text), Some(prefix.as_deref().unwrap_or("#")))
    }

    #[test]
    fn recall_stops_at_gits_comment_prefixed_scissors() {
        let scissors = SCISSORS.replacen('#', ";", 1);
        let draft = format!("#483 Correct totals\n\n; On branch main\n{scissors}\n+private\n");
        let text = Text::from(draft.as_str());
        assert_eq!(&*recall(&text), "#483 Correct totals");
        let body = format!("Draft\n\nExample{}\nKeep this line", &SCISSORS[1..]);
        assert_eq!(&*recall(&Text::from(body.as_str())), body);
    }

    #[test]
    fn scissors_alone_do_not_make_an_inline_diff() {
        let text =
            Text::from(format!("Subject\n{SCISSORS}\n# Changes to be committed:\n#\tmodified: a\n").as_str());
        let (message, diff) = message_parts(&text, Some("#"));
        assert_eq!(text.slice(message).to_cow(), "Subject\n");
        assert!(diff.is_none());
    }

    #[test]
    fn notes_use_the_prefix_from_gits_template() {
        let text =
            Text::from("Issue\n#384 investigate\n\n;\n; Write/edit the notes for the following object:\n");
        assert_eq!(blank_before_comments(&text, ";"), None);
        assert_eq!(&*recall(&text), "Issue\n#384 investigate");
    }

    #[test]
    fn a_comment_inside_the_message_does_not_end_it() {
        let typed = "Subject\n\n# a note\nBody\n\n# another\n\nLast\n";
        let text = Text::from(format!("{typed}\n# Please enter\n#\tmodified: a\n").as_str());
        assert_eq!(message_range(&text), 0..typed.len());
        assert_eq!(&*recall(&text), "Subject\n\nBody\n\nLast");
        let squash =
            Text::from("# This is a combination of 2 commits.\nOne\n\n# The 2nd:\n\nTwo\n\n# Please\n");
        assert_eq!(&*recall(&squash), "One\n\nTwo");
        let verbose =
            Text::from(format!("Fix\n\n# Please\n{SCISSORS}\n# Do not modify\ndiff --git a b\n").as_str());
        let (message, diff) = message_parts(&verbose, Some("#"));
        assert_eq!(
            &*message_of(&verbose, message, Some("#")),
            "Fix",
            "the diff is no message"
        );
        assert_eq!(
            verbose.slice(diff.unwrap()).to_cow(),
            "# Do not modify\ndiff --git a b\n"
        );
    }
}
