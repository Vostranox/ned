// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Only the innermost prompt is visible. Covered prompts retain their input, selection and scroll.
//! Close the input gate before returning an answer so later keys wait for the asking command.

pub mod annotation;
pub mod buffer;
pub mod choice;
pub mod completer;
pub mod dir_pivot;
pub mod echo;
pub mod history;
pub mod keys;
pub mod launch;
pub mod messages;
pub mod messages_look;
pub mod notify;

use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, FrameId, InvocationId, PromptId, ViewId};
use ned_display::Key;
use ned_platform::fs::FileKind;
use tokio::sync::mpsc::UnboundedReceiver;

pub use self::buffer::{CANDIDATES_MAP, PROMPT_FACE, PROMPT_MAP, SHELL_MAP, YES_NO_MAP};
use self::buffer::{Kind, Opening, Reply};
pub use self::choice::{KeyAnswer, read_buffer_choice, read_choice};
pub use self::completer::PromptCompleter;
pub use self::echo::EchoArea;
pub use self::messages::Messages;
use crate::command::StaticPlace;
use crate::command::args::{ArgResolver, ArgSpec, ArgValue, Initial, SourceSpec, cancellable};
use crate::command::def::{CmdError, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::command::lookup::Keyboard;
use crate::cx::{AsyncCx, Reentrant};
use crate::editor::Editor;
use crate::files::visit::{abbreviate, abbreviate_dir};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::CoreSender;

pub const RUN_COMMAND_LABEL: &str = "Run command: ";

tokio::task_local! {
    static EXIT_QUESTIONS: ();
}

/// Each question asked while leaving, including an exit hook's, waits for the UI to show it.
pub async fn exit_questions<T>(questions: impl Future<Output = T>) -> T {
    EXIT_QUESTIONS.scope((), questions).await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub id: PromptId,
    pub buffer: BufferId,
    pub view: ViewId,
    pub depth: u8,
    /// The window the prompt belongs to (mode-line dimming, submission targets).
    pub origin: ViewId,
    pub parent: Option<PromptId>,
    /// Resolving a launcher's chain also closes the parent.
    pub launched: bool,
}

#[derive(Clone, Debug)]
pub struct Asker {
    /// The waiting invocation, whose input gate the prompt opens and holds again.
    pub inv: Option<InvocationId>,
    pub frame: FrameId,
    pub origin: ViewId,
    pub cancel: CancelToken,
    /// Keys typed during [`look_up`](crate::command::look_up) belong to the prompt.
    pub keyboard: Option<Keyboard>,
}

impl Asker {
    pub fn of(inv: &Invocation) -> Asker {
        Asker {
            inv: Some(inv.id),
            frame: inv.frame,
            origin: inv.view,
            cancel: inv.cancel.clone(),
            keyboard: None,
        }
    }

    pub fn focused(ed: &Editor, cancel: CancelToken) -> Option<Asker> {
        let frame = ed.focused_frame()?;
        let origin = ed.frames.get(frame)?.tab()?.selected;
        Some(Asker {
            inv: None,
            frame,
            origin,
            cancel,
            keyboard: None,
        })
    }

    /// Use the task's token even when asking on behalf of an invocation.
    pub fn for_task(core: &AsyncCx, cancel: CancelToken) -> Result<Option<Asker>, Reentrant> {
        match core.invocation() {
            Some(inv) => Ok(Some(Asker {
                cancel,
                ..Asker::of(&inv)
            })),
            None => core.read(|r| Asker::focused(r.editor(), cancel)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Prompts;

impl ArgResolver for Prompts {
    fn resolve(
        &self,
        core: AsyncCx,
        inv: Invocation,
        spec: ArgSpec,
    ) -> LocalBoxFuture<'static, Result<ArgValue, CmdError>> {
        Box::pin(async move { ask(&core, Asker::of(&inv), &spec, None).await })
    }
}

/// Aborting returns [`CmdError::Quit`]. Losing the prompt returns [`CmdError::Cancelled`].
pub async fn ask(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    label: Option<&str>,
) -> Result<ArgValue, CmdError> {
    ask_in(core, asker, spec, label, None, None, None).await
}

/// The process can turn off echo while its input prompt is already open.
/// Once hidden, the answer stays hidden through delivery.
pub async fn ask_process_input(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    hidden: impl Fn(&mut Editor) -> bool + 'static,
) -> Result<(ArgValue, bool), CmdError> {
    let (id, replies) = open_in(core, &asker, spec, None, None, None, None)?;
    let masked = core.update(|cx| buffer::watch_mask(cx.editor(), id, hidden))?;
    let answer = wait(core, &asker, id, replies).await?;
    Ok((answer, masked.get()))
}

/// The prompt takes no answer unless the entire question fits.
pub async fn ask_question(
    core: &AsyncCx,
    asker: Asker,
    question: &str,
    spec: &ArgSpec,
) -> Result<ArgValue, CmdError> {
    let (id, replies) = core.update(|cx| {
        let opening = Opening {
            question: Some(Arc::from(question)),
            ..describe(cx.editor(), &asker, spec, None)?
        };
        buffer::open(cx, &asker, opening, Some(spec))
    })??;
    wait(core, &asker, id, replies).await
}

/// The local map should inherit the prompt kind's bindings.
pub async fn ask_with_map(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    label: Option<&str>,
    map: &str,
) -> Result<ArgValue, CmdError> {
    ask_in(core, asker, spec, label, Some(map), None, None).await
}

/// The caller interprets an empty answer as the default.
pub async fn ask_with_default(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    default: &str,
) -> Result<ArgValue, CmdError> {
    ask_in(core, asker, spec, None, None, None, Some(default)).await
}

/// Read text with an empty input. `prompt.history_next` offers `suggestion` for editing when nonempty.
/// An empty answer stays empty.
pub async fn ask_text_with_suggestion(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    history: &str,
    suggestion: &str,
) -> Result<Arc<str>, CmdError> {
    let spec = ArgSpec::Text {
        prompt: Arc::from(prompt),
        history: Some(Arc::from(history)),
        initial: Initial::Empty,
    };
    let (id, replies) = core.update(|cx| {
        let opening = describe(cx.editor(), &asker, &spec, None)?;
        let (id, replies) = buffer::open(cx, &asker, opening, Some(&spec))?;
        if !suggestion.is_empty() {
            buffer::set_history_view(cx.editor(), id, None, Rc::from([Arc::from(suggestion)]));
        }
        Ok::<_, CmdError>((id, replies))
    })??;
    let ArgValue::Text(text) = wait(core, &asker, id, replies).await? else {
        return Err(CmdError::Cancelled);
    };
    Ok(text)
}

/// Returns the choice and whether the picker showed annotations when the user submitted it.
pub async fn ask_with_map_and_default(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    map: &str,
    default: &str,
) -> Result<(ArgValue, bool), CmdError> {
    let (id, replies) = open_in(core, &asker, spec, None, Some(map), None, Some(default))?;
    wait_with_annotations(core, &asker, id, replies).await
}

/// Edit text such as the search string where it already appears, even with card layouts.
pub async fn ask_in_echo_area(core: &AsyncCx, asker: Asker, spec: &ArgSpec) -> Result<ArgValue, CmdError> {
    let command_context = command_context(core, &asker, spec)?;
    let (id, replies) = core.update(|cx| {
        let opening = Opening {
            command_context,
            in_echo_area: true,
            ..describe(cx.editor(), &asker, spec, None)?
        };
        buffer::open(cx, &asker, opening, Some(spec))
    })??;
    wait(core, &asker, id, replies).await
}

/// Ask a yes-or-no question that follows a buffer's name while the answer is pending.
pub async fn ask_about_buffer(
    core: &AsyncCx,
    asker: Asker,
    buffer: BufferId,
    question: impl Fn(&str) -> String + 'static,
) -> Result<ArgValue, CmdError> {
    ask_with_subject(
        core,
        asker,
        buffer,
        move |name| yes_no_question(&question(name)),
        None,
    )
    .await
}

/// Choose an action on a buffer whose name can change while the menu is open.
pub async fn choose_for_buffer(
    core: &AsyncCx,
    asker: Asker,
    buffer: BufferId,
    source: SourceSpec,
) -> Result<ArgValue, CmdError> {
    ask_with_subject(core, asker, buffer, |name| format!("{name}: "), Some(source)).await
}

async fn ask_with_subject(
    core: &AsyncCx,
    asker: Asker,
    buffer: BufferId,
    question: impl Fn(&str) -> String + 'static,
    source: Option<SourceSpec>,
) -> Result<ArgValue, CmdError> {
    let subject = buffer::BufferQuestion {
        buffer,
        question: Box::new(question),
    };
    let (id, replies) = core.update(|cx| {
        let label = subject
            .label(cx.editor())
            .ok_or_else(|| CmdError::user("The buffer is gone"))?;
        let spec = match source {
            Some(source) => ArgSpec::Choose {
                prompt: label.into(),
                source,
            },
            None => ArgSpec::YesNo { prompt: label.into() },
        };
        let opening = describe(cx.editor(), &asker, &spec, None)?;
        let (id, replies) = buffer::open(cx, &asker, opening, Some(&spec))?;
        buffer::track_question(cx.editor(), id, subject);
        Ok::<_, CmdError>((id, replies))
    })??;
    wait(core, &asker, id, replies).await
}

/// Trim a user-supplied name without allowing control characters even at the ends.
pub fn clean_name(input: &str) -> Result<&str, CmdError> {
    if input.chars().any(char::is_control) {
        return Err(CmdError::user("A name cannot contain control characters"));
    }
    Ok(input.trim())
}

/// Ask for a replacement name with the old name selected. Refuse invalid input in place.
pub async fn ask_name(
    core: &AsyncCx,
    asker: Asker,
    old: &str,
    check: impl Fn(&Editor, &str) -> Result<(), CmdError> + 'static,
) -> Result<String, CmdError> {
    ask_name_for(core, asker, old, None, check).await
}

pub(crate) async fn ask_name_for(
    core: &AsyncCx,
    asker: Asker,
    old: &str,
    target: Option<BufferId>,
    check: impl Fn(&Editor, &str) -> Result<(), CmdError> + 'static,
) -> Result<String, CmdError> {
    let label = |name: &str| format!("Rename {name} to: ");
    let spec = ArgSpec::Text {
        prompt: Arc::from(label(old)),
        history: None,
        initial: Initial::Text(Arc::from(old)),
    };
    let (id, replies) = core.update(|cx| {
        let mut opening = describe(cx.editor(), &asker, &spec, None)?;
        opening.keymap = Some(Arc::from("prompt:rename"));
        let (id, replies) = buffer::open(cx, &asker, opening, Some(&spec))?;
        buffer::select_name(cx.editor(), id, Box::new(check));
        if let Some(buffer) = target {
            buffer::track_question(
                cx.editor(),
                id,
                buffer::BufferQuestion {
                    buffer,
                    question: Box::new(label),
                },
            );
        }
        Ok::<_, CmdError>((id, replies))
    })??;
    let ArgValue::Text(input) = wait(core, &asker, id, replies).await? else {
        return Err(CmdError::Cancelled);
    };
    Ok(clean_name(&input)?.to_owned())
}

/// Read a file in the default file's directory with its name selected.
pub async fn ask_file_with_default(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    file: &Path,
) -> Result<ArgValue, CmdError> {
    let ArgSpec::File { prompt, .. } = spec else {
        return Err(CmdError::user("A file prompt is required"));
    };
    let default = file.file_name().and_then(|n| n.to_str());
    let label = default.map(|name| format!("{} (default {name}): ", prompt.trim_end().trim_end_matches(':')));
    ask_in(core, asker, spec, label.as_deref(), None, file.parent(), default).await
}

/// Submitting the untouched directory accepts `start`.
pub async fn ask_file_in(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    start: &Path,
    history: &str,
) -> Result<ArgValue, CmdError> {
    if !matches!(spec, ArgSpec::File { .. } | ArgSpec::VisitFile { .. }) {
        return Err(CmdError::user(format!(
            "ask_file_in reads a file name, not {spec:?}"
        )));
    }
    let (id, replies) = core.update(|cx| {
        let mut opening = describe(cx.editor(), &asker, spec, None)?;
        opening.initial = directory_input(start);
        opening.dir = start.to_path_buf();
        opening.history = Some(Arc::from(history));
        opening.seed_answers = true;
        buffer::open(cx, &asker, opening, Some(spec))
    })??;
    wait(core, &asker, id, replies).await
}

/// Candidates from `picker` join the file list only while the input names the start directory.
pub async fn ask_file_joining(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    start: &Path,
    picker: &str,
) -> Result<ArgValue, CmdError> {
    if !matches!(spec, ArgSpec::File { .. } | ArgSpec::VisitFile { .. }) {
        return Err(CmdError::user(format!(
            "ask_file_joining reads a file name, not {spec:?}"
        )));
    }
    let (id, replies) = core.update(|cx| {
        let mut opening = describe(cx.editor(), &asker, spec, None)?;
        opening.initial = directory_input(start);
        opening.dir = start.to_path_buf();
        opening.joins = Some(Arc::from(picker));
        buffer::open(cx, &asker, opening, Some(spec))
    })??;
    wait(core, &asker, id, replies).await
}

/// Start with the abbreviated name of `input` in its parent directory.
pub async fn ask_file_with_input(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    input: &Path,
) -> Result<ArgValue, CmdError> {
    if !matches!(spec, ArgSpec::File { .. } | ArgSpec::VisitFile { .. }) {
        return Err(CmdError::user(format!(
            "ask_file_with_input reads a file name, not {spec:?}"
        )));
    }
    let (id, replies) = core.update(|cx| {
        let mut opening = describe(cx.editor(), &asker, spec, None)?;
        opening.initial = abbreviate(input);
        if let Some(parent) = input.parent() {
            opening.dir = parent.to_path_buf();
        }
        buffer::open(cx, &asker, opening, Some(spec))
    })??;
    wait(core, &asker, id, replies).await
}

/// Capture the invocation under a shared read so Lua layer predicates can inspect the editor.
fn command_context(
    core: &AsyncCx,
    asker: &Asker,
    spec: &ArgSpec,
) -> Result<Option<crate::command::CommandContext>, CmdError> {
    let ArgSpec::Command { query, .. } = spec else {
        return Ok(None);
    };
    if *query == crate::command::CommandQuery::All {
        return Ok(None);
    }
    Ok(Some(core.read(|r| {
        let ed = r.editor();
        let view = buffer::started_from(ed, asker.inv, asker.origin)
            .and_then(|id| ed.prompts.get(id).map(|p| p.view))
            .unwrap_or(asker.origin);
        crate::command::CommandContext::capture(r, core, view, query)
    })?))
}

async fn ask_in(
    core: &AsyncCx,
    asker: Asker,
    spec: &ArgSpec,
    label: Option<&str>,
    map: Option<&str>,
    dir: Option<&Path>,
    default: Option<&str>,
) -> Result<ArgValue, CmdError> {
    let (id, replies) = open_in(core, &asker, spec, label, map, dir, default)?;
    let answer = wait(core, &asker, id, replies).await?;
    match (spec, answer) {
        (ArgSpec::Delimiter, ArgValue::Char(c)) => keys::delimiter(c).map(ArgValue::Char),
        (_, answer) => Ok(answer),
    }
}

fn open_in(
    core: &AsyncCx,
    asker: &Asker,
    spec: &ArgSpec,
    label: Option<&str>,
    map: Option<&str>,
    dir: Option<&Path>,
    default: Option<&str>,
) -> Result<(PromptId, UnboundedReceiver<Reply>), CmdError> {
    let command_context = command_context(core, asker, spec)?;
    core.update(|cx| {
        let ed = cx.editor();
        let mut opening = describe(ed, asker, spec, label)?;
        opening.command_context = command_context;
        opening.default = default.map(Arc::from);
        if let Some(map) = map {
            ed.reg
                .keymaps
                .id(map)
                .ok_or_else(|| CmdError::user(format!("No keymap named {map}")))?;
            opening.keymap = Some(Arc::from(map));
        }
        if let Some(dir) = dir {
            opening.dir = dir.to_path_buf();
            if default.is_some() && matches!(spec, ArgSpec::File { .. }) {
                opening.initial.clear();
            }
        }
        buffer::open(cx, asker, opening, Some(spec))
    })?
}

pub async fn read_key(core: &AsyncCx, asker: Asker, label: &str) -> Result<Key, CmdError> {
    read_key_hinted(core, asker, label, "").await
}

/// Omit the hint if it would need a row of its own.
pub async fn read_key_hinted(core: &AsyncCx, asker: Asker, label: &str, hint: &str) -> Result<Key, CmdError> {
    let (id, replies) = core.update(|cx| {
        let dir = crate::view::buffer_dir(cx.editor(), asker.origin);
        let opening = Opening {
            hint: hint.to_owned(),
            ..Opening::new(Kind::Key { sequence: false }, label, dir)
        };
        buffer::open(cx, &asker, opening, None)
    })??;
    match wait(core, &asker, id, replies).await? {
        ArgValue::Keys(keys) => keys
            .keys()
            .first()
            .copied()
            .ok_or_else(|| CmdError::user("No key was read")),
        other => Err(CmdError::user(format!("A key prompt answered {other:?}"))),
    }
}

async fn wait(
    core: &AsyncCx,
    asker: &Asker,
    id: PromptId,
    replies: UnboundedReceiver<Reply>,
) -> Result<ArgValue, CmdError> {
    wait_with_annotations(core, asker, id, replies)
        .await
        .map(|(value, _)| value)
}

async fn wait_with_annotations(
    core: &AsyncCx,
    asker: &Asker,
    id: PromptId,
    replies: UnboundedReceiver<Reply>,
) -> Result<(ArgValue, bool), CmdError> {
    let unanswered = Unanswered {
        core: core.services().core.clone(),
        id,
        armed: true,
    };
    let answer = answer_of(core, asker, id, replies).await;
    unanswered.disarm();
    // Release the frame held by `buffer::close` now that the asker has the answer.
    core.update(|cx| cx.gate().release_frame(id))?;
    answer
}

/// If the wait is dropped, close the prompt on the next core update.
struct Unanswered {
    core: CoreSender,
    id: PromptId,
    armed: bool,
}

impl Unanswered {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if self.armed {
            let id = self.id;
            self.core.apply("prompt: a wait dropped midway", move |cx| {
                cx.gate().release_frame(id);
                buffer::close(cx, id, None);
            });
        }
    }
}

async fn answer_of(
    core: &AsyncCx,
    asker: &Asker,
    id: PromptId,
    mut replies: UnboundedReceiver<Reply>,
) -> Result<(ArgValue, bool), CmdError> {
    buffer::refresh_label(core, id)?;
    let mut reply = cancellable(&asker.cancel, replies.recv()).await;
    loop {
        let check = match reply {
            Err(cancelled) => {
                core.update(|cx| buffer::close(cx, id, None))?;
                return Err(cancelled);
            }
            // The prompt went away without an answer (its buffer was killed).
            Ok(None) => return Err(CmdError::Cancelled),
            Ok(Some(Reply::Done(answer))) => return answer,
            Ok(Some(Reply::Check(check))) => check,
        };
        // Keep later keys queued for the asking command while the file check runs.
        // A new submission or a close wins even if the old check just finished.
        let found = tokio::select! {
            biased;
            next = replies.recv() => {
                reply = Ok(next);
                continue;
            }
            result = exists(core, asker, id, &check.answer) => result,
        };
        if core.update(|cx| buffer::checked(cx, id, &check, found))?? {
            return Ok((check.answer, false));
        }
        reply = cancellable(&asker.cancel, replies.recv()).await;
    }
}

/// Leave stat errors other than a missing file for the asking command to report.
/// Checking a visit with a location suffix can itself fail.
async fn exists(core: &AsyncCx, asker: &Asker, id: PromptId, answer: &ArgValue) -> Result<bool, CmdError> {
    let ArgValue::Path(path) = answer else {
        return Ok(true);
    };
    let (dir_only, locations) = core.read(|r| buffer::file_checks(r.editor(), id))?;
    if locations && path.to_str().and_then(ned_base::FileLocation::split).is_some() {
        return Ok(crate::files::location::existing(core, path, &asker.cancel)
            .await?
            .is_some());
    }
    let stat = cancellable(&asker.cancel, core.services().vfs.stat(path)).await?;
    Ok(match stat {
        Ok(stat) => !dir_only || stat.kind == FileKind::Dir,
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    })
}

fn describe(ed: &Editor, asker: &Asker, spec: &ArgSpec, label: Option<&str>) -> Result<Opening, CmdError> {
    let dir = crate::view::buffer_dir(ed, asker.origin);
    let labelled = |prompt: &Arc<str>| label.map_or_else(|| prompt.to_string(), str::to_owned);
    let opening = match spec {
        ArgSpec::Text {
            prompt,
            history,
            initial,
        } => {
            let masked = *initial == Initial::Masked;
            Opening {
                initial: initial_text(ed, asker.origin, initial),
                // Never record a secret, even if the caller named a history.
                history: text_history(history.as_ref()).filter(|_| !masked),
                masked,
                ..Opening::new(Kind::Text, &labelled(prompt), dir)
            }
        }
        ArgSpec::File {
            prompt, must_exist, ..
        }
        | ArgSpec::VisitFile { prompt, must_exist } => {
            let kind = Kind::File {
                must_exist: *must_exist,
                dir_only: matches!(spec, ArgSpec::File { dir_only: true, .. }),
                locations: matches!(spec, ArgSpec::VisitFile { .. }),
            };
            Opening {
                initial: directory_input(&dir),
                history: Some(Arc::from(history::FILES)),
                ..Opening::new(kind, &labelled(prompt), dir)
            }
        }
        ArgSpec::Buffer { prompt, must_exist } => Opening {
            history: Some(Arc::from(history::BUFFERS)),
            ..Opening::new(
                Kind::Buffer {
                    must_exist: *must_exist,
                },
                &labelled(prompt),
                dir,
            )
        },
        ArgSpec::Command { prompt, .. } => Opening {
            history: Some(Arc::from(history::COMMANDS)),
            ..Opening::new(Kind::Command, &labelled(prompt), dir)
        },
        ArgSpec::Choose { prompt, source } => match source {
            SourceSpec::Static(items) => {
                Opening::new(Kind::Choose(Arc::clone(items)), &labelled(prompt), dir)
            }
            // Without a completer only the names are visible.
            SourceSpec::Annotated(items) | SourceSpec::Live { choices: items, .. } => {
                let names = items.iter().map(|choice| Arc::clone(&choice.name)).collect();
                Opening::new(Kind::Choose(names), &labelled(prompt), dir)
            }
            // An ordered list requires no match: the prompt takes the text typed.
            SourceSpec::Ordered(_) => Opening::new(Kind::Source, &labelled(prompt), dir),
            // These sources fall back to plain text without a completer.
            SourceSpec::Named(_) | SourceSpec::Script(_) | SourceSpec::Buffers { .. } => {
                Opening::new(Kind::Source, &labelled(prompt), dir)
            }
            SourceSpec::Many { initial, .. } => Opening {
                initial: initial.as_deref().unwrap_or_default().to_owned(),
                ..Opening::new(Kind::Source, &labelled(prompt), dir)
            },
        },
        ArgSpec::YesNo { prompt } => Opening {
            keys: YES_NO_KEYS.to_owned(),
            ..Opening::new(Kind::YesNo, &yes_no_question(&labelled(prompt)), dir)
        },
        ArgSpec::Char | ArgSpec::Delimiter => Opening::new(Kind::Char, label.unwrap_or(""), dir),
        ArgSpec::KeySeq => Opening::new(Kind::Key { sequence: true }, label.unwrap_or(""), dir),
        other => {
            return Err(CmdError::user(format!("A prompt cannot read {other:?}")));
        }
    };
    Ok(opening)
}

fn text_history(named: Option<&Arc<str>>) -> Option<Arc<str>> {
    match named {
        Some(name) if **name == *history::NONE => None,
        Some(name) => Some(Arc::clone(name)),
        None => Some(Arc::from(history::MINIBUFFER)),
    }
}

fn yes_no_question(question: &str) -> String {
    let gap = if question.ends_with(char::is_whitespace) || question.is_empty() {
        ""
    } else {
        " "
    };
    format!("{question}{gap}")
}

const YES_NO_KEYS: &str = "(\\[prompt.answer_yes] or \\[prompt.answer_no]) ";

fn initial_text(ed: &Editor, origin: ViewId, initial: &Initial) -> String {
    match initial {
        Initial::Empty | Initial::Masked => String::new(),
        Initial::Text(text) => text.to_string(),
        Initial::Region => region_text(ed, origin).unwrap_or_default(),
    }
}

pub fn region_text(ed: &Editor, view: ViewId) -> Option<String> {
    region_text_at(ed, view, ed.views.get(view)?.sels.primary_index())
}

/// Read one selection with the same display and privacy rules as prompt defaults.
pub fn region_text_at(ed: &Editor, view: ViewId, cursor: usize) -> Option<String> {
    let v = ed.views.get(view)?;
    // Prompt defaults can enter history or become arguments to external tools.
    if !v.sels.region.is_active() || ed.buffers.get(v.buffer)?.is_decrypted() {
        return None;
    }
    let region = v.sels.region(cursor)?;
    if v.sels.rect {
        if let Some(term) = crate::term::TerminalText::of(ed, v.buffer) {
            return (term.region)(ed, v.buffer, region);
        }
        let text = ed.buffers.get(v.buffer)?.text();
        let tab = crate::option::opt(ed, crate::option::TAB_WIDTH, v.buffer, view);
        let rows = crate::select::rect::copy_rows(text, region.start, region.end, tab, &CancelToken::never());
        let rows = rows.ok()?;
        return rows.iter().any(|row| !row.is_empty()).then(|| rows.join("\n"));
    }
    let text = crate::term::TerminalText::of(ed, v.buffer)
        .and_then(|term| (term.region)(ed, v.buffer, region.clone()))
        .or_else(|| crate::kill::copy_range(ed, v.buffer, region.clone()))
        .or_else(|| Some(ed.buffers.get(v.buffer)?.text().get_slice(region)?.to_string()))?;
    (!text.is_empty()).then_some(text)
}

pub(crate) fn directory_input(dir: &Path) -> String {
    if dir.as_os_str().is_empty() {
        return String::new();
    }
    abbreviate_dir(dir)
}

pub fn directory_label(ed: &Editor, dir: &Path) -> String {
    let expanded = crate::project::root::expanded(ed, dir);
    if let Some(Some(root)) = ed.projects.lookup(&expanded)
        && root.dir == expanded.as_ref()
    {
        return format!("Project {}", crate::project::root::display_name(ed, dir));
    }
    let shown = directory_input(dir);
    match shown.strip_suffix(|c| ned_platform::path::Style::HOST.is_separator(c)) {
        Some(trimmed) if !trimmed.is_empty() => trimmed.to_owned(),
        _ => shown,
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let commands: [(&str, StaticPlace, &str, Handler); 9] = [
        (
            "prompt.submit",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): answer the prompt with its input.",
            Handler::Sync(buffer::submit),
        ),
        (
            "prompt.abort",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): close the prompt; the command that asked quits.",
            Handler::Sync(buffer::abort),
        ),
        (
            "prompt.abort_all",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): close the prompt and every prompt it was started from; their \
             commands quit.",
            Handler::Sync(buffer::abort_all),
        ),
        (
            "prompt.answer_yes",
            StaticPlace::States(&["yes-or-no"]),
            "In a yes-or-no question: answer yes.",
            Handler::Sync(buffer::answer_yes),
        ),
        (
            "prompt.answer_no",
            StaticPlace::States(&["yes-or-no"]),
            "In a yes-or-no question: answer no.",
            Handler::Sync(buffer::answer_no),
        ),
        (
            "prompt.refuse",
            StaticPlace::States(&["yes-or-no"]),
            "In a yes-or-no question: ask for \\[prompt.answer_yes] or \\[prompt.answer_no] again.",
            Handler::Sync(buffer::refuse),
        ),
        (
            "prompt.history_previous",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): replace the input with the previous (older) entry of the prompt's \
             history.",
            Handler::Async(history::previous),
        ),
        (
            "prompt.history_next",
            StaticPlace::States(&["prompt"]),
            "In a prompt (such as `\\[command.execute]`): replace the input with the next (newer) entry of the prompt's \
             history.",
            Handler::Async(history::next),
        ),
        (
            "prompt.history_next_or_clear",
            StaticPlace::States(&["prompt:shell-command"]),
            "In a shell command prompt (`shell.async_here`): replace the input with the next (newer) history \
             entry; past the newest, clear it, never showing what `prompt.history_next` offers there (a \
             project's tasks in the compile prompt).",
            Handler::Sync(history::next_or_clear),
        ),
    ];
    for (name, place, doc, handler) in commands {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    inherit(reg, "prompt:rename", PROMPT_MAP);
    install_shell_map(reg);
    keys::install_map(reg)?;
    choice::install(reg)?;
    launch::install(reg)?;
    reg.arg_resolver(Rc::new(Prompts));
    Ok(())
}

fn install_shell_map(reg: &mut Registrar<'_>) {
    inherit(reg, SHELL_MAP, PROMPT_MAP);
}

fn inherit(reg: &mut Registrar<'_>, child: &str, parent: &str) {
    let (child, parent) = (reg.keymap(child), reg.keymap(parent));
    let Some(km) = reg.editor().reg.keymaps.get_mut(child) else {
        return;
    };
    if km.parents.contains(&parent) {
        return;
    }
    km.parents.push(parent);
    reg.record(move |cx| {
        if let Some(km) = cx.editor().reg.keymaps.get_mut(child) {
            km.parents.retain(|p| *p != parent);
        }
    });
}
