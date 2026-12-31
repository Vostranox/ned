// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Language-server documentation, signature help and hierarchies at point.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{Either, LocalBoxFuture, join3, select};
use ned_base::{BufferId, CancelToken, FaceId, Pos, SubId, TimerId, UnitId, ViewId};
use ned_core::buffer::{BufferKind, BufferSpec};
use ned_core::command::args::Args;
use ned_core::decor::icon::Icon;
use ned_core::edit::{Caps, Origin};
use ned_core::event::{EventKind, Scope};
use ned_core::face::{FaceSpec, Weight, ensure_face};
use ned_core::list::{FileRef, Target};
use ned_core::mode::activate::set_major;
use ned_core::option::opt;
use ned_core::prompt::echo::{EchoLine, flash_styled};
use ned_core::redisplay::modeline::icon_text;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::value::Handle;
use ned_core::view::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, Callback, CmdError, CmdResult, CommandDef, Cx, Editor, Handler, Invocation, Value};
use ned_lsp::lsp_types::{
    self, CallHierarchyItem, Documentation, HoverContents, MarkedString, ParameterLabel, SignatureHelp,
    SymbolKind, TypeHierarchyItem, request as req,
};
use ned_lsp::{LspError, PositionEncoding, Uri};
use ned_text::{Decoration, SelectionSet};
use smallvec::{SmallVec, smallvec};

use crate::attach::{self, Prepared, lsp_error};
use crate::definitions::DefinitionItem;
use crate::moved::{self, Moves};
use crate::util::{provider_enabled, subscription, symbol_char};

ned_core::declare_options! {
    /// Whether point resting in a buffer a language server manages shows what the server says about it. Half
    /// a second after point stops, the echo area shows the signature of the call around point, else the first
    /// line of the symbol's documentation; the symbol's occurrences are highlighted, and a lightbulb says
    /// that the server has code actions there (`lsp.code_actions`). `lsp.hover` and `lsp.signature` show the
    /// same on demand.
    pub AT_POINT: bool = "lsp.at_point", default false, scopes GLOBAL, flags PERSIST, example true,
        apply at_point_changed;
}

pub const BUFFER: &str = "hover";

const KIND: &str = "hover";

const NAMESPACE: &str = "lsp-highlight";

const HIGHLIGHT_FACE: &str = "lsp-highlight";

const PARAMETER_FACE: &str = "lsp-active-parameter";

const DELAY: Duration = Duration::from_millis(500);

pub const LIGHTBULB: Icon = Icon::new("lightbulb", "\u{f0eb}", "*");

#[derive(Default)]
struct AtPoint {
    timer: Option<TimerId>,
    asking: Option<CancelToken>,
    /// The range is the symbol at point.
    highlighted: Option<(BufferId, Range<Pos>)>,
    /// Buffer and line with code actions.
    actions: Option<(BufferId, u32)>,
}

/// Subscribe only while enabled to avoid an extra event turn per key.
struct Watch {
    unit: UnitId,
    sub: Option<SubId>,
}

fn at_point_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let on = args.first().and_then(Value::as_bool).unwrap_or(false);
    let ed = cx.editor();
    let Some(watch) = ed.ext.get_mut::<Watch>() else {
        return Ok(Value::Nil);
    };
    match (on, watch.sub.take()) {
        (true, None) => {
            let sub = subscription(
                watch.unit,
                Scope::Global,
                EventKind::ViewSelectionChanged,
                on_moved,
            );
            let id = ed.subscribe(sub);
            if let Some(watch) = ed.ext.get_mut::<Watch>() {
                watch.sub = Some(id);
            }
        }
        (false, Some(sub)) => {
            ed.reg.subscriptions.remove(sub);
            if let Some(armed) = state(ed).timer.take() {
                ed.timers.cancel(armed);
            }
            if let Some(asking) = state(ed).asking.take() {
                asking.cancel();
            }
            state(ed).actions = None;
            clear_highlights(ed);
        }
        (_, kept) => watch.sub = kept,
    }
    Ok(Value::Nil)
}

