// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Create a user language pack from a grammar repository.

mod builtin;
mod checkout;
mod repository;

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{fs, io};

use futures_util::future::LocalBoxFuture;
use ned_base::cpu_pool::Prio;
use ned_base::reaper::Deferred;
use ned_base::{BufferId, CancelToken, LanguageId, OptionId, ViewId};
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Initial, Invocation,
};
use ned_core::cx::AsyncCx;
use ned_core::editor::Editor;
use ned_core::files::visit;
use ned_core::keymap::places;
use ned_core::option::{OptScope, Source, opt, store};
use ned_core::prompt::{Asker, ask, ask_with_default};
use ned_core::redisplay::modeline::{Activity, set_activity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::languages;
use ned_core::value::Value;
use ned_lang::pack::{self, Pack, PackFiles, PackGrammar, PackOrigin};
use ned_platform::dirs::Dirs;
use ned_platform::fs::{SaveRequest, atomic};

use crate::language_install::{self, PACKS_DIR};
use ned_core::option::literal::toml_string;
use repository::Grammar;

pub const NEW: &str = "language.new";

const DEFAULT_COMMENT: &str = "# ";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scaffold {
    name: String,
    git: String,
    rev: String,
    files: Vec<String>,
    comment: String,
    mode: String,
    grammar: Grammar,
}

impl Scaffold {
    fn manifest(&self) -> String {
        let quote = toml_string;
        let files: Vec<String> = self.files.iter().map(|f| quote(f)).collect();
        let mut out = format!(
            "# Created by `language.new`.\n\ndisplay_name = {display}\nfiles = [{files}]\n",
            display = quote(self.grammar.display.as_deref().unwrap_or(&self.name)),
            files = files.join(", "),
        );
        if let Some(scope) = &self.grammar.scope {
            let _ = writeln!(out, "# Tree-sitter scope: {}", quote(scope));
        }
        if let Some(pattern) = &self.grammar.injection {
            let _ = writeln!(out, "injection = {}", quote(pattern));
        }
        let _ = write!(
            out,
            "\n[grammar]\ngit = {}\nrev = {}\n",
            quote(&self.git),
            quote(&self.rev)
        );
        if let Some(dir) = &self.grammar.subpath {
            let _ = writeln!(out, "subpath = {}", quote(dir));
        }
        if let Some(name) = &self.grammar.name
            && name != &self.name
        {
            let _ = writeln!(out, "name = {}", quote(name));
        }
        let start = self.comment.trim();
        let entries = syntax_entries(start);
        if !entries.is_empty() {
            let entries: Vec<String> = entries
                .iter()
                .map(|(chars, class)| format!("[{}, {}]", quote(chars), quote(class)))
                .collect();
            let _ = write!(out, "\n[syntax]\nentries = [{}]\n", entries.join(", "));
        }
        let skip = format!("{}[ \\t]*", regex::escape(start));
        let _ = write!(
            out,
            "\n[comment]\nstart = {}\nstart_skip = {}\n",
            quote(&self.comment),
            quote(&skip)
        );
        if entries.is_empty() {
            out.push_str("use_syntax = false\n");
        }
        let _ = write!(
            out,
            "\n[indent]\nengine = {}\noffset = 4\n\n[mode]\nname = {}\n",
            quote(if self.grammar.braces { "brace" } else { "relative" }),
            quote(&self.mode)
        );
        out
    }

    fn highlights(&self) -> String {
        format!(
            "; Highlights of {name} in ned's capture vocabulary. A capture paints the face of its \
             name, else\n; of its longest dotted prefix (@keyword.control.import, @keyword.control, \
             @keyword); a theme's\n; [syntax] section colours any of them, and without one each takes the \
             syntax face of its kind\n; (syntax-keyword). The node names are the grammar's \
             (src/node-types.json): a pattern that\n; names a node the grammar lacks keeps the file from \
             compiling. Uncomment and adapt:\n;\n{}",
            EXAMPLE
                .lines()
                .map(|line| format!("; {line}\n"))
                .collect::<String>(),
            name = self.name,
        )
    }
}

const EXAMPLE: &str = r#"(comment) @comment
(string) @string
(escape_sequence) @constant.character.escape
(number) @constant.numeric
["if" "else" "while" "for" "return"] @keyword.control
"import" @keyword.control.import
(function_definition name: (identifier) @function)
(call_expression function: (identifier) @function.call)
(type_identifier) @type
(parameter (identifier) @variable.parameter)
(identifier) @variable"#;

/// In Emacs syntax, `. 12` marks both halves of a doubled delimiter like `//`.
/// Longer delimiters rely on the comment start regex alone.
fn syntax_entries(start: &str) -> Vec<(String, String)> {
    let mut chars = start.chars();
    let entries = match (chars.next(), chars.next(), chars.next()) {
        (Some(a), None, _) => vec![(a.to_string(), "<".to_owned())],
        (Some(a), Some(b), None) if a == b => vec![(a.to_string(), ". 12".to_owned())],
        (Some(a), Some(b), None) => vec![
            (a.to_string(), ". 1".to_owned()),
            (b.to_string(), ". 2".to_owned()),
        ],
        _ => return Vec::new(),
    };
    entries
        .into_iter()
        .chain([("\n".to_owned(), ">".to_owned())])
        .collect()
}

/// The pack name doubles as a directory name and the default mode name.
/// The default C symbol is `tree_sitter_<name>` with `-` replaced by `_`.
fn valid_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn check_name(name: &str) -> Result<(), CmdError> {
    if valid_name(name) {
        return Ok(());
    }
    Err(CmdError::user(format!(
        "`{name}` cannot name a language: use letters, digits, `_` and `-`"
    )))
}

/// A collision could replace a language or fail mode registration after writing the pack.
fn check_new(ed: &Editor, name: &str) -> Result<(), CmdError> {
    if languages(ed).by_name(name).is_some() {
        return Err(CmdError::user(format!("The language `{name}` exists already")));
    }
    if ed.reg.modes.id(name).is_some() {
        return Err(CmdError::user(format!("The mode `{name}` exists already")));
    }
    if let Some(owner) = places::taken_for_language(ed, name) {
        return Err(CmdError::user(format!("The name `{name}` is taken by {owner}")));
    }
    Ok(())
}

fn check(scaffold: &Scaffold) -> Result<PackGrammar, CmdError> {
    check_name(&scaffold.name)?;
    let files = PackFiles {
        name: Arc::from(scaffold.name.as_str()),
        manifest: scaffold.manifest().into(),
        indent: None,
        queries: Vec::new(),
        origin: PackOrigin::User(PathBuf::new()),
    };
    let pack = Pack::parse(LanguageId(0), &files).map_err(|err| CmdError::user(err.to_string()))?;
    ned_lang::Languages::new()
        .define(pack.def)
        .map_err(|err| CmdError::user(err.to_string()))?;
    pack.grammar
        .ok_or_else(|| CmdError::user("The pack has no grammar source"))
}

/// Write the queries before publishing the manifest, so a simultaneous directory read sees
/// either the complete pack or no pack. Only the invocation that creates the directory owns it.
#[expect(
    clippy::disallowed_methods,
    reason = "the I/O lane reserves the pack name and rolls back its own incomplete directory"
)]
fn write(dir: &Path, scaffold: &Scaffold, cancel: &CancelToken) -> io::Result<PackFiles> {
    let pack = dir.join(&scaffold.name);
    ned_platform::fs::ops::create_dir_all(dir)?;
    ned_platform::dirs::check_access(&pack)?;
    fs::create_dir(&pack).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            io::Error::new(e.kind(), format!("{} exists already", pack.display()))
        } else {
            e
        }
    })?;
    let request = SaveRequest {
        create_parents: true,
        replace_protected: true,
        ..SaveRequest::default()
    };
    let result = (|| {
        let queries = pack.join("queries");
        for (name, source) in &scaffold.grammar.queries {
            cancel.check().map_err(io::Error::other)?;
            atomic::save_named(&queries.join(name), source.as_bytes(), &request)?;
        }
        if !scaffold.grammar.queries.contains_key("highlights.scm") {
            atomic::save_named(
                &queries.join("highlights.scm"),
                scaffold.highlights().as_bytes(),
                &request,
            )?;
        }
        cancel.check().map_err(io::Error::other)?;
        atomic::save_named(
            &pack.join("language.toml"),
            scaffold.manifest().as_bytes(),
            &request,
        )?;
        pack::read_pack(&pack).map_err(io::Error::other)
    })();
    if result.is_err() {
        fs::remove_dir_all(&pack)?;
    }
    result
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        NEW,
        "Create a language pack from a grammar repository URL or local path. Pin its commit, import its \
         queries and ask for missing settings. Open language.toml for review and start building the grammar.",
        Handler::Async(new_command),
    ))?;
    Ok(())
}

