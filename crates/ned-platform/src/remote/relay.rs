// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Reuse a shell across runs because starting `wsl.exe` can take longer than the command.
//! Once a request is sent, a lost reply is a failure. Retrying could run the command twice.
//! Only startup and the input handshake have deadlines. A long command may be silent.

use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::fs::Bytes;
use crate::fs::ssh::Output;
use crate::proc::ProcessExit;

/// Allow for cancelled callers whose commands still occupy relays on the host.
pub const MOST: usize = 2 * crate::fs::ssh::SESSIONS;

const ERR_LIMIT: usize = 64 << 10;

pub const STREAM_ERR_KEEP: usize = 1 << 20;

const READY: &str = "ned-relay-ready";

/// A stopped distribution has to boot first.
pub const START_LIMIT: Duration = Duration::from_secs(30);

const NOTICE_LINES: usize = 32;

const NOTICE_BYTES: usize = 64 << 10;

pub const GO_LIMIT: Duration = Duration::from_secs(10);

pub const RETRY: Duration = Duration::from_secs(30);

/// Even one idle relay keeps the WSL distribution running.
pub const IDLE: Duration = Duration::from_secs(60);

pub const SPARE: Duration = Duration::from_secs(10);

/// Requests start with `LINE_BYTES INPUT_BYTES`. Append `s` to stream or `m` to merge stderr too.
/// Batch replies give `STATUS OUT_BYTES ERR_BYTES`, then stdout and stderr in that order.
/// Streams send `o BYTES` chunks, then `x STATUS ERR_BYTES` and any separate stderr.
/// Background jobs in noninteractive shells ignore INT and QUIT.
/// Keep the command in the foreground and put only the FIFO reader in the background.
pub const LOOP: &str = concat!(
    "t=$(mktemp -d) || exit 1; trap 'rm -rf -- \"$t\"' EXIT; trap 'exit 1' HUP INT TERM; ",
    "j=n; if command -v setsid >/dev/null 2>&1; then mkfifo \"$t/p\" && j=1 || j=t; fi; ",
    "printf 'ned-relay-ready\\n'; ",
    "while read -r n m k; do ",
    "head -c \"$n\" > \"$t/l\" || exit 1; ",
    "if [ \"$m\" -gt 0 ]; then printf 'go\\n'; head -c \"$m\" > \"$t/i\" || exit 1; i=$t/i; else i=/dev/null; fi; ",
    "if [ -z \"$k\" ]; then ",
    "sh \"$t/l\" < \"$i\" > \"$t/o\" 2> \"$t/e\"; s=$?; ",
    "o=$(wc -c < \"$t/o\") && e=$(wc -c < \"$t/e\") || exit 1; ",
    "printf '%s %s %s\\n' \"$s\" \"$o\" \"$e\" && cat \"$t/o\" \"$t/e\" || exit 1; ",
    "elif [ \"$j\" != 1 ]; then printf '%s\\n' \"$j\" || exit 1; ",
    "else : > \"$t/e\"; ",
    "{ while dd bs=65536 count=1 of=\"$t/c\" 2>/dev/null || exit 1; ",
    "c=$(wc -c < \"$t/c\") || exit 1; [ \"$c\" -gt 0 ]; do ",
    "printf 'o %s\\n' \"$c\" && cat \"$t/c\" || exit 1; done; } < \"$t/p\" & r=$!; ",
    "if [ \"$k\" = m ]; then setsid sh \"$t/l\" < \"$i\" > \"$t/p\" 2>&1; ",
    "else setsid sh \"$t/l\" < \"$i\" > \"$t/p\" 2> \"$t/e\"; fi; s=$?; ",
    "wait \"$r\" || exit 1; ",
    "e=$(wc -c < \"$t/e\") || exit 1; ",
    "printf 'x %s %s\\n' \"$s\" \"$e\" && cat \"$t/e\" || exit 1; ",
    "fi; done"
);