pub fn lightbulb(ed: &Editor, b: BufferId) -> bool {
    ed.ext
        .get::<AtPoint>()
        .and_then(|state| state.actions)
        .is_some_and(|(buffer, _)| buffer == b)
}

fn hover_text(contents: HoverContents) -> String {
    let marked = |m: MarkedString| match m {
        MarkedString::String(text) => text,
        MarkedString::LanguageString(code) => format!("```{}\n{}\n```", code.language, code.value),
    };
    match contents {
        HoverContents::Scalar(m) => marked(m),
        HoverContents::Array(all) => all.into_iter().map(marked).collect::<Vec<_>>().join("\n\n"),
        HoverContents::Markup(markup) => markup.value,
    }
}

fn first_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))
}

fn active_signature(help: &SignatureHelp) -> Option<&lsp_types::SignatureInformation> {
    help.signatures
        .get(help.active_signature.unwrap_or(0) as usize)
        .or_else(|| help.signatures.first())
}

/// The active parameter's range is in bytes.
/// LSP parameter offsets count UTF-16 units even when the document uses another encoding.
fn signature_line(help: &SignatureHelp) -> Option<(String, Option<Range<usize>>)> {
    let signature = active_signature(help)?;
    let label = signature.label.clone();
    let active = signature.active_parameter.or(help.active_parameter);
    let parameter = active.and_then(|n| signature.parameters.as_ref()?.get(n as usize));
    let range = parameter.and_then(|p| match &p.label {
        ParameterLabel::Simple(name) if !name.is_empty() => parameter_in(&label, name),
        ParameterLabel::Simple(_) => None,
        ParameterLabel::LabelOffsets([from, to]) => {
            Some(utf16_to_byte(&label, *from)?..utf16_to_byte(&label, *to)?)
        }
    });
    Some((label, range))
}

/// Skip the function name and prefer a whole identifier to a substring.
fn parameter_in(label: &str, name: &str) -> Option<Range<usize>> {
    let from = label.find('(').map_or(0, |open| open + 1);
    let mut first = None;
    for (offset, _) in label[from..].match_indices(name) {
        let range = from + offset..from + offset + name.len();
        let apart = !(name.starts_with(symbol_char) && label[..range.start].ends_with(symbol_char))
            && !(name.ends_with(symbol_char) && label[range.end..].starts_with(symbol_char));
        if apart {
            return Some(range);
        }
        first.get_or_insert(range);
    }
    first
}

fn utf16_to_byte(text: &str, units: u32) -> Option<usize> {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        if seen >= units {
            return Some(at);
        }
        seen += u32::try_from(c.len_utf16()).ok()?;
    }
    (seen >= units).then_some(text.len())
}

fn documentation(doc: Option<&Documentation>) -> Option<&str> {
    match doc? {
        Documentation::String(text) => Some(text),
        Documentation::MarkupContent(markup) => Some(&markup.value),
    }
}

pub(crate) fn calls_enabled(caps: &lsp_types::ServerCapabilities) -> bool {
    matches!(
        &caps.call_hierarchy_provider,
        Some(
            lsp_types::CallHierarchyServerCapability::Simple(true)
                | lsp_types::CallHierarchyServerCapability::Options(_)
        )
    )
}

pub(crate) fn hover_enabled(caps: &lsp_types::ServerCapabilities) -> bool {
    matches!(
        &caps.hover_provider,
        Some(
            lsp_types::HoverProviderCapability::Simple(true) | lsp_types::HoverProviderCapability::Options(_)
        )
    )
}

