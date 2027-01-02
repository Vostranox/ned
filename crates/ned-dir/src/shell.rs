// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Expand `*` once for all files and `?` once per file. Detect background requests before
//! inserting names. On cmd and PowerShell, trailing `&` still runs files sequentially.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use futures_util::future::LocalBoxFuture;
use ned_base::{BatchLimits, BufferId, CancelToken, batch_channel};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Initial, Invocation, StaticPlace};
use ned_core::edit::{Caps, Origin};
use ned_core::option::{OptionError, opt};
use ned_core::project::ask::{self, Use};
use ned_core::project::config;
use ned_core::prompt::{Asker, SHELL_MAP, ask_with_map};
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::ShellKind;
use ned_core::value::Value;
use ned_core::view::display_rule::{DisplayAction, DisplayParams, display_buffer};
use ned_core::{AsyncCx, CmdError};
use ned_platform::fs::ssh::{RemoteName, is_remote};
use ned_platform::remote::wsl;
use ned_proc::output::batch::BatchingSink;
use ned_proc::output::shown::ShownText;
use ned_proc::{Capture, ChildContext, ExitStatus, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_search::regex::{CaseMode, Context, Matcher, Pattern, RegexError, Syntax};
use tokio::sync::Notify;

use crate::buffer;
use crate::marks;

/// Unpacks an rpm. GNU cpio needs the last option to keep a member named `../x` in the directory.
const UNPACK_RPM: &str = "rpm2cpio * | cpio -id --no-absolute-filenames";

/// [`UNPACK_RPM`] with macOS's own cpio, which has no such option and refuses those names by itself.
const UNPACK_RPM_MACOS: &str = "rpm2cpio * | /usr/bin/cpio -id";

const GUESSES: &[(&str, &str)] = &[
    (r"\.tar\'", "tar xf"),
    (
        r"\.\(?:tar\.\(?:gz\|bz2\|xz\|zst\|Z\|lz\)\|tgz\|tbz2?\|txz\)\'",
        "tar xf",
    ),
    (r"\.zip\'", "unzip"),
    (r"\.7z\'", "7z x"),
    (r"\.rar\'", "unrar x"),
    (r"\.gz\'", "gunzip"),
    (r"\.bz2\'", "bunzip2"),
    (r"\.xz\'", "unxz"),
    (r"\.zst\'", "unzstd"),
    (r"\.Z\'", "uncompress"),
    (r"\.deb\'", "dpkg -x"),
    (r"\.rpm\'", UNPACK_RPM),
    (r"\.\(?:diff\|patch\)\'", "cat * | patch"),
    (r"\.sh\'", "sh"),
    (r"\.py\'", "python3"),
    (r"\.pl\'", "perl"),
    (r"\.rb\'", "ruby"),
    (r"\.lua\'", "lua"),
    (
        r"\.\(?:png\|jpe?g\|gif\|webp\|svg\|bmp\|tiff?\|pdf\|e?ps\|djvu\|html?\|mp[34]\|mkv\|webm\|avi\|mov\|ogg\|flac\|wav\|odt\|ods\|docx?\|xlsx?\|pptx?\)\'",
        "xdg-open",
    ),
];

ned_core::declare_options! {
    /// Commands `\<dir>\[dir.shell_command]` and `\[dir.async_shell_command]` offer for files by name, before the built-in guesses: an Emacs regexp of the
    /// file's name and the command; the prompt offers it when every file chosen matches, and an empty answer
    /// runs it.
    pub GUESS_SHELL: BTreeMap<Arc<str>, Arc<str>> = "dir.guess_shell", default BTreeMap::new(),
        scopes GLOBAL, flags PERSIST,
        example BTreeMap::from([(Arc::from(r"\.log\'"), Arc::from("tail -n 100"))]), validate check_guesses;
}

fn name_matcher(regexp: &str) -> Result<Matcher, RegexError> {
    Pattern::compile(regexp, Syntax::Emacs, CaseMode::Fold, Context::Picker)?.matcher()
}

fn check_guesses(value: &Value) -> Result<(), OptionError> {
    if let Value::Map(rules) = value {
        for regexp in rules.keys() {
            name_matcher(regexp).map_err(|err| OptionError::Applier {
                name: Arc::from(GUESS_SHELL.name),
                message: Arc::from(err.to_string()),
            })?;
        }
    }
    Ok(())
}

static BUILT_IN: LazyLock<Vec<(Option<Matcher>, &'static str)>> = LazyLock::new(|| {
    GUESSES
        .iter()
        .map(|(regexp, command)| (name_matcher(regexp).ok(), *command))
        .collect()
});

