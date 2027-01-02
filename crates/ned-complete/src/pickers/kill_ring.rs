// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The kill-ring picker and `edit.yank_pop`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, DecorId, PickerId, Pos, ViewId};
use ned_core::command::{
    Args, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation, Prefix, look_up,
};
use ned_core::keymap::map;
use ned_core::kill::{self, KillEntry};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_text::{DecorKind, DecorScope, Decoration, Gravity, Placement, StyledText, VRow};

use crate::presenter::ghost::{GHOST_FACE, Ghost};
use crate::preview::Preview;
use crate::session::{self, Choice, PickerContext, PickerDef, SessionSpec, SortOrder, pick_named};
use crate::source::fixed::StaticSource;
use crate::source::{Candidate, Category};

pub const NAME: &str = "kill-ring";

fn texts(ed: &Editor) -> Vec<Arc<str>> {
    let mut seen = HashSet::new();
    (0..ed.kill.len())
        .filter_map(|n| ed.kill.get(n))
        .map(KillEntry::joined)
        .filter(|text| seen.insert(Arc::clone(text)))
        .collect()
}

const FOR_SEARCH: &str = "isearch.picking_kill";

/// `isearch.yank_pop` inserts into the search string, so skip the buffer preview.
fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let candidates: Vec<Candidate> = texts(cx.editor()).into_iter().map(Candidate::new).collect();
    if candidates.is_empty() {
        return Err(CmdError::user("Kill ring is empty"));
    }
    let for_search = map::named_predicate(cx.editor(), FOR_SEARCH)
        .is_some_and(|predicate| map::holds_in(cx, &predicate, Some(ctx.view)));
    let preview = (!for_search).then(|| Rc::new(Insertion::new(ctx.view, ctx.buffer)) as Rc<dyn Preview>);
    let source = StaticSource::new(NAME, Category::KillRing, candidates);
    Ok(SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        preview,
        ..SessionSpec::new("Yank from kill-ring: ", Rc::new(source))
    })
}

const LINES_NAMESPACE: &str = "kill-ring.preview";

struct Insertion {
    view: ViewId,
    buffer: BufferId,
    shown: RefCell<Vec<Shown>>,
}

impl Insertion {
    fn new(view: ViewId, buffer: BufferId) -> Self {
        Self {
            view,
            buffer,
            shown: RefCell::default(),
        }
    }
}

struct Shown {
    ghost: Ghost,
    lines: Vec<DecorId>,
}

impl Shown {
    fn remove_lines(&mut self, ed: &mut Editor, buffer: BufferId) {
        if self.lines.is_empty() {
            return;
        }
        let ns = ned_core::decor::namespace(ed, LINES_NAMESPACE);
        ed.flush(buffer);
        if let Some(b) = ed.buffers.get_mut(buffer) {
            for id in self.lines.drain(..) {
                b.derived().decor.remove(ns, id);
            }
        }
    }
}

fn in_view(view: ViewId, range: std::ops::Range<Pos>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::View(view),
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

/// The text after `at` on the original line is concealed and appears at the end of the last row.
fn more_lines(
    ed: &mut Editor,
    view: ViewId,
    buffer: BufferId,
    at: Pos,
    rest: &str,
    after: usize,
) -> Vec<DecorId> {
    let ns = ned_core::decor::namespace(ed, LINES_NAMESPACE);
    let face = ed.reg.faces.id(GHOST_FACE);
    // The first line is already shown by the ghost at point.
    let room = crate::preview::pane_rows(ed, view).saturating_sub(1).max(1) as usize;
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return Vec::new();
    };
    let text = b.text();
    let line_end = text.line_range(text.line_of(at)).end;
    let total = memchr::memchr_iter(b'\n', rest.as_bytes()).count() + 1;
    let visible = if total > room { room - 1 } else { total };
    let mut rows = Vec::new();
    for (i, line) in rest.split('\n').take(visible).enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let shown = if i + 1 == total && (at < line_end || after > 0) {
            Arc::from(format!("{line}{}{}", " ".repeat(after), text.slice(at..line_end)))
        } else {
            Arc::from(line)
        };
        rows.push(preview_row(shown, line.len(), face));
    }
    if total > visible {
        let more = format!("… {} more lines", total - visible);
        let len = more.len();
        rows.push(preview_row(Arc::from(more), len, face));
    }
    let decor = &mut b.derived().decor;
    let mut ids = vec![decor.add(
        ns,
        in_view(
            view,
            at..at,
            DecorKind::VirtualLines {
                placement: Placement::Below,
                rows: rows.into(),
                wrap: true,
                embed: None,
            },
        ),
    )];
    if at < line_end {
        ids.push(decor.add(
            ns,
            in_view(view, at..line_end, DecorKind::Conceal { replacement: None }),
        ));
    }
    ids
}