async fn hover(prepared: &Prepared, at: Pos, cancel: &CancelToken) -> Result<Option<String>, LspError> {
    let params = lsp_types::HoverParams {
        text_document_position_params: prepared.at(at),
        work_done_progress_params: Default::default(),
    };
    let answer = prepared
        .server
        .request::<req::HoverRequest>(params, cancel)
        .await?;
    Ok(answer
        .map(|h| hover_text(h.contents))
        .filter(|text| !text.trim().is_empty()))
}

async fn signature(
    prepared: &Prepared,
    at: Pos,
    cancel: &CancelToken,
) -> Result<Option<SignatureHelp>, CmdError> {
    let params = lsp_types::SignatureHelpParams {
        context: None,
        text_document_position_params: prepared.at(at),
        work_done_progress_params: Default::default(),
    };
    prepared
        .server
        .request::<req::SignatureHelpRequest>(params, cancel)
        .await
        .map(|help| help.filter(|h| !h.signatures.is_empty()))
        .map_err(|err| lsp_error(&err))
}

fn show_doc(cx: &mut Cx<'_>, text: &str) -> CmdResult {
    let ed = cx.editor();
    let buf = ed.create_singleton(BufferSpec::new(BUFFER, BufferKind::Special).tool(KIND));
    ed.flush(buf);
    let len = ed.buffers.get(buf).map_or(0, |b| b.text().len());
    {
        let mut tx = cx
            .edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(|e| CmdError::user(e.to_string()))?;
        tx.delete(0..len).map_err(|e| CmdError::user(e.to_string()))?;
        tx.insert(0, text).map_err(|e| CmdError::user(e.to_string()))?;
    }
    if let Some(markdown) = ned_core::mode::named(cx.editor(), "markdown") {
        set_major(cx, buf, markdown).map_err(|e| CmdError::user(e.to_string()))?;
    }
    let params = DisplayParams {
        select: false,
        ..DisplayParams::POPUP
    };
    let view = display_buffer(cx, buf, DisplayAction::BottomPopup, params)
        .ok_or_else(|| CmdError::user("No window to show the documentation in"))?;
    if let Some(v) = cx.editor().views.get_mut(view) {
        v.sels = SelectionSet::new(0);
    }
    Ok(())
}

fn hover_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let start = crate::definitions::origin(&core, &inv)?;
        let prepared = attach::prepare(&core, inv.buffer, &inv.cancel).await?;
        crate::definitions::check_origin(&core, &inv, start)?;
        let at = start.0;
        let offered = prepared
            .server
            .capabilities()
            .is_some_and(|caps| hover_enabled(&caps));
        if !offered {
            return Err(CmdError::user("No documentation at point"));
        }
        let activity = attach::waiting(&core, &prepared.server, "documentation")?;
        let text = crate::lookup::lookup(
            &core,
            &prepared.server,
            "documentation",
            hover(&prepared, at, &inv.cancel),
            Option::is_none,
        )
        .await?
        .ok_or_else(|| CmdError::user("No documentation at point"))?;
        drop(activity);
        crate::definitions::check_origin(&core, &inv, start)?;
        core.update(|cx| show_doc(cx, &text))?
    })
}

fn signature_echo(help: &SignatureHelp, parameter: FaceId, bulb: Option<&str>) -> Option<EchoLine> {
    let (label, active) = signature_line(help)?;
    let mut text = bulb.map_or_else(String::new, |bulb| format!("{bulb} "));
    let offset = text.len();
    text.push_str(&label);
    let faces = active
        .map(|active| (offset + active.start..offset + active.end, parameter))
        .into_iter()
        .collect();
    let doc = active_signature(help)
        .and_then(|s| documentation(s.documentation.as_ref()))
        .and_then(first_line);
    if let Some(doc) = doc {
        text.push_str(": ");
        text.push_str(doc);
    }
    Some(EchoLine {
        text,
        faces,
        right: None,
        tag: None,
    })
}