/// A single rule must match every name. User rules take precedence.
pub fn guess<'a>(user: &'a BTreeMap<Arc<str>, Arc<str>>, names: &[&str], dir: &Path) -> Option<&'a str> {
    if names.is_empty() {
        return None;
    }
    let all = |m: &Matcher| names.iter().all(|n| m.is_match(n.as_bytes()).unwrap_or(false));
    // User rules can change between prompts, so only the built-in matchers are cached.
    user.iter()
        .find(|(regexp, _)| name_matcher(regexp).is_ok_and(|m| all(&m)))
        .map(|(_, command)| &**command)
        .or_else(|| {
            BUILT_IN
                .iter()
                .find(|(m, _)| m.as_ref().is_some_and(all))
                .map(|(_, command)| match *command {
                    UNPACK_RPM
                        if ned_platform::RUNNING_ON_MACOS && !ned_platform::fs::ssh::is_remote(dir) =>
                    {
                        UNPACK_RPM_MACOS
                    }
                    command => command,
                })
        })
}

pub const OUTPUT_BUFFER: &str = "Shell Command Output";

const OUTPUT_KIND: &str = "output";

const OUTPUT_LIMIT: usize = 4 << 20;

/// Find complete, unquoted shell words once, before inserting any file names.
/// The backquoted placeholder also works inside a word.
fn substitutions(cmd: &str, kind: ShellKind) -> (Vec<&OsStr>, bool, bool) {
    let escape = match kind {
        ShellKind::Cmd => b'^',
        ShellKind::PowerShell | ShellKind::Pwsh => b'`',
        _ => b'\\',
    };
    let boundary =
        |b: u8| b.is_ascii_whitespace() || b"|&<>()".contains(&b) || (b == b';' && kind != ShellKind::Cmd);
    let bytes = cmd.as_bytes();
    let mut parts = Vec::new();
    let (mut star, mut qmark, mut offset) = (false, false, 0);
    let mut quote = None;
    let mut nested = Vec::new();
    let mut start = true;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote.is_none() && bytes[i..].starts_with(b"`?`") {
            parts.push(OsStr::new(&cmd[offset..i]));
            qmark = true;
            i += 3;
            offset = i;
            start = false;
            continue;
        }
        // A command substitution starts its own quoting context even inside double quotes.
        if quote.is_none() && nested.last().is_some_and(|&(end, _)| end == b) {
            quote = nested.pop().and_then(|(_, outer)| outer);
            start = false;
            i += 1;
            continue;
        }
        if b == escape && quote != Some(b'\'') {
            i += 1;
        } else if quote != Some(b'\'')
            && !matches!(kind, ShellKind::Cmd | ShellKind::Nu)
            && bytes[i..].starts_with(b"$(")
            && !bytes[i..].starts_with(b"$((")
        {
            nested.push((b')', quote.take()));
            start = true;
            i += 2;
            continue;
        } else if kind == ShellKind::Posix && b == b'`' && quote != Some(b'\'') {
            nested.push((b'`', quote.take()));
            start = true;
            i += 1;
            continue;
        } else if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || (b == b'\'' && kind != ShellKind::Cmd) {
            quote = Some(b);
        } else if b == b'(' && !nested.is_empty() {
            nested.push((b')', None));
        } else if start
            && matches!(b, b'*' | b'?')
            && bytes
                .get(i + 1)
                .is_none_or(|&c| boundary(c) || nested.last().is_some_and(|&(end, _)| end == c))
        {
            parts.push(OsStr::new(&cmd[offset..i]));
            star |= b == b'*';
            qmark |= b == b'?';
            offset = i + 1;
        }
        start = quote.is_none() && boundary(b);
        i += 1;
    }
    parts.push(OsStr::new(&cmd[offset..]));
    (parts, star, qmark)
}

