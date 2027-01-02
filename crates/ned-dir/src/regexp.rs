// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ViewId};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Initial, Invocation, Prefix, StaticPlace};
use ned_core::prompt::choice::QUESTION_MAP;
use ned_core::prompt::keys::char_of;
use ned_core::prompt::{Asker, ask, read_choice, read_key};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Editor};
use ned_platform::fs::{FileKind, FileType};
use ned_search::grep::{GrepOptions, GrepQuery};
use ned_search::regex::template::{Template, TemplateSyntax};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, Syntax};
use ned_search::walk::IgnoreMode;
use rustc_hash::FxHashSet;

use crate::buffer::{self, Tag, entries, here, rerender, state_mut};
use crate::marks::{self, MARKED};
use crate::ops::{self, Answer, Item, Kind, Op};

pub(crate) fn typed_syntax(ed: &Editor, buffer: BufferId, view: ViewId) -> (Syntax, TemplateSyntax) {
    let syntax = ned_complete::input::regex_syntax_for(ed, Some(buffer), Some(view));
    (syntax, template_syntax(syntax))
}

fn template_syntax(syntax: Syntax) -> TemplateSyntax {
    match syntax {
        Syntax::Emacs => TemplateSyntax::Emacs,
        Syntax::Ned => TemplateSyntax::Ned,
        Syntax::Python | Syntax::Pcre => TemplateSyntax::Python,
    }
}

pub(crate) async fn read_pattern(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
    ctx: Context,
    case: CaseMode,
) -> Result<(Arc<str>, Pattern), CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(prompt),
        history: Some(Arc::from("dired-regexp")),
        initial: Initial::Empty,
    };
    let regexp = match ask(core, Asker::of(inv), &spec, None).await? {
        ArgValue::Text(t) if !t.is_empty() => t,
        _ => return Err(CmdError::user("No regexp given")),
    };
    let (syntax, _) = core.read(|r| typed_syntax(r.editor(), inv.buffer, inv.view))?;
    let pattern = Pattern::compile(&regexp, syntax, case, ctx).map_err(|e| CmdError::user(e.to_string()))?;
    Ok((regexp, pattern))
}

pub(crate) async fn read_regexp(
    core: &AsyncCx,
    inv: &Invocation,
    prompt: &str,
) -> Result<(Arc<str>, Matcher), CmdError> {
    let (regexp, pattern) = read_pattern(core, inv, prompt, Context::Picker, CaseMode::Fold).await?;
    let matcher = pattern.matcher().map_err(|e| CmdError::user(e.to_string()))?;
    Ok((regexp, matcher))
}

/// `pattern.as_str()` omits the case rule. Grep takes it from `options.case`.
pub(crate) fn grep_query(pattern: &Pattern, options: &GrepOptions) -> Result<GrepQuery, CmdError> {
    GrepQuery::new(&[pattern.as_str()], options).map_err(|e| CmdError::user(e.to_string()))
}

async fn read_char(core: &AsyncCx, inv: &Invocation, label: &str) -> Result<char, CmdError> {
    let key = read_key(core, Asker::of(inv), label).await?;
    char_of(key)
        .filter(|c| !c.is_control())
        .ok_or_else(|| CmdError::user("Not a character"))
}

fn change_marks(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| here(cx, &inv).map(drop))??;
        let old = read_char(&core, &inv, "Change (old mark): ").await?;
        let new = read_char(&core, &inv, &format!("Change {old} marks to (new mark): ")).await?;
        core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            // A space as the old mark stands for the unmarked files the listing shows.
            let unmarked: Vec<Arc<str>> = if old == ' ' {
                entries(cx.editor(), buf)
                    .into_iter()
                    .filter(|(_, _, t)| !t.entry.is_dots())
                    .map(|(_, _, t)| Arc::clone(&t.entry.key))
                    .collect()
            } else {
                Vec::new()
            };
            let d = state_mut(cx.editor(), buf).ok_or_else(buffer::not_listing)?;
            let keys: Vec<Arc<str>> = if old == ' ' {
                unmarked.into_iter().filter(|k| d.mark(k).is_none()).collect()
            } else {
                d.marks()
                    .iter()
                    .filter(|(_, m)| **m == old)
                    .map(|(k, _)| Arc::clone(k))
                    .collect()
            };
            for key in keys {
                d.set_mark(&key, (new != ' ').then_some(new));
            }
            rerender(cx, buf);
            Ok(())
        })?
    })
}

/// Opening a pipe, socket or device could block indefinitely.
async fn regular_files(core: &AsyncCx, tags: Vec<Arc<Tag>>) -> Vec<Arc<Tag>> {
    let vfs = core.services().vfs.clone();
    let mut out = Vec::with_capacity(tags.len());
    for tag in tags {
        let entry = &tag.entry;
        let regular = match entry.ls.kind {
            FileType::Regular => true,
            FileType::Symlink if !entry.broken && !entry.is_dir => vfs
                .stat(&entry.path)
                .await
                .is_ok_and(|s| s.kind == FileKind::File),
            _ => false,
        };
        if regular {
            out.push(tag);
        }
    }
    out
}

