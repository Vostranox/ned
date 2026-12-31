// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! On Wayland the selection disappears with its owner. The keeper serves copies after
//! ned exits, until another client takes them or the session ends.

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const FLAG: &str = "--keep-clipboard";

pub const START_LIMIT: Duration = Duration::from_secs(2);

static THIS_BINARY: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Take {
    New,
    /// Recheck the text at handover so a newer selection is left alone.
    Held,
}

/// Opt in only from a binary that handles [`FLAG`], so embedders never relaunch themselves.
pub fn use_this_binary() {
    THIS_BINARY.store(true, Ordering::Relaxed);
}

pub fn run() -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        linux::run()
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("ned-editor: {FLAG}: only Wayland needs a clipboard keeper");
        ExitCode::from(2)
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::{Keepers, copy_type, paste_type};

#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "setsid(2), close_range(2) and prctl(2) detach the keeper from ned"
)]
mod linux {
    use std::env;
    use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
    use std::sync::atomic::Ordering;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use crossbeam_channel::RecvTimeoutError;
    use ned_base::{Role, spawn_named};
    use ned_display::{ClipError, ClipSelection};
    use wl_clipboard_rs::{copy, paste};

    use super::{FLAG, THIS_BINARY, Take};

    /// Leave time to report the result within [`super::START_LIMIT`].
    const CONFIRM_LIMIT: Duration = Duration::from_millis(1500);

    const CHUNK: usize = 64 * 1024;

    const CONFIRM_EVERY: Duration = Duration::from_millis(5);

    const OK: &str = "ok";

    #[derive(Debug, Default)]
    pub(crate) struct Keepers(Vec<Child>);

    impl Keepers {
        /// A keeper may serve some copies even when startup reports failure.
        pub(crate) fn start(
            &mut self,
            copies: Vec<(ClipSelection, String)>,
            take: Take,
            deadline: Instant,
        ) -> Result<(), ClipError> {
            if !THIS_BINARY.load(Ordering::Relaxed) {
                return Err(ClipError::Unavailable);
            }
            self.0.retain_mut(|keeper| matches!(keeper.try_wait(), Ok(None)));
            let mut keeper = spawn().map_err(|err| platform(&format!("the keeper did not start: {err}")))?;
            let answer = hand_over(&mut keeper, copies, take, deadline);
            self.0.push(keeper);
            answer
        }
    }

    /// A separate systemd scope lets the keeper survive its parent unit stopping.
    fn spawn() -> io::Result<Child> {
        // This process's executable even after a rebuild replaced its file, and also from inside
        // `systemd-run`, which execs it in place (`/proc/self/exe` would name `systemd-run` there).
        let mut command = Command::new(format!("/proc/{}/exe", std::process::id()));
        if let Ok(path) = env::current_exe() {
            command.arg0(path);
        }
        command
            .arg(FLAG)
            // The keeper connects to the display ned's window is on, by name.
            .env_remove("WAYLAND_SOCKET")
            .current_dir("/");
        crate::env::for_child_command(&mut command);
        crate::autostart::scoped(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
    }

    /// Use a separate thread so the deadline holds even if the keeper never reads its input.
    fn hand_over(
        keeper: &mut Child,
        copies: Vec<(ClipSelection, String)>,
        take: Take,
        deadline: Instant,
    ) -> Result<(), ClipError> {
        let (Some(stdin), Some(stdout)) = (keeper.stdin.take(), keeper.stdout.take()) else {
            return Err(platform("the keeper has no pipes"));
        };
        let (answered, answer) = crossbeam_channel::bounded(1);
        spawn_named("ned-clip-keeper".to_owned(), Role::Clipboard, move || {
            let _ = answered.send(converse(stdin, stdout, &copies, take));
        })
        .map_err(|err| platform(&err.to_string()))?;
        match answer.recv_deadline(deadline) {
            Ok(Ok(line)) => match line.trim_end() {
                OK => Ok(()),
                "" => Err(platform("the keeper ended without an answer")),
                said => Err(platform(said.strip_prefix("error: ").unwrap_or(said))),
            },
            Ok(Err(err)) => Err(platform(&format!("the keeper: {err}"))),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                let _ = keeper.kill();
                let _ = keeper.wait();
                Err(platform("the keeper did not answer in time"))
            }
        }
    }

