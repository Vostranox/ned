// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Clipboard owners can stall indefinitely. A slow reader can still answer its caller
//! after the queue moves on. Undo snapshots get their full deadline before the next
//! write so they cannot read the replacement.
//! Masked copies must never go to a keeper.

use std::io;
use std::iter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use ned_base::{Role, spawn_named};
use ned_display::clip::READ_TIMEOUT;
use ned_display::{
    ClipError, ClipPersist, ClipReply, ClipRequest, ClipRequests, ClipSelection, ClipboardClient, WriteOpts,
    clipboard_channel,
};
use ned_platform::gui::clipboard::PlatformClipboard;
use ned_platform::gui::keeper::{self, Take};

pub(crate) const STOP_WAIT: Duration = Duration::from_millis(100);

/// Allow two keeper starts, one for an `always` write in progress and one at exit.
pub(crate) const KEEP_WAIT: Duration = keeper::START_LIMIT.saturating_mul(2).saturating_add(STOP_WAIT);

/// The readers kept ready: one for the next read and a spare for when it is left behind.
pub(crate) const READERS_READY: usize = 2;

/// This limit stops new threads. Existing spare readers can still take jobs.
pub(crate) const READERS_BEHIND: usize = 4;

/// How long an ordinary read holds the queue before its reader is left behind.
pub(crate) const READ_TURN: Duration = READ_TIMEOUT;

#[derive(Debug)]
pub(crate) struct ClipService {
    stop: Arc<AtomicBool>,
    client: ClipboardClient,
    ended: Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl ClipService {
    pub fn start<F>(open: F) -> io::Result<(ClipService, ClipboardClient)>
    where
        F: FnOnce() -> Result<Box<dyn PlatformClipboard>, ClipError> + Send + 'static,
    {
        let (client, requests) = clipboard_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (ended_tx, ended) = crossbeam_channel::bounded::<()>(0);
        let stopping = Arc::clone(&stop);
        let thread = spawn_named("ned-clip".to_owned(), Role::Clipboard, move || {
            serve(open, &requests, &stopping);
            drop(ended_tx);
        })?;
        let service = ClipService {
            stop,
            client: client.clone(),
            ended,
            thread: Some(thread),
        };
        Ok((service, client))
    }

    /// Returns false if queued writes and handover outlast the shutdown deadline.
    pub fn stop(mut self) -> bool {
        self.finish()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the exit waits for ned-clip, bounded by STOP_WAIT plus KEEP_WAIT, before the windows go"
    )]
    fn finish(&mut self) -> bool {
        let Some(thread) = self.thread.take() else {
            return true;
        };
        self.stop.store(true, Ordering::SeqCst);
        // A read nobody waits for wakes the thread, which then sees the flag.
        drop(self.client.read(ClipSelection::Clipboard));
        // Only the acknowledgement covers the gaps between queued stores
        // and the final handover.
        let ended = matches!(
            self.ended.recv_timeout(STOP_WAIT + KEEP_WAIT),
            Err(RecvTimeoutError::Disconnected)
        );
        if ended {
            let _ = thread.join();
        } else {
            tracing::warn!(target: "ned_ui", "the clipboard did not end in time; leaving it behind");
        }
        ended
    }
}

impl Drop for ClipService {
    /// Panic unwinding can skip `stop`. The handover still runs.
    fn drop(&mut self) {
        self.finish();
    }
}