async fn containing(
    core: &AsyncCx,
    inv: &Invocation,
    files: &[Arc<Tag>],
    pattern: &Pattern,
    options: &GrepOptions,
) -> Result<(FxHashSet<Arc<Path>>, Vec<String>), CmdError> {
    let roots = files.iter().map(|t| t.entry.path.clone()).collect();
    let (paths, failures) =
        crate::find::matching_files(core, inv, roots, pattern, options, Vec::new()).await?;
    Ok((paths.into_iter().map(Arc::from).collect(), failures))
}

fn mark_containing(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        core.update(|cx| here(cx, &inv).map(drop))??;
        let unmark = matches!(inv.prefix, Prefix::Universal(_));
        let label = if unmark {
            "Unmark files containing (regexp): "
        } else {
            "Mark files containing (regexp): "
        };
        let (_, pattern) = read_pattern(&core, &inv, label, Context::Grep, CaseMode::Fold).await?;
        let options = GrepOptions {
            ignore: IgnoreMode::None,
            globs: Vec::new(),
            max_columns: None,
            case: CaseMode::Fold,
            ..GrepOptions::default()
        };
        let (buf, candidates, changed) = core.update(|cx| {
            let (buf, _) = here(cx, &inv)?;
            let ed = cx.editor();
            let changed = state_mut(ed, buf).ok_or_else(buffer::not_listing)?.watch_marks();
            let files = entries(ed, buf)
                .into_iter()
                .map(|(_, _, t)| t)
                .filter(|t| !t.entry.is_dots() && !t.entry.is_dir)
                .collect();
            Ok::<_, CmdError>((buf, files, changed))
        })??;
        let files = regular_files(&core, candidates).await;
        let (found, failures) = containing(&core, &inv, &files, &pattern, &options).await?;
        core.update(|cx| {
            let ed = cx.editor();
            ed.flush(buf);
            let Some(d) = buffer::state(ed, buf) else { return };
            let hits: Vec<_> = files
                .into_iter()
                .filter(|tag| {
                    let entry = &tag.entry;
                    found.contains(entry.path.as_path())
                        && d.actionable(entry)
                        && !changed.borrow().contains(&entry.key)
                })
                .collect();
            drop(changed);
            let n = marks::set_marks(ed, buf, &hits, (!unmark).then_some(MARKED));
            let mut message = marks::mark_message(n, "file", unmark);
            if !failures.is_empty() {
                message.push_str(". ");
                message.push_str(&crate::find::incomplete(&failures));
            }
            ed.message_literal(message);
            rerender(cx, buf);
        })?;
        Ok(())
    })
}

pub fn renamed(matcher: &Matcher, template: &Template, name: &str) -> Option<String> {
    let groups = captures(matcher, name)?;
    let whole = groups.first().cloned().flatten()?;
    let mut out = String::with_capacity(name.len() + 8);
    out.push_str(&name[..whole.start]);
    template.expand(
        |i| groups.get(i).cloned().flatten().and_then(|r| name.get(r)),
        0,
        &mut out,
    );
    out.push_str(&name[whole.end..]);
    Some(out)
}

/// Match only the final component, even when a file list displays a path.
pub fn rename_target(matcher: &Matcher, template: &Template, path: &Path) -> Option<(String, PathBuf)> {
    let name = path.file_name()?;
    let new = ned_platform::path::edit_name(name, |s| renamed(matcher, template, s))?;
    if new == name || Path::new(&new).file_name() != Some(new.as_os_str()) {
        return None;
    }
    let to = path.with_file_name(&new);
    Some((name.to_string_lossy().into_owned(), to))
}

fn captures(matcher: &Matcher, hay: &str) -> Option<Vec<Option<Range<usize>>>> {
    match matcher {
        Matcher::Rust(re) => re
            .captures(hay.as_bytes())
            .map(|c| (0..c.len()).map(|i| c.get(i).map(|m| m.range())).collect()),
        Matcher::Fancy(re) => re
            .captures(hay)
            .ok()
            .flatten()
            .map(|c| (0..c.len()).map(|i| c.get(i).map(|m| m.range())).collect()),
        #[allow(
            unreachable_patterns,
            reason = "PCRE2 exists only with ned-search's `pcre2` feature"
        )]
        _ => None,
    }
}

fn group_names(matcher: &Matcher) -> Vec<Option<String>> {
    match matcher {
        Matcher::Rust(re) => re.capture_names().map(|n| n.map(str::to_owned)).collect(),
        Matcher::Fancy(re) => re.capture_names().map(|n| n.map(str::to_owned)).collect(),
        #[allow(
            unreachable_patterns,
            reason = "PCRE2 exists only with ned-search's `pcre2` feature"
        )]
        _ => vec![None],
    }
}

