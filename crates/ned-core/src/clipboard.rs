// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! After the first kill, consecutive kills share a pending write. Flush it before a read,
//! on focus changes, when the run ends and before handing off the clipboard on exit.
//! Nonempty text is foreign if it differs from what ned last wrote successfully or took.

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, Prio, ViewId};
use ned_display::ClipError;
pub use ned_display::{ClipPersist, ClipSelection, WriteOpts};
use parking_lot::Mutex;

use crate::command::def::{CmdError, CmdFlags};
use crate::command::dispatch::{CommandEnd, PostInvocationHook};
use crate::cx::{AsyncCx, Cx, Reentrant};
use crate::edit::PASTE_ON_POOL;
use crate::editor::Editor;
use crate::kill::KillEntry;
use crate::option::{OptType, opt};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;

/// A slow clipboard owner can take longer than the clip thread's 50 ms turn to answer.
pub const PASTE_WAIT: Duration = Duration::from_millis(400);

/// Late replies can still refresh the focus-in cache.
pub const LATE_ANSWER: Duration = Duration::from_secs(2);

pub const NO_ANSWER: &str = "Clipboard did not answer; pasted the newest kill";

crate::declare_options! {
    /// What keeps ned's copies on the system clipboard once ned has exited.
    /// `exit` hands what ned still holds of the clipboard and the primary selection when it exits
    /// (`\[editor.exit]`, the last window closed, SIGTERM, SIGHUP, SIGINT, a panic of the UI) to a keeper
    /// process (`ned-editor --keep-clipboard`), which serves it until another application copies; `always`
    /// hands every copy to a keeper at once, so it outlives even `kill -9` or a crash; `never` lets the
    /// copies go with ned. A copy of masked input is never kept. On Wayland the keeper needs the
    /// compositor's data-control (sway, Hyprland, KDE; GNOME keeps copies itself); on X11 a clipboard
    /// manager takes the clipboard at exit unless this is `never`; macOS and Windows keep copies anyway.
    /// A change applies from the next copy.
    pub PERSIST: Arc<str> = "clipboard.persist", default Arc::from(ClipPersist::Exit.name()), scopes GLOBAL,
        type persist_values();
}

fn persist_values() -> OptType {
    OptType::Enum(Arc::from(
        ClipPersist::ALL.map(|persist| Arc::from(persist.name())),
    ))
}

fn persistence(ed: &Editor) -> ClipPersist {
    let name = opt(ed, PERSIST, BufferId::default(), ViewId::default());
    ClipPersist::from_name(&name).unwrap_or_default()
}

/// A failed write must restore the previous text with its own undo information.
#[derive(Clone, Debug, Default)]
struct Own {
    text: Option<Arc<str>>,
    undo: Option<ClipboardUndo>,
}

#[derive(Debug, Default)]
struct ClipState {
    /// Each write gets its own slot. A read queued behind it sees the result even if
    /// the core has yet to process the failure message.
    own: Arc<Mutex<Own>>,
    /// The clipboard's foreign text when a frame last gained focus, until it is taken or ned writes.
    cache: Option<Arc<str>>,
    /// A write or adoption invalidates reads already in flight.
    writes: u64,
    /// A newer pending copy supersedes an older one even before either writes.
    copies: u64,
    /// Bumped by every focus-in read: only the newest fills the cache.
    focus_reads: u64,
    focused: bool,
    pending: Option<(Arc<str>, Option<ClipboardUndo>)>,
}

impl ClipState {
    fn clear_at(&mut self, focus_reads: u64) {
        if self.focus_reads == focus_reads {
            self.focus_reads += 1;
            self.cache = None;
        }
    }

    fn adopt(&mut self, text: Arc<str>) {
        self.own = Arc::new(Mutex::new(Own {
            text: Some(text),
            undo: None,
        }));
        self.cache = None;
        self.writes += 1;
    }

    fn queue(&mut self, text: Arc<str>, undo: Option<ClipboardUndo>) {
        self.pending = Some((text, undo));
        self.cache = None;
        self.writes += 1;
    }
}