fn serve<F>(open: F, requests: &ClipRequests, stop: &AtomicBool)
where
    F: FnOnce() -> Result<Box<dyn PlatformClipboard>, ClipError>,
{
    // On Wayland the whole process shares one clipboard and one primary selection device.
    let platform: Option<Arc<dyn PlatformClipboard>> = open().ok().map(Arc::from);
    let mut readers = platform.clone().map(Readers::new);
    let mut held = Held::default();
    let take_write = |held: &mut Held, selection: ClipSelection, text: &Arc<str>, opts: WriteOpts| {
        let platform = platform.as_deref().ok_or(ClipError::Unavailable)?;
        let kept = write(platform, selection, text, opts)?;
        held.wrote(selection, text, opts, kept);
        Ok(())
    };
    while let Some(request) = requests.recv_blocking() {
        if stop.load(Ordering::SeqCst) {
            // Drain queued writes so the keeper gets the latest copy.
            let queued = iter::once(request).chain(iter::from_fn(|| requests.try_recv()));
            for request in queued {
                if let ClipRequest::Write {
                    selection,
                    text,
                    opts,
                    reply,
                } = request
                {
                    reply.send(take_write(&mut held, selection, &text, opts));
                }
            }
            break;
        }
        if request.is_abandoned() {
            // The deadline may have passed before the caller polled its timeout.
            match request {
                ClipRequest::Read { reply, .. } => Reply::Text(reply).fail(ClipError::Timeout),
                ClipRequest::ReadImage { reply, .. } => Reply::Image(reply).fail(ClipError::Timeout),
                ClipRequest::Write { .. } => {}
            }
            continue;
        }
        match request {
            ClipRequest::Read {
                selection,
                before_write,
                deadline,
                reply,
            } => {
                let job = Job {
                    selection,
                    deadline,
                    kept: held.kept[selection as usize].clone(),
                    reply: Reply::Text(reply),
                };
                job.submit(readers.as_mut(), before_write);
            }
            ClipRequest::ReadImage { deadline, reply } => {
                let job = Job {
                    selection: ClipSelection::Clipboard,
                    deadline,
                    kept: None,
                    reply: Reply::Image(reply),
                };
                job.submit(readers.as_mut(), false);
            }
            ClipRequest::Write {
                selection,
                text,
                opts,
                reply,
            } => reply.send(take_write(&mut held, selection, &text, opts)),
        }
    }
    // Drop ready readers first. On X11 arboard asks the clipboard manager to take over
    // when the last clipboard is dropped.
    if let Some(readers) = readers {
        readers.close();
    }
    if let Some(platform) = platform {
        hand_over(&*platform, &held);
        platform.release(held.wants(ClipSelection::Clipboard));
    }
}

/// A failed store leaves the previous selection and its policy intact.
fn write(
    platform: &dyn PlatformClipboard,
    selection: ClipSelection,
    text: &Arc<str>,
    opts: WriteOpts,
) -> Result<bool, ClipError> {
    if opts.persist == ClipPersist::Always && !opts.exclude_from_history {
        match platform.keep(vec![(selection, text.to_string())], Take::New) {
            Ok(()) => return Ok(true),
            Err(err) => {
                tracing::debug!(target: "ned_ui", %err, ?selection, "no clipboard keeper; ned serves the copy");
            }
        }
    }
    // Wayland data-control waits up to 250 ms for the compositor to keep copies in order.
    if let Err(err) = platform.store(selection, Arc::clone(text), opts) {
        tracing::debug!(target: "ned_ui", %err, ?selection, "clipboard write failed");
        return Err(err);
    }
    Ok(false)
}

#[derive(Debug, Default)]
struct Held {
    hand_over: [Option<Arc<str>>; 2],
    kept: [Option<Arc<str>>; 2],
}

impl Held {
    fn wrote(&mut self, selection: ClipSelection, text: &Arc<str>, opts: WriteOpts, kept: bool) {
        self.hand_over[selection as usize] =
            (!kept && opts.persist != ClipPersist::Never && !opts.exclude_from_history)
                .then(|| Arc::clone(text));
        self.kept[selection as usize] = kept.then(|| Arc::clone(text));
    }

    fn wants(&self, selection: ClipSelection) -> bool {
        self.hand_over[selection as usize].is_some()
    }

    /// Without keyboard focus smithay-clipboard can silently drop a write, leaving a masked copy.
    fn is_last_copy(&self, selection: ClipSelection, owned: &str) -> bool {
        self.hand_over[selection as usize].as_deref() == Some(owned)
    }
}

/// `Take::Held` rechecks the text in case another client copied during keeper startup.
fn hand_over(platform: &dyn PlatformClipboard, held: &Held) {
    let owned: Vec<(ClipSelection, String)> = [ClipSelection::Clipboard, ClipSelection::Primary]
        .into_iter()
        .filter(|selection| held.wants(*selection))
        .filter_map(|selection| platform.owned(selection).map(|text| (selection, text)))
        .filter(|(selection, text)| held.is_last_copy(*selection, text))
        .collect();
    if owned.is_empty() {
        return;
    }
    match platform.keep(owned, Take::Held) {
        Ok(()) => tracing::debug!(target: "ned_ui", "a keeper serves ned's copies"),
        Err(err) => {
            tracing::info!(target: "ned_ui", %err, "ned's copies leave the clipboard with it: no keeper took them")
        }
    }
}