/// Quoting a leading dash still lets the program treat a name as an option.
fn operand(name: &OsStr, kind: ShellKind) -> Option<OsString> {
    ned_platform::path::edit_name(name, |s| {
        let dot = if kind == ShellKind::Cmd { ".\\" } else { "./" };
        Some(if s.starts_with('-') {
            kind.quote(&format!("{dot}{s}"))
        } else {
            kind.quote(s)
        })
    })
}

fn in_background(cmd: &str) -> bool {
    let cmd = cmd.trim_end();
    cmd.ends_with('&') && !cmd.ends_with("&&")
}

pub fn command_line(cmd: &str, files: &[impl AsRef<OsStr>], kind: ShellKind) -> Result<OsString, CmdError> {
    let trimmed = cmd.trim_end();
    let background = in_background(trimmed);
    let cmd = if background {
        trimmed[..trimmed.len() - 1].trim_end()
    } else {
        trimmed
    };
    // A semicolon before `&` keeps the per-file commands sequential.
    let sequential = cmd.ends_with(';');
    let cmd = if sequential {
        cmd[..cmd.len() - 1].trim_end()
    } else {
        cmd
    };
    let (parts, star, qmark) = substitutions(cmd, kind);
    if star && qmark {
        return Err(CmdError::user(
            "You can not combine `*' and `?' substitution marks",
        ));
    }
    let quoted = files
        .iter()
        .map(|f| operand(f.as_ref(), kind))
        .collect::<Option<Vec<_>>>()
        .ok_or(CmdError::Cancelled)?;
    let posix = matches!(kind, ShellKind::Posix | ShellKind::Fish);
    let parallel = background && !sequential && posix;
    let mut line = if star {
        parts.join(quoted.join(OsStr::new(" ")).as_os_str())
    } else {
        let each = |f: &OsString| {
            if qmark {
                parts.join(f.as_os_str())
            } else {
                [OsStr::new(cmd), f.as_os_str()].join(OsStr::new(" "))
            }
        };
        // In cmd, `&` separates sequential commands.
        let sep = if parallel || kind == ShellKind::Cmd {
            "&"
        } else {
            ";"
        };
        let mut joined = quoted.iter().map(each).collect::<Vec<_>>().join(OsStr::new(sep));
        if parallel {
            joined.push(" &\nwait");
        }
        joined
    };
    if background {
        line.push("&");
    }
    Ok(line)
}

