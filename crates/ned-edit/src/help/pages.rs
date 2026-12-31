// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The `Help` buffer holds plain text. `ned_core::help_look` draws over it.
//! `buffer.revert` calls [`Again`] for the current page when available.

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ViewId};
use ned_core::AsyncCx;
use ned_core::buffer::{BufferFlags, BufferKind, BufferProvider, BufferSpec, Refresh};
use ned_core::command::{Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::cx::Cx;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::editor::Editor;
use ned_core::event::kinds::EventKind;
use ned_core::keymap::describe::{BindingContext, KeyNames};
use ned_core::keymap::{LayerDef, LayerWhen, layer};
use ned_core::modal::state::StateKind;
use ned_core::mode::activate::set_major;
use ned_core::option::OptionDef;
use ned_core::option::literal::lua_value;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::view::frame::metrics_of;
use ned_core::view::{
    DisplayAction, DisplayParams, Fit, display_beside_list, display_buffer, display_rule, ops,
};
use ned_text::{DecorFilter, DecorKind, DecorScope, Decoration, Gravity, Selection};

use super::reflow::reflow;
use crate::motion::{Landing, move_heads, per_selection};

pub const BUFFER: &str = "Help";
pub const MODE: &str = ned_core::mode::HELP_PAGE;
pub const KIND: &str = "help";
const COMMAND_MAP: &str = "help-page-in-normal";

pub(crate) fn key_names(ed: &Editor, view: Option<ViewId>) -> KeyNames<'_> {
    view.map_or_else(|| KeyNames::here(ed), |view| KeyNames::in_view(ed, view))
}

const HISTORY_LIMIT: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    /// Help search parses titles like `command file.find` to list recent pages.
    pub title: Arc<str>,
    pub text: String,
    pub buttons: Vec<Button>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    /// The bytes of the page's text it covers.
    pub range: Range<usize>,
    pub command: Arc<str>,
    pub args: Vec<Arc<str>>,
}

#[derive(Debug, Default)]
pub struct Writer {
    text: String,
    buttons: Vec<Button>,
}

impl Writer {
    pub fn line(&mut self, text: &str) -> &mut Self {
        self.text.push_str(text);
        self.text.push('\n');
        self
    }

    /// Adds an empty line, unless the page is empty or ends with one.
    pub fn blank(&mut self) -> &mut Self {
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.text.push('\n');
        }
        self
    }

    /// Adds a newline if missing.
    pub fn text(&mut self, text: &str) -> &mut Self {
        self.text.push_str(text);
        if !text.ends_with('\n') {
            self.text.push('\n');
        }
        self
    }

    /// Join soft breaks so the window and preview can wrap independently.
    pub fn doc(&mut self, text: &str) -> &mut Self {
        self.text(&reflow(text).text)
    }

    pub fn push(&mut self, text: &str) -> &mut Self {
        self.text.push_str(text);
        self
    }

    pub fn button(&mut self, label: &str, command: &str, args: &[&str]) -> &mut Self {
        let start = self.text.len();
        self.text.push_str(label);
        self.buttons.push(Button {
            range: start..self.text.len(),
            command: Arc::from(command),
            args: args.iter().map(|&a| Arc::from(a)).collect(),
        });
        self
    }

    /// Button offsets are relative to the start of `line`.
    pub fn line_buttons(&mut self, line: &str, buttons: Vec<Button>) -> &mut Self {
        self.text_buttons(line, buttons)
    }

    /// Button offsets are relative to the start of `text`.
    pub fn text_buttons(&mut self, text: &str, buttons: Vec<Button>) -> &mut Self {
        let at = self.text.len();
        self.buttons.extend(buttons.into_iter().map(|b| Button {
            range: b.range.start + at..b.range.end + at,
            ..b
        }));
        self.text(text)
    }

    pub fn page_text(&mut self, page: &Page) -> &mut Self {
        let at = self.text.len();
        self.buttons.extend(page.buttons.iter().map(|b| Button {
            range: b.range.start + at..b.range.end + at,
            ..b.clone()
        }));
        self.text(&page.text)
    }

    pub fn page(self, title: &str) -> Page {
        Page {
            title: Arc::from(title),
            text: self.text,
            buttons: self.buttons,
        }
    }
}