struct Readers {
    platform: Arc<dyn PlatformClipboard>,
    ready: Vec<Reader>,
    behind: Vec<Reader>,
}

impl Readers {
    fn new(platform: Arc<dyn PlatformClipboard>) -> Readers {
        let mut readers = Readers {
            platform,
            ready: Vec::with_capacity(READERS_READY),
            behind: Vec::new(),
        };
        readers.refill();
        readers
    }

    fn read(&mut self, job: Job, turn: Instant) {
        self.take_back();
        self.refill();
        let Some(reader) = self.ready.pop() else {
            job.reply.fail(if self.behind.len() >= READERS_BEHIND {
                ClipError::Timeout
            } else {
                ClipError::Unavailable
            });
            return;
        };
        let selection = job.selection;
        match reader.ask(job, turn) {
            Turn::Answered => self.ready.push(reader),
            Turn::Waiting => {
                tracing::debug!(target: "ned_ui", ?selection, "a clipboard read outlasted its turn; its reader waits behind");
                self.behind.push(reader);
            }
            Turn::Gone => {}
        }
        self.refill();
    }

    fn take_back(&mut self) {
        let mut index = 0;
        while index < self.behind.len() {
            match self.behind[index].finished() {
                Some(true) => {
                    let reader = self.behind.swap_remove(index);
                    if self.ready.len() < READERS_READY {
                        self.ready.insert(0, reader);
                    }
                }
                Some(false) => index += 1,
                None => {
                    self.behind.swap_remove(index);
                }
            }
        }
    }

    /// Readers still blocked on owners release their clipboards when the owners answer.
    #[expect(
        clippy::disallowed_methods,
        reason = "ned-clip waits for its idle readers at exit; they end once their jobs close"
    )]
    fn close(self) {
        for Reader { jobs, thread, .. } in self.ready {
            drop(jobs);
            let _ = thread.join();
        }
    }

    fn refill(&mut self) {
        while self.ready.len() < READERS_READY && self.behind.len() < READERS_BEHIND {
            match Reader::start(&self.platform) {
                Ok(reader) => self.ready.insert(0, reader),
                Err(err) => {
                    tracing::warn!(target: "ned_ui", %err, "no clipboard reader");
                    return;
                }
            }
        }
    }
}

enum Turn {
    Answered,
    Waiting,
    Gone,
}

struct Job {
    selection: ClipSelection,
    deadline: Instant,
    kept: Option<Arc<str>>,
    reply: Reply,
}

enum Reply {
    Text(ClipReply),
    Image(ClipReply<Vec<u8>>),
}

impl Reply {
    fn fail(self, err: ClipError) {
        match self {
            Self::Text(tx) => {
                let _ = tx.send(Err(err));
            }
            Self::Image(tx) => {
                let _ = tx.send(Err(err));
            }
        }
    }
}

impl Job {
    fn submit(self, readers: Option<&mut Readers>, before_write: bool) {
        let Some(readers) = readers else {
            return self.reply.fail(ClipError::Unavailable);
        };
        let turn = if before_write {
            self.deadline
        } else {
            self.deadline.min(Instant::now() + READ_TURN)
        };
        readers.read(self, turn);
    }
}

struct Reader {
    jobs: Sender<Job>,
    done: Receiver<()>,
    thread: JoinHandle<()>,
}

