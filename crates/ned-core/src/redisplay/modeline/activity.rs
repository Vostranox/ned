// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Global activities stay visible across buffer switches.
//! Running activities share the busy file mark's spinner and timer.

use std::cell::Cell;
use std::rc::{Rc, Weak};
use std::time::Instant;

use super::*;
use crate::Cx;
use crate::files::marks::FileMark;
use crate::keymap::describe::KeyNames;
use crate::runtime::CoreSender;
use crate::runtime::gate::InterruptOffer;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Activity {
    pub text: String,
    pub failed: bool,
    pub running: bool,
    pub command: Option<&'static str>,
}

impl Activity {
    pub fn set_with_compact(self, ed: &mut Editor, source: &'static str, compact: String) {
        ed.ext
            .get_or_default::<Activities>()
            .shown
            .insert(source, Source::Global(self, Some(compact)));
    }

    pub fn running_spans(ed: &Editor, label: Span, role: FaceId) -> [Span; 3] {
        let space = Span::new(" ", &label.faces);
        [label, space, Span::file_mark(ed, FileMark::Busy, role)]
    }
}

#[derive(Default)]
pub(super) struct Activities {
    shown: BTreeMap<&'static str, Source>,
    /// The [`SharedActivity`] holders of each source, with its label.
    running: BTreeMap<&'static str, (usize, String)>,
    workers: Vec<(Weak<()>, Activity)>,
}

type BufferActivity = fn(&Editor, BufferId) -> Option<Activity>;

enum Source {
    Global(Activity, Option<String>),
    Buffer(UnitId, BufferActivity),
}

impl Source {
    fn for_buffer(&self, ed: &Editor, buffer: BufferId) -> Option<(Cow<'_, Activity>, Option<&str>)> {
        match self {
            Self::Global(activity, compact) => Some((Cow::Borrowed(activity), compact.as_deref())),
            Self::Buffer(_, read) => Some((Cow::Owned(read(ed, buffer)?), None)),
        }
    }
}

/// Shows the activity of the selected buffer, including when selection changes between reports.
pub fn define_buffer_activity(reg: &mut Registrar<'_>, source: &'static str, read: BufferActivity) {
    let unit = reg.unit();
    let shown = &mut reg.editor().ext.get_or_default::<Activities>().shown;
    let previous = shown.insert(source, Source::Buffer(unit, read));
    reg.record(move |cx| {
        let shown = &mut cx.editor().ext.get_or_default::<Activities>().shown;
        if matches!(shown.get(source), Some(Source::Buffer(owner, _)) if *owner == unit) {
            match previous {
                Some(previous) => shown.insert(source, previous),
                None => shown.remove(source),
            };
        }
    });
}

/// Dropping the owner clears the echo unless a later message replaced it.
#[must_use]
#[derive(Debug)]
pub struct WorkNotice {
    core: CoreSender,
    echo: Arc<str>,
}

impl WorkNotice {
    /// Records and echoes `text` as [`Editor::message`] does, with its `\[command]`s written as keys.
    pub fn say(cx: &mut Cx<'_>, text: &str) -> Self {
        let line = KeyNames::here(cx.editor()).substitute(text).into_owned();
        Self::say_literal(cx, line)
    }

    pub fn say_literal(cx: &mut Cx<'_>, line: impl Into<Arc<str>>) -> Self {
        let echo = line.into();
        cx.editor().message_literal(Arc::clone(&echo));
        Self::shown(cx, echo)
    }

    pub fn shown(cx: &Cx<'_>, echo: Arc<str>) -> Self {
        Self {
            core: cx.services().core.clone(),
            echo,
        }
    }
}

impl Drop for WorkNotice {
    fn drop(&mut self) {
        let echo = Arc::clone(&self.echo);
        // Drop can run while the editor is borrowed.
        self.core
            .apply("work notice", move |cx| cx.editor().clear_echo_if(&echo));
    }
}

#[must_use]
#[derive(Debug)]
pub struct WorkerActivity {
    _shown: WorkNotice,
    _live: Rc<()>,
    started: Instant,
    notice: Arc<str>,
    _interrupt: Option<InterruptOffer>,
}