/// `None` when the subject no longer exists.
pub type Again = Rc<dyn Fn(&AsyncCx) -> Option<Page>>;

#[derive(Clone, Copy)]
enum KeyContext {
    View(ViewId),
    Reference,
}

impl KeyContext {
    fn capture(self, ed: &mut Editor) -> Option<BindingContext> {
        match self {
            Self::View(view) => BindingContext::capture(ed, view),
            Self::Reference => BindingContext::reference(ed),
        }
    }
}

struct Shown {
    described: Option<(BufferId, Arc<str>)>,
    page: Page,
    again: Option<(KeyContext, Again)>,
    context: Option<BindingContext>,
}

#[derive(Default)]
struct History {
    buffer: Option<BufferId>,
    pages: Vec<Shown>,
    at: usize,
}

struct Redescribe;

impl BufferProvider for Redescribe {
    fn refresh(&self, core: AsyncCx, _buf: BufferId, _why: Refresh) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            let again = core.read(|r| {
                let history = r.editor().ext.get::<History>()?;
                history
                    .pages
                    .get(history.at)?
                    .again
                    .as_ref()
                    .map(|(_, again)| Rc::clone(again))
            })?;
            let page = again.and_then(|again| again(&core));
            core.update(|cx| {
                let history = cx.editor().ext.get_or_default::<History>();
                let Some(shown) = history.pages.get_mut(history.at) else {
                    return Err(CmdError::user("No help page"));
                };
                if let Some(page) = page {
                    shown.page = page;
                }
                let page = shown.page.clone();
                render(cx, &page, Showing::ByRules)
            })?
        })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("help pages")
    }
}

pub fn value_text(value: &Value) -> String {
    match value {
        Value::Handle(handle) => format!("{handle:?}"),
        Value::Script(_) => "a Lua value".to_owned(),
        _ => lua_value(value),
    }
}