async fn answer(
    core: &AsyncCx,
    inv: &Invocation,
    argument: Option<&ArgValue>,
    prompt: &str,
    default: &str,
) -> Result<String, CmdError> {
    let given = argument.and_then(text_arg);
    let text = match given {
        Some(text) => text.to_owned(),
        None => {
            let spec = ArgSpec::Text {
                prompt: Arc::from(prompt),
                history: None,
                initial: Initial::Text(Arc::from(default)),
            };
            match ask_with_default(core, Asker::of(inv), &spec, default).await? {
                ArgValue::Text(text) => text.to_string(),
                _ => String::new(),
            }
        }
    };
    let text = text.trim_end_matches('\n');
    Ok(if text.trim().is_empty() {
        default.to_owned()
    } else {
        text.to_owned()
    })
}

fn text_arg(argument: &ArgValue) -> Option<&str> {
    match argument {
        ArgValue::Text(text) | ArgValue::Value(Value::Str(text)) => Some(text),
        _ => None,
    }
}

/// Resolve local names against the invoking buffer before git changes working directories.
fn repository(core: &AsyncCx, inv: &Invocation, source: &str) -> Result<String, CmdError> {
    let source = source.trim();
    PackGrammar::check_source(source, "HEAD", None).map_err(CmdError::user)?;
    if source.contains("://") {
        return if ["https://", "git://", "ssh://", "file://"]
            .iter()
            .any(|scheme| source.starts_with(scheme))
        {
            Ok(source.to_owned())
        } else {
            Err(CmdError::user("Use an HTTPS or git URL, or a local path"))
        };
    }
    if builtin::scp_remote(source).is_some() {
        return Ok(source.to_owned());
    }
    // Allow drive paths (`C:/…`) but reject typos like `htps:/…`.
    if let Some((scheme, _)) = source.split_once(":/")
        && scheme.len() > 1
        && scheme.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return Err(CmdError::user("Use an HTTPS or git URL, or a local path"));
    }
    let dir = core.read(|r| ned_core::view::buffer_dir(r.editor(), inv.view))?;
    let resolved = visit::resolve_path(&dir, Path::new(source));
    let path = ned_platform::remote::wsl::windows_dir(&resolved).unwrap_or(resolved);
    let absolute = std::path::absolute(path).map_err(|e| CmdError::user(e.to_string()))?;
    Ok(absolute.to_string_lossy().into_owned())
}