    fn converse(
        stdin: ChildStdin,
        stdout: ChildStdout,
        copies: &[(ClipSelection, String)],
        take: Take,
    ) -> io::Result<String> {
        // The keeper's input closes with the writer, so it reads to the end of the last copy.
        encode(copies, take, &mut BufWriter::new(stdin))?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line)?;
        Ok(line)
    }

    fn platform(message: &str) -> ClipError {
        ClipError::Platform(message.to_owned())
    }

    pub(super) fn run() -> ExitCode {
        detach();
        serve_batch(&mut io::stdin().lock(), &mut io::stdout().lock())
    }

    pub(super) fn serve_batch(input: &mut impl BufRead, output: &mut impl Write) -> ExitCode {
        let copies = match decode(input) {
            Ok(copies) => copies,
            Err(err) => {
                answer(output, Some(&format!("its input: {err}")));
                return ExitCode::FAILURE;
            }
        };
        let deadline = Instant::now() + CONFIRM_LIMIT;
        let mut serving = Vec::new();
        let mut failed = None;
        for (selection, take, text) in copies {
            match keep(selection, take, text, deadline) {
                Ok(thread) => serving.push(thread),
                Err(err) => failed = failed.or(Some(err)),
            }
        }
        answer(output, failed.as_deref());
        if serving.is_empty() {
            return ExitCode::FAILURE;
        }
        for thread in serving {
            let _ = thread.join();
        }
        ExitCode::SUCCESS
    }

    /// Detach before opening descriptors or starting threads so closing the terminal
    /// cannot kill the keeper.
    fn detach() {
        // SAFETY: setsid(2) takes no arguments; it fails only in a process group leader, which a process
        // ned spawned is not.
        unsafe { libc::setsid() };
        // SAFETY: close_range(2) takes plain numbers and closes only descriptors this process holds, none of
        // which is in use: nothing has been opened yet. A kernel without it (before 5.9) leaves them open.
        unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) };
        // SAFETY: PR_SET_NAME reads a NUL-terminated name of at most 16 bytes.
        unsafe { libc::prctl(libc::PR_SET_NAME, c"ned-clipboard".as_ptr()) };
    }

    fn answer(out: &mut impl Write, failed: Option<&str>) {
        let _ = match failed {
            None => writeln!(out, "{OK}"),
            Some(err) => writeln!(out, "error: {err}"),
        };
        let _ = out.flush();
    }

    fn keep(
        selection: ClipSelection,
        take: Take,
        text: Vec<u8>,
        deadline: Instant,
    ) -> Result<JoinHandle<()>, String> {
        let text = match take {
            Take::New => text,
            Take::Held => still_held(selection, text, deadline)?,
        };
        // Read back a new copy so an immediate paste sees it. At handover the text is
        // identical, so the editor waits for cancellation of its own source.
        let expected = (take == Take::New).then(|| text.clone());
        let (prepared, ready) = crossbeam_channel::bounded(1);
        let source = text.into_boxed_slice();
        let thread = ned_base::thread::builder()
            .name(format!("serve-{}", name(selection)))
            .spawn(move || {
                // A prepared copy stays on the thread that made it (it is not `Send`).
                let mut options = copy::Options::new();
                options.clipboard(copy_type(selection)).foreground(true);
                match options.prepare_copy(copy::Source::Bytes(source), copy::MimeType::Text) {
                    Ok(copy) => {
                        if prepared.send(Ok(())).is_ok() && Instant::now() < deadline {
                            let _ = copy.serve();
                        }
                    }
                    Err(err) => {
                        let _ = prepared.send(Err(err.to_string()));
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        ready.recv_deadline(deadline).map_err(|err| err.to_string())??;
        if Instant::now() >= deadline {
            return Err(format!("the {} did not answer in time", name(selection)));
        }
        if let Some(expected) = expected {
            confirm(selection, expected, deadline)?;
        }
        Ok(thread)
    }

    fn still_held(selection: ClipSelection, text: Vec<u8>, deadline: Instant) -> Result<Vec<u8>, String> {
        let kind = paste_type(selection);
        let (compared, answer) = crossbeam_channel::bounded(1);
        thread::spawn(move || {
            let held = holds(kind, &text);
            let _ = compared.send((held, text));
        });
        match answer.recv_deadline(deadline) {
            Ok((true, text)) => Ok(text),
            Ok((false, _)) => Err(format!("the {} no longer holds ned's copy", name(selection))),
            Err(_) => Err(format!("the {} did not answer in time", name(selection))),
        }
    }

    fn holds(kind: paste::ClipboardType, text: &[u8]) -> bool {
        let Ok((pipe, _)) = paste::get_contents(kind, paste::Seat::Unspecified, paste::MimeType::Text) else {
            return false;
        };
        matches_text(BufReader::with_capacity(CHUNK, pipe), text)
    }

    pub(super) fn matches_text(mut pipe: impl BufRead, text: &[u8]) -> bool {
        let mut rest = text;
        loop {
            let Ok(chunk) = pipe.fill_buf() else {
                return false;
            };
            if chunk.is_empty() {
                return rest.is_empty();
            }
            let read = chunk.len();
            if rest.get(..read) != Some(chunk) {
                return false;
            }
            rest = &rest[read..];
            pipe.consume(read);
        }
    }

    /// Compare through EOF. Two copies can share an arbitrarily long prefix.
    fn confirm(selection: ClipSelection, text: Vec<u8>, deadline: Instant) -> Result<(), String> {
        let kind = paste_type(selection);
        let (read, held) = crossbeam_channel::bounded(1);
        thread::spawn(move || {
            while Instant::now() < deadline {
                if holds(kind, &text) {
                    let _ = read.send(());
                    return;
                }
                thread::sleep(CONFIRM_EVERY);
            }
        });
        held.recv_deadline(deadline)
            .map_err(|_| format!("the compositor did not hand the {} over", name(selection)))
    }

    pub(crate) fn copy_type(selection: ClipSelection) -> copy::ClipboardType {
        match selection {
            ClipSelection::Clipboard => copy::ClipboardType::Regular,
            ClipSelection::Primary => copy::ClipboardType::Primary,
        }
    }

    pub(crate) fn paste_type(selection: ClipSelection) -> paste::ClipboardType {
        match selection {
            ClipSelection::Clipboard => paste::ClipboardType::Regular,
            ClipSelection::Primary => paste::ClipboardType::Primary,
        }
    }

    fn name(selection: ClipSelection) -> &'static str {
        match selection {
            ClipSelection::Clipboard => "clipboard",
            ClipSelection::Primary => "primary",
        }
    }

    fn take_name(take: Take) -> &'static str {
        match take {
            Take::New => "new",
            Take::Held => "held",
        }
    }

    /// Each `<selection> <take> <byte count>` line is followed by the raw text.
    pub(super) fn encode<S: AsRef<str>>(
        copies: &[(ClipSelection, S)],
        take: Take,
        out: &mut impl Write,
    ) -> io::Result<()> {
        for (selection, text) in copies {
            let text = text.as_ref();
            writeln!(out, "{} {} {}", name(*selection), take_name(take), text.len())?;
            out.write_all(text.as_bytes())?;
        }
        out.flush()
    }

    /// EOF between copies is normal. A partial copy invalidates the entire input.
    pub(super) fn decode(input: &mut impl BufRead) -> io::Result<Vec<(ClipSelection, Take, Vec<u8>)>> {
        let malformed = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
        let mut copies = Vec::new();
        let mut line = String::new();
        while input.read_line(&mut line)? > 0 {
            let fields: Vec<&str> = line.trim_end().split(' ').collect();
            let [selection, take, length] = fields[..] else {
                return Err(malformed("a copy without its selection, take and length"));
            };
            let selection = [ClipSelection::Clipboard, ClipSelection::Primary]
                .into_iter()
                .find(|s| name(*s) == selection)
                .ok_or_else(|| malformed("an unknown selection"))?;
            let take = [Take::New, Take::Held]
                .into_iter()
                .find(|t| take_name(*t) == take)
                .ok_or_else(|| malformed("an unknown take"))?;
            let length: u64 = length.parse().map_err(|_| malformed("a malformed length"))?;
            let mut text = Vec::new();
            input.by_ref().take(length).read_to_end(&mut text)?;
            if text.len() as u64 != length {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "a copy cut short"));
            }
            copies.push((selection, take, text));
            line.clear();
        }
        if copies.is_empty() {
            return Err(malformed("no copies"));
        }
        Ok(copies)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{self, Cursor};

    use ned_display::ClipSelection;

    use super::Take;
    use super::linux::{decode, encode};

    #[test]
    fn an_input_cut_short_or_malformed_is_refused() {
        let mut input = Vec::new();
        encode(
            &[(ClipSelection::Clipboard, "a whole copy")],
            Take::Held,
            &mut input,
        )
        .unwrap();
        input.truncate(input.len() - 3);
        let err = decode(&mut Cursor::new(&input)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "ned died while writing");
        for malformed in [
            "secondary new 3\nabc",
            "clipboard 3\nabc",
            "clipboard new\nabc",
            "clipboard later 3\nabc",
            "clipboard new x\nabc",
            "clipboard new 3 more\nabc",
        ] {
            let err = decode(&mut Cursor::new(malformed)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{malformed:?}");
        }
    }
}
