// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Notifications wait behind questions that can take an answer from the keyboard.
//! `notify.act` repeats the whole question because a toast can truncate it or appear in another frame.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, FrameId, TimerId, ViewId};
use ned_text::Text;
use tokio::sync::mpsc;

use super::echo::{self, EchoLine};
use super::messages::{self, ErrorEntry};
use super::{Asker, ask_question};
use crate::buffer::{BufferFlags, BufferKind, BufferSpec};
use crate::command::args::{ArgSpec, ArgValue, Args, SourceSpec};
use crate::command::def::{CmdError, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::diagnostics::store::Severity;
use crate::editor::Editor;
use crate::event::kinds::EventKind;
use crate::face::ensure_face;
use crate::keymap::describe;
use crate::option::{OptType, opt};
use crate::redisplay::echo::wrap;
use crate::registry::{RegisterError, Registrar};
use crate::value::{Callback, Value};
use crate::view::float::{self, FloatAnchor, Z_TOASTS};

crate::declare_options! {
    /// How long a notification lasts, in milliseconds; an error's lasts twice as long.
    /// Its toast shows that long, and `notify.act` offers its actions.
    pub TIMEOUT_MS: u32 = "notify.timeout_ms", default 5_000, scopes GLOBAL,
        type OptType::Int { min: 0, max: 600_000 };
    /// Whether notifications show as toasts, cards in the frame's top right corner. `false` shows them in the
    /// echo area, an error in the `error` face. Either way `Messages` logs them and `notify.act` runs their
    /// actions; turned off, the toasts shown close.
    pub TOASTS: bool = "notify.toasts", default false, scopes GLOBAL, flags PERSIST,
        example true, apply apply_toasts;
    /// Whether ned sends desktop notifications while no frame of ned has the focus.
    /// They are the agents': one that needs you, finished or failed. `false` sends none. On Windows they
    /// need `ned --register`, which registers ned's toasts; until then the notification shows in ned only.
    pub DESKTOP: bool = "notify.desktop", default false, scopes GLOBAL, flags PERSIST,
        example true;
}

const ACT: &str = "notify.act";

/// Waiting questions wrap instead of truncating.
const MAX_COLS: u16 = 60;

/// A waiting question can use the full float height.
const MAX_ROWS: u16 = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Level {
    #[default]
    Info,
    Warning,
    /// An error: also in `Errors`, shown twice as long.
    Error,
}

impl Level {
    pub fn parse(name: &str) -> Option<Level> {
        match name {
            "info" => Some(Level::Info),
            "warning" | "warn" => Some(Level::Warning),
            "error" => Some(Level::Error),
            _ => None,
        }
    }

    fn face(self) -> &'static str {
        match self {
            Level::Info => "success",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Action {
    pub label: Arc<str>,
    /// Called without arguments.
    pub run: Callback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NoticeId(u64);

#[derive(Clone, Debug)]
pub struct Notification {
    pub text: Arc<str>,
    pub level: Level,
    pub actions: Vec<Action>,
    /// Wait for an action or dismissal even after the usual timeout.
    pub sticky: bool,
    /// Suppress idle repeats when the sender already shows a reminder.
    pub echo_once: bool,
}

impl Notification {
    pub fn info(text: &str) -> Notification {
        Notification {
            text: Arc::from(text),
            level: Level::Info,
            actions: Vec::new(),
            sticky: false,
            echo_once: false,
        }
    }

    /// Whether it is a question that waits for its answer with nothing else on screen saying so.
    fn waits(&self) -> bool {
        self.sticky && !self.echo_once
    }
}

struct Shown {
    id: NoticeId,
    frame: FrameId,
    notification: Notification,
    /// The flash this notice put in the echo area, for acknowledging it while still visible.
    echo: Option<Arc<str>>,
    toast: Option<(ViewId, BufferId)>,
    /// Whether the line can reappear in an idle echo area without a toast (`sticky` and no `echo_once`).
    lasts: bool,
    timer: Option<TimerId>,
}

#[derive(Default)]
struct Notices {
    /// Oldest first. Toasts stack in this order and `notify.act` searches in reverse.
    list: Vec<Shown>,
    next: u64,
}

pub fn log(ed: &mut Editor, text: &str, level: Level) {
    let severity = match level {
        Level::Error => Severity::Error,
        Level::Warning => Severity::Warning,
        Level::Info => Severity::Info,
    };
    ed.messages.push_as(text, severity);
    if level == Level::Error {
        messages::record(ed, ErrorEntry::new("notify", text));
    }
}

/// The log entry remains even if no frame or toast can show the notification.
pub fn notify(cx: &mut Cx<'_>, n: Notification) -> Option<NoticeId> {
    let logged = Arc::clone(&n.text);
    notify_logged_as(cx, n, &logged)
}

/// Use `logged` to keep secrets in the notification out of the log.
pub fn notify_logged_as(cx: &mut Cx<'_>, n: Notification, logged: &str) -> Option<NoticeId> {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    log(ed, logged, n.level);
    let frame = ed.focused_frame()?;
    let notices = ed.ext.get_or_default::<Notices>();
    notices.next += 1;
    let id = NoticeId(notices.next);
    let (toast, echo) = if opt(ed, TOASTS, BufferId::default(), ViewId::default()) {
        (Some(show_toast(ed, frame, id, &n)?), None)
    } else {
        (None, Some(show_echo(ed, frame, &n)))
    };
    let timer = (!n.sticky).then(|| {
        let ms = opt(ed, TIMEOUT_MS, BufferId::default(), ViewId::default());
        let timeout = Duration::from_millis(u64::from(ms));
        let due = now
            + if n.level == Level::Error {
                timeout * 2
            } else {
                timeout
            };
        let actionable = !n.actions.is_empty();
        let end = Callback::Rust(Rc::new(move |cx: &mut Cx<'_>, _: &[Value]| {
            if actionable {
                acknowledge(cx.editor(), id);
            } else {
                dismiss(cx.editor(), id);
            }
            Ok(Value::Nil)
        }));
        ed.timers.add(due, None, end)
    });
    let lasts = n.waits();
    ed.ext.get_or_default::<Notices>().list.push(Shown {
        id,
        frame,
        notification: n,
        echo,
        toast,
        lasts,
        timer,
    });
    if lasts {
        show_lasting(ed);
    }
    Some(id)
}

fn show_toast(ed: &mut Editor, frame: FrameId, id: NoticeId, n: &Notification) -> Option<(ViewId, BufferId)> {
    let name = format!("toast-{}", id.0);
    let text = toast_text(ed, n);
    let most = if n.waits() { float::MAX_ROWS } else { MAX_ROWS };
    let (cols, rows) = float::fit(&text, most);
    let buffer = ed.create_buffer(
        BufferSpec::new(&name, BufferKind::Special)
            .internal("toast")
            .with_text(text)
            .with_flags(BufferFlags::READ_ONLY),
    );
    let view = float::open_sized(
        ed,
        frame,
        buffer,
        FloatAnchor::Frame,
        Z_TOASTS,
        (cols.min(MAX_COLS), rows),
    );
    let Some(view) = view else {
        ed.kill_buffer(buffer);
        return None;
    };
    set_border(ed, frame, view, n.level);
    let look = float::rounded_look(ed);
    float::set_look(ed, view, look);
    ed.queue_event(EventKind::BufferCreated, Some(buffer), Vec::new());
    Some((view, buffer))
}

fn show_echo(ed: &mut Editor, frame: FrameId, n: &Notification) -> Arc<str> {
    let text = echo_text(ed, &n.text, &n.actions);
    let error = (n.level == Level::Error).then_some(0..n.text.trim_end().len());
    match error {
        Some(range) => {
            let face = ensure_face(ed, Level::Error.face());
            let line = EchoLine {
                text,
                faces: vec![(range, face)],
                right: None,
                tag: None,
            };
            echo::post_styled(ed, frame, line)
        }
        None => {
            let message: Arc<str> = text.into();
            echo::post(ed, frame, Arc::clone(&message), None);
            message
        }
    }
}

fn echo_text(ed: &Editor, text: &str, actions: &[Action]) -> String {
    let mut line = text.trim_end().to_owned();
    if let Some(offer) = offer(ed, actions) {
        line.push_str("  ");
        line.push_str(&offer);
    }
    line
}

fn show_lasting(ed: &mut Editor) {
    let lines: Vec<(FrameId, Arc<str>)> = ed
        .ext
        .get::<Notices>()
        .map(|n| {
            n.list
                .iter()
                .filter(|shown| shown.lasts && shown.toast.is_none())
                .map(|shown| {
                    (
                        shown.frame,
                        Arc::from(echo_text(
                            ed,
                            &shown.notification.text,
                            &shown.notification.actions,
                        )),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    for (id, frame) in ed.frames.iter_mut() {
        frame.echo.notice = lines
            .iter()
            .rev()
            .find(|(shown_in, _)| *shown_in == id)
            .map(|(_, line)| Arc::clone(line));
    }
}

fn toast_text(ed: &Editor, n: &Notification) -> Text {
    let mut text = n.text.trim_end().to_owned();
    if n.waits() {
        let rows: Vec<&str> = text
            .split('\n')
            .flat_map(|line| wrap(line, u32::from(MAX_COLS)).map(|row| row.text))
            .collect();
        text = rows.join("\n");
    }
    if let Some(offer) = offer(ed, &n.actions) {
        text.push('\n');
        text.push_str(&offer);
    }
    Text::from(text.as_str())
}

fn offer(ed: &Editor, actions: &[Action]) -> Option<String> {
    if actions.is_empty() {
        return None;
    }
    let labels: Vec<&str> = actions.iter().map(|a| &*a.label).collect();
    let key = ed
        .focused_frame()
        .and_then(|frame| ed.focused_view(frame))
        .map_or_else(
            || ACT.to_owned(),
            |view| describe::KeyNames::in_view(ed, view).key(ACT),
        );
    Some(format!("[{}]  ({key})", labels.join(" | ")))
}

fn set_border(ed: &mut Editor, frame: FrameId, view: ViewId, level: Level) {
    let face = ed.reg.faces.id(level.face());
    if let Some(float) = ed
        .frames
        .get_mut(frame)
        .and_then(|f| f.floats.iter_mut().find(|fl| fl.view == view))
    {
        float.border = face;
    }
}

/// A visit acknowledges a notification immediately, including its echo if still on screen.
pub fn acknowledge(ed: &mut Editor, id: NoticeId) {
    if let Some(echo) = ed
        .ext
        .get::<Notices>()
        .and_then(|ns| ns.list.iter().find(|n| n.id == id))
        .and_then(|n| n.echo.clone())
    {
        ed.clear_echo_if(&echo);
    }
    dismiss(ed, id);
}

/// Changes the text of a live notification without logging it again or renewing its timer.
pub fn update_text(ed: &mut Editor, id: NoticeId, text: String) {
    let Some(shown) = ed
        .ext
        .get_mut::<Notices>()
        .and_then(|ns| ns.list.iter_mut().find(|n| n.id == id))
    else {
        return;
    };
    if *shown.notification.text == text {
        return;
    }
    shown.notification.text = text.into();
    let frame = shown.frame;
    let n = shown.notification.clone();
    let lasts = shown.lasts;
    let toast = shown.toast.take();
    let mut echo = shown.echo.take();
    let replacement = if let Some((view, buf)) = toast {
        let position = ed
            .frames
            .get(frame)
            .and_then(|frame| frame.floats.iter().position(|f| f.view == view));
        close_toast(ed, view, buf);
        let new = show_toast(ed, frame, id, &n);
        if let (Some(at), Some((next, _)), Some(frame)) = (position, new, ed.frames.get_mut(frame))
            && let Some(now) = frame.floats.iter().position(|f| f.view == next)
            && at < now
        {
            frame.floats[at..=now].rotate_right(1);
        }
        new
    } else {
        if let Some(old) = &echo
            && ed.frames.get(frame).is_some_and(|f| f.echo.contains(old))
        {
            // A nested prompt can move the replacement between the two echo slots.
            ed.clear_echo_if(old);
            echo = Some(show_echo(ed, frame, &n));
        }
        None
    };
    if let Some(shown) = ed
        .ext
        .get_mut::<Notices>()
        .and_then(|ns| ns.list.iter_mut().find(|n| n.id == id))
    {
        shown.toast = replacement;
        shown.echo = echo;
    }
    if lasts {
        show_lasting(ed);
    }
}

pub fn dismiss(ed: &mut Editor, id: NoticeId) -> bool {
    let Some(notices) = ed.ext.get_mut::<Notices>() else {
        return false;
    };
    let Some(at) = notices.list.iter().position(|n| n.id == id) else {
        return false;
    };
    let shown = notices.list.remove(at);
    if let Some(timer) = shown.timer {
        ed.timers.cancel(timer);
    }
    if let Some((view, buffer)) = shown.toast {
        close_toast(ed, view, buffer);
    }
    if shown.lasts {
        show_lasting(ed);
    }
    true
}

fn close_toast(ed: &mut Editor, view: ViewId, buffer: BufferId) {
    float::close(ed, view);
    ed.kill_buffer(buffer);
}

pub fn shown(ed: &Editor) -> Vec<NoticeId> {
    ed.ext
        .get::<Notices>()
        .map(|n| n.list.iter().map(|shown| shown.id).collect())
        .unwrap_or_default()
}

pub fn toasts(ed: &Editor) -> Vec<ViewId> {
    ed.ext
        .get::<Notices>()
        .map(|n| {
            n.list
                .iter()
                .filter_map(|shown| shown.toast)
                .map(|(view, _)| view)
                .collect()
        })
        .unwrap_or_default()
}

/// Turning off `notify.toasts` closes the toasts without ending their notifications. Sticky
/// notifications can then show in the echo area unless they have `echo_once` set.
fn apply_toasts(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if opt(ed, TOASTS, BufferId::default(), ViewId::default()) {
        return Ok(Value::Nil);
    }
    let closing: Vec<(ViewId, BufferId)> = ed
        .ext
        .get_mut::<Notices>()
        .map(|n| n.list.iter_mut().filter_map(|shown| shown.toast.take()).collect())
        .unwrap_or_default();
    for (view, buffer) in closing {
        close_toast(ed, view, buffer);
    }
    show_lasting(ed);
    Ok(Value::Nil)
}

fn dismiss_all(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    for id in shown(ed) {
        dismiss(ed, id);
    }
    Ok(())
}

fn run_action(cx: &mut Cx<'_>, id: NoticeId, chosen: &str) {
    let action = cx
        .editor()
        .ext
        .get::<Notices>()
        .and_then(|n| n.list.iter().find(|s| s.id == id))
        .and_then(|n| n.notification.actions.iter().find(|a| &*a.label == chosen))
        .map(|a| a.run.clone());
    if let Some(run) = action {
        dismiss(cx.editor(), id);
        cx.fire(&run, Vec::new(), None);
    } else {
        cx.editor().message("That notification has ended");
    }
}

/// Whether the focused frame can show `text` whole above `notify.act`'s answer line.
pub fn fits(cx: &mut Cx<'_>, text: &str) -> bool {
    let Some(frame) = cx.editor().focused_frame() else {
        return false;
    };
    echo::text_fits(cx, frame, text.trim_end())
}

/// Return the chosen action's index, or `None` on dismissal, cancellation or lack of a frame.
/// The notification leaves keyboard input with the selected window.
pub async fn choose(
    core: &AsyncCx,
    text: &str,
    labels: &[&str],
    cancel: &CancelToken,
) -> Result<Option<usize>, CmdError> {
    choose_logged_as(core, text, labels, cancel, text).await
}

/// [`choose`] with only `logged` kept in `Messages`, as in [`notify_logged_as`].
pub async fn choose_logged_as(
    core: &AsyncCx,
    text: &str,
    labels: &[&str],
    cancel: &CancelToken,
    logged: &str,
) -> Result<Option<usize>, CmdError> {
    let (answers, mut answered) = mpsc::unbounded_channel();
    let actions = labels
        .iter()
        .enumerate()
        .map(|(at, label)| {
            let answers = answers.clone();
            Action {
                label: Arc::from(*label),
                run: Callback::Rust(Rc::new(move |_: &mut Cx<'_>, _: &[Value]| {
                    // The asker may have left.
                    let _ = answers.send(at);
                    Ok(Value::Nil)
                })),
            }
        })
        .collect();
    // The actions hold the only senders left, so a notification dismissed without an answer ends the wait.
    drop(answers);
    let question = Notification {
        level: Level::Warning,
        actions,
        sticky: true,
        ..Notification::info(text)
    };
    let Some(shown) = core.update(|cx| notify_logged_as(cx, question, logged))? else {
        return Ok(None);
    };
    tokio::select! {
        answer = answered.recv() => Ok(answer),
        () = cancel.cancelled() => {
            core.update(|cx| acknowledge(cx.editor(), shown))?;
            Ok(None)
        }
    }
}

fn act(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let offered = core.read(|r| {
            let notices = r.editor().ext.get::<Notices>()?;
            let shown = notices
                .list
                .iter()
                .rev()
                .find(|n| !n.notification.actions.is_empty())?;
            let n = &shown.notification;
            let labels: Arc<[Arc<str>]> = n.actions.iter().map(|a| Arc::clone(&a.label)).collect();
            Some((shown.id, labels, Arc::clone(&n.text)))
        })?;
        let (id, labels, question) =
            offered.ok_or_else(|| CmdError::user("No notification offers an action"))?;
        let spec = ArgSpec::Choose {
            prompt: Arc::from("Action: "),
            source: SourceSpec::Static(labels),
        };
        let ArgValue::Text(chosen) = ask_question(&core, Asker::of(&inv), &question, &spec).await? else {
            return Ok(());
        };
        core.update(|cx| run_action(cx, id, &chosen))?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "notify.dismiss",
        "Close every notification.",
        Handler::Sync(dismiss_all),
    ))?;
    reg.command(CommandDef::anywhere(
        ACT,
        "Choose an action of the newest notification that offers one and run it.",
        Handler::Async(act),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_expired_notice_has_no_action() {
        let t = crate::server::tests::TestCore::new();
        let ran = Rc::new(std::cell::Cell::new(false));
        let (id, inv) = t.update(|cx| {
            let mut note = Notification::info("first");
            let called = Rc::clone(&ran);
            note.actions.push(Action {
                label: Arc::from("act"),
                run: Callback::Rust(Rc::new(move |_, _| {
                    called.set(true);
                    Ok(Value::Nil)
                })),
            });
            let id = notify(cx, note).unwrap();
            (id, cx.editor().test_invocation(ned_base::CommandId(0)))
        });
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let frame = inv.frame;
            let mut choosing = act(t.core.clone(), inv, Args::default());
            assert!(futures_util::poll!(&mut choosing).is_pending());
            t.update(|cx| {
                let prompt = crate::prompt::buffer::innermost(cx.editor(), frame).unwrap();
                dismiss(cx.editor(), id);
                crate::prompt::buffer::accept(cx, prompt, ArgValue::Text(Arc::from("act")));
            });
            choosing.await.unwrap();
        });
        assert!(!ran.get());
    }

    #[test]
    fn a_notice_can_be_logged_without_its_details() {
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let note = Notification {
                level: Level::Error,
                sticky: true,
                ..Notification::info("agent wants kill.new\n{\"text\":\"hunter2\"}")
            };
            notify_logged_as(cx, note, "agent wants kill.new").unwrap();
            let ed = cx.editor();
            let frame = ed.focused_frame().unwrap();
            let shown = ed.frames[frame].echo.message.as_deref().unwrap();
            assert!(shown.contains("hunter2"), "the user sees the details: {shown}");
            let logged = ed.messages.lines().map(|line| &**line).collect::<Vec<_>>();
            assert_eq!(logged, ["agent wants kill.new"]);
        });
    }
}