async fn user_copy(
    core: &AsyncCx,
    inv: &Invocation,
    known: &builtin::Builtin,
    argument: Option<&ArgValue>,
) -> Result<bool, CmdError> {
    if let Some(answer) = argument {
        return Ok(matches!(
            answer,
            ArgValue::Bool(true) | ArgValue::Value(Value::Bool(true))
        ));
    }
    let spec = ArgSpec::YesNo {
        prompt: Arc::from(format!("{}. Make a user copy that replaces it?", known.hint)),
    };
    let answer = ask(core, Asker::of(inv), &spec, None).await?;
    Ok(answer == ArgValue::Bool(true))
}

#[derive(Default)]
struct ActiveImports(usize);

/// Overlapping imports share one spinner until the last finishes.
async fn working<T>(
    core: &AsyncCx,
    inv: &Invocation,
    message: &str,
    work: impl Future<Output = Result<T, CmdError>>,
) -> Result<T, CmdError> {
    core.update(|cx| {
        // Let the quit key through while the worker remains in the invocation's quit scope.
        cx.gate().prompt_opened(inv.id);
        let ed = cx.editor();
        ed.ext.get_or_default::<ActiveImports>().0 += 1;
        set_activity(
            ed,
            NEW,
            Some(Activity {
                text: "Language pack".into(),
                failed: false,
                running: true,
                command: None,
            }),
        );
        ed.message(format!("{message}… (\\[keyboard.quit_dwim] to stop)"));
    })?;
    let result = work.await;
    core.update(|cx| {
        cx.gate().prompt_closed(inv.id);
        let ed = cx.editor();
        let active = &mut ed.ext.get_or_default::<ActiveImports>().0;
        *active -= 1;
        if *active == 0 {
            set_activity(ed, NEW, None);
        }
    })?;
    result
}

