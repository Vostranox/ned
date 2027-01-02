// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Built-in guides resolve `\[command]` in the invoking window's key scheme.

use std::fmt::Write as _;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, UnitId, ViewId};
use ned_core::AsyncCx;
use ned_core::command::{
    ArgSpec, ArgValue, Args, Choice, CmdError, CmdResult, CommandDef, Handler, Invocation, SourceSpec,
};
use ned_core::cx::{Cx, ReadCx};
use ned_core::editor::Editor;
use ned_core::files::encoding;
use ned_core::help::{HelpKind, HelpTarget};
use ned_core::keymap::KeySeq;
use ned_core::keymap::describe::{self, describe_key};
use ned_core::keymap::resolve::Outcome;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::state;
use ned_text::{DecorFilter, DecorKind, Selection};

use super::pages::{self, Again, BUFFER, Button, Page, Writer};
use super::reflow::reflow;
use super::search;

#[derive(Debug)]
pub(crate) struct GuidePage {
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    pub(crate) text: &'static str,
}

impl GuidePage {
    pub(crate) fn listed(&self) -> bool {
        self.name != "index"
    }
}

macro_rules! guide {
    ($name:literal, $title:literal) => {
        GuidePage {
            name: $name,
            title: $title,
            text: include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../docs/guides/",
                $name,
                ".md"
            )),
        }
    };
}

pub(crate) static PAGES: &[GuidePage] = &[
    guide!("help", "Help"),
    guide!("index", "Guides"),
    guide!("keys", "Keys"),
    guide!("leader", "The leader and key hints"),
    guide!("lua", "Lua"),
    guide!("extending", "Extending ned"),
    guide!("projects", "Project settings"),
    guide!("languages", "Languages"),
    guide!("lines", "Lines, rows and the text's size"),
    guide!("display", "Fonts and display"),
    guide!("themes", "Themes"),
    guide!("modeline", "The mode line"),
    guide!("dir", "Directories"),
    guide!("diffs", "Diffs"),
    guide!("files", "Files"),
    guide!("buffers", "Buffers"),
    guide!("spaces", "Spaces"),
    guide!("search", "Searching"),
    guide!("symbols", "The symbol index"),
    guide!("git", "Git"),
    guide!("server", "Running the server"),
    guide!("terminals", "Terminals and shells"),
    guide!("agents", "Agents"),
];

pub(crate) fn page_named(name: &str) -> Option<&'static GuidePage> {
    PAGES.iter().find(|p| p.name == name)
}

pub(crate) fn page_titled(title: &str) -> Option<&'static GuidePage> {
    PAGES.iter().find(|p| p.title == title)
}

fn guide_link(range: Range<usize>, name: &str) -> Option<Button> {
    let name = page_named(name)?.name;
    Some(Button {
        range,
        command: Arc::from(search::page::SHOW),
        args: vec![Arc::from("guide"), Arc::from(name)],
    })
}

/// Link backquoted guide names followed by “page” or “guide”, and names in the index.
fn guide_links(text: &str) -> Vec<Button> {
    let mut links: Vec<Button> = ["` page", "` guide"]
        .into_iter()
        .flat_map(|after| text.match_indices(after))
        .filter_map(|(end, _)| {
            let start = text[..end].rfind('`')?;
            guide_link(start..end + 1, &text[start + 1..end])
        })
        .collect();
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("- `")
            && let Some(len) = rest.find("`:")
        {
            let start = at + "- ".len();
            links.extend(guide_link(start..start + len + 2, &rest[..len]));
        }
        at += line.len();
    }
    links.sort_by_key(|link| link.range.start);
    links
}

fn left_out(text: &str) -> impl Iterator<Item = bool> + '_ {
    let mut started = false;
    text.lines().map(move |line| {
        let out = (line.starts_with("<!--") && line.ends_with("-->")) || (!started && line.is_empty());
        started |= !out;
        out
    })
}

/// Convert a zero-based source line to a zero-based line in [`shown_text`].
pub(crate) fn shown_line(page: &GuidePage, raw: usize) -> usize {
    raw - left_out(page.text).take(raw).filter(|out| *out).count()
}

