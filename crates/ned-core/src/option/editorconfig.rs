// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! EditorConfig values override project and mode settings. Explicit buffer settings win.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, CpuPool, ErrorKind, Prio};

use super::provenance::Source;
use super::scope::OptScope;
use super::store::{self, SetRequest};
use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

crate::declare_options! {
    /// Whether `.editorconfig` files set the buffer options of the files they cover. On by default: the
    /// files are declarative, and other editors and CI honour them.
    pub EDITORCONFIG: bool = "files.editorconfig", default true, scopes GLOBAL, flags SAFE | PERSIST,
        apply crate::files::context::editorconfig_changed;
}

#[derive(Clone, Copy, Debug)]
enum Conversion {
    IndentStyle,
    Count,
    CountOrOff,
    Flag,
    Mapped(&'static [(&'static str, &'static str)]),
    Text,
}

const CHARSETS: [(&str, &str); 5] = [
    ("utf-8", "UTF-8"),
    ("utf-8-bom", "UTF-8 with BOM"),
    ("latin1", "Western (ISO 8859-1)"),
    ("utf-16be", "UTF-16 BE with BOM"),
    ("utf-16le", "UTF-16 LE with BOM"),
];

const END_OF_LINES: [(&str, &str); 3] = [("lf", "LF"), ("crlf", "CRLF"), ("cr", "CR")];

const PROPERTIES: [(&str, &str, Conversion); 9] = [
    ("indent_style", "indent.tabs", Conversion::IndentStyle),
    ("indent_size", "indent.width", Conversion::Count),
    ("tab_width", "editing.tab_width", Conversion::Count),
    ("end_of_line", "files.eol", Conversion::Mapped(&END_OF_LINES)),
    ("charset", "files.encoding", Conversion::Mapped(&CHARSETS)),
    (
        "trim_trailing_whitespace",
        "whitespace.trim_on_save",
        Conversion::Flag,
    ),
    (
        "insert_final_newline",
        "whitespace.final_newline",
        Conversion::Flag,
    ),
    ("max_line_length", "ui.fill_column", Conversion::CountOrOff),
    ("spelling_language", "spell.language", Conversion::Text),
];

pub fn options() -> impl Iterator<Item = &'static str> {
    PROPERTIES.iter().map(|(_, option, _)| *option)
}

/// The I/O pool needs a thread-safe representation of the option value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setting {
    Flag(bool),
    Count(u32),
    Off,
    Text(Arc<str>),
}