async fn ask_scaffold(
    core: &AsyncCx,
    inv: &Invocation,
    args: &Args,
) -> Result<Option<(Scaffold, Deferred<checkout::Scratch>)>, CmdError> {
    let mut answers = args.0.iter();
    let source = answer(
        core,
        inv,
        answers.next(),
        "Grammar repository (URL or local path): ",
        "",
    )
    .await?;
    let git = repository(core, inv, &source)?;
    let url = git.clone();
    let known = working(core, inv, "Checking grammar repository", async {
        Ok(core
            .services()
            .cpu
            .run(Prio::Io, inv.cancel.clone(), move |_| builtin::find(&url))
            .await?)
    })
    .await?;
    if let Some(known) = &known
        && !user_copy(core, inv, known, answers.next()).await?
    {
        core.update(|cx| cx.editor().message(known.hint.clone()))?;
        return Ok(None);
    }
    let cache = core
        .read(|r| r.editor().ext.get::<Dirs>().map(|d| d.cache().to_owned()))?
        .ok_or_else(|| CmdError::user("No cache directory for the grammar checkout"))?;
    let (rev, mut grammar, scratch) = working(
        core,
        inv,
        "Cloning and inspecting grammar repository",
        checkout::inspect(
            core,
            cache,
            &git,
            known.as_ref().map(|b| b.path.clone()),
            &inv.cancel,
        ),
    )
    .await?;
    let candidate = git
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or("");
    let guess = grammar
        .scope
        .as_deref()
        .and_then(|s| s.strip_prefix("source."))
        .filter(|name| valid_name(name))
        .unwrap_or_else(|| candidate.strip_prefix("tree-sitter-").unwrap_or(candidate));
    let name = match known.as_ref().map(|b| &b.name).or(grammar.name.as_ref()) {
        Some(name) => name.clone(),
        None => answer(
            core,
            inv,
            answers.next(),
            "Language name: ",
            if valid_name(guess) { guess } else { "" },
        )
        .await?
        .trim()
        .to_owned(),
    };
    check_name(&name)?;
    language_install::wait_for_packs(core, inv).await?;
    if known.is_none() {
        core.read(|r| check_new(r.editor(), &name))??;
    }
    let files = if grammar.files.is_empty() {
        answer(
            core,
            inv,
            answers.next(),
            "File names (globs): ",
            &format!("*.{name}"),
        )
        .await?
        .split([' ', ','])
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
    } else {
        std::mem::take(&mut grammar.files)
    };
    if files.is_empty() {
        return Err(CmdError::user("No file names given"));
    }
    let comment = match grammar.comment.take() {
        Some(start) => start,
        None => answer(core, inv, answers.next(), "Comment start: ", DEFAULT_COMMENT).await?,
    };
    let mode = known.map_or_else(|| name.clone(), |b| b.mode);
    Ok(Some((
        Scaffold {
            name,
            git,
            rev,
            files,
            comment,
            mode,
            grammar,
        },
        scratch,
    )))
}