#[derive(Clone, Debug)]
pub struct Start {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

struct Relay {
    child: Arc<Mutex<Child>>,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    idle_since: Instant,
}

impl Relay {
    fn start(start: &Start) -> io::Result<Relay> {
        let mut cmd = Command::new(&start.program);
        cmd.args(&start.args)
            .env_clear()
            .envs(start.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.current_dir(crate::dirs::system_drive_root()?)
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        }
        let mut child = ned_base::spawn_lock::spawn(&mut cmd)?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("the relay started without its pipes"));
        };
        let mut relay = Relay {
            child: Arc::new(Mutex::new(child)),
            input,
            output: BufReader::new(output),
            idle_since: Instant::now(),
        };
        let output = &mut relay.output;
        within(&relay.child, START_LIMIT, || await_ready(output))?;
        Ok(relay)
    }

    /// `wsl --shutdown` can end a relay while it sits idle in the pool.
    fn alive(&self) -> bool {
        matches!(self.child.lock().try_wait(), Ok(None))
    }

    /// Wait for `go` before sending input. BusyBox `head -c` can buffer past the end of the line.
    /// Callers treat a send error as permission to run the command elsewhere.
    fn send(&mut self, line: &str, input: &[u8], kind: Kind) -> io::Result<()> {
        let mut request = match kind {
            Kind::Batch => format!("{} {}\n", line.len(), input.len()),
            Kind::Stream { merged } => {
                format!(
                    "{} {} {}\n",
                    line.len(),
                    input.len(),
                    if merged { 'm' } else { 's' }
                )
            }
        }
        .into_bytes();
        request.extend_from_slice(line.as_bytes());
        self.input.write_all(&request)?;
        self.input.flush()?;
        if input.is_empty() {
            return Ok(());
        }
        let output = &mut self.output;
        let said = within(&self.child, GO_LIMIT, || {
            let mut said = String::new();
            output.read_line(&mut said)?;
            Ok(said)
        })?;
        if said.trim_end() != "go" {
            let _ = self.child.lock().kill();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the relay asked {:?} for the input", said.trim_end()),
            ));
        }
        self.input.write_all(input)?;
        self.input.flush()
    }

    fn answer(&mut self, limit: usize) -> io::Result<Output> {
        let mut header = String::new();
        if self.output.read_line(&mut header)? == 0 {
            return Err(lost());
        }
        let mut fields = header.split_ascii_whitespace().map(str::parse::<u64>);
        let (Some(Ok(status)), Some(Ok(out)), Some(Ok(err))) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the relay answered {:?}", header.trim_end()),
            ));
        };
        let stdout = self.take(out, limit)?;
        let stderr = self.take(err, ERR_LIMIT)?;
        Ok(Output {
            status: ProcessExit::Code(i32::try_from(status).unwrap_or(i32::MAX)),
            stdout: Bytes::from(stdout),
            stderr: Bytes::from(stderr),
        })
    }

    /// Drain the whole field even when retaining only a prefix.
    fn take(&mut self, len: u64, keep: usize) -> io::Result<Vec<u8>> {
        let kept = usize::try_from(len).unwrap_or(usize::MAX).min(keep);
        let mut bytes = vec![0; kept];
        self.output.read_exact(&mut bytes).map_err(|_| lost())?;
        let rest = len - kept as u64;
        if rest > 0 && io::copy(&mut (&mut self.output).take(rest), &mut io::sink())? < rest {
            return Err(lost());
        }
        Ok(bytes)
    }
}