/// For display only. Use [`value_text`] for values that must be read back without units.
pub fn option_value_text(def: &OptionDef, value: &Value) -> String {
    match value {
        Value::Int(i) => def.unit.show(*i),
        _ => value_text(value),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Showing {
    ByRules,
    /// Keep the list visible even if a display rule would cover it.
    BesideList {
        select: bool,
    },
    In(ViewId),
}

pub fn show(cx: &mut Cx<'_>, page: Page) -> CmdResult {
    push(cx, page, None, Showing::ByRules)
}

pub fn show_again(cx: &mut Cx<'_>, view: ViewId, page: Page, again: Again) -> CmdResult {
    push(cx, page, Some((KeyContext::View(view), again)), Showing::ByRules)
}

pub(crate) fn show_reference(cx: &mut Cx<'_>, page: Page, again: Again) -> CmdResult {
    push(cx, page, Some((KeyContext::Reference, again)), Showing::ByRules)
}

/// Describes a buffer whose name may change while the page is open.
pub(crate) fn describe_buffer(
    cx: &mut Cx<'_>,
    view: ViewId,
    page: Page,
    again: Again,
    id: BufferId,
) -> CmdResult {
    show_again(cx, view, page, again)?;
    let ed = cx.editor();
    let described = ed.buffers.get(id).map(|b| (id, b.name().clone()));
    let history = ed.ext.get_or_default::<History>();
    history.pages[history.at].described = described;
    Ok(())
}

fn push(cx: &mut Cx<'_>, page: Page, again: Option<(KeyContext, Again)>, showing: Showing) -> CmdResult {
    render(cx, &page, showing)?;
    let context = again.as_ref().and_then(|(keys, _)| keys.capture(cx.editor()));
    let history = cx.editor().ext.get_or_default::<History>();
    history.pages.truncate(history.at + 1);
    history.pages.push(Shown {
        page,
        again,
        context,
        described: None,
    });
    if history.pages.len() > HISTORY_LIMIT {
        history.pages.remove(0);
    }
    history.at = history.pages.len() - 1;
    Ok(())
}

/// Newest first, each title once.
pub(crate) fn recent(ed: &Editor) -> Vec<Arc<str>> {
    let Some(history) = ed.ext.get::<History>() else {
        return Vec::new();
    };
    let mut titles: Vec<Arc<str>> = Vec::new();
    for shown in history.pages.iter().rev() {
        if !titles.contains(&shown.page.title) {
            titles.push(Arc::clone(&shown.page.title));
        }
    }
    titles
}

pub(crate) fn show_made(
    core: &AsyncCx,
    view: ViewId,
    again: Again,
    missing: impl FnOnce() -> CmdError,
) -> CmdResult {
    show_made_as(core, view, again, missing, Showing::ByRules)
}

pub(crate) fn show_made_as(
    core: &AsyncCx,
    view: ViewId,
    again: Again,
    missing: impl FnOnce() -> CmdError,
    showing: Showing,
) -> CmdResult {
    let page = again(core).ok_or_else(missing)?;
    core.update(|cx| push(cx, page, Some((KeyContext::View(view), again)), showing))?
}

pub(crate) fn help_buffer(cx: &mut Cx<'_>) -> Result<BufferId, CmdError> {
    if let Some(buf) = cx.editor().ext.get::<History>().and_then(|h| h.buffer)
        && cx.editor().buffers.get(buf).is_some()
    {
        return Ok(buf);
    }
    let mode = ned_core::mode::named(cx.editor(), MODE)
        .ok_or_else(|| CmdError::user("The help-page mode is not defined"))?;
    let spec = BufferSpec::new(BUFFER, BufferKind::Special)
        .tool(KIND)
        .with_flags(BufferFlags::READ_ONLY);
    let buf = cx.editor().create_singleton(spec);
    if let Some(b) = cx.editor().buffers.get_mut(buf) {
        b.provider = Some(Rc::new(Redescribe));
        cx.editor().ext.get_or_default::<History>().buffer = Some(buf);
    }
    set_major(cx, buf, mode).map_err(|e| CmdError::user(e.to_string()))?;
    cx.emit(EventKind::BufferCreated, Some(buf), Vec::new());
    Ok(buf)
}

fn display_page(cx: &mut Cx<'_>, buf: BufferId) -> Option<ViewId> {
    let frame = cx.editor().focused_frame()?;
    let metrics = metrics_of(cx, frame);
    let ed = cx.editor();
    let f = ed.frames.get(frame)?;
    if f.areas(&metrics).echo.row > f.windows_min(f.tab(), &metrics)
        || display_rule::matching(ed, buf)
            .is_some_and(|(action, params)| action != DisplayAction::BottomPopup || !params.select)
    {
        return display_buffer(cx, buf, DisplayAction::BottomPopup, DisplayParams::POPUP);
    }

    // A zero-row popup yields focus to the file. Keep the caller's view intact
    // even when it is a hidden tool that ordinary buffer cycling would skip.
    let selected = f.tab()?.selected;
    if ed.views.get(selected)?.buffer == buf
        && ops::cells_of(ed, selected, &metrics).is_some_and(|cells| cells.rows > 0 && cells.cols > 0)
    {
        return Some(selected);
    }
    ops::temporary_tab(ed, frame, buf)
}

fn render(cx: &mut Cx<'_>, page: &Page, showing: Showing) -> CmdResult {
    let buf = help_buffer(cx)?;
    write_page(cx, buf, page)?;
    match showing {
        Showing::ByRules => display_page(cx, buf),
        Showing::BesideList { select } => {
            // Keep the same placement as `list::target::show`.
            let params = DisplayParams {
                height: Fit::ContentRows { max_rows: 25 },
                select,
                no_other_window: false,
                dedicated: false,
            };
            display_beside_list(cx, buf, params)
        }
        Showing::In(view) => Some(cx.editor().show_buffer(view, buf)),
    };
    let views: Vec<ViewId> = cx
        .editor()
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf)
        .map(|(id, _)| id)
        .collect();
    for view in views {
        if let Some(v) = cx.editor().views.get_mut(view) {
            let primary = v.sels.primary_index();
            v.sels.set(primary, Selection::at(0));
        }
    }
    Ok(())
}

/// Updates changed lines so a reader keeps their place when a key name changes.
fn write_page(cx: &mut Cx<'_>, buf: BufferId, page: &Page) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let Some(b) = ed.buffers.get(buf) else {
        return Err(CmdError::user("No Help buffer"));
    };
    let text = ned_text::Text::from(with_blank_end(&page.text).as_ref());
    let changes = ned_core::files::diff::reload_change(b.text(), &text, &ned_base::CancelToken::detached())
        .map_err(|_| CmdError::Cancelled)?;
    {
        let mut tx = cx
            .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|e| CmdError::user(e.to_string()))?;
        for edit in changes.edits().iter().rev() {
            tx.replace(edit.at.clone(), &edit.text)
                .map_err(|e| CmdError::user(e.to_string()))?;
        }
    }
    ned_core::help_look::decorate(cx, buf);
    put_buttons(cx.editor(), buf, &page.buttons);
    Ok(())
}