impl Setting {
    pub fn value(&self) -> Value {
        match self {
            Setting::Flag(b) => Value::Bool(*b),
            Setting::Count(n) => Value::Int(i64::from(*n)),
            Setting::Off => Value::Bool(false),
            Setting::Text(text) => Value::Str(Arc::clone(text)),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorConfigValues {
    pub values: Vec<(Arc<str>, Setting)>,
    pub ignored: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EditorConfigError(pub Arc<str>);

/// Blocking I/O. Use [`lookup`] to keep it off the core thread.
pub fn properties(path: &Path) -> Result<EditorConfigValues, EditorConfigError> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the blocking entry point runs on the CPU pool's I/O class (`lookup`), never on the core"
    )]
    let found = ec4rs::properties_of(path).map_err(|e| EditorConfigError(Arc::from(e.to_string())))?;
    Ok(values_of(found))
}

fn values_of(mut found: ec4rs::Properties) -> EditorConfigValues {
    found.use_fallbacks();
    let raw = |key: &str| {
        found
            .get_raw_for_key(key)
            .into_option()
            .map(str::to_ascii_lowercase)
    };
    let tab_width = raw("tab_width");
    let mut out = EditorConfigValues::default();
    for (property, option, conversion) in PROPERTIES {
        let Some(mut text) = raw(property) else {
            continue;
        };
        // `indent_size = tab` (also what the fallbacks set for tab indentation) means the tab width.
        if property == "indent_size" && text == "tab" {
            let Some(width) = &tab_width else { continue };
            text.clone_from(width);
        }
        match convert(conversion, &text) {
            Some(value) => out.values.push((Arc::from(option), value)),
            None => out.ignored.push(format!("{property} = {text}")),
        }
    }
    out
}

fn convert(conversion: Conversion, text: &str) -> Option<Setting> {
    let count = || text.parse::<u32>().ok().filter(|n| *n > 0).map(Setting::Count);
    match conversion {
        Conversion::IndentStyle => match text {
            "tab" => Some(Setting::Flag(true)),
            "space" => Some(Setting::Flag(false)),
            _ => None,
        },
        Conversion::Count => count(),
        Conversion::CountOrOff if text == "off" => Some(Setting::Off),
        Conversion::CountOrOff => count(),
        Conversion::Flag => match text {
            "true" => Some(Setting::Flag(true)),
            "false" => Some(Setting::Flag(false)),
            _ => None,
        },
        Conversion::Mapped(words) => words
            .iter()
            .find(|(word, _)| *word == text)
            .map(|(_, value)| Setting::Text(Arc::from(*value))),
        Conversion::Text => (!text.is_empty()).then(|| Setting::Text(Arc::from(text))),
    }
}

pub async fn lookup(
    cpu: &CpuPool,
    cancel: CancelToken,
    path: PathBuf,
) -> Result<EditorConfigValues, EditorConfigError> {
    cpu.run(Prio::Io, cancel, move |_| properties(&path))
        .await
        .map_err(|_| EditorConfigError(Arc::from("the lookup was cancelled")))?
}

pub(crate) async fn for_file(
    core: &AsyncCx,
    cancel: &CancelToken,
    path: PathBuf,
) -> Result<EditorConfigValues, EditorConfigError> {
    use ned_platform::fs::ssh;
    if !ssh::is_remote(&path) {
        return lookup(&core.services().cpu, cancel.clone(), path).await;
    }
    let mut parent = ssh::parent(&path);
    let mut configs = Vec::new();
    while let Some(dir) = parent {
        let file = dir.join(".editorconfig");
        let read = crate::command::args::cancellable(cancel, core.services().vfs.read(&file))
            .await
            .map_err(|err| EditorConfigError(Arc::from(err.to_string())))?;
        match read {
            Ok(bytes) => {
                let parser = ec4rs::ConfigParser::new(std::io::Cursor::new(bytes))
                    .map_err(|err| EditorConfigError(Arc::from(err.to_string())))?;
                let root = parser.is_root;
                configs.push((dir.clone(), parser));
                if root {
                    break;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(EditorConfigError(Arc::from(format!(
                    "{}: {err}",
                    ned_platform::path::shown(&file)
                ))));
            }
        }
        parent = ssh::parent(&dir);
    }
    core.services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| apply_configs(&path, configs))
        .await
        .map_err(|_| EditorConfigError(Arc::from("the lookup was cancelled")))?
}

fn apply_configs<R: std::io::BufRead>(
    path: &Path,
    configs: Vec<(PathBuf, ec4rs::ConfigParser<R>)>,
) -> Result<EditorConfigValues, EditorConfigError> {
    use ec4rs::PropertiesSource;
    let mut found = ec4rs::Properties::new();
    for (dir, mut parser) in configs.into_iter().rev() {
        parser
            .apply_to(&mut found, path.strip_prefix(dir).unwrap_or(path))
            .map_err(|e| EditorConfigError(Arc::from(e.to_string())))?;
    }
    Ok(values_of(found))
}

/// Replaces the previous lookup's settings. Missing definitions are skipped.
pub fn apply(cx: &mut Cx<'_>, b: BufferId, values: &EditorConfigValues) {
    let scope = OptScope::EditorConfig(b);
    let ed = cx.editor();
    let earlier: Vec<_> = store::held_ids(ed, &scope);
    let mut requests: Vec<SetRequest> = earlier
        .into_iter()
        .filter(|id| {
            let name = ed.reg.options.get(*id).map(|d| &d.name);
            !values.values.iter().any(|(option, _)| Some(option) == name)
        })
        .map(|option| SetRequest {
            option,
            scope: scope.clone(),
            value: None,
            source: Source::EditorConfig,
        })
        .collect();
    requests.extend(values.values.iter().filter_map(|(name, setting)| {
        Some(SetRequest {
            option: ed.reg.options.id(name)?,
            scope: scope.clone(),
            value: Some(setting.value()),
            source: Source::EditorConfig,
        })
    }));
    for request in requests {
        if let Err(err) = store::set_now(cx, request) {
            cx.editor()
                .message(format!("[ned][warning] .editorconfig: {err}"));
        }
    }
}

fn apply_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (enabled, file) = core
            .read(|r| {
                let ed = r.editor();
                let enabled = super::opt(ed, EDITORCONFIG, inv.buffer, inv.view);
                let file = ed.buffers.get(inv.buffer)?.file.as_ref()?.path.clone();
                Some((enabled, file))
            })?
            .ok_or_else(|| CmdError::user("The buffer visits no file"))?;
        if !enabled {
            return Err(CmdError::user("files.editorconfig is off"));
        }
        let values = for_file(&core, &inv.cancel, file.clone())
            .await
            .map_err(|err| CmdError::failed(ErrorKind::Io, &err))?;
        core.update(|cx| {
            let Some(b) = cx.editor().buffers.get_mut(inv.buffer) else {
                return;
            };
            if b.file.as_ref().is_none_or(|f| f.path != file) {
                return;
            }
            b.ext
                .get_or_default::<crate::files::context::FileContext>()
                .editorconfig = Some(values);
            let before = cx.editor().messages.last().cloned();
            crate::files::context::apply_options(cx, inv.buffer);
            crate::files::context::new_file_meta_of(cx.editor(), inv.buffer);
            let ed = cx.editor();
            // Leave any warning from the option setter visible.
            if ed.messages.last() != before.as_ref() {
                return;
            }
            let applied: Vec<_> = options()
                .filter_map(|name| {
                    let id = ed.reg.options.id(name)?;
                    let (value, layer, _) = store::origin(ed, id, Some(inv.buffer), Some(inv.view));
                    (layer == "editorconfig")
                        .then(|| format!("{name} = {}", super::literal::lua_value(&value)))
                })
                .collect();
            if applied.is_empty() {
                ed.message("No .editorconfig settings apply here");
            } else {
                ed.message_literal(format!("Applied .editorconfig ({})", applied.join(", ")));
            }
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "editorconfig.apply",
        "Apply the .editorconfig files of the current buffer's file again.",
        Handler::Async(apply_command),
    ))?;
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread creates and inspects its private file fixtures"
)]
mod tests {
    use super::*;