impl Relay {
    /// Only an explicit refusal before any output permits fallback.
    fn streamed(&mut self, out: &mut dyn Pieces) -> io::Result<StreamReply> {
        let mut started = false;
        loop {
            let mut header = String::new();
            if self.output.read_line(&mut header)? == 0 {
                return Err(lost());
            }
            let mut fields = header.split_ascii_whitespace();
            let kind = fields.next();
            if !started && header.trim_end() == "t" {
                return Ok(StreamReply::FifoFailed);
            }
            if !started && header.trim_end() == "n" {
                return Ok(StreamReply::MissingSetsid);
            }
            if !started {
                started = true;
                let pid = self.child.lock().id();
                out.piece(Piece::Started(pid));
            }
            let mut numbers = fields.map(str::parse::<u64>);
            match (kind, numbers.next(), numbers.next()) {
                (Some("o"), Some(Ok(len)), None) => {
                    let bytes = self.take(len, usize::MAX)?;
                    out.piece(Piece::Out(Bytes::from(bytes)));
                }
                (Some("x"), Some(Ok(status)), Some(Ok(err))) => {
                    let bytes = self.take(err, STREAM_ERR_KEEP)?;
                    if !bytes.is_empty() {
                        out.piece(Piece::Err(Bytes::from(bytes)));
                    }
                    return Ok(StreamReply::Exit(i32::try_from(status).unwrap_or(i32::MAX)));
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the relay answered {:?}", header.trim_end()),
                    ));
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Batch,
    Stream { merged: bool },
}

enum StreamReply {
    Exit(i32),
    MissingSetsid,
    FifoFailed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Piece {
    /// The local relay PID, before any output.
    Started(u32),
    Out(Bytes),
    /// Separate stderr arrives at exit, truncated to `STREAM_ERR_KEEP` bytes.
    Err(Bytes),
}

/// Called on the relay reader thread. A slow consumer stalls the host job.
pub trait Pieces: Send + 'static {
    fn piece(&mut self, piece: Piece);
}

pub enum Streamed<P> {
    Ran(P, io::Result<i32>),
    Refused(P),
    Gone,
}

/// Watch the relay before sending. An abort that fired earlier must prevent the run.
#[derive(Clone, Debug, Default)]
pub struct Abort(Arc<Mutex<Aborting>>);

#[derive(Debug, Default)]
struct Aborting {
    fired: bool,
    child: Option<Arc<Mutex<Child>>>,
}

impl Abort {
    pub fn fire(&self) {
        let mut state = self.0.lock();
        state.fired = true;
        if let Some(child) = &state.child {
            let _ = child.lock().kill();
        }
    }

    fn watch(&self, child: &Arc<Mutex<Child>>) -> bool {
        let mut state = self.0.lock();
        state.child = Some(Arc::clone(child));
        !state.fired
    }

    fn unwatch(&self) {
        self.0.lock().child = None;
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let mut child = self.child.lock();
        let _ = child.kill();
        #[cfg(unix)]
        let _ = child.wait();
    }
}

/// Splitting a UTF-16 notice from `wsl.exe` at the newline byte can leave a leading NUL
/// on the next line.
fn await_ready(output: &mut BufReader<ChildStdout>) -> io::Result<()> {
    let mut seen = 0;
    for _ in 0..NOTICE_LINES {
        let mut line = Vec::new();
        let room = (NOTICE_BYTES - seen) as u64 + 1;
        let read = (&mut *output).take(room).read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the relay ended before it was ready",
            ));
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim_matches(|c: char| c == '\0' || c.is_whitespace()) == READY {
            return Ok(());
        }
        seen += read;
        if seen > NOTICE_BYTES {
            break;
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "the relay printed notices but never said it was ready",
    ))
}

/// Killing the relay closes the pipe to unblock the read.
fn within<T>(
    child: &Arc<Mutex<Child>>,
    limit: Duration,
    read: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let watched = Arc::clone(child);
    let watchdog = ned_base::thread::builder()
        .name("ned relay watchdog".into())
        .spawn(move || {
            let late = finished.recv_timeout(limit) == Err(std::sync::mpsc::RecvTimeoutError::Timeout);
            if late {
                let _ = watched.lock().kill();
            }
            late
        })?;
    let read = read();
    let _ = done.send(());
    if watchdog.join().unwrap_or(false) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("the relay did not answer within {} s", limit.as_secs()),
        ));
    }
    read
}

fn lost() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the connection ended during the run",
    )
}

