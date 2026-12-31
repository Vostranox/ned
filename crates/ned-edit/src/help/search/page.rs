// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One page per name for the help search, `help.at_point` and the describe commands.

use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::ViewId;
use ned_core::AsyncCx;
use ned_core::command::{ArgValue, Args, CmdError, CmdResult, Invocation};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::help::{HelpKind, HelpTarget, SEARCH_KINDS};
use ned_core::keymap::describe::KeyNames;
use ned_core::kill::{KillEntry, kill_new};
use ned_core::value::Value;

use super::guides;
use super::lua_api::{self, LuaFunction};
use crate::help::describe;
use crate::help::guide::{self, GuidePage};
use crate::help::pages::{self, Again, Page, Writer};

/// The third argument selects an option form or a zero-based guide line before reflow.
pub(crate) const SHOW: &str = "help.show";

/// Copy buttons pass the guide name and one-based source line.
pub(crate) const COPY_EXAMPLE: &str = "help.copy_example";

const QUOTED: usize = 6;
const RELATED: usize = 12;

pub(crate) fn kind_arg(kind: HelpKind) -> String {
    kind.tag().replace(' ', "-")
}

fn kind_of_arg(arg: &str) -> Option<HelpKind> {
    SEARCH_KINDS
        .into_iter()
        .chain([HelpKind::MinorMode, HelpKind::Package])
        .find(|&kind| kind_arg(kind) == arg)
}

pub(crate) fn extend(ed: &Editor, keys: &mut KeyNames<'_>, page: Page, name: &str) -> Page {
    let mut w = Writer::default();
    w.page_text(&page);
    extras(ed, keys, name, &mut w);
    w.page(&page.title)
}

fn extras(ed: &Editor, keys: &mut KeyNames<'_>, name: &str, w: &mut Writer) {
    let lib = guides::library();
    let quoted: Vec<_> = lib
        .paragraphs
        .iter()
        .filter(|p| guides::names(&p.text, name))
        .take(QUOTED)
        .collect();
    if !quoted.is_empty() {
        w.blank().line("In the guides:");
        for p in quoted {
            w.push("- ").push(&keys.substitute(&p.text)).push(" (");
            let line = p.line.to_string();
            w.button(p.page.title, SHOW, &["guide", p.page.name, &line]);
            w.line(")");
        }
    }
    let snippets: Vec<_> = lib.snippets.naming(name).collect();
    if !snippets.is_empty() {
        w.blank().line("Examples:");
        for s in snippets {
            let title = guide::page_named(&s.page).map_or("", |p| p.title);
            let line = s.line.to_string();
            w.blank().push(&format!("From {title}: "));
            w.button("Copy", COPY_EXAMPLE, &[&s.page, &line]);
            w.line("");
            w.line(&format!("```{}", s.lang)).text(&s.code).line("```");
        }
    }
    let related = related(ed, name);
    if !related.is_empty() {
        w.blank().push("Related: ");
        for (n, (kind, other)) in related.iter().enumerate() {
            if n > 0 {
                w.push("  ");
            }
            w.button(other, SHOW, &[&kind_arg(*kind), other]);
        }
        w.line("");
    }
}

fn related(ed: &Editor, name: &str) -> Vec<(HelpKind, Arc<str>)> {
    let Some((space, _)) = name.rsplit_once('.') else {
        return Vec::new();
    };
    let prefix = format!("{space}.");
    let in_space =
        |other: &str| other != name && other.starts_with(&prefix) && !other[prefix.len()..].contains('.');
    let commands = ed
        .reg
        .commands
        .iter()
        .filter(|(_, def)| def.offered() && in_space(&def.name))
        .map(|(_, def)| (HelpKind::Command, Arc::clone(&def.name)));
    let options = ed
        .reg
        .options
        .iter()
        .filter(|(id, def)| ned_core::option::def::live(ed, *id).is_some() && in_space(&def.name))
        .map(|(_, def)| (HelpKind::Option, Arc::clone(&def.name)));
    let mut all: Vec<_> = commands.chain(options).collect();
    // The names that share most of `name` first (`file.find_here` before `file.save` for `file.find`).
    let shared = |other: &str| {
        other
            .bytes()
            .zip(name.bytes())
            .take_while(|(a, b)| a == b)
            .count()
    };
    all.sort_by(|a, b| shared(&b.1).cmp(&shared(&a.1)).then_with(|| a.1.cmp(&b.1)));
    all.dedup_by(|a, b| a.1 == b.1);
    all.truncate(RELATED);
    all.sort_by(|a, b| a.1.cmp(&b.1));
    all
}

pub(crate) fn function_page(keys: &mut KeyNames<'_>, f: &LuaFunction) -> Page {
    let mut w = Writer::default();
    w.line(&format!("{} is a function of the Lua API.", f.name))
        .blank();
    w.line("```lua")
        .line(&format!("{}({})", f.name, f.params))
        .line("```");
    if !f.doc.is_empty() {
        w.blank().doc(&keys.substitute(&f.doc));
    }
    if !f.types.is_empty() {
        w.blank();
        for t in &f.types {
            w.line(&format!("- {t}"));
        }
    }
    w.page(&format!("function {}", f.name))
}

