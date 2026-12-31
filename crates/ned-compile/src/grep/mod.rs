// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shared results mode for grep and other location lists. Preserve any list behaviour
//! the buffer already has when the mode starts.

pub mod edit;
pub mod export;
#[cfg(test)]
mod tests;

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ItemKey, KeymapId, ModeId, OptionId};
use ned_core::editor::Editor;
use ned_core::keymap::map::{self, Predicate};
use ned_core::list::align::{self, RowShape};
use ned_core::list::look;
use ned_core::list::{self, EditTarget, Item, ListBehavior, LocusWords, Visit, grammar, target};
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Handle, Value};
use ned_core::{AsyncCx, CmdError, CmdResult, Cx};
use ned_display::MouseButton;
use smallvec::SmallVec;

use crate::buffer::{COMPILATION_MODE, MAX_BUFFER_BYTES, MAX_LINE_COLUMNS, derives_from};
use crate::rich::RICH;

pub use ned_core::list::RESULTS_MODE;

pub const RESULTS_MAP: &str = "results";

struct GrepList {
    inner: Option<Rc<dyn ListBehavior>>,
    list: BufferId,
}

impl ListBehavior for GrepList {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        match &self.inner {
            Some(inner) => inner.visit(cx, buf, item, how),
            None => Box::pin(async move { target::visit_target(&cx, buf, item, how).await }),
        }
    }

    fn up(&self, cx: AsyncCx, buf: BufferId) -> LocalBoxFuture<'static, CmdResult> {
        match &self.inner {
            Some(inner) => inner.up(cx, buf),
            None => Box::pin(async { Err(CmdError::user("Nothing above this list")) }),
        }
    }

    fn refine(&self, cx: AsyncCx, buf: BufferId, item: ItemKey) -> LocalBoxFuture<'static, CmdResult> {
        if cx.read(|r| export::is_export(r.editor(), buf)).unwrap_or(false) {
            return Box::pin(async move { cx.update(|cx| export::refine(cx, buf, item))? });
        }
        match &self.inner {
            Some(inner) => inner.refine(cx, buf, item),
            None => Box::pin(async { Err(CmdError::user("This list cannot be narrowed")) }),
        }
    }

    fn skip(&self, item: &Item) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.skip(item))
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        Some(Rc::new(edit::ResultsEdit::new(self.list)))
    }

    fn locus_words(&self, ed: &Editor, buf: BufferId) -> Option<LocusWords> {
        self.inner.as_ref()?.locus_words(ed, buf)
    }

    fn click(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        match &self.inner {
            Some(inner) => inner.click(cx, buf, item, button, clicks),
            None => Box::pin(async { Ok(false) }),
        }
    }

    /// The item covers only `file:line:`, but clicks anywhere on the row belong to it.
    fn whole_lines(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.whole_lines())
    }
}

/// The behaviour the results mode installed, saved in the buffer so teardown removes only its own.
struct Installed(Rc<dyn ListBehavior>);

fn enable(ed: &mut Editor, b: BufferId) {
    disable(ed, b);
    if ed
        .buffers
        .get(b)
        .is_some_and(|buffer| buffer.items.behavior.is_some())
    {
        return;
    }
    let lines = list::named_behavior(ed, list::LINES_BEHAVIOR);
    give(ed, b, lines, RowShape::Lines);
}

/// Compilation reports missing files instead of opening empty buffers for stale hits.
pub(crate) fn claim_output(ed: &mut Editor, b: BufferId) {
    disable(ed, b);
    let inner: Rc<dyn ListBehavior> = Rc::new(crate::nav::Compilation);
    let behavior: Rc<dyn ListBehavior> = Rc::new(GrepList {
        inner: Some(inner),
        list: b,
    });
    give(ed, b, Some(behavior), RowShape::Grep);
}

fn give(ed: &mut Editor, b: BufferId, behavior: Option<Rc<dyn ListBehavior>>, shape: RowShape) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    if let Some(behavior) = behavior {
        buffer.items.behavior = Some(Rc::clone(&behavior));
        buffer.ext.insert(Installed(behavior));
    }
    align::enable(buffer, shape);
}