async fn shell_command(core: AsyncCx, inv: Invocation, background: bool) -> CmdResult {
    let (buf, files) = core.update(|cx| marks::chosen(cx, &inv))??;
    for file in files.iter().filter(|file| is_remote(&file.path)) {
        RemoteName::operand(&file.path).map_err(|err| CmdError::user(err.to_string()))?;
    }
    let (dir, names) = core.read(|r| {
        let dir = buffer::state(r.editor(), buf)
            .map(|d| d.root.clone())
            .unwrap_or_default();
        let names: Vec<String> = files.iter().map(|f| f.relative_to(&dir)).collect();
        (dir, names)
    })?;
    let on = match names.as_slice() {
        [one] => one.clone(),
        many => format!("* [{} files]", many.len()),
    };
    let offered = core.read(|r| {
        let user = opt(r.editor(), GUESS_SHELL, buf, inv.view);
        let leaves: Vec<&str> = names.iter().map(|n| n.rsplit('/').next().unwrap_or(n)).collect();
        guess(&user, &leaves, &dir).map(str::to_owned)
    })?;
    let symbol = if background { "&" } else { "!" };
    let label = match &offered {
        Some(command) => format!("{symbol} on {on} (default {command}): "),
        None => format!("{symbol} on {on}: "),
    };
    let spec = ArgSpec::Text {
        prompt: Arc::from(label),
        history: Some(Arc::from("dired-shell-command")),
        initial: Initial::Empty,
    };
    let typed = match (
        ask_with_map(&core, Asker::of(&inv), &spec, None, SHELL_MAP).await?,
        offered,
    ) {
        (ArgValue::Text(t), _) if !t.trim().is_empty() => t,
        (_, Some(command)) => Arc::from(command),
        _ => return Err(CmdError::user("No shell command given")),
    };
    let typed = if background && !typed.trim_end().ends_with('&') {
        format!("{typed} &")
    } else {
        typed.to_string()
    };
    let job_dir = wsl::job_dir(wsl::Feature::Shell, &dir);
    let kind = core.read(|r| ned_core::shell::kind(r.editor(), &r.services().env, buf, &job_dir))?;
    let paths: Vec<_> = files
        .iter()
        .map(|f| f.path.strip_prefix(&dir).unwrap_or(&f.path))
        .collect();
    let line = command_line(&typed, &paths, kind)?;
    // Both the terminal and the collected command can need the project's environment.
    ask::settled(&core, &dir, Use::Process(&line.to_string_lossy())).await?;
    ned_core::command::cancellable(
        &inv.cancel,
        crate::listing::Entry::check_all(&*core.services().vfs, &files),
    )
    .await?
    .map_err(|err| CmdError::user(err.to_string()))?;
    if in_background(&typed) {
        ned_core::shell::run_native_async(&core, &inv, &line, &dir).await
    } else {
        run_collected(&core, buf, &line, &dir).await
    }
}