/// Search and `help.show` use line numbers after removing licence comments but before reflow.
pub(crate) fn shown_text(page: &GuidePage) -> String {
    let mut out = String::with_capacity(page.text.len());
    for (line, left) in page.text.lines().zip(left_out(page.text)) {
        if !left {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub(crate) const GUIDE_TITLE: &str = "guide ";

/// Build links on the text as displayed and translate the source line through reflow.
pub(crate) fn page_at(keys: &mut describe::KeyNames<'_>, page: &GuidePage, line: usize) -> (Page, usize) {
    let flowed = reflow(&keys.substitute(&shown_text(page)));
    let mut w = Writer::default();
    w.text_buttons(&flowed.text, guide_links(&flowed.text));
    (w.page(&format!("{GUIDE_TITLE}{}", page.name)), flowed.line(line))
}

/// `line` is zero-based in [`shown_text`], before reflow.
pub(crate) fn show_at(core: &AsyncCx, view: ViewId, page: &'static GuidePage, line: usize) -> CmdResult {
    let make = move |core: &AsyncCx| {
        core.read(|r| page_at(&mut describe::KeyNames::live(r, core, view), page, line))
    };
    let (page, line) = make(core)?;
    let again: Again = Rc::new(move |core| make(core).ok().map(|(page, _)| page));
    core.update(|cx| {
        pages::show_again(cx, view, page, again)?;
        let ed = cx.editor();
        let Some(buffer) = ed.buffers.find(pages::KIND, BUFFER) else {
            return Ok(());
        };
        ed.flush(buffer);
        let at = ed.buffers.get(buffer).map_or(0, |b| {
            let text = b.text();
            let last = text.line_count().saturating_sub(1);
            text.line_range(u32::try_from(line).unwrap_or(u32::MAX).min(last))
                .start
        });
        for (_, v) in ed.views.iter_mut().filter(|(_, v)| v.buffer == buffer) {
            let primary = v.sels.primary_index();
            v.sels.set(primary, Selection::at(at));
        }
        Ok(())
    })?
}

async fn read_choice(
    core: &AsyncCx,
    inv: &Invocation,
    label: &str,
    choices: Vec<Choice>,
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Choose {
        prompt: Arc::from(label),
        source: SourceSpec::Annotated(Arc::from(choices)),
    };
    match prompt::ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(name) if !name.is_empty() => Ok(name),
        _ => Err(CmdError::user("Nothing was chosen")),
    }
}

async fn read_keys(core: &AsyncCx, inv: &Invocation, label: &str) -> Result<KeySeq, CmdError> {
    match prompt::ask(core, Asker::of(inv), &ArgSpec::KeySeq, Some(label)).await? {
        ArgValue::Keys(keys) => Ok(keys),
        _ => Err(CmdError::user("No key was read")),
    }
}

fn command_of(rcx: &ReadCx<'_>, core: &AsyncCx, view: ViewId, keys: &KeySeq) -> Option<Arc<str>> {
    match describe_key(rcx, core, view, keys.keys()).lookup.outcome {
        Outcome::Command(id) => rcx.editor().reg.commands.get(id).map(|d| Arc::clone(&d.name)),
        _ => None,
    }
}

fn char_summary(ed: &Editor, view: ViewId) -> Option<(String, usize, BufferId)> {
    let v = ed.views.get(view)?;
    let text = ed.buffers.get(v.buffer)?.text();
    let head = v.sels.primary().head.min(text.len());
    let next = text.grapheme_next(head);
    let c = text.get_slice(head..next).and_then(|s| s.to_cow().chars().next());
    let (line, col) = text.to_line_col(head, ned_base::ColumnUnit::Char);
    let what = match c {
        Some(c) => {
            let code = u32::from(c);
            let shown = if c.is_control() {
                format!("{c:?}")
            } else {
                c.to_string()
            };
            format!("Char: {shown} ({code}, #o{code:o}, #x{code:x})")
        }
        None => "End of buffer".to_owned(),
    };
    let summary = format!(
        "{what} point={} of {} line {} column {col}",
        head + 1,
        text.len() + 1,
        line + 1
    );
    Some((summary, head, v.buffer))
}

fn position_page(ed: &Editor, view: ViewId) -> Option<Page> {
    let (summary, at, buffer) = char_summary(ed, view)?;
    let b = ed.buffers.get(buffer)?;
    let face_name = |id| ed.reg.faces.name_of(id).map_or("?", |n| &**n).to_owned();
    let mut w = Writer::default();
    w.line(&summary);
    w.line(&format!("Buffer: {}", b.name()));
    if let Some(mode) = ed.reg.modes.get(b.major) {
        w.line(&format!("Major mode: {}", mode.name));
    }
    if let Some(named) = encoding::describe(ed, buffer) {
        w.line(&format!("Encoding: {named}"));
    }
    w.blank();
    match b.spans().at(at).and_then(|props| props.face) {
        Some(face) => w.line(&format!("Text face: {}", face_name(face))),
        None => w.line("Text face: default"),
    };
    let end = b.text().grapheme_next(at).max(at);
    let filter = DecorFilter {
        view: Some(view),
        ..DecorFilter::default()
    };
    let mut decorations = String::new();
    for (range, ns, deco) in b.decor().query(at..end, &filter) {
        let ns = ed.reg.namespaces.name_of(ns).map_or("?", |n| &**n);
        let kind = match &deco.kind {
            DecorKind::Highlight { face, .. } => format!("face {}", face_name(*face)),
            DecorKind::LineFace { face, .. } => format!("line face {}", face_name(*face)),
            DecorKind::LineBand { face } => format!("line band {}", face_name(*face)),
            DecorKind::LineShape { face } => format!("line shape {}", face_name(*face)),
            DecorKind::Underlay { face } => format!("underlay {}", face_name(*face)),
            DecorKind::Fringe { .. } => "fringe mark".to_owned(),
            DecorKind::Sized { .. } => "sized text".to_owned(),
            DecorKind::Inline { .. } => "virtual text".to_owned(),
            DecorKind::Conceal { .. } => "concealed text".to_owned(),
            #[allow(unreachable_patterns, reason = "decoration kinds may grow")]
            _ => "decoration".to_owned(),
        };
        let _ = writeln!(
            decorations,
            "  {ns}: {kind} over {}..{}",
            range.start + 1,
            range.end + 1
        );
    }
    if decorations.is_empty() {
        w.line("No decorations here.");
    } else {
        w.line("Decorations here:").text(&decorations);
    }
    Some(w.page(&format!("position {}", at + 1)))
}

fn describe_position(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    cx.editor().flush(inv.buffer);
    let page = position_page(cx.editor(), inv.view).ok_or_else(|| CmdError::user("No window"))?;
    pages::show(cx, page)
}

fn describe_encoding(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let b = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let meta = b.meta();
    let named = encoding::buffer_label(ed, inv.buffer).unwrap_or_default();
    let mut w = Writer::default();
    w.line(&format!("Encoding of {}: {named}", b.name()));
    w.line(&format!(
        "Byte-order mark: {}",
        if meta.bom { "yes" } else { "no" }
    ));
    w.line(&format!(
        "Line endings: {}, {}",
        encoding::eol_label(meta.eol),
        encoding::eol_description(meta.eol)
    ));
    w.blank();
    let mut keys = describe::KeyNames::new(ed, inv.buffer);
    w.line(&format!(
        "{} reopens the file in another encoding; {} saves the buffer in another, or with other line \
         endings. A click on a mode line's encoding offers them.",
        keys.key("file.reopen_with_encoding"),
        keys.key("file.set_encoding")
    ));
    let page = w.page(&format!("encoding {}", b.name()));
    pages::show(cx, page)
}

fn describe_syntax(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let b = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No buffer"))?;
    let mut w = Writer::default();
    w.line(&format!("Syntax of {}", b.name()));
    if let Some(mode) = ed.reg.modes.get(b.major) {
        w.line(&format!("Major mode: {}", mode.name));
    }
    match state::state(ed, inv.buffer) {
        Some(syntax) => {
            w.line(&format!("Language: {}", syntax.def().name));
            if crate::language_install::missing(ed, syntax.def()) {
                let install = describe::KeyNames::new(ed, inv.buffer).key(crate::language_install::INSTALL);
                w.line(&format!("Grammar: not installed. Use {install} to install it."));
            } else {
                w.line(match syntax.tree() {
                    Some(_) if syntax.is_fresh(b.version()) => "Syntax tree: parsed, up to date",
                    Some(_) => "Syntax tree: parsed, catching up with the latest edits",
                    None if syntax.blocked() == Some(&state::Blocked::NoGrammar) => "Syntax tree: no grammar",
                    None => "Syntax tree: not parsed yet",
                });
            }
        }
        None => {
            w.line("Language: none (no tree-sitter grammar applies to this buffer)");
        }
    }
    let page = w.page(&format!("syntax {}", b.name()));
    pages::show(cx, page)
}

fn describe_event(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let keys = read_keys(&core, &inv, "Describe event: ").await?;
        let page = core.read(|r| {
            let mut w = Writer::default();
            w.line(&format!("Event: {keys}"));
            for key in keys.keys() {
                w.line(&format!("  {key}: {:?} with {:?}", key.code(), key.mods()));
            }
            w.line(&match command_of(r, &core, inv.view, &keys) {
                Some(name) => format!("Here it runs {name}."),
                None => "Here it runs no command.".to_owned(),
            });
            w.page(&format!("event {keys}"))
        })?;
        core.update(|cx| pages::show(cx, page))?
    })
}