fn state(ed: &mut Editor) -> &mut ClipState {
    ed.ext.get_or_default::<ClipState>()
}

/// Only publish a delayed copy while it is still the user's latest copy.
pub struct CopyRequest {
    number: u64,
    writes: u64,
}

impl CopyRequest {
    pub fn begin(ed: &mut Editor) -> Self {
        let st = state(ed);
        st.copies += 1;
        Self {
            number: st.copies,
            writes: st.writes,
        }
    }

    pub fn current(&self, ed: &Editor) -> bool {
        ed.ext
            .get::<ClipState>()
            .is_some_and(|st| st.copies == self.number && st.writes == self.writes)
    }
}

pub fn write(cx: &mut Cx<'_>, text: Arc<str>) {
    write_selection(cx, ClipSelection::Clipboard, text, WriteOpts::default());
}

pub fn write_selection(cx: &mut Cx<'_>, selection: ClipSelection, text: Arc<str>, opts: WriteOpts) {
    let opts = WriteOpts {
        persist: persistence(cx.editor()),
        ..opts
    };
    publish(cx, selection, text, opts);
}

/// Undo republishes a masked copy with the options from the original write.
fn publish(cx: &mut Cx<'_>, selection: ClipSelection, text: Arc<str>, opts: WriteOpts) {
    if selection == ClipSelection::Primary {
        cx.clipboard().write(selection, text, opts);
        return;
    }
    let masked = opts
        .exclude_from_history
        .then(|| ClipboardUndo::Masked(Arc::clone(&text), opts));
    state(cx.editor()).queue(text, masked);
    send_pending(cx, opts);
}

pub fn write_later(ed: &mut Editor, text: Arc<str>) {
    state(ed).queue(text, None);
}

pub(crate) fn write_kill(cx: &mut Cx<'_>, later: bool) {
    let Some(entry) = cx.editor().kill.current().cloned() else {
        return;
    };
    state(cx.editor()).queue(entry.joined(), Some(ClipboardUndo::Kill(entry)));
    if !later {
        flush(cx);
    }
}

pub fn flush(cx: &mut Cx<'_>) {
    if state(cx.editor()).pending.is_some() {
        let opts = WriteOpts {
            persist: persistence(cx.editor()),
            ..WriteOpts::default()
        };
        send_pending(cx, opts);
    }
}

fn send_pending(cx: &mut Cx<'_>, opts: WriteOpts) {
    let st = state(cx.editor());
    let Some((text, undo)) = st.pending.take() else {
        return;
    };
    let generation = st.writes;
    let own = Arc::new(Mutex::new(Own {
        text: Some(Arc::clone(&text)),
        undo,
    }));
    let previous = std::mem::replace(&mut st.own, Arc::clone(&own));
    let core = cx.services().core.clone();
    cx.clipboard().write_with_reply(
        ClipSelection::Clipboard,
        text,
        opts,
        generation,
        move |generation, result| {
            if let Err(err) = result {
                // The writer completes requests in order, including consecutive failures.
                *own.lock() = previous.lock().clone();
                core.apply("clipboard.write", move |cx| {
                    if state(cx.editor()).writes == generation {
                        cx.editor()
                            .message_literal(format!("Could not copy to the clipboard ({err})"));
                    }
                });
            }
        },
    );
}

pub(crate) fn take_cached_foreign(ed: &mut Editor) -> Option<Arc<str>> {
    let st = state(ed);
    let text = st.cache.take()?;
    st.adopt(Arc::clone(&text));
    Some(text)
}

enum Answer {
    Own(Arc<str>),
    Text(Arc<str>),
    Empty,
    Late,
    Failed,
}