fn refresh_keys(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    let Some(history) = ed.ext.get::<History>() else {
        return;
    };
    let Some(buf) = history.buffer.filter(|&b| ed.view_showing(b).is_some()) else {
        return;
    };
    let Some(shown) = history.pages.get(history.at) else {
        return;
    };
    let Some((keys, again)) = shown.again.clone() else {
        return;
    };
    let old = shown.context.clone();
    let old_subject = shown.described.clone();
    let described = shown
        .described
        .as_ref()
        .and_then(|(id, _)| ed.buffers.get(*id).map(|b| (*id, b.name().clone())));
    let context = keys.capture(ed);
    if context == old && described == old_subject {
        return;
    }
    let history = ed.ext.get_or_default::<History>();
    history.pages[history.at].context = context;
    history.pages[history.at].described = described;
    cx.spawn(
        ned_core::runtime::task::TaskScope::QuitScoped,
        "help.keys",
        move |core| {
            Box::pin(async move {
                let Some(page) = again(&core) else { return };
                let _ = core.update(|cx| {
                    let history = cx.editor().ext.get_or_default::<History>();
                    let Some(shown) = history.pages.get_mut(history.at) else {
                        return;
                    };
                    if shown.again.as_ref().is_some_and(|(_, f)| Rc::ptr_eq(f, &again)) && shown.page != page
                    {
                        if let Err(err) = write_page(cx, buf, &page) {
                            cx.editor().report_error("Help", &err);
                            return;
                        }
                        let history = cx.editor().ext.get_or_default::<History>();
                        history.pages[history.at].page = page;
                    }
                });
            })
        },
    );
}

const BUTTONS: &str = "help-buttons";

fn put_buttons(ed: &mut Editor, buf: BufferId, buttons: &[Button]) {
    ed.flush(buf);
    let ns = ned_core::decor::namespace(ed, BUTTONS);
    let decorations = buttons
        .iter()
        .map(|b| Decoration {
            range: b.range.clone(),
            kind: DecorKind::Button {
                command: Arc::clone(&b.command),
                args: Some(Arc::from(args_json(&b.args))),
            },
            priority: 10,
            scope: DecorScope::Buffer,
            gravity: (Gravity::Right, Gravity::Left),
            evaporate: true,
            data: None,
        })
        .collect();
    if let Some(b) = ed.buffers.get_mut(buf) {
        b.derived().decor.replace(ns, None, decorations);
    }
}