/// Another feature may have replaced the mode's behaviour since setup.
fn disable(ed: &mut Editor, b: BufferId) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    align::disable(buffer);
    let Some(Installed(ours)) = buffer.ext.remove::<Installed>() else {
        return;
    };
    buffer.ext.remove::<list::line_targets::LineTargets>();
    if buffer
        .items
        .behavior
        .as_ref()
        .is_some_and(|own| Rc::ptr_eq(own, &ours))
    {
        buffer.items.behavior = None;
    }
}

fn buffer_hook(f: fn(&mut Editor, BufferId)) -> Callback {
    Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, args: &[Value]| {
        if let Some(Value::Handle(Handle::Buffer(b))) = args.first() {
            f(cx.editor(), *b);
        }
        Ok(Value::Nil)
    }))
}

/// Editing needs complete rows. Use list colours even when the tool emits its own.
fn grep_options(reg: &mut Registrar<'_>) -> Vec<(OptionId, Value)> {
    let options = &reg.editor().reg.options;
    [
        (MAX_LINE_COLUMNS.name, Value::Int(0)),
        (MAX_BUFFER_BYTES.name, Value::Int(0)),
        (RICH.name, Value::Bool(false)),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((options.id(name)?, value)))
    .collect()
}

fn results_mode(reg: &mut Registrar<'_>, compilation: ModeId) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(RESULTS_MODE),
        kind: ModeKind::Major,
        parent: Some(compilation),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Results")),
        keymap: KeymapId(0),
        options: grep_options(reg),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: Some(buffer_hook(enable)),
        teardown: Some(buffer_hook(disable)),
        globalize: None,
        owner: reg.unit(),
        doc: Arc::from(
            "Search results: grep's rows, a buffer's matching lines, a symbol's references, the pickers' \
             exports; `\\[locus.next]` and `\\<results>\\[list.next]` walk them, `\\<list>\\[list.edit_toggle]` edits them. \
             Use `\\<results>\\[list.refresh]` to repeat a search or `\\<results>\\[compile.recompile]` to rerun a command.",
        ),
    }
}

/// Without a provider, refresh falls back to recompiling a command or the list binding.
fn reruns(r: &ned_core::keymap::KeyCtx<'_>) -> bool {
    let ed = r.editor();
    let searches = ed.buffers.get(r.buffer()).is_some_and(|b| b.provider.is_some());
    searches && !grammar::editing(r)
}

/// Without a local compile request these keys could act on a compilation elsewhere.
fn runs(r: &ned_core::keymap::KeyCtx<'_>) -> bool {
    if grammar::editing(r) {
        return false;
    }
    let ed = r.editor();
    let buffer = r.buffer();
    let results = ed
        .buffers
        .get(buffer)
        .is_some_and(|b| derives_from(ed, b.major, RESULTS_MODE));
    !results || crate::run::last_request(ed, buffer).is_some()
}

/// Grep output follows the compilation locus walk instead of stepping from point.
fn steps_items(r: &ned_core::keymap::KeyCtx<'_>) -> bool {
    let ed = r.editor();
    !grammar::editing(r) && !crate::buffer::is_output(ed, r.buffer())
}

fn steps_files(r: &ned_core::keymap::KeyCtx<'_>) -> bool {
    let ed = r.editor();
    !grammar::editing(r) && (!crate::buffer::is_output(ed, r.buffer()) || export::is_export(ed, r.buffer()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let compilation = ned_core::mode::named(reg.editor(), COMPILATION_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the compile-output mode is not defined")))?;
    let mode = results_mode(reg, compilation);
    reg.mode(mode)?;
    look::follow_mode(reg, RESULTS_MODE);
    map::define_predicate(reg, "grep.reruns", Predicate::Key(reruns))?;
    map::define_predicate(reg, "results.items", Predicate::Key(steps_items))?;
    map::define_predicate(reg, "results.files", Predicate::Key(steps_files))?;
    map::define_predicate(reg, "compile.runs", Predicate::Key(runs))
}
