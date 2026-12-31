// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The echo area keeps the rows a prompt grew to until the list shrinks or the prompt changes.
//! A temporary message can borrow extra rows without changing the prompt's height.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, FaceId, FrameId, PromptId, ViewId};
use ned_display::{KeySeq, MetricsTable};
use ned_text::ProseStyle;
use smallvec::SmallVec;

use crate::cx::Cx;
use crate::editor::Editor;
use crate::redisplay::echo::wrap;
use crate::redisplay::frame_layout::FRINGE_PX;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Value};
use crate::view::frame::{ECHO_MAX_PERCENT, Frame, echo_rows, metrics_of};

pub const MESSAGE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EchoArea {
    pub message: Option<Arc<str>>,
    /// The latest outside message while a key can answer the displayed question.
    pub held: Option<Arc<str>>,
    pub(super) held_look: Option<EchoLook>,
    /// Incremental search uses the message for its prompt. Idle hints must leave it visible.
    pub isearch: bool,
    pub prefix_echo: Option<KeySeq>,
    /// The caller must keep the hint to one row.
    pub hint: Option<Arc<str>>,
    /// Keep a pending permission request visible after its message disappears.
    pub notice: Option<Arc<str>>,
    /// Open prompts, innermost last.
    pub prompts: Vec<PromptId>,
    /// `editor.exit` checks whether `exit.query` opened a prompt, even if it has since closed.
    pub opened: u64,
    /// A window can take focus while the prompt and its session stay open.
    pub away: bool,
    pub rows: u16,
    pub below: u16,
    /// A list takes rows on one side only.
    pub above: u16,
    pub list_percent: Option<u8>,
    /// The card that shows a prompt's line instead of the area, while that prompt is the innermost.
    pub host: Option<PromptHost>,
    /// Styles belong to one message instance, even if a later message has identical text.
    pub look: Option<EchoLook>,
    /// Questions can exceed the usual height cap and must stay clear of toasts.
    pub asks: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EchoLook {
    pub message: Arc<str>,
    /// Faces over byte ranges of the message.
    pub faces: Arc<[(Range<usize>, FaceId)]>,
    /// Start of the right-aligned suffix, excluding the blanks before it.
    pub right: Option<usize>,
    pub tag: Option<EchoTag>,
}

/// Drop the entire tag if it won't fit. Keep the count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EchoTag {
    pub end: usize,
    /// The variable-pitch style it is measured and drawn in; `None` on the grid.
    pub prose: Option<ProseStyle>,
    /// Its height in percent of the default.
    pub pct: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EchoLine {
    pub text: String,
    pub faces: Vec<(Range<usize>, FaceId)>,
    pub right: Option<usize>,
    pub tag: Option<(usize, FaceId)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PromptHost {
    pub prompt: ViewId,
    pub float: ViewId,
    /// Columns and rows the float must leave clear at the top left for the prompt.
    pub size: (u16, u16),
}

impl EchoArea {
    pub(super) fn contains(&self, message: &Arc<str>) -> bool {
        [&self.message, &self.held]
            .into_iter()
            .flatten()
            .any(|m| Arc::ptr_eq(m, message))
    }

    pub(crate) fn clear_if(&mut self, message: &Arc<str>) {
        if self.message.take_if(|m| Arc::ptr_eq(m, message)).is_some() {
            self.look = None;
        }
        if self.held.take_if(|m| Arc::ptr_eq(m, message)).is_some() {
            self.held_look = None;
        }
    }

    pub fn max_percent(&self) -> u8 {
        if self.asks {
            return 100;
        }
        self.list_percent.unwrap_or(ECHO_MAX_PERCENT)
    }

    pub fn shown_look(&self) -> Option<&EchoLook> {
        let message = self.message.as_ref()?;
        self.look
            .as_ref()
            .filter(|look| Arc::ptr_eq(&look.message, message))
    }

    pub fn list_rows(&self) -> u16 {
        self.below.saturating_add(self.above)
    }

    pub fn host_of(&self, prompt: ViewId) -> Option<PromptHost> {
        self.host.filter(|host| host.prompt == prompt)
    }

    pub fn shown(&self) -> Option<Cow<'_, str>> {
        if let Some(message) = &self.message {
            return Some(Cow::Borrowed(message));
        }
        if !self.prompts.is_empty() {
            return None;
        }
        self.prefix_echo
            .as_ref()
            .filter(|keys| !keys.keys().is_empty())
            .map(|keys| Cow::Owned(format!("{keys}-")))
            .or_else(|| self.notice.as_deref().or(self.hint.as_deref()).map(Cow::Borrowed))
    }
}

pub(crate) fn post(ed: &mut Editor, frame: FrameId, text: Arc<str>, look: Option<EchoLook>) {
    let hold = super::buffer::holds_echo(ed, frame);
    if let Some(f) = ed.frames.get_mut(frame) {
        if hold {
            f.echo.held = Some(text);
            f.echo.held_look = look;
        } else {
            f.echo.message = Some(text);
            f.echo.look = look;
        }
    }
}

/// Shows a line without logging it in Messages. It waits behind an answerable question.
/// Over an ordinary prompt it disappears after the timeout or at the next key.
pub fn flash(ed: &mut Editor, frame: FrameId, text: &str) {
    post(ed, frame, Arc::from(text), None);
}

pub fn flash_styled(ed: &mut Editor, frame: FrameId, line: EchoLine) {
    post_styled(ed, frame, line);
}

pub(super) fn post_styled(ed: &mut Editor, frame: FrameId, line: EchoLine) -> Arc<str> {
    let tag = line.tag.map(|(end, face)| {
        let (prose, pct) = crate::face::prose_look(ed, face);
        if prose.is_some() {
            crate::view::frame::hold_for_prose(ed);
        }
        EchoTag { end, prose, pct }
    });
    let message: Arc<str> = Arc::from(line.text);
    let look = EchoLook {
        message: Arc::clone(&message),
        faces: Arc::from(line.faces),
        right: line.right,
        tag,
    };
    post(ed, frame, Arc::clone(&message), Some(look));
    message
}

#[derive(Default)]
struct EchoBooks {
    armed: HashMap<FrameId, Arc<str>>,
    measured: HashMap<FrameId, (Measured, u32, u32)>,
    holds: HashMap<FrameId, Hold>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Hold {
    prompt: Option<PromptHold>,
    typing: bool,
}

#[derive(Clone, Copy, Debug)]
struct PromptHold {
    id: PromptId,
    list: u16,
    rows: u16,
}

struct Area {
    cols: u32,
    frame_rows: u32,
    windows_min: u32,
    percent: u8,
    most: u32,
}

impl Area {
    fn of(f: &Frame, metrics: &MetricsTable) -> Area {
        let cell_h = u32::from(metrics.cell_h.max(1));
        let fringe = (FRINGE_PX * f.scale.max(0.25)).round() as u32;
        let frame_rows = (f.size_px.1 / cell_h).max(2);
        let windows_min = f.windows_min(f.tab(), metrics);
        Area {
            cols: metrics.cols_in(f.size_px.0.saturating_sub(2 * fringe)).max(1),
            frame_rows,
            windows_min,
            percent: f.echo.max_percent(),
            most: echo_rows(u16::MAX, frame_rows, windows_min, f.echo.max_percent()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Measured {
    Nothing,
    Text(Arc<str>, u16, u32),
    /// Inline candidates are decorations, so the buffer version alone cannot identify a layout.
    Prompt(PromptId, ned_base::Version, u64, u16, u32),
    Prefix(KeySeq, u32),
}

fn step(cx: &mut Cx<'_>) {
    super::buffer::sweep(cx);
    super::buffer::sync_secrets(cx);
    let ed = cx.editor();
    if let Some(books) = ed.ext.get_mut::<EchoBooks>() {
        books.holds.retain(|f, _| ed.frames.get(*f).is_some());
        books.armed.retain(|f, _| ed.frames.get(*f).is_some());
        books.measured.retain(|f, _| ed.frames.get(*f).is_some());
    }
    let frames: SmallVec<[FrameId; 2]> = ed.frames.keys().collect();
    for frame in frames {
        follow_question(cx.editor(), frame);
        let metrics = metrics_of(cx, frame);
        crate::redisplay::modeline::refresh_agent_echo(cx.editor(), frame, &metrics);
        resize(cx, frame, &metrics);
        arm_timeout(cx, frame);
    }
}

pub(super) fn follow_question(ed: &mut Editor, frame: FrameId) {
    // Approval requires the entire question, including its answer keys, to be in view.
    let asks =
        super::buffer::innermost(ed, frame).is_some_and(|id| super::buffer::needs_full_display(ed, id));
    if let Some(f) = ed.frames.get_mut(frame)
        && f.echo.asks != asks
    {
        f.echo.asks = asks;
        ed.dirty_mut().geometry = true;
    }
}

pub(super) fn shows_whole(cx: &mut Cx<'_>, id: PromptId) -> bool {
    let ed = cx.editor();
    let Some(prompt) = ed.prompts.get(id).cloned() else {
        return false;
    };
    let Some(frame) =
        super::buffer::frame_of(ed, id).filter(|f| super::buffer::innermost(ed, *f) == Some(id))
    else {
        return false;
    };
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let Some(f) = ed.frames.get(frame) else {
        return false;
    };
    let room = match f.echo.host_of(prompt.view) {
        Some(host) => crate::redisplay::hosted_cells(f, host, &metrics),
        None => {
            let area = Area::of(f, &metrics);
            Some((area.cols, area.most.saturating_sub(f.echo.list_rows().into())))
        }
    };
    let buffer = ed.buffers.get(prompt.buffer);
    room.zip(buffer)
        .is_some_and(|((cols, rows), buffer)| fits(buffer, cols, rows))
}

pub(crate) fn fits(b: &crate::buffer::Buffer, cols: u32, rows: u32) -> bool {
    prompt_rows(b, cols, rows.saturating_add(1)) <= rows
}

fn resize(cx: &mut Cx<'_>, frame: FrameId, metrics: &MetricsTable) {
    let ed = cx.editor();
    let Some(f) = ed.frames.get(frame) else {
        return;
    };
    let area = Area::of(f, metrics);
    let open = !f.echo.prompts.is_empty();
    if let Some(prompt) = f.echo.prompts.last().and_then(|id| ed.prompts.get(*id)) {
        let cols = f.echo.host_of(prompt.view).is_none().then_some(area.cols);
        let id = prompt.id;
        super::buffer::fit_to_width(cx, id, cols);
    }
    let ed = cx.editor();
    let what = measured(ed, frame, area.cols);
    let prompt = match &what {
        Measured::Prompt(id, _, _, list, _) => Some((*id, *list)),
        _ => None,
    };
    let held = floor(ed, frame);
    let wanted = if held.prompt >= area.most && what != Measured::Nothing {
        // Once the prompt holds the maximum height, measuring it again cannot change the result.
        area.most
    } else {
        let books = ed.ext.get_or_default::<EchoBooks>();
        match books.measured.get(&frame) {
            Some((seen, most, rows)) if *seen == what && *most == area.most => *rows,
            _ => {
                let rows = rows_of(ed, &what, area.cols, area.most);
                ed.ext
                    .get_or_default::<EchoBooks>()
                    .measured
                    .insert(frame, (what, area.most, rows));
                rows
            }
        }
    };
    // A prompt opened mid-sequence must not inherit the sequence's extra rows.
    let least = match prompt {
        Some(_) => held.prompt,
        None => held.prompt.max(held.typing),
    };
    let grown = if wanted == 0 { 1 } else { least.max(wanted) };
    let grown = u16::try_from(grown).unwrap_or(u16::MAX);
    let rows = u16::try_from(echo_rows(grown, area.frame_rows, area.windows_min, area.percent)).unwrap_or(1);
    let Some(f) = ed.frames.get_mut(frame) else {
        return;
    };
    if rows != f.echo.rows {
        f.echo.rows = rows;
        ed.dirty_mut().geometry = true;
    }
    let hold = hold_of(ed, frame);
    match prompt {
        Some((id, list)) => hold.prompt = Some(PromptHold { id, list, rows }),
        None if !open => hold.prompt = None,
        // A message in the prompt's place: the rows the prompt took stay its own.
        None => {}
    }
}

pub fn set_host(ed: &mut Editor, frame: FrameId, host: Option<PromptHost>) {
    let Some(f) = ed.frames.get_mut(frame) else {
        return;
    };
    if f.echo.host != host {
        f.echo.host = host;
        ed.dirty_mut().geometry = true;
    }
}

pub fn release_host(ed: &mut Editor, frame: FrameId, float: ViewId) {
    let hosted = ed
        .frames
        .get(frame)
        .and_then(|f| f.echo.host)
        .is_some_and(|host| host.float == float);
    if hosted {
        set_host(ed, frame, None);
    }
}

pub fn line_rows(ed: &Editor, buffer: BufferId, cols: u32, most: u32) -> u32 {
    ed.buffers
        .get(buffer)
        .map_or(1, |b| prompt_rows(b, cols, most))
        .max(1)
}

fn hold_of(ed: &mut Editor, frame: FrameId) -> &mut Hold {
    ed.ext
        .get_or_default::<EchoBooks>()
        .holds
        .entry(frame)
        .or_default()
}

#[derive(Default)]
struct Floor {
    prompt: u32,
    typing: u32,
}

fn floor(ed: &mut Editor, frame: FrameId) -> Floor {
    let typing = ed.focused_frame() == Some(frame) && crate::keymap::prefix_arg::unfinished(ed).is_some();
    let Some(echo) = ed.frames.get(frame).map(|f| &f.echo) else {
        return Floor::default();
    };
    let (rows_now, innermost, list) = (echo.rows, echo.prompts.last().copied(), echo.list_rows());
    let hold = hold_of(ed, frame);
    let typed_on = std::mem::replace(&mut hold.typing, typing) && typing;
    let prompt = match hold.prompt {
        Some(held) if Some(held.id) == innermost && list >= held.list => held.rows,
        _ => 0,
    };
    Floor {
        prompt: u32::from(prompt),
        typing: if typed_on { u32::from(rows_now) } else { 0 },
    }
}

pub(crate) fn cols(cx: &mut Cx<'_>, frame: FrameId) -> Option<u32> {
    let metrics = metrics_of(cx, frame);
    cx.editor().frames.get(frame).map(|f| Area::of(f, &metrics).cols)
}

/// A fit must leave at least one row free.
pub(super) fn text_fits(cx: &mut Cx<'_>, frame: FrameId, text: &str) -> bool {
    let metrics = metrics_of(cx, frame);
    let Some(area) = cx.editor().frames.get(frame).map(|f| Area::of(f, &metrics)) else {
        return false;
    };
    wrapped_rows(text, area.cols, area.most) < area.most
}

/// Reserve space for the wrapped prompt and decorations so the list cannot push the label out of view.
pub fn rows_below(cx: &mut Cx<'_>, frame: FrameId, buffer: BufferId, percent: u8) -> u32 {
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let Some(f) = ed.frames.get(frame) else {
        return 0;
    };
    let area = Area::of(f, &metrics);
    let percent = if f.echo.asks { area.percent } else { percent };
    let most = echo_rows(u16::MAX, area.frame_rows, area.windows_min, percent);
    let prompt = ed
        .buffers
        .get(buffer)
        .map_or(1, |b| prompt_rows(b, area.cols, most));
    most.saturating_sub(prompt)
}

pub fn prompt_room(cx: &mut Cx<'_>, frame: FrameId) -> Option<(u32, u32)> {
    let metrics = metrics_of(cx, frame);
    let area = Area::of(cx.editor().frames.get(frame)?, &metrics);
    Some((area.cols, area.most))
}

fn measured(ed: &Editor, frame: FrameId, cols: u32) -> Measured {
    let Some(echo) = ed.frames.get(frame).map(|f| &f.echo) else {
        return Measured::Nothing;
    };
    if let Some(message) = &echo.message {
        return Measured::Text(Arc::clone(message), echo.list_rows(), cols);
    }
    if let Some(prompt) = echo.prompts.last().and_then(|p| ed.prompts.get(*p)) {
        if echo.host_of(prompt.view).is_some() {
            // Its card shows it: the area keeps one row for the messages.
            return Measured::Nothing;
        }
        let (version, decorated) = ed
            .buffers
            .get(prompt.buffer)
            .map(|b| (b.version(), b.decor().doc_epoch()))
            .unwrap_or_default();
        return Measured::Prompt(prompt.id, version, decorated, echo.list_rows(), cols);
    }
    match (&echo.prefix_echo, echo.notice.as_ref().or(echo.hint.as_ref())) {
        (Some(keys), _) => Measured::Prefix(keys.clone(), cols),
        (None, Some(line)) => Measured::Text(Arc::clone(line), 0, cols),
        (None, None) => Measured::Nothing,
    }
}

/// Stop at the height cap to avoid wrapping text below the last visible row.
fn rows_of(ed: &Editor, what: &Measured, cols: u32, most: u32) -> u32 {
    match what {
        Measured::Nothing => 0,
        Measured::Text(text, list, _) => {
            let list = u32::from(*list);
            (wrapped_rows(text, cols, most.saturating_sub(list).max(1)) + list).min(most)
        }
        Measured::Prefix(keys, _) => wrapped_rows(&format!("{keys}-"), cols, most),
        Measured::Prompt(id, _, _, list, _) => {
            let list = u32::from(*list);
            let prompt_rows = ed
                .prompts
                .get(*id)
                .and_then(|p| ed.buffers.get(p.buffer))
                .map_or(1, |b| prompt_rows(b, cols, most.saturating_sub(list).max(1)));
            (prompt_rows + list).min(most)
        }
    }
}

/// Measure what the view draws, including inline candidates and replacements for hidden labels.
fn prompt_rows(b: &crate::buffer::Buffer, cols: u32, most: u32) -> u32 {
    let text = b.text();
    let filter = ned_text::DecorFilter {
        layer: ned_text::DecorLayer::Doc,
        ..ned_text::DecorFilter::default()
    };
    let mut rows = 0;
    // The cursor and hints can sit on the empty line after a final newline.
    for line in 0..=text.line_of(text.len()) {
        if rows >= most {
            break;
        }
        let range = text.line_range(line);
        // Layout assigns anchors on the line break to this line, including both bytes of CRLF.
        // On the last line include the empty anchor after the input.
        let limit = if range.end == text.len() {
            range.end + 1
        } else {
            text.line_range(line + 1).start
        };
        let mut kept = vec![range.clone()];
        let mut inline = String::new();
        for (at, _, decoration) in b.decor().query(range.start..limit, &filter) {
            let anchored = (range.start..limit).contains(&at.start);
            match &decoration.kind {
                ned_text::DecorKind::Inline { text, .. } if anchored => inline.push_str(&text.text),
                ned_text::DecorKind::VirtualLines {
                    rows: lines, wrap, ..
                } if anchored => {
                    for line in lines.iter() {
                        rows += if *wrap {
                            ned_layout::virtual_rows(line, cols)
                        } else {
                            1
                        };
                        if rows >= most {
                            return most;
                        }
                    }
                }
                ned_text::DecorKind::Conceal { replacement }
                    if at.start.max(range.start) < at.end.min(range.end) =>
                {
                    kept = kept.into_iter().flat_map(|part| without(part, &at)).collect();
                    if let Some(replacement) = replacement {
                        inline.push_str(&replacement.text);
                    }
                }
                _ => {}
            }
        }
        let mut shown: String = kept
            .into_iter()
            .map(|part| text.slice(part).to_cow().into_owned())
            .collect();
        shown.push_str(&inline);
        rows += rows_for(&shown, cols, most - rows);
    }
    rows
}

fn without(part: Range<usize>, hidden: &Range<usize>) -> impl Iterator<Item = Range<usize>> {
    let before = part.start..part.end.min(hidden.start);
    let after = part.start.max(hidden.end)..part.end;
    [before, after].into_iter().filter(|range| !range.is_empty())
}

pub fn wrapped_rows(text: &str, cols: u32, most: u32) -> u32 {
    let mut rows = 0;
    for line in text.split('\n') {
        if rows >= most {
            break;
        }
        rows += rows_for(line, cols, most - rows);
    }
    rows.max(1)
}

/// Keep wrapping consistent with `redisplay::echo::wrap`.
fn rows_for(line: &str, cols: u32, most: u32) -> u32 {
    let most = usize::try_from(most.max(1)).unwrap_or(usize::MAX);
    u32::try_from(wrap(line, cols).take(most).count()).unwrap_or(u32::MAX)
}

fn arm_timeout(cx: &mut Cx<'_>, frame: FrameId) {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    let Some(echo) = ed.frames.get(frame).map(|f| &f.echo) else {
        return;
    };
    let shown = echo.message.clone().filter(|_| !echo.prompts.is_empty());
    let books = ed.ext.get_or_default::<EchoBooks>();
    let Some(message) = shown else {
        books.armed.remove(&frame);
        return;
    };
    if books
        .armed
        .get(&frame)
        .is_some_and(|armed| Arc::ptr_eq(armed, &message))
    {
        return;
    }
    books.armed.insert(frame, Arc::clone(&message));
    let clear = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
        if let Some(f) = cx.editor().frames.get_mut(frame)
            && f.echo.message.as_ref().is_some_and(|m| Arc::ptr_eq(m, &message))
        {
            f.echo.message = None;
        }
        Ok(Value::Nil)
    }));
    let due = now + MESSAGE_TIMEOUT;
    ed.timers.add(due, None, clear);
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.background("prompt.echo", step);
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_text::{DecorKind, Decoration, Placement, StyledText, Text, VRow};

    use super::*;

    fn decorated_rows(input: &str, range: Range<usize>, kind: DecorKind, cols: u32) -> u32 {
        use crate::buffer::BufferSpec;

        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let buffer = ed.create_buffer(BufferSpec::scratch("prompt").with_text(Text::from(input)));
        let ns = crate::decor::namespace(&mut ed, "hints");
        let decoration = Decoration {
            kind,
            ..Decoration::highlight(range, FaceId(0))
        };
        let b = ed.buffers.get_mut(buffer).unwrap();
        b.derived().decor.replace(ns, None, vec![decoration]);
        line_rows(&ed, buffer, cols, 6)
    }

    #[test]
    fn prompt_height_counts_wrapped_virtual_rows_as_the_layout_draws_them() {
        // The layout starts after the row's indent and gives a TAB one cell.
        for (indent, text, rows) in [(0, "abcdefgh", 2), (2, "abcd", 2), (0, "\tabc", 1)] {
            let question = DecorKind::VirtualLines {
                placement: Placement::Above,
                rows: Arc::from([VRow {
                    indent,
                    text: StyledText::plain(text, None),
                    face: None,
                    extend: false,
                }]),
                wrap: true,
                embed: None,
            };
            assert_eq!(decorated_rows("a", 0..0, question, 4), rows + 1, "{text:?}");
        }
    }
}