async fn run_collected(core: &AsyncCx, buffer: BufferId, command: &OsStr, dir: &Path) -> CmdResult {
    let line = command.to_string_lossy();
    // Keep the shell and side chosen for this line while WSL answers.
    let cwd = wsl::job_dir(wsl::Feature::Shell, dir).into_owned();
    let (program, args) =
        core.read(|r| ned_core::shell::native_command_line(r.editor(), &r.services().env, buffer, command))?;
    ned_core::files::wsl::shell_hint(core, &cwd, &line).await?;
    let (jobs, extra_env) = core.read(|r| {
        if r.editor().buffers.get(buffer).is_none() {
            return Err(CmdError::Cancelled);
        }
        Ok((r.services().jobs.clone(), config::environment(r.editor(), dir)))
    })??;
    let spec = JobSpec {
        program,
        args,
        cwd,
        context: ChildContext::Job,
        extra_env,
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Stream,
            stderr: Capture::MergeIntoStdout,
        },
        input: None,
        label: line.to_string(),
        session: Session::Group,
        owner: Owner::Buffer(buffer),
        kill: KillPolicy::immediate(),
        cancel: core
            .invocation()
            .map_or_else(CancelToken::detached, |inv| inv.cancel.child()),
        query_on_exit: false,
    };
    let cancel = Rc::new(spec.cancel.clone());
    let (buf, header_len, origin, _notice) = core.update(|cx| {
        let origin = ned_core::list::target::selected_window(cx.editor());
        let buf = output_buffer(cx);
        crate::jobs::stop_on_quit(cx.editor(), buffer, &cancel);
        crate::jobs::stop_on_quit(cx.editor(), buf, &cancel);
        // The key as the output reads it: a scheme's state may shadow the global map's.
        let stop = ned_core::keymap::describe::KeyNames::new(cx.editor(), buf).key("keyboard.quit_dwim");
        if let Some(b) = cx.editor().buffers.get_mut(buf) {
            b.ext.insert(Running(cancel.as_ref().clone()));
            b.ext.insert(ned_core::view::display_rule::StreamsOutput);
        }
        let header = format!("Running {line}… ({stop} to stop)\n");
        replace_output(cx, buf, 0, &header)?;
        let notice = WorkNotice::say_literal(cx, header.trim_end());
        Ok::<_, CmdError>((buf, header.len(), origin, notice))
    })??;
    let ready = Arc::new(Notify::new());
    let wake = Arc::clone(&ready);
    let (sink, source) = batch_channel(BatchLimits::BYTES, Arc::new(move || wake.notify_one()));
    let handle = jobs.spawn(spec, Box::new(BatchingSink::new(sink)));
    let mut shown = ShownText::new(OUTPUT_LIMIT);
    let started = handle.started().await;
    let mut select_output = true;
    loop {
        ready.notified().await;
        let Some(batch) = source.take() else { continue };
        for chunk in batch.chunks() {
            shown.push(&chunk.bytes);
        }
        if select_output
            && (!batch.chunks().is_empty()
                || batch
                    .exit()
                    .is_some_and(|exit| exit.status != ExitStatus::Code(0)))
        {
            select_output = false;
            core.update(|cx| {
                let select = ned_core::list::target::selected_window(cx.editor()) == origin;
                let view = display_buffer(
                    cx,
                    buf,
                    DisplayAction::BottomPopup,
                    DisplayParams {
                        select,
                        ..DisplayParams::POPUP
                    },
                );
                if let Some(v) = view.and_then(|id| cx.editor().views.get_mut(id)) {
                    v.sels = ned_text::SelectionSet::new(header_len);
                    v.scroll = ned_core::view::ScrollPolicy::Conservative;
                }
            })?;
        }
        if let Some(exit) = batch.exit() {
            let offset = shown.unfinished_line();
            let (mut text, cut) = shown.finish();
            if cut {
                text.push_str("\n[Output truncated]\n");
            }
            let failure = match (started.as_ref(), exit.status) {
                _ if cancel.is_cancelled() => Some("Shell command cancelled".to_owned()),
                (Err(err), _) => Some(err.to_string()),
                (_, ExitStatus::Code(0)) => None,
                (_, ExitStatus::Code(code)) => Some(format!("Shell command failed with code {code}")),
                (_, ExitStatus::Signal(signal)) => Some(format!("Shell command stopped by signal {signal}")),
                (_, ExitStatus::NotStarted) => Some("Shell command did not start".to_owned()),
            };
            let report = if let Some(reason) = failure {
                let status = format!("{reason} ({:.1}s)", exit.duration.as_secs_f64());
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&status);
                text.push('\n');
                Some(status)
            } else if text.is_empty() {
                Some("(Shell command succeeded with no output)".to_owned())
            } else {
                None
            };
            return core.update(|cx| {
                replace_output(cx, buf, header_len + offset, &text[offset..])?;
                cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                    .and_then(|mut tx| tx.replace(0..header_len, ""))
                    .map_err(|err| CmdError::user(err.to_string()))?;
                if let Some(b) = cx.editor().buffers.get_mut(buf) {
                    b.ext.remove::<Running>();
                    b.ext.remove::<ned_core::view::display_rule::StreamsOutput>();
                }
                if exit.status != ExitStatus::NotStarted {
                    buffer::relist(cx.editor(), buffer);
                    buffer::kick(cx, buffer);
                }
                if let Some(report) = report {
                    cx.editor().message(report);
                }
                Ok(())
            })?;
        }
        let (offset, suffix) = shown.take_update();
        if let Err(err) = core.update(|cx| replace_output(cx, buf, header_len + offset, suffix))? {
            cancel.cancel();
            return Err(err);
        }
    }
}