fn unit_lines(ed: &Editor, units: &[UnitId], w: &mut Writer) {
    let mut section = |title: &str, mut names: Vec<Arc<str>>| {
        if names.is_empty() {
            return;
        }
        names.sort();
        w.blank().line(&format!("{title} ({}):", names.len()));
        for name in names {
            w.line(&format!("  {name}"));
        }
    };
    section(
        "Commands",
        ed.reg
            .commands
            .iter()
            .filter(|(_, d)| d.unavailable.is_none() && units.contains(&d.owner))
            .map(|(_, d)| Arc::clone(&d.name))
            .collect(),
    );
    section(
        "Options",
        ed.reg
            .options
            .iter()
            .filter(|(_, d)| units.contains(&d.owner))
            .map(|(_, d)| Arc::clone(&d.name))
            .collect(),
    );
    section(
        "Modes",
        ed.reg
            .modes
            .iter()
            .filter(|(_, d)| units.contains(&d.owner))
            .map(|(_, d)| Arc::clone(&d.name))
            .collect(),
    );
}

pub(super) fn package_page(ed: &Editor, name: &str) -> Option<Page> {
    let (sources, parts): (Vec<_>, Vec<_>) = ed
        .units
        .iter()
        .filter(|(_, u)| u.name.as_ref() == name)
        .partition(|(_, u)| !u.part);
    sources.first()?;
    let mut w = Writer::default();
    w.line(&format!(
        "{name} is a load unit: what it registered goes when it is rolled back."
    ));
    let mut group: Vec<_> = parts.into_iter().map(|(id, _)| id).collect();
    for (unit, _) in sources {
        group.push(unit);
        let count: usize = group.iter().map(|&id| ed.units.registrations(id)).sum();
        w.line(&format!("Status: loaded; {count} registrations."));
        unit_lines(ed, &group, &mut w);
        group.clear();
    }
    Some(w.page(&format!("package {name}")))
}