fn example_page(name: &str) -> Option<Page> {
    let s = guides::snippet_named(name)?;
    let guide = guide::page_named(&s.page)?;
    let mut w = Writer::default();
    w.push("From ");
    let line = guides::snippet_line(s).to_string();
    w.button(guide.title, SHOW, &["guide", guide.name, &line]);
    if !s.section.is_empty() {
        w.push(&format!(", {}", s.section));
    }
    w.push(": ");
    let raw_line = s.line.to_string();
    w.button("Copy", COPY_EXAMPLE, &[&s.page, &raw_line]);
    w.line("").blank();
    w.line(&format!("```{}", s.lang)).text(&s.code).line("```");
    Some(w.page(&format!("example {name}")))
}

/// `Some(None)` means an unknown name. `None` delegates the kind to `describe`.
pub(crate) fn guide_kinds_page(
    ed: &Editor,
    keys: &mut KeyNames<'_>,
    target: &HelpTarget,
) -> Option<Option<Page>> {
    let name = &*target.name;
    Some(match target.kind {
        HelpKind::Function => lua_api::function(name).map(|f| {
            let page = function_page(keys, f);
            extend(ed, keys, page, name)
        }),
        HelpKind::Guide => guide::page_titled(name).map(|page| guide::page_at(keys, page, 0).0),
        HelpKind::Example => example_page(name),
        _ => return None,
    })
}

/// The picker previews a snippet on its own page but opens it in the guide.
fn guide_place(target: &HelpTarget) -> Option<(&'static GuidePage, usize)> {
    let name = &*target.name;
    match target.kind {
        HelpKind::Guide => Some((guide::page_titled(name)?, 0)),
        HelpKind::Example => {
            let s = guides::snippet_named(name)?;
            Some((guide::page_named(&s.page)?, guides::snippet_line(s)))
        }
        _ => None,
    }
}

pub(crate) async fn show_target(core: &AsyncCx, view: ViewId, target: HelpTarget) -> CmdResult {
    if target.kind == HelpKind::Symbol {
        return show_named(core, view, &target.name).await;
    }
    if let Some((page, line)) = guide_place(&target) {
        return guide::show_at(core, view, page, line);
    }
    let missing = format!("Nothing is named {}", target.name);
    let again: Again = Rc::new(move |core| describe::target_page(core, &target, view));
    pages::show_made(core, view, again, || CmdError::user(missing))
}

pub(crate) async fn show_named(core: &AsyncCx, view: ViewId, name: &str) -> CmdResult {
    let place = [HelpKind::Guide, HelpKind::Example]
        .into_iter()
        .find_map(|kind| guide_place(&HelpTarget::new(kind, name)));
    if let Some((page, line)) = place {
        return guide::show_at(core, view, page, line);
    }
    let shown: Arc<str> = Arc::from(name);
    let again: Again = Rc::new(move |core| describe::name_page(core, view, &shown));
    pages::show_made(core, view, again, || {
        CmdError::user(format!("Nothing is named {name}"))
    })
}

fn text_arg(args: &Args, n: usize) -> Option<Arc<str>> {
    match args.get(n) {
        Some(ArgValue::Text(text) | ArgValue::Value(Value::Str(text))) => Some(Arc::clone(text)),
        _ => None,
    }
}

pub(crate) fn show(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (Some(kind), Some(name)) = (text_arg(&args, 0), text_arg(&args, 1)) else {
            return Err(CmdError::user("help.show takes a kind and a name"));
        };
        let view = inv.view;
        if &*kind == "guide" {
            let line = text_arg(&args, 2).and_then(|l| l.parse().ok()).unwrap_or(0);
            let page = guide::page_named(&name).ok_or_else(|| CmdError::user(format!("No guide {name}")))?;
            return guide::show_at(&core, view, page, line);
        }
        let kind = kind_of_arg(&kind).ok_or_else(|| CmdError::user(format!("No kind {kind}")))?;
        if let Some(form) = text_arg(&args, 2) {
            core.update(|cx| describe::set_option_form(cx.editor(), &form))?;
        }
        show_target(&core, view, HelpTarget::new(kind, name)).await
    })
}

pub(crate) fn copy_example(cx: &mut Cx<'_>, _inv: &Invocation, args: &Args) -> CmdResult {
    let (Some(page), Some(line)) = (
        text_arg(args, 0),
        text_arg(args, 1).and_then(|l| l.parse::<usize>().ok()),
    ) else {
        return Err(CmdError::user("help.copy_example takes a guide and a line"));
    };
    let snippet = guides::library()
        .snippets
        .all()
        .iter()
        .find(|s| *s.page == *page && s.line == line)
        .ok_or_else(|| CmdError::user("No such example"))?;
    let code = Arc::clone(&snippet.code);
    kill_new(cx, KillEntry::text(code));
    cx.editor().message("Copied the example");
    Ok(())
}