impl WorkerActivity {
    /// When quit stops the worker, keep the interrupt key bound until it ends.
    pub fn begin(cx: &mut Cx<'_>, text: String, stop: Option<&'static str>) -> Self {
        let started = cx.services().clock.now();
        let quit_stops_it = stop == Some("keyboard.quit_dwim");
        if let Some(inv) = cx.core().invocation() {
            cx.gate().show_worker(inv.id);
        }
        let interrupt = quit_stops_it.then(|| InterruptOffer::here(cx.runtime()));
        let ed = cx.editor();
        let notice = notice(ed, &text, stop);
        ed.message(Arc::clone(&notice));
        let live = Rc::new(());
        let workers = &mut ed.ext.get_or_default::<Activities>().workers;
        workers.retain(|(owner, _)| owner.strong_count() != 0);
        workers.push((
            Rc::downgrade(&live),
            Activity {
                text,
                failed: false,
                running: true,
                command: None,
            },
        ));
        Self {
            _shown: WorkNotice::shown(cx, Arc::clone(&notice)),
            _live: live,
            started,
            notice,
            _interrupt: interrupt,
        }
    }

    /// Announces work whose progress is already displayed in a feature's own header or mode line.
    pub fn announce(ed: &mut Editor, text: &str, stop: Option<&str>) {
        let notice = notice(ed, text, stop);
        ed.message(notice);
    }

    pub fn finish(self, cx: &mut Cx<'_>, outcome: &str) {
        let seconds = cx
            .services()
            .clock
            .now()
            .saturating_duration_since(self.started)
            .as_secs_f32();
        cx.editor().message(format!("{outcome} ({seconds:.2} s)"));
    }

    pub fn clear(self, ed: &mut Editor) {
        ed.clear_echo_if(&self.notice);
    }
}

fn notice(ed: &Editor, text: &str, stop: Option<&str>) -> Arc<str> {
    match stop {
        Some(command) => format!("{text} ({} to stop)", KeyNames::here(ed).key(command)).into(),
        None => text.into(),
    }
}

/// Match the LSP lookup delay so quick operations never flash.
pub const RUNNING_SHOWN_AFTER: Duration = Duration::from_millis(200);

struct RunningItem {
    id: u64,
    source: &'static str,
    text: Arc<str>,
    /// Target frame and fallback text for other frames.
    only: Option<(FrameId, Arc<str>)>,
    shown: bool,
    echo: Option<Arc<str>>,
}

/// Running operations in launch order. The newest shown one of a kind supplies its mode-line label.
#[derive(Default)]
struct RunningWork {
    next: u64,
    items: Vec<RunningItem>,
}

impl RunningWork {
    fn show(ed: &mut Editor, source: &'static str) {
        let current = ed
            .ext
            .get_or_default::<Self>()
            .items
            .iter()
            .rev()
            .find(|item| item.source == source && item.shown)
            .map(|item| item.text.to_string())
            .or_else(|| {
                let shared = ed.ext.get::<Activities>()?.running.get(source)?;
                Some(shared.1.clone())
            })
            .map(|text| Activity {
                text,
                failed: false,
                running: true,
                command: None,
            });
        set_activity(ed, source, current);
    }

    /// Prefer the newest operation reachable from this frame's keys.
    fn label(&self, source: &str, frame: Option<FrameId>) -> Option<&Arc<str>> {
        let shown = || self.items.iter().rev().filter(|i| i.source == source && i.shown);
        shown().find(|item| item.only.is_some())?;
        shown()
            .find(|item| item.only.as_ref().is_none_or(|(own, _)| Some(*own) == frame))
            .map(|item| &item.text)
            .or_else(|| shown().next()?.only.as_ref().map(|(_, text)| text))
    }

    /// Match by ID because progress updates can change the label.
    fn remove(ed: &mut Editor, source: &'static str, id: u64) {
        let items = &mut ed.ext.get_or_default::<Self>().items;
        let ended = items.iter().position(|item| item.id == id);
        if let Some(echo) = ended.and_then(|at| items.remove(at).echo) {
            ed.clear_echo_if(&echo);
        }
        Self::show(ed, source);
    }