fn plain_echo(text: &str, bulb: Option<&str>) -> EchoLine {
    EchoLine {
        text: bulb.map_or_else(|| text.to_owned(), |bulb| format!("{bulb} {text}")),
        faces: Vec::new(),
        right: None,
        tag: None,
    }
}

fn echo(ed: &mut Editor, line: EchoLine) {
    if let Some(frame) = ed.focused_frame() {
        flash_styled(ed, frame, line);
    }
}

fn signature_command(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let start = crate::definitions::origin(&core, &inv)?;
        let prepared = attach::prepare(&core, inv.buffer, &inv.cancel).await?;
        crate::definitions::check_origin(&core, &inv, start)?;
        let at = start.0;

        let activity = attach::waiting(&core, &prepared.server, "signature")?;
        let help = signature(&prepared, at, &inv.cancel)
            .await?
            .ok_or_else(|| CmdError::user("No signature at point"))?;
        drop(activity);
        crate::definitions::check_origin(&core, &inv, start)?;
        core.update(|cx| {
            let ed = cx.editor();
            let face = ensure_face(ed, PARAMETER_FACE);
            if let Some(line) = signature_echo(&help, face, None) {
                echo(ed, line);
            }
        })?;
        Ok(())
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relation {
    Caller,
    Callee,
    Supertype,
    Subtype,
}

impl Relation {
    fn word(self) -> &'static str {
        match self {
            Relation::Caller => "called by",
            Relation::Callee => "calls",
            Relation::Supertype => "supertype",
            Relation::Subtype => "subtype",
        }
    }
}

struct HierarchyItem<'a> {
    name: &'a str,
    kind: SymbolKind,
    detail: Option<&'a str>,
    uri: &'a lsp_types::Uri,
    range: lsp_types::Range,
}

impl<'a> From<&'a CallHierarchyItem> for HierarchyItem<'a> {
    fn from(item: &'a CallHierarchyItem) -> Self {
        HierarchyItem {
            name: &item.name,
            kind: item.kind,
            detail: item.detail.as_deref(),
            uri: &item.uri,
            range: item.selection_range,
        }
    }
}

impl<'a> From<&'a TypeHierarchyItem> for HierarchyItem<'a> {
    fn from(item: &'a TypeHierarchyItem) -> Self {
        HierarchyItem {
            name: &item.name,
            kind: item.kind,
            detail: item.detail.as_deref(),
            uri: &item.uri,
            range: item.selection_range,
        }
    }
}

fn hierarchy_item(
    relation: Relation,
    item: HierarchyItem<'_>,
    moves: &Moves,
    encoding: PositionEncoding,
) -> Option<DefinitionItem> {
    let path = Uri::from(item.uri).to_file_path()?;
    let range = moves.range(&path, encoding, item.range)?;
    let mut summary = format!("{} ", relation.word());
    let start = summary.len();
    summary.push_str(item.name);
    let end = summary.len();
    let what = item
        .detail
        .filter(|d| !d.is_empty())
        .unwrap_or(kind_name(item.kind));
    summary.push_str(&format!(" ({what})"));
    let to_u32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Some(DefinitionItem {
        target: Target::Location {
            file: FileRef::Path(path),
            at: attach::loc_pos(range.start, encoding),
            end: Some(attach::loc_pos(range.end, encoding)),
        },
        summary: Arc::from(summary),
        matched: smallvec![to_u32(start)..to_u32(end)],
    })
}

fn kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::FUNCTION => "function",
        SymbolKind::METHOD => "method",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::CLASS => "class",
        SymbolKind::STRUCT => "struct",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::ENUM => "enum",
        _ => "symbol",
    }
}