impl Answer {
    async fn of(core: &AsyncCx, read: Result<String, ClipError>, own: Option<Arc<str>>) -> Answer {
        match read {
            Ok(text) => received(core, text, own).await,
            Err(err) => {
                if err != ClipError::Unavailable {
                    tracing::debug!(target: "ned_core", %err, "clipboard read");
                }
                match err {
                    ClipError::Empty => Answer::Empty,
                    ClipError::Timeout => Answer::Late,
                    ClipError::Unavailable | ClipError::Platform(_) => Answer::Failed,
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum ClipboardUndo {
    Kill(KillEntry),
    /// A copy that must stay out of the kill ring and clipboard managers.
    Masked(Arc<str>, WriteOpts),
}

impl ClipboardUndo {
    fn text(text: Arc<str>) -> Self {
        Self::Kill(KillEntry::text(text))
    }

    pub fn restore(&self, cx: &mut Cx<'_>) {
        match self {
            Self::Kill(entry) => crate::kill::kill_new(cx, entry.clone()),
            Self::Masked(text, opts) => publish(cx, ClipSelection::Clipboard, Arc::clone(text), *opts),
        }
    }
}

/// Starts reading the clipboard for Undo before its replacement is queued. Both the fallback and
/// the metadata belong to this read, even if another copy finishes first.
pub fn read_for_undo(cx: &mut Cx<'_>) -> impl Future<Output = Option<ClipboardUndo>> + use<> {
    flush(cx);
    let core = cx.core();
    let read = cx
        .clipboard()
        .read_before_write(ClipSelection::Clipboard, Instant::now() + PASTE_WAIT);
    let st = state(cx.editor());
    let (published, cached) = (Arc::clone(&st.own), st.cache.clone());
    async move {
        let read = read.await;
        let Own { text: own, undo } = published.lock().clone();
        match Answer::of(&core, read, own.clone()).await {
            Answer::Own(text) => Some(undo.unwrap_or_else(|| ClipboardUndo::text(text))),
            Answer::Text(text) => Some(ClipboardUndo::text(text)),
            Answer::Empty => None,
            Answer::Failed | Answer::Late => cached
                .map(ClipboardUndo::text)
                .or(undo)
                .or_else(|| own.map(ClipboardUndo::text)),
        }
    }
}

/// A clipboard reply awaiting delivery. The destination must still be valid before a paste
/// takes ownership of foreign text.
pub struct PasteRead {
    focus_reads: u64,
    writes: u64,
    answer: Answer,
}

pub async fn read_for_paste(core: &AsyncCx) -> Result<PasteRead, Reentrant> {
    let (client, writes, own, focus_reads) = core.update(|cx| {
        flush(cx);
        let client = cx.clipboard();
        let st = state(cx.editor());
        (client, st.writes, st.own.clone(), st.focus_reads)
    })?;
    let read = client
        .read_within(ClipSelection::Clipboard, Instant::now() + PASTE_WAIT)
        .await;
    let own = own.lock().text.clone();
    let answer = Answer::of(core, read, own).await;
    Ok(PasteRead {
        writes,
        answer,
        focus_reads,
    })
}

impl PasteRead {
    pub(crate) fn empty(&self) -> bool {
        match &self.answer {
            Answer::Empty => true,
            Answer::Text(text) | Answer::Own(text) => text.is_empty(),
            Answer::Failed | Answer::Late => false,
        }
    }

    fn current(self, ed: &mut Editor) -> Result<Answer, CmdError> {
        if state(ed).writes != self.writes {
            return Err(CmdError::user(
                "Clipboard changed while waiting. Paste cancelled.",
            ));
        }
        Ok(self.answer)
    }

    /// A terminal can execute a pasted newline. Even while ned stays focused, a
    /// different process can replace the clipboard, so require a current reply.
    pub fn text(self, ed: &mut Editor) -> Result<Option<Arc<str>>, CmdError> {
        let reads = self.focus_reads;
        match self.current(ed)? {
            Answer::Late | Answer::Failed => Err(CmdError::user(
                "The clipboard did not answer. Nothing was pasted.",
            )),
            answer => Ok(answer.text(ed, ClipSelection::Clipboard, reads)),
        }
    }

    /// A terminal yank imports new clipboard text like a file yank, but a timeout
    /// must never execute a cached command.
    pub fn terminal_yank(self, ed: &mut Editor) -> Result<Option<Arc<str>>, CmdError> {
        if !matches!(self.answer, Answer::Text(_)) {
            return self.text(ed);
        }
        let text = self.take_foreign(ed)?;
        if let Some(text) = &text {
            ed.kill.push(KillEntry::text(Arc::clone(text)));
        }
        Ok(text)
    }

    /// Takes new text for the kill ring. Only an unchanged clipboard permits a ring fallback.
    pub fn take_foreign(self, ed: &mut Editor) -> Result<Option<Arc<str>>, CmdError> {
        let text = self.foreign(ed)?;
        if let Some(text) = &text {
            state(ed).adopt(Arc::clone(text));
        }
        Ok(text)
    }

    /// A masked prompt must leave neither a fallback copy nor a focus read that can refill the cache.
    pub(crate) fn take_secret(self, ed: &mut Editor) -> Result<Option<Arc<str>>, CmdError> {
        let reads = self.focus_reads;
        let text = self.foreign(ed)?;
        // Count this read for the current focus so FocusWatch won't request the secret again.
        let focused = any_focused(ed);
        let st = state(ed);
        st.focused = focused;
        st.clear_at(reads);
        Ok(text)
    }

    fn foreign(self, ed: &mut Editor) -> Result<Option<Arc<str>>, CmdError> {
        let reads = self.focus_reads;
        let answer = self.current(ed)?;
        let failed = matches!(answer, Answer::Late | Answer::Failed);
        let st = state(ed);
        let text = match answer {
            Answer::Text(text) if !text.is_empty() => Some(text),
            Answer::Own(_) | Answer::Text(_) | Answer::Empty => {
                st.clear_at(reads);
                None
            }
            Answer::Failed | Answer::Late => st.cache.take(),
        };
        if text.is_none() && failed && ed.kill.current().is_some() {
            ed.message(NO_ANSWER);
        }
        Ok(text)
    }
}

/// On a failed read, try the focus-in cache before the current kill and report the fallback.
pub async fn read_foreign(core: &AsyncCx) -> Result<Option<Arc<str>>, CmdError> {
    let read = read_for_paste(core).await?;
    core.update(|cx| read.take_foreign(cx.editor()))?
}

/// On failure or timeout, try the focus-in cache, then the last text written or taken.
/// The primary selection has no fallback.
pub async fn read_text(core: &AsyncCx, selection: ClipSelection) -> Result<Option<Arc<str>>, Reentrant> {
    let (client, reads) = core.update(|cx| {
        flush(cx);
        (cx.clipboard(), state(cx.editor()).focus_reads)
    })?;
    let read = client.read_within(selection, Instant::now() + PASTE_WAIT).await;
    let answer = Answer::of(core, read, None).await;
    core.update(|cx| answer.text(cx.editor(), selection, reads))
}

impl Answer {
    fn text(self, ed: &mut Editor, selection: ClipSelection, reads: u64) -> Option<Arc<str>> {
        let clipboard = selection == ClipSelection::Clipboard;
        if clipboard && !matches!(self, Answer::Late | Answer::Failed) {
            state(ed).clear_at(reads);
        }
        match self {
            Answer::Own(text) | Answer::Text(text) => Some(text),
            Answer::Empty => None,
            Answer::Late | Answer::Failed if clipboard => {
                let st = state(ed);
                st.cache.clone().or_else(|| st.own.lock().text.clone())
            }
            Answer::Late | Answer::Failed => None,
        }
    }
}

async fn received(core: &AsyncCx, text: String, own: Option<Arc<str>>) -> Answer {
    if text.len() <= PASTE_ON_POOL {
        return compared(text, own);
    }
    let pool = core.services().cpu.clone();
    let converted = pool.run(Prio::Interactive, CancelToken::detached(), move |_| {
        compared(text, own)
    });
    // If the pool drops the sender, we cannot tell whether the text is foreign.
    converted.await.unwrap_or(Answer::Failed)
}

fn compared(text: String, own: Option<Arc<str>>) -> Answer {
    match own {
        Some(own) if *own == *text => Answer::Own(own),
        _ => Answer::Text(Arc::from(text)),
    }
}

/// Call after updating the frame.
pub fn focus_changed(cx: &mut Cx<'_>, focused: bool) {
    flush(cx);
    let any = any_focused(cx.editor());
    state(cx.editor()).focused = any;
    if focused {
        read_on_focus(cx);
    }
}

fn any_focused(ed: &Editor) -> bool {
    ed.frames.iter().any(|(_, frame)| frame.focused)
}

fn read_on_focus(cx: &mut Cx<'_>) {
    let client = cx.clipboard();
    let st = state(cx.editor());
    st.focus_reads += 1;
    st.cache = None;
    let (reads, writes, own) = (st.focus_reads, st.writes, st.own.clone());
    cx.spawn(TaskScope::Detached, "clipboard.focus-in", move |core| {
        Box::pin(async move {
            let read = client
                .read_within(ClipSelection::Clipboard, Instant::now() + LATE_ANSWER)
                .await;
            let own = own.lock().text.clone();
            let foreign = match Answer::of(&core, read, own).await {
                Answer::Text(text) if !text.is_empty() => Some(text),
                Answer::Empty | Answer::Own(_) | Answer::Text(_) => None,
                Answer::Late | Answer::Failed => return,
            };
            // A cache refresh can be skipped if the editor is already borrowed.
            let _ = core.update(|cx| {
                let st = state(cx.editor());
                if st.focus_reads == reads && st.writes == writes {
                    st.cache = foreign;
                }
            });
        })
    });
}

/// Check for focus gains the dispatcher missed.
struct FocusWatch;

impl PostInvocationHook for FocusWatch {
    fn after(&self, cx: &mut Cx<'_>, ended: &CommandEnd<'_>) {
        let inv = ended.inv;
        let kill = crate::kill::ended_cut(cx.editor(), inv)
            || cx
                .editor()
                .reg
                .commands
                .get(inv.command)
                .is_some_and(|def| def.flags.contains(CmdFlags::KILL));
        if !kill {
            flush(cx);
        }
        let any = any_focused(cx.editor());
        let st = state(cx.editor());
        let gained = any && !st.focused;
        st.focused = any;
        if gained {
            read_on_focus(cx);
        }
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.post_invocation(Rc::new(FocusWatch));
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::{ClipRequest, clipboard_channel};

    use super::*;
    use crate::server::tests::TestCore;

    #[test]
    fn a_fresh_terminal_paste_retires_the_focus_read_for_editor_yanks() {
        let t = TestCore::new();
        t.update(|cx| {
            let ed = cx.editor();
            let st = state(ed);
            st.adopt(Arc::from("old"));
            let (writes, focus_reads) = (st.writes, st.focus_reads);
            let paste = |answer| PasteRead {
                writes,
                focus_reads,
                answer,
            };
            assert!(paste(Answer::Failed).text(ed).is_err());
            state(ed).cache = Some(Arc::from("A"));
            assert!(paste(Answer::Failed).text(ed).is_err());
            let fresh = paste(Answer::Text(Arc::from("B")));
            assert_eq!(fresh.text(ed).unwrap().as_deref(), Some("B"));
            assert_ne!(state(ed).focus_reads, focus_reads);
            assert!(paste(Answer::Late).text(ed).is_err());
            assert!(paste(Answer::Late).take_foreign(ed).unwrap().is_none());
        });
    }

    #[test]
    fn a_terminal_paste_needs_a_reply_even_after_a_copy_in_the_same_focus() {
        let t = TestCore::new();
        t.update(|cx| {
            state(cx.editor()).focused = true;
            write(cx, Arc::from("echo old\n"));
            let ed = cx.editor();
            let paste = |ed: &mut Editor, answer| {
                let st = state(ed);
                PasteRead {
                    focus_reads: st.focus_reads,
                    writes: st.writes,
                    answer,
                }
                .text(ed)
            };
            assert_eq!(
                paste(ed, Answer::Own("echo old\n".into())).unwrap().as_deref(),
                Some("echo old\n")
            );
            assert!(paste(ed, Answer::Late).is_err());
            state(ed).cache = Some(Arc::from("also old\n"));
            assert!(paste(ed, Answer::Failed).is_err());
            assert_eq!(
                paste(ed, Answer::Text("new".into())).unwrap().as_deref(),
                Some("new")
            );
        });
    }

    #[test]
    fn a_yank_queued_behind_a_failed_write_pastes_the_new_kill() {
        let t = TestCore::new();
        let (client, requests) = clipboard_channel();
        *t.core.runtime().clipboard.borrow_mut() = Some(client);
        let inv = t.update(|cx| {
            for text in ["old", "new"] {
                crate::kill::kill_new(cx, KillEntry::text(text));
            }
            cx.editor().test_invocation(ned_base::CommandId(0))
        });
        tokio::task::LocalSet::new().block_on(&t.rt, async {
            let mut paste = std::pin::pin!(crate::kill::yank(&t.core, &inv));
            assert!(futures_util::poll!(&mut paste).is_pending());
            for result in [Ok(()), Err(ClipError::Platform("busy".into()))] {
                let Some(ClipRequest::Write { reply, .. }) = requests.try_recv() else {
                    panic!("missing write");
                };
                reply.send(result);
            }
            let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
                panic!("missing paste");
            };
            reply.send(Ok("old".into())).unwrap();
            paste.await.unwrap();
        });
        t.drain();
        t.read(|ed| {
            let text = ed.buffers.get(inv.buffer).unwrap().text();
            assert_eq!(text.slice(0..text.len()).to_string(), "new");
            assert_eq!(ed.kill.len(), 2);
            assert!(ed.messages.last().is_some_and(|s| s.contains("busy")));
        });
    }

    #[test]
    fn consecutive_failures_keep_the_previous_history_policy_for_undo() {
        let t = TestCore::new();
        let opts = WriteOpts {
            exclude_from_history: true,
            ..WriteOpts::default()
        };
        t.update(|cx| write_selection(cx, ClipSelection::Clipboard, Arc::from("private\r\n"), opts));
        let (client, requests) = clipboard_channel();
        *t.core.runtime().clipboard.borrow_mut() = Some(client);
        let undo = t.update(|cx| {
            write(cx, Arc::from("first"));
            write(cx, Arc::from("second"));
            read_for_undo(cx)
        });
        for _ in 0..2 {
            let Some(ClipRequest::Write { reply, .. }) = requests.try_recv() else {
                panic!("missing write");
            };
            reply.send(Err(ClipError::Unavailable));
        }
        let Some(ClipRequest::Read { reply, .. }) = requests.try_recv() else {
            panic!("missing undo read");
        };
        reply.send(Ok("private\r\n".into())).unwrap();
        let undo = tokio::task::LocalSet::new().block_on(&t.rt, undo);
        let Some(ClipboardUndo::Masked(text, saved)) = undo else {
            panic!("lost the history exclusion");
        };
        assert_eq!(&*text, "private\r\n");
        assert_eq!(saved, opts);
    }

    #[test]
    fn failure_of_an_older_write_cannot_undo_a_newer_one() {
        let t = TestCore::new();
        let (client, requests) = clipboard_channel();
        *t.core.runtime().clipboard.borrow_mut() = Some(client);
        t.update(|cx| {
            write(cx, Arc::from("first"));
            write_later(cx.editor(), Arc::from("latest"));
            flush(cx);
        });
        for result in [Err(ClipError::Platform("busy".into())), Ok(())] {
            let Some(ClipRequest::Write { reply, .. }) = requests.try_recv() else {
                panic!("missing write");
            };
            reply.send(result);
        }
        t.drain();
        t.update(|cx| {
            let ed = cx.editor();
            assert_eq!(state(ed).own.lock().text.as_deref(), Some("latest"));
            assert!(!ed.messages.last().is_some_and(|s| s.contains("busy")));
        });
    }
}