fn units(ed: &Editor) -> Vec<Choice> {
    let mut counts = std::collections::BTreeMap::new();
    for (id, u) in ed.units.iter() {
        let (count, visible) = counts.entry(Arc::clone(&u.name)).or_insert((0, false));
        *count += ed.units.registrations(id);
        *visible |= !u.part;
    }
    let mut out: Vec<_> = counts
        .into_iter()
        .filter(|(_, (_, visible))| *visible)
        .map(|(name, (n, _))| {
            Choice::new(name.clone(), [Field::value(format!("{n} registrations"), 0)])
                .with_help(HelpTarget::new(HelpKind::Package, name))
        })
        .collect();
    out.sort_by_key(|choice| (!choice.name.starts_with("package "), Arc::clone(&choice.name)));
    out
}

fn describe_package(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let choices = core.read(|r| units(r.editor()))?;
        let name = read_choice(&core, &inv, "Describe package: ", choices).await?;
        let page = core
            .read(|r| package_page(r.editor(), &name))?
            .ok_or_else(|| CmdError::user(format!("No package named {name}")))?;
        let again: Again = Rc::new(move |core| core.read(|r| package_page(r.editor(), &name)).ok().flatten());
        core.update(|cx| pages::show_again(cx, inv.view, page, again))?
    })
}