/// Killing the output buffer drops this guard and cancels the command.
struct Running(CancelToken);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn output_buffer(cx: &mut ned_core::Cx<'_>) -> BufferId {
    let ed = cx.editor();
    // Replacing a live command's `Running` guard would cancel it.
    match ed.buffers.find(OUTPUT_KIND, OUTPUT_BUFFER).filter(|&id| {
        ed.buffers
            .get(id)
            .is_some_and(|b| b.ext.get::<Running>().is_none())
    }) {
        Some(b) => b,
        None => ed.create_buffer(
            BufferSpec::new(OUTPUT_BUFFER, BufferKind::Special)
                .tool(OUTPUT_KIND)
                .with_flags(BufferFlags::READ_ONLY),
        ),
    }
}

fn replace_output(cx: &mut ned_core::Cx<'_>, buf: BufferId, start: usize, output: &str) -> CmdResult {
    let ed = cx.editor();
    ed.flush(buf);
    let len = ed.buffers.get(buf).map_or(0, |b| b.text().len());
    if start == len && output.is_empty() {
        return Ok(());
    }
    let follow: Vec<_> = ed
        .views
        .iter()
        .filter(|(_, v)| v.buffer == buf && v.sels.len() == 1 && v.sels.primary().head == len)
        .map(|(id, _)| id)
        .collect();
    cx.edit_with(buf, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .and_then(|mut tx| tx.replace(start..len, output))
        .map_err(|e| CmdError::user(e.to_string()))?;
    let ed = cx.editor();
    ed.flush(buf);
    for id in follow {
        if let Some(v) = ed.views.get_mut(id) {
            v.sels = ned_text::SelectionSet::new(start + output.len());
        }
    }
    Ok(())
}

fn bang(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(shell_command(core, inv, false))
}

fn ampersand(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(shell_command(core, inv, true))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.shell_command",
                "Run a shell command on the marked entries or the entry at point. An unquoted `*` \
                 supplies all names together. Use `?` for one command per file, or leave out both \
                 to append each name in turn. A trailing `&` runs the command in a terminal.",
                bang,
            ),
            (
                "dir.async_shell_command",
                "Run a shell command in the background in a terminal on the marked entries or the entry \
                 at point. The same `*` and `?` placeholders work as in `dir.shell_command`.",
                ampersand,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn quitting_stops_the_lookup_that_a_plain_wsl_line_waits_for() {
        use ned_app::headless::Harness;
        use ned_platform::test_tools::{FakeWsl, in_own_process};

        const NAME: &str = "shell::tests::quitting_stops_the_lookup_that_a_plain_wsl_line_waits_for";
        in_own_process(NAME, || {
            let limit = std::time::Duration::from_secs(20);
            let hung = FakeWsl::hanging("wsl-dir").unwrap();
            let mut h = Harness::new(Default::default()).unwrap();
            let ended = Rc::new(std::cell::Cell::new(None));
            let result = Rc::clone(&ended);
            h.update(|cx| {
                let ed = cx.editor();
                let view = ned_core::list::target::selected_window(ed).unwrap();
                let buffer = ed.views[view].buffer;
                cx.spawn(ned_core::TaskScope::Detached, "test.shell", move |core| {
                    Box::pin(async move {
                        let folder = std::path::Path::new("/wsl:ned-test-none:/work");
                        let ran = run_collected(&core, buffer, OsStr::new("wsl make"), folder).await;
                        result.set(Some(matches!(ran, Err(CmdError::Cancelled))));
                    })
                });
            });
            h.wait_for(|_| hung.is_running(), limit).expect("wsl.exe runs");
            assert_eq!(ended.get(), None);
            h.interrupt();
            h.wait_for(|_| ended.get() == Some(true) && !hung.is_running(), limit)
                .expect("the command and wsl.exe end");
        });
    }

    #[test]
    fn shell_operators_end_words_but_quotes_protect_marks() {
        for (input, expected) in [
            ("chmod 600 *; echo done", "chmod 600 chosen; echo done"),
            ("chmod 600 ?|cat", "chmod 600 chosen|cat"),
            (r#"echo '*' "?" \*;cat *"#, r#"echo '*' "?" \*;cat chosen"#),
            (
                r#"echo "$(git restore -- * 2>&1)" "*""#,
                r#"echo "$(git restore -- chosen 2>&1)" "*""#,
            ),
            (
                r#"echo "$(echo "$(cat *)" '?') *""#,
                r#"echo "$(echo "$(cat chosen)" '?') *""#,
            ),
            (r#"echo "`cat *`" "*""#, r#"echo "`cat chosen`" "*""#),
        ] {
            let line = command_line(input, &["chosen"], ShellKind::Posix);
            assert_eq!(line.ok().as_deref(), Some(OsStr::new(expected)));
        }
    }

    #[test]
    fn a_shell_operand_keeps_undecodable_bytes() {
        let raw = ned_platform::test_tools::not_unicode;
        let line = command_line("cat *", &[raw("caf", ".txt")], ShellKind::Posix).expect("command");
        assert_eq!(line, raw("cat 'caf", ".txt'"));
    }

    #[test]
    fn marks_in_a_name_are_not_replaced() {
        let line = |cmd: &str, name: &str, kind| {
            command_line(cmd, &files(&[name]), kind)
                .ok()
                .and_then(|s| s.into_string().ok())
        };
        for kind in [ShellKind::Pwsh, ShellKind::PowerShell, ShellKind::Nu] {
            let name = "a ? ;echo; b";
            assert_eq!(
                line("cp ? `?`.bak", name, kind).as_deref(),
                Some("cp 'a ? ;echo; b' 'a ? ;echo; b'.bak"),
                "{kind:?}"
            );
            assert_eq!(
                line("cat `?`", name, kind).as_deref(),
                Some("cat 'a ? ;echo; b'"),
                "{kind:?}"
            );
            assert_eq!(
                line("cat ?", "a `?` b", kind).as_deref(),
                Some("cat 'a `?` b'"),
                "{kind:?}"
            );
            assert_eq!(
                line("cat *", "a * b", kind).as_deref(),
                Some("cat 'a * b'"),
                "{kind:?}"
            );
        }
        assert_eq!(
            line("cp ? `?`.bak", "a ? b", ShellKind::Posix).as_deref(),
            Some("cp 'a ? b' 'a ? b'.bak")
        );
        assert_eq!(
            line("echo `?`? ?`?` x? `?`", "f", ShellKind::Posix).as_deref(),
            Some("echo f? ?f x? f"),
            "a plain mark next to another character is that character"
        );
    }

    #[test]
    fn windows_shells_quote_and_separate_by_their_own_rules() {
        let names = files(&["a b", "c"]);
        assert_eq!(
            command_line("type *", &names, ShellKind::Cmd)
                .ok()
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            Some("type \"a b\" c")
        );
        assert_eq!(
            command_line("type", &names, ShellKind::Cmd)
                .ok()
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            Some("type \"a b\"&type c")
        );
        assert_eq!(
            command_line("gzip &", &names, ShellKind::Cmd)
                .ok()
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            Some("gzip \"a b\"&gzip c&"),
            "no background of its own: one after the other"
        );
        assert_eq!(
            command_line("Get-Content", &names, ShellKind::Pwsh)
                .ok()
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            Some("Get-Content 'a b';Get-Content c")
        );
        assert_eq!(
            command_line("type", &files(&["-x"]), ShellKind::Cmd)
                .ok()
                .and_then(|s| s.into_string().ok())
                .as_deref(),
            Some("type .\\-x"),
            "cmd takes `/` for a switch"
        );
    }

    #[test]
    fn a_name_is_one_word_of_the_shell_that_reads_it() {
        let names = files(&["it's $(id)", "-n x"]);
        let line = |kind| {
            command_line("wc *", &names, kind)
                .ok()
                .and_then(|s| s.into_string().ok())
        };
        assert_eq!(
            line(ShellKind::Posix).as_deref(),
            Some(r"wc 'it'\''s $(id)' './-n x'")
        );
        assert_eq!(
            line(ShellKind::Fish).as_deref(),
            Some(r"wc 'it\'s $(id)' './-n x'")
        );
    }
}