fn call_hierarchy(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let start = crate::definitions::origin(&core, &inv)?;
        let prepared = attach::prepare(&core, inv.buffer, &inv.cancel).await?;
        crate::definitions::check_origin(&core, &inv, start)?;
        let offered = prepared
            .server
            .capabilities()
            .is_some_and(|caps| calls_enabled(&caps));
        if !offered {
            return Err(CmdError::user(format!(
                "{} shows no call hierarchy",
                prepared.server.name()
            )));
        }
        let at = start.0;

        let activity = attach::waiting(&core, &prepared.server, "call hierarchy")?;
        let server = &prepared.server;
        let params = lsp_types::CallHierarchyPrepareParams {
            text_document_position_params: prepared.at(at),
            work_done_progress_params: Default::default(),
        };
        let root = server
            .request::<req::CallHierarchyPrepare>(params, &inv.cancel)
            .await
            .map_err(|err| lsp_error(&err))?
            .unwrap_or_default()
            .into_iter()
            .next()
            .ok_or_else(|| CmdError::user("No call hierarchy at point"))?;
        let incoming = lsp_types::CallHierarchyIncomingCallsParams {
            item: root.clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let (callers, calling) =
            moved::ask::<req::CallHierarchyIncomingCalls>(&core, server, incoming, &inv.cancel).await?;
        let outgoing = lsp_types::CallHierarchyOutgoingCallsParams {
            item: root,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let (callees, called) =
            moved::ask::<req::CallHierarchyOutgoingCalls>(&core, server, outgoing, &inv.cancel).await?;
        let (calling, called) = core.update(|cx| (calling.moves(cx.editor()), called.moves(cx.editor())))?;
        let encoding = prepared.encoding;
        let items: Vec<DefinitionItem> =
            callers
                .iter()
                .flatten()
                .filter_map(|call| hierarchy_item(Relation::Caller, (&call.from).into(), &calling, encoding))
                .chain(callees.iter().flatten().filter_map(|call| {
                    hierarchy_item(Relation::Callee, (&call.to).into(), &called, encoding)
                }))
                .collect();
        if items.is_empty() {
            return Err(CmdError::user("No calls to or from the symbol at point"));
        }
        drop(activity);
        crate::definitions::check_origin(&core, &inv, start)?;
        crate::definitions::present(&core, &inv, items, "Call hierarchy").await
    })
}

fn type_hierarchy(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let start = crate::definitions::origin(&core, &inv)?;
        let prepared = attach::prepare(&core, inv.buffer, &inv.cancel).await?;
        crate::definitions::check_origin(&core, &inv, start)?;
        let at = start.0;

        let activity = attach::waiting(&core, &prepared.server, "type hierarchy")?;
        let server = &prepared.server;
        let params = lsp_types::TypeHierarchyPrepareParams {
            text_document_position_params: prepared.at(at),
            work_done_progress_params: Default::default(),
        };
        let root = server
            .request::<req::TypeHierarchyPrepare>(params, &inv.cancel)
            .await
            .map_err(|err| lsp_error(&err))?
            .unwrap_or_default()
            .into_iter()
            .next()
            .ok_or_else(|| CmdError::user("No type hierarchy at point"))?;
        let up = lsp_types::TypeHierarchySupertypesParams {
            item: root.clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let (supertypes, above) =
            moved::ask::<req::TypeHierarchySupertypes>(&core, server, up, &inv.cancel).await?;
        let down = lsp_types::TypeHierarchySubtypesParams {
            item: root,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let (subtypes, below) =
            moved::ask::<req::TypeHierarchySubtypes>(&core, server, down, &inv.cancel).await?;
        let (above, below) = core.update(|cx| (above.moves(cx.editor()), below.moves(cx.editor())))?;
        let encoding = prepared.encoding;
        let items: Vec<DefinitionItem> = supertypes
            .iter()
            .flatten()
            .filter_map(|item| hierarchy_item(Relation::Supertype, item.into(), &above, encoding))
            .chain(
                subtypes
                    .iter()
                    .flatten()
                    .filter_map(|item| hierarchy_item(Relation::Subtype, item.into(), &below, encoding)),
            )
            .collect();
        if items.is_empty() {
            return Err(CmdError::user("No supertypes or subtypes of the type at point"));
        }
        drop(activity);
        crate::definitions::check_origin(&core, &inv, start)?;
        crate::definitions::present(&core, &inv, items, "Type hierarchy").await
    })
}