    fn reveal(ed: &mut Editor, id: u64) {
        let Some(item) = ed
            .ext
            .get_or_default::<Self>()
            .items
            .iter_mut()
            .find(|item| item.id == id)
        else {
            return;
        };
        item.shown = true;
        item.echo = Some(Arc::clone(&item.text));
        let (source, text) = (item.source, Arc::clone(&item.text));
        match item.only {
            Some((frame, _)) => ed.message_in(frame, text),
            None => ed.message_literal(text),
        }
        Self::show(ed, source);
    }
}

pub(crate) struct RunningNotice {
    source: &'static str,
    id: u64,
    reveal: crate::TaskHandle,
}

impl RunningNotice {
    pub(crate) fn begin(cx: &mut Cx<'_>, source: &'static str, text: Arc<str>) -> Self {
        let work = cx.editor().ext.get_or_default::<RunningWork>();
        work.next += 1;
        let id = work.next;
        work.items.push(RunningItem {
            id,
            source,
            text,
            only: None,
            shown: false,
            echo: None,
        });
        let wait = cx.services().clock.sleep(RUNNING_SHOWN_AFTER);
        let reveal = cx.spawn(crate::TaskScope::Detached, "running-activity", move |core| {
            Box::pin(async move {
                wait.await;
                let _ = core.update(|cx| RunningWork::reveal(cx.editor(), id));
            })
        });
        Self { source, id, reveal }
    }

    /// Replaces the text without another line in Messages. An echo that still shows the old text follows.
    pub(crate) fn set(&self, ed: &mut Editor, text: Arc<str>, only: Option<(FrameId, Arc<str>)>) {
        let items = ed.ext.get_mut::<RunningWork>().map(|work| &mut work.items);
        let Some(item) = items.and_then(|items| items.iter_mut().find(|item| item.id == self.id)) else {
            return;
        };
        item.only = only;
        item.text = Arc::clone(&text);
        if let Some(echo) = &mut item.echo {
            let old = std::mem::replace(echo, Arc::clone(&text));
            ed.replace_echo(&old, &text);
        }
        RunningWork::show(ed, self.source);
    }

    /// Clear the notice in this turn because its stop key no longer works.
    pub(crate) fn end(self, ed: &mut Editor) {
        self.reveal.cancel();
        RunningWork::remove(ed, self.source, self.id);
    }
}

/// Dropping the future also ends the notice and spinner.
pub struct RunningActivity {
    core: crate::AsyncCx,
    notice: RunningNotice,
    /// Held while the notice names the interrupt key as the operation's cancel.
    interrupt: Cell<Option<InterruptOffer>>,
}

impl RunningActivity {
    /// Offer the interrupt key only for reachable work, even after its invocation ends.
    pub fn begin(core: &crate::AsyncCx, source: &'static str, text: String) -> Result<Self, crate::CmdError> {
        Self::begin_for(core, source, text, None)
    }

    /// A detached task can offer cancellation by checking its own token.
    pub fn begin_for(
        core: &AsyncCx,
        source: &'static str,
        text: String,
        cancel: Option<&CancelToken>,
    ) -> Result<Self, CmdError> {
        let offer = InterruptOffer::for_work(core.runtime(), cancel);
        if !offer.reaches_work() {
            return Self::begin_with_own_stop(core, source, text.into());
        }
        let key = core.interrupt_key();
        let activity = Self::begin_with_own_stop(core, source, format!("{text} ({key} to cancel)").into())?;
        activity.interrupt.set(Some(offer));
        Ok(activity)
    }

    /// The caller has already formatted the interrupt hint.
    pub fn begin_with_notice(
        core: &crate::AsyncCx,
        source: &'static str,
        text: Arc<str>,
    ) -> Result<Self, crate::CmdError> {
        let activity = Self::begin_with_own_stop(core, source, text)?;
        activity.interrupt.set(Some(InterruptOffer::here(core.runtime())));
        Ok(activity)
    }

    /// The interrupt key cannot reach work through this notice.
    pub fn begin_with_own_stop(
        core: &crate::AsyncCx,
        source: &'static str,
        text: Arc<str>,
    ) -> Result<Self, crate::CmdError> {
        Ok(Self {
            core: core.clone(),
            notice: core.update(|cx| RunningNotice::begin(cx, source, text))?,
            interrupt: Cell::new(None),
        })
    }