#[derive(Default)]
pub struct Relays {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    idle: Vec<Relay>,
    live: usize,
    refused_until: Option<Instant>,
    /// Retire a busy relay after its run if the pool was cleared.
    generation: u64,
    reaping: bool,
    /// Missing `setsid` disables streaming for the connection. A FIFO failure affects one relay.
    no_streams: bool,
}

impl std::fmt::Debug for Relays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock();
        f.debug_struct("Relays")
            .field("idle", &state.idle.len())
            .field("live", &state.live)
            .field("refused_until", &state.refused_until)
            .finish()
    }
}

/// A reserved slot belongs to the blocking task, even if it never starts or unwinds.
struct Slot {
    pool: Arc<Relays>,
    generation: u64,
    taken: Option<Relay>,
    abort: Option<Abort>,
    returned: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort.unwatch()
        }
        if !self.returned {
            self.pool.state.lock().live -= 1
        }
    }
}

impl Slot {
    fn open(&mut self, start: &Start) -> Option<Relay> {
        self.taken
            .take()
            .or_else(|| Relay::start(start).inspect_err(|err| self.pool.refuse(err)).ok())
    }

    fn send(&self, relay: &mut Relay, line: &str, input: &[u8], kind: Kind) -> bool {
        if let Err(err) = relay.send(line, input, kind) {
            if matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::InvalidData) {
                self.pool.refuse(&err);
            }
            return false;
        }
        true
    }

    fn put_back(mut self, mut relay: Relay, rt: &tokio::runtime::Handle) {
        if let Some(abort) = self.abort.take() {
            abort.unwatch()
        }
        relay.idle_since = Instant::now();
        self.returned = true;
        self.pool.put_back(relay, self.generation, rt);
    }
}

impl Relays {
    /// An inner `None` reserves a new slot. An outer `None` means the pool is full or backing off.
    fn take(&self, may_start: bool) -> Option<(Option<Relay>, u64)> {
        // Drop retired children only after releasing the pool lock. A failed status query may
        // leave a process to wait for.
        let mut retired = Vec::new();
        let mut state = self.state.lock();
        if state.refused_until.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        while let Some(relay) = state.idle.pop() {
            if relay.alive() {
                return Some((Some(relay), state.generation));
            }
            state.live -= 1;
            retired.push(relay);
        }
        if !may_start || state.live >= MOST {
            return None;
        }
        state.live += 1;
        Some((None, state.generation))
    }

    fn reserve(self: &Arc<Self>, may_start: bool) -> Option<Slot> {
        let (taken, generation) = self.take(may_start)?;
        Some(Slot {
            pool: Arc::clone(self),
            generation,
            taken,
            abort: None,
            returned: false,
        })
    }

    /// Without a start command a poll can only borrow a living relay.
    /// Only a caller with a start command may fall back on `None`.
    pub async fn run(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        start: Option<Start>,
        line: String,
        input: Option<Bytes>,
        limit: usize,
    ) -> Option<io::Result<Output>> {
        let mut slot = self.reserve(start.is_some())?;
        let reaper = rt.clone();
        let ran = rt.spawn_blocking(move || {
            let input = input.as_deref().unwrap_or_default();
            let mut relay = match start {
                Some(start) => slot.open(&start)?,
                None => slot.taken.take()?,
            };
            if !slot.send(&mut relay, &line, input, Kind::Batch) {
                return None;
            }
            let answer = relay.answer(limit);
            if answer.is_ok() {
                slot.put_back(relay, &reaper)
            }
            Some(answer)
        });
        ran.await.unwrap_or_else(|err| Some(Err(io::Error::other(err))))
    }