impl Reader {
    fn start(platform: &Arc<dyn PlatformClipboard>) -> io::Result<Reader> {
        let (jobs, job_rx) = crossbeam_channel::bounded::<Job>(1);
        // A reader finishing after its turn must never block on the acknowledgement.
        let (done_tx, done) = crossbeam_channel::bounded(1);
        let platform = Arc::clone(platform);
        let thread = spawn_named("ned-clip-read".to_owned(), Role::Clipboard, move || {
            read_all(&*platform, &job_rx, &done_tx);
        })?;
        Ok(Reader { jobs, done, thread })
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "ned-clip waits for a reader until its turn ends"
    )]
    fn ask(&self, job: Job, turn: Instant) -> Turn {
        if let Err(crossbeam_channel::SendError(job)) = self.jobs.send(job) {
            job.reply.fail(ClipError::Unavailable);
            return Turn::Gone;
        }
        match self.done.recv_deadline(turn) {
            Ok(()) => Turn::Answered,
            Err(RecvTimeoutError::Timeout) => Turn::Waiting,
            Err(RecvTimeoutError::Disconnected) => Turn::Gone,
        }
    }

    /// `None` means the reader thread ended.
    fn finished(&self) -> Option<bool> {
        match self.done.try_recv() {
            Ok(()) => Some(true),
            Err(TryRecvError::Empty) => Some(false),
            Err(TryRecvError::Disconnected) => None,
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs on ned-clip-read, which waits for jobs; never on the UI thread"
)]
fn read_all(platform: &dyn PlatformClipboard, jobs: &Receiver<Job>, done: &Sender<()>) {
    for job in jobs.iter() {
        match job.reply {
            Reply::Text(reply) => {
                let result = platform.load(job.selection, job.deadline, job.kept.as_deref());
                answer(reply, job.deadline, result);
            }
            Reply::Image(reply) => answer(reply, job.deadline, platform.load_image(job.deadline)),
        }
        if done.send(()).is_err() {
            return;
        }
    }
}