    /// Keep the interrupt key on the invocation after the gate releases typed-ahead keys.
    pub async fn wait<T>(
        &self,
        inv: &crate::Invocation,
        work: impl Future<Output = T>,
    ) -> Result<T, crate::CmdError> {
        self.core.update(|cx| cx.gate().show_worker(inv.id))?;
        let result = crate::command::cancellable(&inv.cancel, work).await?;
        inv.cancel.check()?;
        Ok(result)
    }

    /// Withdraw the interrupt offer without resetting the reveal time.
    pub(crate) fn notice(&self, text: Arc<str>) {
        drop(self.interrupt.take());
        let _ = self.core.update(|cx| {
            let ed = cx.editor();
            let Some(item) = ed
                .ext
                .get_or_default::<RunningWork>()
                .items
                .iter_mut()
                .find(|item| item.id == self.notice.id)
            else {
                return;
            };
            item.text = text;
            if item.shown {
                RunningWork::reveal(ed, self.notice.id);
            }
        });
    }

    pub(crate) fn end_silently(self) {
        let _ = self.core.update(|cx| {
            let ed = cx.editor();
            let items = &ed.ext.get_or_default::<RunningWork>().items;
            let notice = items.iter().find(|item| item.id == self.notice.id);
            if let Some(notice) = notice.map(|item| Arc::clone(&item.text)) {
                ed.clear_echo_if(&notice);
            }
        });
    }

    /// Update the counts without adding another entry to Messages.
    pub fn progress(&self, text: String) {
        let offered = self.interrupt.take();
        let stoppable = offered.is_some();
        self.interrupt.set(offered);
        let _ = self.core.update(|cx| {
            let key = cx.gate().interrupt_key();
            let ed = cx.editor();
            if let Some(item) = ed
                .ext
                .get_or_default::<RunningWork>()
                .items
                .iter_mut()
                .find(|item| item.id == self.notice.id)
            {
                item.text = if stoppable {
                    format!("{text} ({key} to cancel)").into()
                } else {
                    text.into()
                };
            }
            RunningWork::show(ed, self.notice.source);
        });
    }
}

impl Drop for RunningActivity {
    fn drop(&mut self) {
        self.notice.reveal.cancel();
        let (id, source) = (self.notice.id, self.notice.source);
        let remove = move |cx: &mut crate::Cx<'_>| {
            RunningWork::remove(cx.editor(), source, id);
        };
        if self.core.update(remove).is_err() {
            self.core.services().core.apply("finish activity", remove);
        }
    }
}

pub fn set_activity(ed: &mut Editor, source: &'static str, activity: Option<Activity>) {
    let activities = ed.ext.get_or_default::<Activities>();
    match activity {
        Some(activity) => activities.shown.insert(source, Source::Global(activity, None)),
        None => activities.shown.remove(source),
    };
}

/// Keeps a spinner visible until the last operation using this source finishes.
pub struct SharedActivity {
    core: crate::runtime::CoreSender,
    source: &'static str,
}

/// Overlapping operations with the same source share the first label.
pub fn running(
    core: &AsyncCx,
    source: &'static str,
    label: &str,
) -> Result<SharedActivity, crate::Reentrant> {
    core.update(|cx| {
        let ed = cx.editor();
        ed.ext
            .get_or_default::<Activities>()
            .running
            .entry(source)
            .or_insert_with(|| (0, label.to_owned()))
            .0 += 1;
        // A shown [`RunningActivity`] of the same source keeps its more detailed label.
        RunningWork::show(ed, source);
    })?;
    Ok(SharedActivity {
        core: core.services().core.clone(),
        source,
    })
}

impl Drop for SharedActivity {
    fn drop(&mut self) {
        let source = self.source;
        self.core.apply("modeline.activity", move |cx| {
            let ed = cx.editor();
            let a = ed.ext.get_or_default::<Activities>();
            if let Some((count, _)) = a.running.get_mut(source) {
                *count -= 1;
                if *count == 0 {
                    a.running.remove(source);
                    // A separate RunningActivity may still need this source's label.
                    RunningWork::show(ed, source);
                }
            }
        });
    }
}

pub fn activity<'a>(ed: &'a Editor, source: &str) -> Option<&'a Activity> {
    match ed.ext.get::<Activities>()?.shown.get(source)? {
        Source::Global(activity, _) => Some(activity),
        Source::Buffer(..) => None,
    }
}