fn state(ed: &mut Editor) -> &mut AtPoint {
    ed.ext.get_or_default::<AtPoint>()
}

fn clear_highlights(ed: &mut Editor) {
    let Some((b, _)) = state(ed).highlighted.take() else {
        return;
    };
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    ed.flush(b);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.derived().decor.replace(ns, None, Vec::new());
    }
}

/// Highlights follow the symbol, but the lightbulb stays until point leaves the line.
/// Output scrolling in another window must not reset the selected window's timer.
fn on_moved(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let due = cx.services().clock.now() + DELAY;
    let ed = cx.editor();
    let selected = ed.focused_frame().and_then(|f| ed.focused_view(f));
    if let Some(Value::Handle(Handle::View(moved))) = args.get(1)
        && Some(*moved) != selected
    {
        return Ok(Value::Nil);
    }
    let on = opt(ed, AT_POINT, BufferId::default(), ViewId::default());
    let here = selected
        .and_then(|v| ed.views.get(v))
        .map(|v| (v.buffer, v.sels.primary().head));
    let line = here.and_then(|(b, at)| Some((b, ed.buffers.get(b)?.text().line_of(at))));
    if let Some(armed) = state(ed).timer.take() {
        ed.timers.cancel(armed);
    }
    let st = state(ed);
    if let Some(asking) = st.asking.take() {
        asking.cancel();
    }
    if st.actions != line {
        st.actions = None;
    }
    let inside = match (&st.highlighted, here) {
        (Some((hb, range)), Some((b, at))) => *hb == b && range.start <= at && at <= range.end,
        _ => false,
    };
    if !inside || !on {
        clear_highlights(ed);
    }
    if on {
        let timer = ed.timers.add(due, None, Callback::Rust(Rc::new(rested)));
        state(ed).timer = Some(timer);
    }
    Ok(Value::Nil)
}

fn rested(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    state(ed).timer = None;
    let Some(view) = ed.focused_frame().and_then(|f| ed.focused_view(f)) else {
        return Ok(Value::Nil);
    };
    let Some((b, at)) = ed.views.get(view).map(|v| (v.buffer, v.sels.primary().head)) else {
        return Ok(Value::Nil);
    };
    if attach::server_for(ed, b).is_none() {
        return Ok(Value::Nil);
    }
    let Some(prepared) = attach::prepared_now(ed, b) else {
        return Ok(Value::Nil);
    };
    let cancel = CancelToken::detached();
    state(cx.editor()).asking = Some(cancel.clone());
    cx.spawn(TaskScope::Detached, "lsp at point", move |core| {
        Box::pin(async move { ask(&core, view, &prepared, at, &cancel).await })
    });
    Ok(Value::Nil)
}

#[derive(Default)]
struct Found {
    signature: Option<SignatureHelp>,
    hover: Option<String>,
    /// Whether the echo lookup has finished, even if neither signature nor hover has text.
    echo_ready: bool,
    highlights: Vec<lsp_types::DocumentHighlight>,
    actions: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Echo,
    Highlights,
    Actions,
}

#[derive(Clone, Copy, Default)]
struct Offers {
    signature: bool,
    hover: bool,
    highlights: bool,
    actions: bool,
}

/// Returns a signature without waiting for hover. Running the lookups together lets the echo
/// area use an already available hover if the server returns no signature.
async fn preferred_hint<S, H>(
    signature: impl Future<Output = Option<S>>,
    hover: impl Future<Output = Option<H>>,
) -> (Option<S>, Option<H>) {
    futures_util::pin_mut!(signature, hover);
    match select(signature, hover).await {
        Either::Left((Some(sig), _)) => (Some(sig), None),
        Either::Left((None, hover)) => (None, hover.await),
        Either::Right((hover, signature)) => match signature.await {
            Some(sig) => (Some(sig), None),
            None => (None, hover),
        },
    }
}