fn packages(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let mut w = Writer::default();
    let describe = pages::key_names(cx.editor(), None).key("help.describe_package");
    w.line(&format!("Load units, packages first; {describe} describes one."));
    w.blank();
    for unit in units(cx.editor()) {
        let count = ned_core::prompt::annotation::text(&unit.annotation);
        w.line(&format!("  {:<40} {count}", unit.name));
    }
    pages::show(cx, w.page("packages"))
}

const SYNC: &[crate::SyncCommand] = &[
    (
        "help.describe_position",
        "Show the character at point, its character code, position, face and decorations.",
        describe_position,
    ),
    (
        "help.describe_encoding",
        "Describe the buffer's encoding and line ending.",
        describe_encoding,
    ),
    (
        "help.describe_syntax",
        "Describe the buffer's language and syntax tree.",
        describe_syntax,
    ),
    (
        "help.packages",
        "List loaded packages and features and what they registered.",
        packages,
    ),
];

const ASYNC: &[crate::AsyncCommand] = &[
    (
        "help.describe_event",
        "Read an input event and show what it runs here.",
        describe_event,
    ),
    (
        "help.describe_package",
        "Show what a package registered when it loaded.",
        describe_package,
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, doc, run) in SYNC {
        reg.command(CommandDef::anywhere(name, doc, Handler::Sync(*run)))?;
    }
    for (name, doc, run) in ASYNC {
        reg.command(CommandDef::anywhere(name, doc, Handler::Async(*run)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::disallowed_methods, reason = "checks the source tree's guide files")]
    fn every_guide_file_is_bundled() {
        use std::collections::BTreeSet;
        use std::path::Path;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/guides");
        let files: BTreeSet<_> = std::fs::read_dir(dir)
            .expect("read the guides directory")
            .map(|entry| entry.expect("read a guide entry").path())
            .filter(|path| path.is_dir() || path.extension().is_some_and(|ext| ext == "md"))
            .map(|path| path.file_name().expect("guide filename").to_owned())
            .collect();
        let bundled = PAGES.iter().map(|p| format!("{}.md", p.name).into()).collect();
        assert_eq!(files, bundled);
    }

    #[test]
    fn the_guide_index_links_to_each_listed_page_once() {
        let index = shown_text(page_named("index").expect("guide index"));
        let mut links: Vec<_> = guide_links(&index)
            .iter()
            .map(|link| index[link.range.clone()].trim_matches('`'))
            .collect();
        let mut listed: Vec<_> = PAGES
            .iter()
            .filter(|page| page.listed())
            .map(|page| page.name)
            .collect();
        links.sort_unstable();
        listed.sort_unstable();
        assert_eq!(links, listed);
    }

    #[test]
    fn links_name_pages_that_exist() {
        for page in PAGES {
            let text = shown_text(page);
            assert_eq!(
                text.lines().next().and_then(|line| line.strip_prefix("# ")),
                Some(page.title)
            );
            for (at, _) in text.match_indices("` page").chain(text.match_indices("` guide")) {
                let name = text[..at].rsplit('`').next().unwrap_or_default();
                assert!(page_named(name).is_some(), "{} links to page {name}", page.name);
            }
        }
    }
}