    /// Signal the job's group through another run. `abort` kills the relay itself.
    #[expect(
        clippy::too_many_arguments,
        reason = "one run's request, its relays and its output"
    )]
    pub async fn stream<P: Pieces>(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        start: Start,
        line: String,
        input: Option<Bytes>,
        merged: bool,
        abort: Abort,
        mut out: P,
    ) -> Streamed<P> {
        let interrupted = |out| {
            Streamed::Ran(
                out,
                Err(io::Error::new(io::ErrorKind::Interrupted, "the run was ended")),
            )
        };
        if abort.0.lock().fired {
            return interrupted(out);
        }
        if self.state.lock().no_streams {
            return Streamed::Refused(out);
        }
        let Some(mut slot) = self.reserve(true) else {
            return Streamed::Refused(out);
        };
        let reaper = rt.clone();
        let ran = rt.spawn_blocking(move || {
            let refused = |out| {
                if abort.0.lock().fired {
                    interrupted(out)
                } else {
                    Streamed::Refused(out)
                }
            };
            let Some(mut relay) = slot.open(&start) else {
                return refused(out);
            };
            slot.abort = Some(abort.clone());
            if !abort.watch(&relay.child) {
                return interrupted(out);
            }
            if !slot.send(
                &mut relay,
                &line,
                input.as_deref().unwrap_or_default(),
                Kind::Stream { merged },
            ) {
                return refused(out);
            }
            match relay.streamed(&mut out) {
                Ok(StreamReply::Exit(status)) => {
                    slot.put_back(relay, &reaper);
                    Streamed::Ran(out, Ok(status))
                }
                Ok(StreamReply::MissingSetsid) => {
                    let mut state = slot.pool.state.lock();
                    if state.generation == slot.generation {
                        state.no_streams = true;
                    }
                    drop(state);
                    slot.put_back(relay, &reaper);
                    refused(out)
                }
                Ok(StreamReply::FifoFailed) => refused(out),
                Err(err) => Streamed::Ran(out, Err(err)),
            }
        });
        match ran.await {
            Ok(streamed) => streamed,
            Err(err) => match err.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(_) => Streamed::Gone,
            },
        }
    }

    fn refuse(&self, err: &io::Error) {
        let mut state = self.state.lock();
        let first = state.refused_until.is_none();
        state.refused_until = Some(Instant::now() + RETRY);
        drop(state);
        if first {
            tracing::info!(target: "ned_platform", %err, "a relay failed: a program's run each for {} s", RETRY.as_secs());
        } else {
            tracing::debug!(target: "ned_platform", %err, "a relay failed again");
        }
    }

    fn put_back(self: &Arc<Self>, relay: Relay, generation: u64, rt: &tokio::runtime::Handle) {
        let mut state = self.state.lock();
        if generation != state.generation {
            state.live -= 1;
            drop(state);
            drop(relay);
            return;
        }
        state.idle.push(relay);
        if std::mem::replace(&mut state.reaping, true) {
            return;
        }
        let relays = Arc::downgrade(self);
        rt.spawn(async move {
            let mut wait = SPARE;
            loop {
                tokio::time::sleep(wait).await;
                let Some(relays) = relays.upgrade() else {
                    return;
                };
                let mut state = relays.state.lock();
                let (expired, left) = reap(&mut state);
                state.reaping = left.is_some();
                drop(state);
                drop(expired);
                let Some(left) = left else { return };
                // The base wait is capped at SPARE because another relay can become the newest meanwhile.
                wait = left.min(SPARE) + Duration::from_millis(10);
            }
        });
    }

    pub fn clear(&self) {
        let mut state = self.state.lock();
        let idle = std::mem::take(&mut state.idle);
        state.live -= idle.len();
        state.refused_until = None;
        state.no_streams = false;
        state.generation += 1;
        drop(state);
        drop(idle);
    }

    pub fn live(&self) -> usize {
        self.state.lock().live
    }

    #[cfg(all(test, unix))]
    pub(crate) fn end_idle(&self) {
        for relay in &self.state.lock().idle {
            let mut child = relay.child.lock();
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn refused(&self) -> bool {
        self.state
            .lock()
            .refused_until
            .is_some_and(|until| Instant::now() < until)
    }
}

fn reap(state: &mut State) -> (Vec<Relay>, Option<Duration>) {
    let newest = state.idle.iter().map(|relay| relay.idle_since).max();
    let limit = |relay: &Relay| {
        if Some(relay.idle_since) == newest {
            IDLE
        } else {
            SPARE
        }
    };
    let expired: Vec<_> = state
        .idle
        .extract_if(.., |relay| relay.idle_since.elapsed() >= limit(relay))
        .collect();
    state.live -= expired.len();
    let left = state
        .idle
        .iter()
        .map(|relay| limit(relay).saturating_sub(relay.idle_since.elapsed()))
        .min();
    (expired, left)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Sink;

    impl Pieces for Sink {
        fn piece(&mut self, _: Piece) {}
    }

    fn shell(script: String) -> Start {
        Start {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: std::env::vars_os().collect(),
        }
    }

    fn start(reply: &str) -> Start {
        shell(format!(
            "printf 'ned-relay-ready\\n'; read -r n m k; head -c \"$n\" >/dev/null; printf '{reply}\\n'"
        ))
    }

    #[test]
    fn a_failed_stdout_reader_cannot_confirm_a_successful_exit() {
        for tool in ["dd", "wc"] {
            // Return plausible bytes before reporting failure. No real session is needed.
            let script =
                format!("setsid() {{ \"$@\"; }}; {tool}() {{ command {tool} \"$@\"; return 1; }}; {LOOP}");
            let mut relay = Relay::start(&shell(script)).unwrap();
            relay
                .send("printf data", &[], Kind::Stream { merged: false })
                .unwrap();
            assert!(relay.streamed(&mut Sink).is_err(), "ignored failure of {tool}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn dropping_a_running_relay_reaps_its_child() {
        let mut relay = Relay::start(&start("x 0 0")).unwrap();
        let pid = relay.child.lock().id();
        let inspector = crate::proc::inspector();
        let token = inspector.start_token(pid).unwrap();
        relay.idle_since -= IDLE;
        let mut state = State {
            idle: vec![relay],
            live: 1,
            ..State::default()
        };
        let (expired, next) = reap(&mut state);
        assert_eq!((state.live, next), (0, None));
        assert_eq!(inspector.start_token(pid), Some(token), "shutdown is deferred");
        drop(expired);
        assert_ne!(inspector.start_token(pid), Some(token));
    }

    #[tokio::test]
    async fn a_failed_relay_task_cannot_authorize_a_second_run() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let handle = rt.handle().clone();
        rt.shutdown_background();
        let pool = Arc::new(Relays::default());
        let result = pool
            .run(&handle, Some(start("x 0 0")), ":".into(), None, 32)
            .await;
        assert!(matches!(result, Some(Err(_))));
        assert_eq!(pool.live(), 0);
    }

    #[tokio::test]
    async fn cancelled_runs_never_take_a_relay_or_offer_fallback() {
        let pool = Arc::new(Relays::default());
        let abort = Abort::default();
        abort.fire();
        pool.state.lock().no_streams = true;
        let ran = pool
            .stream(
                &tokio::runtime::Handle::current(),
                start("x 0 0"),
                ":".into(),
                None,
                false,
                abort,
                Sink,
            )
            .await;
        assert!(matches!(ran, Streamed::Ran(_, Err(err)) if err.kind() == io::ErrorKind::Interrupted));
        assert_eq!(pool.live(), 0);
    }

    #[tokio::test]
    async fn a_malformed_relay_reply_cannot_authorize_a_second_run() {
        let pool = Arc::new(Relays::default());
        let ran = pool
            .stream(
                &tokio::runtime::Handle::current(),
                start("n extra"),
                ":".into(),
                None,
                false,
                Abort::default(),
                Sink,
            )
            .await;
        assert!(matches!(ran, Streamed::Ran(_, Err(err)) if err.kind() == io::ErrorKind::InvalidData));
        assert_eq!(pool.live(), 0);
    }
}