fn preview_row(text: Arc<str>, styled: usize, face: Option<ned_base::FaceId>) -> VRow {
    let faces = face.map(|f| (0..u32::try_from(styled).unwrap_or(u32::MAX), f));
    VRow {
        indent: 0,
        text: StyledText {
            text,
            faces: faces.into_iter().collect(),
        },
        face: None,
        extend: false,
    }
}

fn preview_lines(text: &Arc<str>) -> (Arc<str>, Option<&str>) {
    match text.split_once('\n') {
        Some((first, rest)) => (Arc::from(first.strip_suffix('\r').unwrap_or(first)), Some(rest)),
        None => (Arc::clone(text), None),
    }
}

impl Preview for Insertion {
    fn quick(&self, _candidate: &Candidate) -> bool {
        true
    }

    fn in_place(&self) -> bool {
        true
    }

    fn show(&self, cx: &mut Cx<'_>, session: PickerId, candidate: &Candidate) -> Result<(), CmdError> {
        self.clear(cx, session);
        let ed = cx.editor();
        let entry = entry_index(ed, &candidate.text)
            .and_then(|n| ed.kill.get(n).cloned())
            .unwrap_or_else(|| KillEntry::text(Arc::clone(&candidate.text)));
        let kill::PastePreview { ranges, parts } = kill::preview(ed, self.view, self.buffer, entry)?;
        if ranges.is_empty() {
            return Ok(());
        }
        let view = &ed.views[self.view];
        let buffer = ed.buffers.get(self.buffer).ok_or(CmdError::Cancelled)?;
        let text = buffer.text();
        let (first, last) = match view.visible.filter(|r| r.version == buffer.version()) {
            Some(r) => (r.first_line, r.last_line),
            None => {
                let at = text.line_of(view.sels.primary().head);
                let rows = crate::preview::pane_rows(ed, self.view);
                (at.saturating_sub(rows), at.saturating_add(rows))
            }
        };
        let start = text.line_range(first).start;
        let end = text.line_range(last).end;
        let common = (parts.len() != ranges.len()).then(|| preview_lines(&candidate.text));
        let from = ranges.partition_point(|p| p.range.end < start);
        for (i, piece) in ranges.into_iter().enumerate().skip(from) {
            let range = piece.range;
            if range.start > end {
                break;
            }
            let (mut first, rest) = common.clone().unwrap_or_else(|| preview_lines(&parts[i]));
            let after = if rest.is_none() { piece.after } else { 0 };
            if piece.before > 0 || after > 0 {
                first = Arc::from(format!(
                    "{}{first}{}",
                    " ".repeat(piece.before),
                    " ".repeat(after)
                ));
            }
            let Some(ghost) = Ghost::show(cx, self.view, range.start, first) else {
                break;
            };
            let ed = cx.editor();
            let mut lines = rest.map_or_else(Vec::new, |s| {
                more_lines(ed, self.view, self.buffer, range.end, s, piece.after)
            });
            if !range.is_empty() {
                let ns = ned_core::decor::namespace(ed, LINES_NAMESPACE);
                let hidden = in_view(self.view, range, DecorKind::Conceal { replacement: None });
                if let Some(b) = ed.buffers.get_mut(self.buffer) {
                    lines.push(b.derived().decor.add(ns, hidden));
                }
            }
            self.shown.borrow_mut().push(Shown { ghost, lines });
        }
        Ok(())
    }