    #[test]
    fn applying_updates_the_file_context_unless_the_visit_moved() {
        crate::files::visit::tests::with_file("apply-config", async |t, b, path, _| {
            // The visit reads its own settings in parallel with the file contents.
            while t.read(|ed| crate::files::context::context(ed, b).is_none()) {
                tokio::task::yield_now().await;
            }
            let config = path.with_file_name(".editorconfig");
            let inv = t.update(|cx| {
                let ed = cx.editor();
                let mut inv = ed.test_invocation(ed.reg.commands.id("editorconfig.apply").unwrap());
                ed.show_buffer(inv.view, b);
                inv.buffer = b;
                inv
            });
            std::fs::write(&config, "root=true\n[*.txt]\nindent_size=7\n").unwrap();
            apply_command(t.core.clone(), inv.clone(), Args::default())
                .await
                .unwrap();
            let cached = || {
                t.read(|ed| {
                    crate::files::context::context(ed, b)
                        .unwrap()
                        .editorconfig
                        .clone()
                        .unwrap()
                })
            };
            assert!(cached().values.iter().any(|(_, v)| *v == Setting::Count(7)));
            std::fs::write(&config, "root=true\n[*.txt]\nindent_size=4\n").unwrap();
            let held = t.hold(ned_base::Prio::Io);
            let mut changed = apply_command(t.core.clone(), inv, Args::default());
            assert!(futures_util::poll!(&mut changed).is_pending());
            drop(held);
            t.update(|cx| crate::files::visit::renamed(cx, b, path.with_extension("rs")));
            changed.await.unwrap();
            assert!(cached().values.iter().any(|(_, v)| *v == Setting::Count(7)));
        });
    }

    #[test]
    fn remote_sections_use_paths_relative_to_their_own_directory() {
        let configs = [
            ("/ssh:h:/p/src", "[*.rs]\nindent_size=3\n"),
            ("/ssh:h:/p", "root=true\n[src/*.rs]\nindent_size=4\ntab_width=7\n"),
        ]
        .map(|(dir, text)| {
            (
                PathBuf::from(dir),
                ec4rs::ConfigParser::new(text.as_bytes()).unwrap(),
            )
        });
        let found = apply_configs(Path::new("/ssh:h:/p/src/lib.rs"), Vec::from(configs)).unwrap();
        assert!(found.values.iter().any(|(_, v)| *v == Setting::Count(3)));
        assert!(found.values.iter().any(|(_, v)| *v == Setting::Count(7)));
    }
}