fn new_command(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        language_install::require_window(&core)?;
        let Some((scaffold, scratch)) = ask_scaffold(&core, &inv, &args).await? else {
            return Ok(());
        };
        let (dir, configure, at_startup) = core.read(|r| {
            let ed = r.editor();
            let configured = opt(ed, PACKS_DIR, BufferId::default(), ViewId::default());
            let id = ed.reg.options.id(PACKS_DIR.name);
            let dir = if configured.is_empty() {
                ed.ext.get::<Dirs>().map(|d| d.config().join("languages"))
            } else {
                Some(PathBuf::from(&*configured))
            };
            (
                dir,
                id.filter(|_| configured.is_empty()),
                !configured.is_empty() && id.is_some_and(|id| read_at_startup(ed, id)),
            )
        })?;
        let dir = dir.ok_or_else(|| CmdError::user("No directory for language packs"))?;
        let parser = scaffold.grammar.parser;
        let manifest = dir.join(&scaffold.name).join("language.toml");
        let target = dir.clone();
        let builds = core.update(|cx| language_install::grammar_dir(cx.editor(), core.services()))?;
        inv.cancel.check()?;
        let cancel = inv.cancel.clone();
        let message = format!("Writing the {} language pack", scaffold.name);
        let files = working(&core, &inv, &message, async {
            core.services()
                .cpu
                .run(Prio::Io, CancelToken::never(), move |_| {
                    let grammar = check(&scaffold)?;
                    cancel.check()?;
                    let files = write(&target, &scaffold, &cancel).map_err(|e| {
                        if cancel.is_cancelled() {
                            CmdError::Quit
                        } else {
                            CmdError::user(format!("Cannot write the language pack: {e}"))
                        }
                    })?;
                    if parser && let Some(builds) = builds {
                        // On a different volume the normal first-open fetch supplies the same pin.
                        let _ = builds.adopt_checkout(&grammar, &scratch.path);
                    }
                    Ok(files)
                })
                .await?
        })
        .await?;
        let shown_dir = ned_platform::path::shown(&dir);
        if let Some(id) = configure {
            core.set_option(id, OptScope::Global, Value::Str(Arc::from(shown_dir.as_ref())))
                .await
                .map_err(|e| CmdError::user(e.to_string()))?;
            language_install::wait_for_packs(&core, &inv).await?;
        } else {
            language_install::wait_for_packs(&core, &inv).await?;
            core.update(|cx| language_install::define_packs(cx, std::slice::from_ref(&files)))?;
        }
        let startup = if at_startup {
            String::new()
        } else {
            format!("; set `language.packs_dir` to {shown_dir} in init.lua to read it at startup")
        };
        visit::find(&core, inv.view, &manifest, &inv.cancel).await?;
        core.update(|cx| {
            languages(cx.editor())
                .by_name(&files.name)
                .ok_or_else(|| CmdError::user("Cannot register the new language pack"))?;
            if !parser {
                cx.editor().message(format!(
                    "Wrote {}. The {} grammar needs src/parser.c before it can build{startup}",
                    ned_platform::path::shown(&manifest),
                    files.name
                ));
                return Ok(());
            }
            cx.editor().message(format!(
                "Wrote {}. Starting the {} grammar build{startup}",
                ned_platform::path::shown(&manifest),
                files.name
            ));
            language_install::build_new(cx, &files.name)
        })?
    })
}

/// A session value from an earlier `language.new` will not survive a restart.
fn read_at_startup(ed: &Editor, id: OptionId) -> bool {
    let (_, _, provenance) = store::origin(ed, id, None, None);
    provenance.is_some_and(|p| match p.source {
        Source::SettingsToml { .. } => true,
        Source::Unit { file, .. } => ed.ext.get::<Dirs>().is_some_and(|d| {
            ned_store::config::LUA_FILES
                .into_iter()
                .any(|name| d.config().join(name) == Path::new(file.as_ref()))
        }),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scaffold(comment: &str) -> Scaffold {
        Scaffold {
            name: "mylang".to_owned(),
            git: "https://example.org/tree-sitter-mylang".to_owned(),
            rev: "0123abcd".to_owned(),
            files: vec!["*.my".to_owned(), "Myfile".to_owned()],
            comment: comment.to_owned(),
            mode: "mylang".into(),
            grammar: Grammar::default(),
        }
    }

    #[test]
    fn bad_answers_are_refused_before_anything_is_written() {
        assert!(check(&scaffold("# ")).is_ok());
        let named = |name: &str| Scaffold {
            name: name.to_owned(),
            ..scaffold("# ")
        };
        for name in ["", "-x", "a b", "../x", "x/y", "x.y"] {
            assert!(check(&named(name)).is_err(), "{name:?}");
        }
        let unpinned = Scaffold {
            rev: "--upload-pack=x".to_owned(),
            ..scaffold("# ")
        };
        assert!(check(&unpinned).is_err());
    }
}