/// Button spans expect a JSON array of strings.
fn args_json(args: &[Arc<str>]) -> String {
    serde_json::Value::Array(
        args.iter()
            .map(|a| serde_json::Value::String(a.to_string()))
            .collect(),
    )
    .to_string()
}

/// Leave space between the last line and the window edge.
fn with_blank_end(text: &str) -> Cow<'_, str> {
    if text.is_empty() || text.ends_with("\n\n") {
        Cow::Borrowed(text)
    } else if text.ends_with('\n') {
        Cow::Owned(format!("{text}\n"))
    } else {
        Cow::Owned(format!("{text}\n\n"))
    }
}

fn step(cx: &mut Cx<'_>, older: bool) -> CmdResult {
    let history = cx.editor().ext.get_or_default::<History>();
    let at = if older {
        history.at.checked_sub(1)
    } else {
        Some(history.at + 1).filter(|&at| at < history.pages.len())
    };
    let Some(at) = at else {
        let end = if older {
            "No previous help page"
        } else {
            "No next help page"
        };
        return Err(CmdError::user(end));
    };
    history.at = at;
    let page = history.pages[at].page.clone();
    render(cx, &page, Showing::ByRules)
}

fn back(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, true)
}

fn forward(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    step(cx, false)
}

fn move_link(cx: &mut Cx<'_>, inv: &Invocation, forward: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    // Like button.press, use live ranges. The shared button priority gives us text order.
    let filter = DecorFilter {
        namespaces: Some(vec![ned_core::decor::namespace(ed, BUTTONS)]),
        ..Default::default()
    };
    let buffer = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No Help buffer"))?;
    let links: Vec<_> = buffer
        .decor()
        .query(0..buffer.text().len(), &filter)
        .map(|(range, ..)| range)
        .collect();
    if links.is_empty() {
        return Err(CmdError::user("No links on this help page"));
    }
    move_heads(cx, inv, |_, sel| {
        let index = if forward {
            links.partition_point(|link| link.start <= sel.head) % links.len()
        } else {
            links
                .partition_point(|link| link.end <= sel.head)
                .checked_sub(1)
                .unwrap_or(links.len() - 1)
        };
        Landing::At(links[index].start)
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::session::restore::register_singleton(reg, KIND);
    reg.background("help.keys", refresh_keys);
    let keymap = reg.keymap(COMMAND_MAP);
    let mode = ned_core::mode::named(reg.editor(), MODE).ok_or_else(|| RegisterError::Unknown {
        what: "mode",
        name: Arc::from(MODE),
    })?;
    layer::register(
        reg,
        LayerDef {
            name: Arc::from(COMMAND_MAP),
            priority: layer::priority::STATE + 1,
            keymap,
            when: LayerWhen::MajorState(mode, StateKind::Command),
            owner: Default::default(),
            registered: 0,
        },
    )?;
    for (name, doc, handler) in [
        (
            "help.next_link",
            "In a help page, move to the next link, wrapping to the first.",
            Handler::Sync(|cx, inv, _| move_link(cx, inv, true)),
        ),
        (
            "help.previous_link",
            "In a help page, move to the previous link, wrapping to the last.",
            Handler::Sync(|cx, inv, _| move_link(cx, inv, false)),
        ),
    ] {
        reg.command(per_selection(
            CommandDef::at(StaticPlace::Modes(&[MODE]), name, doc, handler)
                .with_flags(CmdFlags::SHIFT_SELECT),
        ))?;
    }
    reg.command(CommandDef::at(
        StaticPlace::Modes(&[MODE]),
        "help.back",
        "In a help page (such as `help.describe_command`'s): show the previous page of the help history.",
        Handler::Sync(back),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&[MODE]),
        "help.forward",
        "In a help page (such as `help.describe_command`'s): show the next page of the help history.",
        Handler::Sync(forward),
    ))?;
    Ok(())
}