/// `question.stop` keeps accepted renames. Quitting the prompt aborts the whole batch.
async fn ask_rename(core: &AsyncCx, inv: &Invocation, from: &str, to: &str) -> Result<Answer, CmdError> {
    let label = format!("Rename '{from}' to '{to}'? ");
    loop {
        let choice = read_choice(core, Asker::of(inv), QUESTION_MAP, &label, ops::ANSWERS).await?;
        if let Some(answer) = Answer::of(&choice) {
            return Ok(answer);
        }
    }
}

fn rename_regexp(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files) = core.update(|cx| marks::chosen(cx, &inv))??;
        let (regexp, matcher) = read_regexp(&core, &inv, "Rename from (regexp): ").await?;
        let (_, template_syntax) = core.read(|r| typed_syntax(r.editor(), inv.buffer, inv.view))?;
        let spec = ArgSpec::Text {
            prompt: Arc::from(format!("Rename {regexp} to: ")),
            history: Some(Arc::from("dired-regexp")),
            initial: Initial::Empty,
        };
        let to = match ask(&core, Asker::of(&inv), &spec, None).await? {
            ArgValue::Text(t) => t,
            _ => Arc::from(""),
        };
        let owned = group_names(&matcher);
        let names: Vec<Option<&str>> = owned.iter().map(Option::as_deref).collect();
        let template =
            Template::parse(&to, template_syntax, &names[..]).map_err(|e| CmdError::user(e.to_string()))?;
        let mut items = Vec::new();
        let mut renames = Vec::new();
        let mut all = false;
        for file in &files {
            let Some((name, to)) = rename_target(&matcher, &template, &file.path) else {
                continue;
            };
            let mut last = false;
            if !all {
                let new = to
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                match ask_rename(&core, &inv, &name, &new).await? {
                    Answer::Yes => {}
                    Answer::Last => last = true,
                    Answer::No => continue,
                    Answer::All => all = true,
                    Answer::NoneMore | Answer::Stop => break,
                }
            }
            renames.push(Arc::clone(file));
            items.push(Item {
                from: file.path.clone(),
                to: Some(to),
            });
            if last {
                break;
            }
        }
        if items.is_empty() {
            core.update(|cx| cx.editor().message("Rename: 0 files renamed"))?;
            return Ok(());
        }
        let label = format!("Rename {} by {regexp}", ops::describe(&files));
        core.update(|cx| {
            // Queue one batch so files can trade names.
            ops::enqueue(
                cx,
                Op {
                    view: Some(inv.view),
                    renames,
                    ..Op::new(Kind::Move, items, Some(buf), label)
                },
            )
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.change_marks",
                "In a directory listing (`dir.open`): change the marks of one character into another (a space unmarks).",
                change_marks,
            ),
            (
                "dir.mark_containing",
                "Mark listed files whose saved contents match a regexp, ignoring case. This skips \
                 directories. With \\[prefix.universal], unmark matching files.",
                mark_containing,
            ),
            (
                "dir.rename_regexp",
                "In a directory listing (`dir.open`): rename the marked files (or the file at point) whose names match a \
                 regexp, asking for each.",
                rename_regexp,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled(regexp: &str, to: &str) -> Option<(Matcher, Template)> {
        let pattern = Pattern::compile(regexp, Syntax::Emacs, CaseMode::Fold, Context::Picker).ok()?;
        let matcher = pattern.matcher().ok()?;
        let owned = group_names(&matcher);
        let names: Vec<Option<&str>> = owned.iter().map(Option::as_deref).collect();
        let template = Template::parse(to, TemplateSyntax::Emacs, &names[..]).ok()?;
        Some((matcher, template))
    }

    #[test]
    fn a_file_of_a_file_list_is_renamed_in_its_own_directory() {
        let (matcher, template) = compiled(r"\.txt$", ".md").expect("compiles");
        let (name, to) =
            rename_target(&matcher, &template, Path::new("/root/src/a.txt")).expect("the leaf name matches");
        assert_eq!(
            name, "a.txt",
            "matched and shown by its own name, not the listing's sub/a.txt"
        );
        assert_eq!(to, Path::new("/root/src/a.md"));
        let raw = ned_platform::test_tools::not_unicode;
        let (_, to) = rename_target(&matcher, &template, Path::new(&raw("caf", ".txt"))).expect("suffix");
        assert_eq!(to.as_os_str(), raw("caf", ".md"));
        let (matcher, template) = compiled("^src", "lib").expect("compiles");
        assert_eq!(
            rename_target(&matcher, &template, Path::new("/root/src/a.txt")),
            None,
            "the directory part is never matched"
        );
        let (matcher, template) = compiled("a", "a").expect("compiles");
        assert_eq!(
            rename_target(&matcher, &template, Path::new("/d/a")),
            None,
            "unchanged: no rename"
        );
    }
}