// After the deadline a write may already have replaced the selection.
fn answer<T>(reply: ClipReply<T>, deadline: Instant, result: Result<T, ClipError>) {
    let _ = reply.send(if Instant::now() >= deadline {
        Err(ClipError::Timeout)
    } else {
        result
    });
}

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "the tests wait for ned-clip's answers")]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;

    use super::*;

    type Kept = (Take, Vec<(ClipSelection, String)>);

    #[derive(Default)]
    struct Selections {
        slots: Mutex<[Option<String>; 2]>,
        /// The stopped owner: dropping the sender resumes it.
        stopped: Mutex<Option<Receiver<()>>>,
        delay: Duration,
        reads: AtomicU32,
        taken: Mutex<[bool; 2]>,
        kept: Mutex<Vec<Kept>>,
        store_delay: Duration,
        storing: Option<Sender<()>>,
        fail_store: AtomicBool,
        /// Stores succeed but change nothing (smithay-clipboard without the keyboard focus).
        drop_store: AtomicBool,
        /// Whether the last release let the X11 clipboard manager take the clipboard.
        released: Mutex<Option<bool>>,
    }

    impl Selections {
        fn stop_owner(&self) -> Sender<()> {
            let (resume, stopped) = crossbeam_channel::bounded(0);
            *self.stopped.lock().unwrap() = Some(stopped);
            resume
        }

        fn wait_for(&self, selection: ClipSelection, text: &str) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.slots.lock().unwrap()[selection as usize].as_deref() != Some(text) {
                assert!(Instant::now() < deadline, "{selection:?} never held {text:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn kept(&self) -> Vec<Kept> {
            self.kept.lock().unwrap().clone()
        }

        fn released(&self) -> Option<bool> {
            *self.released.lock().unwrap()
        }
    }

    struct Fake(Arc<Selections>);

    impl PlatformClipboard for Fake {
        fn load(&self, selection: ClipSelection, _: Instant, _: Option<&str>) -> Result<String, ClipError> {
            self.0.reads.fetch_add(1, Ordering::SeqCst);
            let stopped = self.0.stopped.lock().unwrap().clone();
            if let Some(stopped) = stopped {
                let _ = stopped.recv();
            }
            std::thread::sleep(self.0.delay);
            self.0.slots.lock().unwrap()[selection as usize]
                .clone()
                .ok_or(ClipError::Empty)
        }

        fn store(&self, selection: ClipSelection, text: Arc<str>, _opts: WriteOpts) -> Result<(), ClipError> {
            if let Some(entered) = &self.0.storing {
                let _ = entered.send(());
            }
            if self.0.fail_store.load(Ordering::SeqCst) {
                return Err(ClipError::Unavailable);
            }
            if self.0.drop_store.load(Ordering::SeqCst) {
                return Ok(());
            }
            std::thread::sleep(self.0.store_delay);
            self.0.slots.lock().unwrap()[selection as usize] = Some(text.to_string());
            self.0.taken.lock().unwrap()[selection as usize] = false;
            // ned owns the selection now: reads no longer go to the stopped owner.
            *self.0.stopped.lock().unwrap() = None;
            Ok(())
        }

        fn owned(&self, selection: ClipSelection) -> Option<String> {
            if self.0.taken.lock().unwrap()[selection as usize] {
                return None;
            }
            self.0.slots.lock().unwrap()[selection as usize].clone()
        }

        fn keep(&self, copies: Vec<(ClipSelection, String)>, take: Take) -> Result<(), ClipError> {
            for (selection, text) in &copies {
                self.0.slots.lock().unwrap()[*selection as usize] = Some(text.clone());
                self.0.taken.lock().unwrap()[*selection as usize] = true;
            }
            self.0.kept.lock().unwrap().push((take, copies));
            Ok(())
        }

        fn release(&self, hand_over: bool) {
            *self.0.released.lock().unwrap() = Some(hand_over);
        }
    }

    fn start(selections: &Arc<Selections>) -> (ClipService, ClipboardClient) {
        let shared = Arc::clone(selections);
        ClipService::start(move || Ok(Box::new(Fake(shared)))).unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn a_stopped_owner_wedges_neither_writes_nor_later_reads() {
        let selections = Arc::new(Selections::default());
        selections.slots.lock().unwrap()[0] = Some("theirs".into());
        let (service, client) = start(&selections);
        let rt = runtime();
        let resume = selections.stop_owner();
        assert_eq!(
            rt.block_on(client.read(ClipSelection::Clipboard)),
            Err(ClipError::Timeout),
            "the owner does not answer"
        );
        client.write(ClipSelection::Clipboard, "ours".into(), WriteOpts::default());
        selections.wait_for(ClipSelection::Clipboard, "ours");
        assert_eq!(
            rt.block_on(client.read(ClipSelection::Clipboard)),
            Ok("ours".into()),
            "a spare reader takes the read"
        );
        drop(resume);
        for _ in 0..READERS_READY + 1 {
            assert_eq!(
                rt.block_on(client.read(ClipSelection::Clipboard)),
                Ok("ours".into())
            );
        }
        assert!(service.stop());
    }

    #[test]
    fn at_most_a_few_readers_wait_for_owners_that_never_answer() {
        let selections = Arc::new(Selections::default());
        let (service, client) = start(&selections);
        let rt = runtime();
        let resume = selections.stop_owner();
        for _ in 0..READERS_BEHIND + READERS_READY + 2 {
            assert_eq!(
                rt.block_on(client.read(ClipSelection::Primary)),
                Err(ClipError::Timeout)
            );
        }
        let stuck = selections.reads.load(Ordering::SeqCst);
        assert!(
            usize::try_from(stuck).unwrap() <= READERS_BEHIND + READERS_READY,
            "{stuck} readers wait"
        );
        let started = Instant::now();
        assert_eq!(
            rt.block_on(client.read(ClipSelection::Primary)),
            Err(ClipError::Timeout)
        );
        assert!(
            started.elapsed() < READ_TIMEOUT,
            "no reader to wait for: it fails at once"
        );
        assert_eq!(selections.reads.load(Ordering::SeqCst), stuck);
        selections.slots.lock().unwrap()[1] = Some("back".into());
        drop(resume);
        let deadline = Instant::now() + Duration::from_secs(2);
        let read = loop {
            let read = rt.block_on(client.read(ClipSelection::Primary));
            if read.is_ok() || Instant::now() >= deadline {
                break read;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            read,
            Ok("back".into()),
            "the readers came back when the owner answered"
        );
        assert!(service.stop());
    }

    #[test]
    fn undo_reads_the_previous_selection_even_when_the_owner_outlasts_a_read_turn() {
        let selections = Arc::new(Selections {
            delay: READ_TURN * 3,
            ..Selections::default()
        });
        selections.slots.lock().unwrap()[0] = Some("before".into());
        let (service, client) = start(&selections);
        let previous = client.read_before_write(
            ClipSelection::Clipboard,
            Instant::now() + Duration::from_millis(400),
        );
        client.write(ClipSelection::Clipboard, "agent".into(), WriteOpts::default());
        assert_eq!(runtime().block_on(previous).as_deref(), Ok("before"));
        selections.wait_for(ClipSelection::Clipboard, "agent");
        assert!(service.stop());
    }

    #[test]
    fn a_stopped_owner_holds_the_replacement_only_until_the_undo_deadline() {
        let selections = Arc::new(Selections::default());
        let resume = selections.stop_owner();
        let (service, client) = start(&selections);
        let deadline = Instant::now() + READ_TURN * 3;
        let previous = client.read_before_write(ClipSelection::Clipboard, deadline);
        client.write(ClipSelection::Clipboard, "agent".into(), WriteOpts::default());
        selections.wait_for(ClipSelection::Clipboard, "agent");
        assert!(Instant::now() >= deadline);
        drop(resume);
        assert_eq!(runtime().block_on(previous), Err(ClipError::Timeout));
        assert!(service.stop());
    }

    fn persisting(persist: ClipPersist) -> WriteOpts {
        WriteOpts {
            persist,
            ..WriteOpts::default()
        }
    }

    #[test]
    fn a_selection_another_client_took_stays_theirs() {
        let selections = Arc::new(Selections::default());
        let (service, client) = start(&selections);
        client.write(ClipSelection::Clipboard, "mine".into(), WriteOpts::default());
        selections.wait_for(ClipSelection::Clipboard, "mine");
        selections.taken.lock().unwrap()[0] = true;
        assert!(service.stop());
        assert!(selections.kept().is_empty(), "no keeper starts");
    }

    #[test]
    fn never_and_masked_copies_go_with_ned() {
        let selections = Arc::new(Selections::default());
        let (service, client) = start(&selections);
        client.write(
            ClipSelection::Clipboard,
            "let go".into(),
            persisting(ClipPersist::Never),
        );
        let masked = WriteOpts {
            exclude_from_history: true,
            persist: ClipPersist::Always,
        };
        client.write(ClipSelection::Primary, "secret".into(), masked);
        assert!(service.stop());
        selections.wait_for(ClipSelection::Primary, "secret");
        assert!(selections.kept().is_empty(), "no keeper starts");
        assert_eq!(
            selections.released(),
            Some(false),
            "nor does the X11 clipboard manager get the clipboard"
        );
    }

    fn read_after_copy(client: &ClipboardClient) -> Result<String, ClipError> {
        let deadline = Instant::now() + Duration::from_secs(60);
        runtime().block_on(client.read_within(ClipSelection::Clipboard, deadline))
    }

    #[test]
    fn the_writer_reports_a_failed_store_before_the_next_read() {
        let selections = Arc::new(Selections::default());
        selections.slots.lock().unwrap()[0] = Some("old".into());
        selections.fail_store.store(true, Ordering::SeqCst);
        let (service, client) = start(&selections);
        let (sent, received) = crossbeam_channel::bounded(1);
        client.write_with_reply(
            ClipSelection::Clipboard,
            "new".into(),
            WriteOpts::default(),
            42,
            move |generation, result| sent.send((generation, result)).unwrap(),
        );
        assert_eq!(read_after_copy(&client).as_deref(), Ok("old"));
        assert_eq!(received.try_recv().unwrap(), (42, Err(ClipError::Unavailable)));
        assert!(service.stop());
    }

    #[test]
    fn failed_replacement_does_not_expose_a_masked_copy() {
        // A platform can report the error or silently drop the write.
        for fails in [true, false] {
            let selections = Arc::new(Selections::default());
            let (service, client) = start(&selections);
            client.write(
                ClipSelection::Clipboard,
                "private".into(),
                WriteOpts {
                    exclude_from_history: true,
                    ..Default::default()
                },
            );
            selections.wait_for(ClipSelection::Clipboard, "private");
            selections.fail_store.store(fails, Ordering::SeqCst);
            selections.drop_store.store(!fails, Ordering::SeqCst);
            client.write(
                ClipSelection::Clipboard,
                "replacement".into(),
                WriteOpts::default(),
            );
            assert!(service.stop());
            assert!(selections.kept().is_empty());
            if fails {
                assert_eq!(selections.released(), Some(false));
            }
        }
    }

    #[test]
    fn the_stop_waits_for_a_write_under_way_and_hands_its_copy_over() {
        let (storing, entered) = crossbeam_channel::bounded(1);
        let selections = Arc::new(Selections {
            storing: Some(storing),
            store_delay: STOP_WAIT * 2,
            ..Selections::default()
        });
        let (service, client) = start(&selections);
        client.write(ClipSelection::Clipboard, "last kill".into(), WriteOpts::default());
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            service.stop(),
            "ned-clip ended once the write and the hand-over were done"
        );
        assert_eq!(
            selections.kept(),
            [(
                Take::Held,
                vec![(ClipSelection::Clipboard, "last kill".to_owned())]
            )],
            "the copy the slow write made outlives ned"
        );
    }
}