/// Display each part independently so one slow provider cannot delay the others.
async fn ask(core: &AsyncCx, view: ViewId, prepared: &Prepared, at: Pos, cancel: &CancelToken) {
    let offers = prepared
        .server
        .capabilities()
        .map_or_else(Offers::default, |c| Offers {
            signature: c.signature_help_provider.is_some(),
            hover: hover_enabled(&c),
            highlights: provider_enabled(c.document_highlight_provider.as_ref()),
            actions: crate::actions::offered(&c),
        });
    let found = RefCell::new(Found::default());
    let show = |part: Part| {
        if !cancel.is_cancelled() {
            // Skip this update if the editor is already borrowed.
            let _ = core.update(|cx| show_at_point(cx.editor(), view, prepared, at, &found.borrow(), part));
        }
    };
    let echo = async {
        let signature = async {
            if offers.signature {
                signature(prepared, at, cancel).await.ok().flatten()
            } else {
                None
            }
        };
        let hover = async {
            if offers.hover {
                hover(prepared, at, cancel).await.ok().flatten()
            } else {
                None
            }
        };
        let (signature, hover) = preferred_hint(signature, hover).await;
        {
            let mut found = found.borrow_mut();
            found.signature = signature;
            found.hover = hover;
            found.echo_ready = true;
        }
        show(Part::Echo);
    };
    let highlights = async {
        if !offers.highlights {
            return;
        }
        let params = lsp_types::DocumentHighlightParams {
            text_document_position_params: prepared.at(at),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let answer = prepared
            .server
            .request::<req::DocumentHighlightRequest>(params, cancel)
            .await;
        found.borrow_mut().highlights = answer.ok().flatten().unwrap_or_default();
        show(Part::Highlights);
    };
    let actions = async {
        if offers.actions {
            found.borrow_mut().actions = code_actions_at(prepared, at, cancel).await;
        }
        show(Part::Actions);
    };
    join3(echo, highlights, actions).await;
}

async fn code_actions_at(prepared: &Prepared, at: Pos, cancel: &CancelToken) -> bool {
    let params = lsp_types::CodeActionParams {
        text_document: prepared.document(),
        range: prepared.range(at..at),
        context: lsp_types::CodeActionContext {
            diagnostics: Vec::new(),
            only: None,
            trigger_kind: Some(lsp_types::CodeActionTriggerKind::AUTOMATIC),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    let answer = prepared
        .server
        .request::<req::CodeActionRequest>(params, cancel)
        .await;
    answer.ok().flatten().is_some_and(|actions| {
        let offered = !actions.is_empty();
        ned_base::defer_drop(actions);
        offered
    })
}

/// If actions arrive after the echo, redraw it with the lightbulb. Diagnostics take precedence.
fn show_at_point(ed: &mut Editor, view: ViewId, prepared: &Prepared, at: Pos, found: &Found, part: Part) {
    let Some(frame) = ed.focused_frame() else {
        return;
    };
    if ed.focused_view(frame) != Some(view) {
        return;
    }
    let b = prepared.buffer;
    ed.flush(b);
    let current = ed
        .views
        .get(view)
        .is_some_and(|v| v.buffer == b && v.sels.primary().head == at)
        && ed
            .buffers
            .get(b)
            .is_some_and(|buffer| buffer.version() == prepared.synced.version);
    if !current {
        return;
    }
    match part {
        Part::Highlights => {
            highlight(ed, prepared, at, &found.highlights);
            return;
        }
        Part::Actions => {
            // The mode line needs the bulb even when a diagnostic takes the echo area.
            state(ed).actions = found.actions.then_some((b, prepared.synced.text.line_of(at)));
            if !found.actions || !found.echo_ready {
                return;
            }
        }
        Part::Echo => {}
    }
    if ed.frames[frame].echo.isearch {
        return;
    }
    let diagnostics = ned_core::diagnostics::map::current(ed);
    let at_diagnostic = ed.buffers.get(b).is_some_and(|buf| {
        crate::diagnostics_ui::echo::touching(buf.text(), diagnostics.of(b), at)
            .next()
            .is_some()
    });
    if at_diagnostic {
        return;
    }
    let bulb = found.actions.then(|| icon_text(ed, LIGHTBULB)).flatten();
    let parameter = ensure_face(ed, PARAMETER_FACE);
    let line = match (&found.signature, found.hover.as_deref().and_then(first_line)) {
        (Some(help), _) => signature_echo(help, parameter, bulb.as_deref()),
        (None, Some(text)) => Some(plain_echo(text, bulb.as_deref())),
        (None, None) => bulb
            .as_deref()
            .map(|bulb| plain_echo("code actions here (lsp.code_actions)", Some(bulb))),
    };
    if let Some(line) = line {
        echo(ed, line);
    }
}

fn highlight(ed: &mut Editor, prepared: &Prepared, at: Pos, found: &[lsp_types::DocumentHighlight]) {
    clear_highlights(ed);
    let ranges: Vec<Range<Pos>> = found.iter().map(|h| prepared.bytes(h.range)).collect();
    let Some(symbol) = ranges.iter().find(|r| r.start <= at && at <= r.end).cloned() else {
        return;
    };
    let face = ensure_face(ed, HIGHLIGHT_FACE);
    let Some(ns) = ed.reg.namespaces.id(NAMESPACE) else {
        return;
    };
    let b = prepared.buffer;
    ed.flush(b);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        let decorations = ranges
            .into_iter()
            .map(|r| Decoration::highlight(r, face))
            .collect();
        buffer.derived().decor.replace(ns, None, decorations);
    }
    state(ed).highlighted = Some((b, symbol));
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_core::session::restore::register_singleton(reg, KIND);
    install_options(reg)?;
    reg.face(
        HIGHLIGHT_FACE,
        FaceSpec {
            weight: Some(Weight(500)),
            ..FaceSpec::default()
        },
    );
    let warning = ensure_face(reg.editor(), "warning");
    let bold = ensure_face(reg.editor(), "bold");
    reg.face(
        PARAMETER_FACE,
        FaceSpec {
            inherit: SmallVec::from_buf([warning, bold]),
            ..FaceSpec::default()
        },
    );
    ned_core::decor::namespace(reg.editor(), NAMESPACE);
    let commands: [(&str, &str, Handler); 4] = [
        (
            "lsp.hover",
            "Show what the buffer's language server documents of the symbol at point, in the `hover` \
             buffer.",
            Handler::Async(hover_command),
        ),
        (
            "lsp.signature",
            "Show the signature of the call around point in the echo area, its active parameter \
             highlighted.",
            Handler::Async(signature_command),
        ),
        (
            "lsp.call_hierarchy",
            "List the callers and the callees of the function at point, as its language server finds \
             them.",
            Handler::Async(call_hierarchy),
        ),
        (
            "lsp.type_hierarchy",
            "List the supertypes and the subtypes of the type at point, as its language server finds \
             them.",
            Handler::Async(type_hierarchy),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    let unit = reg.unit();
    reg.extension(Watch { unit, sub: None });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_offsets_become_byte_offsets() {
        assert_eq!(utf16_to_byte("aé😀b", 0), Some(0));
        assert_eq!(utf16_to_byte("aé😀b", 2), Some(3));
        assert_eq!(utf16_to_byte("aé😀b", 4), Some(7));
        assert_eq!(utf16_to_byte("aé😀b", 5), Some(8));
        assert_eq!(utf16_to_byte("ab", 9), None);
    }
}