    fn clear(&self, cx: &mut Cx<'_>, _session: PickerId) {
        for mut shown in self.shown.take() {
            shown.remove_lines(cx.editor(), self.buffer);
            shown.ghost.clear(cx.editor());
        }
    }
}

/// For duplicate text, use the first entry from the yank pointer, as [`texts`] does.
fn entry_index(ed: &Editor, text: &str) -> Option<usize> {
    (0..ed.kill.len()).find(|&n| ed.kill.get(n).is_some_and(|e| *e.joined() == *text))
}

fn point_at(ed: &mut Editor, text: &str) -> Option<KillEntry> {
    let n = entry_index(ed, text)?;
    ed.kill.rotate(i64::try_from(n).ok()?).cloned()
}

fn yank_pop(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if core.read(|r| kill::follows_yank(r.editor(), &inv))? {
            // A negative argument moves towards newer kills.
            let n = inv.prefix.numeric();
            return core.update(|cx| kill::yank_pop(cx, &inv, n))?;
        }
        // Text copied in another application is the newest kill.
        let ((), asker) = look_up(&core, &inv, kill::import_clipboard(&core, &inv)).await?;
        let Choice::Candidate(candidate) = pick_named(&core, asker, NAME).await? else {
            return Ok(());
        };
        let swap = matches!(inv.prefix, Prefix::Universal(_));
        let entry = core.update(|cx| {
            let ed = cx.editor();
            kill::destination(ed, &inv)?;
            point_at(ed, &candidate.text).ok_or_else(|| CmdError::user("The entry left the kill ring"))
        })??;
        kill::insert_entry(&core, &inv, entry, swap).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    let mut def = CommandDef::anywhere(
        "edit.yank_pop",
        "Right after a yank, replace the yanked text with the Nth older kill; else yank a kill-ring entry \
         chosen with a preview.",
        Handler::Async(yank_pop),
    )
    .with_flags(CmdFlags::YANK | CmdFlags::REQUIRES_WRITABLE)
    .on_text();
    def.delsel = Some(DelSel::Yank);
    reg.command(def).map(drop)
}

#[cfg(test)]
mod tests {
    use ned_core::buffer::BufferSpec;
    use ned_text::{DecorFilter, SelectionSet, Text};

    use super::*;