pub(super) fn shown(
    ed: &Editor,
    buffer: BufferId,
    frame: Option<FrameId>,
) -> impl Iterator<Item = (&'static str, Cow<'_, Activity>, Option<&str>)> {
    let work = ed.ext.get::<RunningWork>();
    ed.ext.get::<Activities>().into_iter().flat_map(move |a| {
        a.shown
            .iter()
            .filter_map(move |(&name, source)| {
                let (mut activity, compact) = source.for_buffer(ed, buffer)?;
                if let Some(text) = work.and_then(|work| work.label(name, frame)) {
                    activity.to_mut().text = text.to_string();
                }
                Some((name, activity, compact))
            })
            .chain(
                a.workers
                    .iter()
                    .filter(|(owner, _)| owner.strong_count() != 0)
                    .map(|(_, activity)| ("worker", Cow::Borrowed(activity), None)),
            )
    })
}

impl Segments<'_> {
    /// Compact labels share the full labels' targets and spinners.
    pub(super) fn activities(&self, base: &SmallVec<[FaceId; 6]>) -> (Vec<Bit>, Option<Vec<Bit>>) {
        let r = self.roles;
        let mut labels = SmallVec::<[(usize, &str); 1]>::new();
        let reported = &self.reported.activities;
        let mut items: Vec<Vec<Part>> = reported
            .iter()
            .enumerate()
            .map(|(i, &(source, ref activity, compact))| {
                if let Some(label) = compact {
                    labels.push((i, label));
                }
                let text = activity.text.clone();
                let span = if activity.failed {
                    Span::new(text, &[r.warn])
                } else {
                    Span::new(text, &[r.muted, r.activity])
                };
                let text = if activity.running {
                    Activity::running_spans(self.ed, span, r.muted)
                        .into_iter()
                        .map(Part::Text)
                        .collect()
                } else {
                    vec![Part::Text(span)]
                };
                self.targeted(Target::Activity(source), text)
            })
            .collect();
        if let Some(count) = parts::unsaved_count(self.ed, self.buffer.id, self.view.id) {
            let text = vec![Part::Text(Span::new(
                format!("{count} unsaved"),
                &[r.muted, r.unsaved],
            ))];
            items.push(self.targeted(Target::Unsaved, text));
        }
        let (activity, ends) = bar::group(items, base, false);
        let mut compact_activity = None;
        for (i, label) in labels {
            let bits = compact_activity.get_or_insert_with(|| activity.clone());
            // The first bit is the label. One gap separates consecutive items.
            let start = if i == 0 { 0 } else { ends[i - 1] + 1 };
            if let Bit::Text { text, .. } = &mut bits[start] {
                label.clone_into(text);
            }
        }
        (activity, compact_activity)
    }
}

pub(super) fn command(ed: &Editor, buffer: BufferId, source: &str) -> Option<&'static str> {
    let source = ed.ext.get::<Activities>()?.shown.get(source)?;
    let (activity, _) = source.for_buffer(ed, buffer)?;
    activity.command
}

#[cfg(test)]
pub(crate) fn reveal_running(ed: &mut Editor) {
    let running: Vec<u64> = ed
        .ext
        .get_or_default::<RunningWork>()
        .items
        .iter()
        .map(|i| i.id)
        .collect();
    for id in running {
        RunningWork::reveal(ed, id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_an_activity_inside_an_update_removes_only_that_activity() {
        let mut t = crate::server::tests::TestCore::new();
        let (tx, mut lane) = crate::runtime::service_lane();
        std::rc::Rc::get_mut(&mut t.core.0).unwrap().sv.core = tx;
        let local = tokio::task::LocalSet::new();
        let _guard = local.enter();
        for revealed in [false, true] {
            let running = RunningActivity::begin_with_notice(&t.core, "read", "reading".into()).unwrap();
            t.update(|cx| {
                if revealed {
                    RunningWork::reveal(cx.editor(), running.notice.id);
                }
                drop(running);
            });
            while let Some(msg) = lane.try_recv() {
                if let crate::runtime::inbox::ServiceMsg::Apply(apply) = msg {
                    t.update(apply.f);
                }
            }
            t.read(|ed| {
                assert!(ed.ext.get::<RunningWork>().unwrap().items.is_empty());
                assert!(activity(ed, "read").is_none());
            });
        }
    }
}