    #[test]
    fn an_insertion_preview_uses_point_after_a_pending_edit() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.type_text("word");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            cx.edit(buffer).expect("edit").insert(0, "new ").expect("prefix");
            Insertion::new(view, buffer)
                .show(cx, PickerId::default(), &Candidate::new("!"))
                .expect("preview");
        });
        assert!(h.screen().contains("word!"), "{}", h.screen());
    }

    #[test]
    fn preview_checks_repetition_before_drawing_and_shares_the_visible_text() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let source = "x\n".repeat(10_000);
            let buffer = ed.create_buffer(BufferSpec::scratch("many").with_text(Text::from(source.as_str())));
            ed.show_buffer(view, buffer);
            let mut sels = SelectionSet::new(0);
            sels.extend((1..10_000).map(|i| ned_text::Selection::at(2 * i)));
            ed.views[view].sels = sels;
            let preview = Insertion::new(view, buffer);
            let id = PickerId::default();
            preview
                .show(cx, id, &Candidate::new("Q".repeat(1 << 20)))
                .expect("oversized");
            assert!(preview.shown.borrow().is_empty());
            let small = Candidate::new("shared");
            preview.show(cx, id, &small).expect("visible rows");
            {
                let shown = preview.shown.borrow();
                assert!(!shown.is_empty() && shown.len() < 10_000);
                for row in shown.iter() {
                    assert!(Arc::ptr_eq(
                        &small.text,
                        &row.ghost.shown(cx.editor()).expect("visible ghost")
                    ));
                }
            }
            preview.clear(cx, id);
            let ed = cx.editor();
            assert!(preview.shown.borrow().is_empty());
            assert_eq!(ed.views[view].sels.len(), 10_000);
            assert_eq!(
                ed.buffers.get(buffer).expect("buffer").text().rope().to_string(),
                source
            );
        });
    }

    #[test]
    fn a_preview_keeps_the_unselected_columns_on_both_sides_of_a_tab() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.create_buffer(BufferSpec::scratch("tabs").with_text(Text::from("ab\n\t99\nab")));
            ed.show_buffer(view, buffer);
            let sels = &mut ed.views[view].sels;
            sels.update(|_, s| {
                s.mark = Some(1);
                s.head = 9;
            });
            sels.set_region(ned_text::RegionState::Active);
            sels.set_rect(true);
            let preview = Insertion::new(view, buffer);
            let id = PickerId::default();
            preview.show(cx, id, &Candidate::new("X")).expect("one line");
            let middle = preview.shown.borrow()[1]
                .ghost
                .shown(cx.editor())
                .expect("middle row");
            assert_eq!(&*middle, " X  ");
            preview.show(cx, id, &Candidate::new("X\nY")).expect("two lines");
            let shown = preview.shown.borrow();
            let middle = &shown[1];
            assert_eq!(&*middle.ghost.shown(cx.editor()).expect("middle row"), " X");
            let decor = cx.editor().buffers.get(buffer).expect("buffer").decor();
            let (_, _, lines) = decor.get(middle.lines[0]).expect("preview");
            let DecorKind::VirtualLines { rows, .. } = &lines.kind else {
                panic!("expected virtual lines");
            };
            assert_eq!(&*rows[0].text.text, "Y  99");
        });
    }

    #[test]
    fn a_long_preview_counts_the_lines_that_do_not_fit() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.views[view].buffer;
            ed.flush(buffer);
            let height = crate::preview::pane_rows(ed, view) as usize;
            let ids = more_lines(ed, view, buffer, 0, &"x\n".repeat(10_000), 0);
            let decor = ed.buffers.get(buffer).expect("buffer").decor();
            let (_, _, lines) = decor.get(ids[0]).expect("preview");
            let DecorKind::VirtualLines { rows, .. } = &lines.kind else {
                panic!("expected virtual lines");
            };
            assert_eq!(rows.len(), height.saturating_sub(1).max(1));
            let marker = &rows.last().expect("continuation").text.text;
            assert_eq!(
                marker.as_ref(),
                format!("… {} more lines", 10_001 - (rows.len() - 1))
            );
        });
    }

    #[test]
    fn a_multiline_preview_between_cr_and_lf_starts_before_the_break() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let view = ed.focused_view(ed.focused_frame().expect("frame")).expect("view");
            let buffer = ed.create_buffer(BufferSpec::scratch("crlf").with_text(Text::from("ab\r\ncd")));
            ed.show_buffer(view, buffer);
            ed.views[view].sels = SelectionSet::new(3);
            Insertion::new(view, buffer)
                .show(cx, PickerId::default(), &Candidate::new("one\ntwo"))
                .expect("preview");
            let filter = DecorFilter {
                view: Some(view),
                ..DecorFilter::default()
            };
            let decor = cx.editor().buffers.get(buffer).expect("buffer").decor();
            let ranges: Vec<_> = decor.query(0..4, &filter).map(|(range, _, _)| range).collect();
            assert_eq!(ranges, [2..2, 2..2], "ghost and virtual rows");
            assert_eq!(cx.editor().views[view].sels.primary().head, 3);
        });
    }
}
