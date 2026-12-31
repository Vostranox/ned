// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Wayland virtual keyboard for windowed tests. To keep keys off the user's desktop,
//! `NED_VKBD_PRIVATE` must name a private `XDG_RUNTIME_DIR` outside `/run/user`.
//! Register the US keymap before the target window opens.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

use ned_display::{KeyInput, Mods};
use ned_platform::proc::wire::{self, SharedMemory, WaylandSocket};
use ned_platform::test_tools;

mod screencopy;

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;

const KEYMAP_XKB_V1: u32 = 1;

/// Shift's evdev key code and modifier mask in the US keymap.
const SHIFT: (u32, u32) = (42, 1);

/// Evdev codes and US keymap masks (Alt is Mod1, Super is Mod4).
const MODIFIERS: [(Mods, u32, u32); 4] = [
    (Mods::CTRL, 29, 4),
    (Mods::SHIFT, SHIFT.0, SHIFT.1),
    (Mods::ALT, 56, 8),
    (Mods::SUPER, 125, 64),
];

/// Lock Num Lock for keypad digits.
const NUM_LOCK: u32 = 16;

/// Wire opcodes follow declaration order within each Wayland interface.
const WL_DISPLAY_SYNC: u16 = 0;
const WL_DISPLAY_GET_REGISTRY: u16 = 1;
const WL_REGISTRY_BIND: u16 = 0;
const VKBD_MANAGER_CREATE: u16 = 0;
const VKBD_KEYMAP: u16 = 0;
const VKBD_KEY: u16 = 1;
const VKBD_MODIFIERS: u16 = 2;

const WL_DISPLAY_ERROR: u16 = 0;
const WL_REGISTRY_GLOBAL: u16 = 0;
const WL_CALLBACK_DONE: u16 = 0;

pub const PRIVATE: &str = "NED_VKBD_PRIVATE";
const SESSIONS: &str = "/run/user";

const SYNC_WAIT: Duration = Duration::from_secs(5);

pub fn run() -> ExitCode {
    match Keyboard::connect().and_then(|keyboard| keyboard.serve()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ned-editor --vkbd: {err}");
            ExitCode::FAILURE
        }
    }
}

struct Keyboard {
    socket: WaylandSocket,
    keyboard: u32,
    next_id: u32,
    started: Instant,
    pace: Duration,
    input: Vec<u8>,
    globals: Vec<Global>,
    frames: Option<screencopy::Screencopy>,
    deadline: Option<Instant>,
}

impl Keyboard {
    fn connect() -> io::Result<Keyboard> {
        let socket = WaylandSocket::connect(&socket_path()?)?;
        let mut this = Keyboard {
            socket,
            keyboard: 0,
            next_id: REGISTRY + 1,
            started: Instant::now(),
            pace: Duration::from_millis(30),
            input: Vec::new(),
            globals: Vec::new(),
            frames: None,
            deadline: None,
        };
        this.send(DISPLAY, WL_DISPLAY_GET_REGISTRY, &Args::new().uint(REGISTRY))?;
        this.globals = this.round_trip()?;
        let find = |interface: &str| this.globals.iter().find(|g| g.interface == interface);
        let seat = find("wl_seat").ok_or_else(|| io::Error::other("the compositor has no seat"))?;
        let manager = find("zwp_virtual_keyboard_manager_v1")
            .ok_or_else(|| io::Error::other("the compositor has no virtual keyboards"))?;
        let (seat_name, seat_version, manager_name) = (seat.name, seat.version.min(7), manager.name);
        let seat = this.bind(seat_name, "wl_seat", seat_version)?;
        let manager = this.bind(manager_name, "zwp_virtual_keyboard_manager_v1", 1)?;
        this.keyboard = this.new_id();
        this.send(
            manager,
            VKBD_MANAGER_CREATE,
            &Args::new().uint(seat).uint(this.keyboard),
        )?;
        this.keymap()?;
        this.round_trip()?;
        // A new keyboard's first key may be eaten while the seat switches keymaps: tap Shift once.
        let (shift, shift_mask) = SHIFT;
        this.key(shift, true)?;
        this.modifiers(shift_mask)?;
        this.key(shift, false)?;
        this.modifiers(0)?;
        this.round_trip()?;
        Ok(this)
    }

    fn serve(mut self) -> io::Result<()> {
        println!("ready");
        io::stdout().flush()?;
        for line in io::stdin().lock().lines() {
            let line = line?;
            // Only the line break goes: `type` keeps trailing spaces.
            let line = line.strip_suffix('\r').unwrap_or(&line);
            let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
            let done = match command {
                "keys" => self.keys(rest),
                "type" => self.type_text(rest),
                "measure" => self.measure(rest),
                "pace" => rest
                    .parse()
                    .map(|ms| self.pace = Duration::from_millis(ms))
                    .map_err(|_| io::Error::other(format!("pace `{rest}` is not milliseconds"))),
                "quit" => return Ok(()),
                "" => Ok(()),
                other => Err(io::Error::other(format!("unknown command `{other}`"))),
            }
            .and_then(|()| self.synced(SYNC_WAIT));
            match done {
                Ok(()) => println!("ok"),
                Err(err) => println!("error: {err}"),
            }
            io::stdout().flush()?;
        }
        Ok(())
    }

    fn keys(&mut self, spec: &str) -> io::Result<()> {
        let presses = KeyInput::try_spec(spec).map_err(|e| io::Error::other(e.to_string()))?;
        for press in presses {
            let code = evdev(&press.code)
                .ok_or_else(|| io::Error::other(format!("no evdev key for `{}`", press.code)))?;
            self.tap(code, press.mods)?;
        }
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> io::Result<()> {
        for c in text.chars() {
            let press = if c == ' ' {
                KeyInput::try_spec("SPC")
            } else {
                KeyInput::try_spec(&c.to_string())
            };
            let press = press
                .ok()
                .and_then(|presses| presses.into_iter().next())
                .ok_or_else(|| io::Error::other(format!("cannot type `{c}`")))?;
            let code = evdev(&press.code).ok_or_else(|| io::Error::other(format!("cannot type `{c}`")))?;
            self.tap(code, press.mods)?;
        }
        Ok(())
    }

    fn tap(&mut self, code: u32, mods: Mods) -> io::Result<()> {
        self.press(code, mods)?;
        thread::sleep(self.pace / 2);
        self.release(code, mods)?;
        thread::sleep(self.pace / 2);
        Ok(())
    }

    fn press(&mut self, code: u32, mods: Mods) -> io::Result<()> {
        let mut held = 0;
        for (modifier, key, mask) in MODIFIERS {
            if mods.contains(modifier) {
                self.key(key, true)?;
                held |= mask;
                self.modifiers(held)?;
            }
        }
        self.key(code, true)?;
        self.socket.flush()
    }

    fn release(&mut self, code: u32, mods: Mods) -> io::Result<()> {
        self.key(code, false)?;
        let mut held = MODIFIERS
            .iter()
            .filter(|(modifier, ..)| mods.contains(*modifier))
            .fold(0, |held, (_, _, mask)| held | mask);
        for (modifier, key, mask) in MODIFIERS.iter().rev() {
            if mods.contains(*modifier) {
                self.key(*key, false)?;
                held &= !mask;
                self.modifiers(held)?;
            }
        }
        self.socket.flush()
    }

    fn key(&mut self, code: u32, pressed: bool) -> io::Result<()> {
        let time = u32::try_from(self.started.elapsed().as_millis()).unwrap_or(u32::MAX);
        let args = Args::new().uint(time).uint(code).uint(u32::from(pressed));
        self.send(self.keyboard, VKBD_KEY, &args)
    }

    fn modifiers(&mut self, depressed: u32) -> io::Result<()> {
        let args = Args::new().uint(depressed).uint(0).uint(NUM_LOCK).uint(0);
        self.send(self.keyboard, VKBD_MODIFIERS, &args)
    }

    fn keymap(&mut self) -> io::Result<()> {
        let compiled = Command::new("xkbcli")
            .args(["compile-keymap", "--layout", "us"])
            .output()?;
        if !compiled.status.success() || compiled.stdout.is_empty() {
            return Err(io::Error::other("xkbcli compile-keymap --layout us failed"));
        }
        let mut keymap = compiled.stdout;
        keymap.push(0);
        let file = SharedMemory::new("ned-vkbd-keymap", &keymap)?;
        let size = u32::try_from(keymap.len()).map_err(io::Error::other)?;
        let message = encode(
            self.keyboard,
            VKBD_KEYMAP,
            &Args::new().uint(KEYMAP_XKB_V1).uint(size),
        );
        self.socket.send_with_memory(&message, &file)
    }

    fn bind(&mut self, name: u32, interface: &str, version: u32) -> io::Result<u32> {
        let id = self.new_id();
        let args = Args::new().uint(name).string(interface).uint(version).uint(id);
        self.send(REGISTRY, WL_REGISTRY_BIND, &args)?;
        Ok(id)
    }

    fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn send(&mut self, object: u32, opcode: u16, args: &Args) -> io::Result<()> {
        self.socket.write_all(&encode(object, opcode, args))
    }

    /// `wl_display.sync` ensures the compositor has handled the keys before we reply `ok`.
    fn round_trip(&mut self) -> io::Result<Vec<Global>> {
        let callback = self.new_id();
        self.send(DISPLAY, WL_DISPLAY_SYNC, &Args::new().uint(callback))?;
        let mut globals = Vec::new();
        loop {
            let (object, opcode, body) = self.event()?;
            match (object, opcode) {
                (DISPLAY, WL_DISPLAY_ERROR) => return Err(refusal(&body)),
                (REGISTRY, WL_REGISTRY_GLOBAL) => {
                    let mut body = Body(&body);
                    if let (Some(name), Some(interface), Some(version)) =
                        (body.uint(), body.string(), body.uint())
                    {
                        globals.push(Global {
                            name,
                            interface,
                            version,
                        });
                    }
                }
                (object, WL_CALLBACK_DONE) if object == callback => return Ok(globals),
                _ => {}
            }
        }
    }

    fn synced(&mut self, limit: Duration) -> io::Result<()> {
        match self.within(Instant::now() + limit, Self::round_trip)? {
            Some(_) => Ok(()),
            None => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the compositor did not answer within {} s", limit.as_secs_f32()),
            )),
        }
    }

    /// All reads share one deadline. A timeout returns `None` and preserves partial events.
    fn within<T>(
        &mut self,
        deadline: Instant,
        read: impl FnOnce(&mut Self) -> io::Result<T>,
    ) -> io::Result<Option<T>> {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let outer = self.deadline;
        self.deadline = Some(outer.map_or(deadline, |outer| outer.min(deadline)));
        let result = read(self);
        self.deadline = outer;
        self.socket.set_read_timeout(None)?;
        match result {
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
            other => other.map(Some),
        }
    }

    fn event(&mut self) -> io::Result<(u32, u16, Vec<u8>)> {
        loop {
            if let Some(event) = take_event(&mut self.input)? {
                return Ok(event);
            }
            if let Some(deadline) = self.deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                self.socket.set_read_timeout(Some(left))?;
            }
            let mut chunk = [0u8; 4096];
            let read = self.socket.read(&mut chunk)?;
            if read == 0 {
                return Err(io::Error::other("the compositor closed the connection"));
            }
            self.input.extend_from_slice(&chunk[..read]);
        }
    }
}

fn take_event(input: &mut Vec<u8>) -> io::Result<Option<(u32, u16, Vec<u8>)>> {
    let size = message_size(input);
    if input.len() >= 8 && size < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the compositor sent a message of {size} bytes, shorter than its header"),
        ));
    }
    if input.len() < size {
        return Ok(None);
    }
    let object = word(input, 0);
    let opcode = (word(input, 4) & 0xffff) as u16;
    let body = input[8..size].to_vec();
    input.drain(..size);
    Ok(Some((object, opcode, body)))
}

fn refusal(body: &[u8]) -> io::Error {
    let mut body = Body(body);
    let (failed, code, message) = (body.uint(), body.uint(), body.string());
    io::Error::other(format!(
        "the compositor refused a request to object {failed:?}: {code:?} {}",
        message.unwrap_or_default()
    ))
}

struct Global {
    name: u32,
    interface: String,
    version: u32,
}

#[derive(Default)]
struct Args(Vec<u8>);

impl Args {
    fn new() -> Args {
        Args::default()
    }

    fn uint(mut self, value: u32) -> Args {
        self.0.extend_from_slice(&value.to_ne_bytes());
        self
    }

    fn string(mut self, value: &str) -> Args {
        let len = u32::try_from(value.len() + 1).unwrap_or(u32::MAX);
        self.0.extend_from_slice(&len.to_ne_bytes());
        self.0.extend_from_slice(value.as_bytes());
        self.0.push(0);
        while !self.0.len().is_multiple_of(4) {
            self.0.push(0);
        }
        self
    }
}

fn encode(object: u32, opcode: u16, args: &Args) -> Vec<u8> {
    let size = u32::try_from(8 + args.0.len()).unwrap_or(u32::MAX);
    let mut message = Vec::with_capacity(8 + args.0.len());
    message.extend_from_slice(&object.to_ne_bytes());
    message.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
    message.extend_from_slice(&args.0);
    message
}

fn word(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0u8; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_ne_bytes(word)
}

fn message_size(bytes: &[u8]) -> usize {
    if bytes.len() < 8 {
        return usize::MAX;
    }
    (word(bytes, 4) >> 16) as usize
}

struct Body<'a>(&'a [u8]);

impl Body<'_> {
    fn uint(&mut self) -> Option<u32> {
        let value = (self.0.len() >= 4).then(|| word(self.0, 0))?;
        self.0 = &self.0[4..];
        Some(value)
    }

    fn string(&mut self) -> Option<String> {
        let len = self.uint()? as usize;
        let padded = len.div_ceil(4) * 4;
        let bytes = self.0.get(..len)?;
        let text = String::from_utf8_lossy(bytes.strip_suffix(&[0]).unwrap_or(bytes)).into_owned();
        self.0 = self.0.get(padded..)?;
        Some(text)
    }
}

fn socket_path() -> io::Result<PathBuf> {
    if !wire::supported() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this system has no Wayland; the virtual keyboard types into a private Wayland compositor only",
        ));
    }
    let runtime = private_runtime(env::var_os(PRIVATE), env::var_os("XDG_RUNTIME_DIR"))?;
    let display = env::var_os("WAYLAND_DISPLAY")
        .filter(|d| !d.is_empty())
        .ok_or_else(|| io::Error::other("WAYLAND_DISPLAY names no compositor"))?;
    socket_in(&runtime, &display)
}

/// Resolve links too, so the socket cannot escape the private runtime directory.
fn socket_in(runtime: &Path, display: &OsStr) -> io::Result<PathBuf> {
    let named = runtime.join(display);
    let socket = fs::canonicalize(&named)
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", named.display())))?;
    if socket.parent() != Some(runtime) {
        return Err(io::Error::other(format!(
            "WAYLAND_DISPLAY names {}, not a socket in {}",
            socket.display(),
            runtime.display()
        )));
    }
    Ok(socket)
}

fn private_runtime(private: Option<OsString>, runtime: Option<OsString>) -> io::Result<PathBuf> {
    let refuse = |why: String| {
        Err(io::Error::other(format!(
            "{why}; the virtual keyboard types into a private compositor only"
        )))
    };
    let Some(private) = private.map(PathBuf::from) else {
        return refuse(format!("{PRIVATE} is not set"));
    };
    if runtime.map(PathBuf::from).as_ref() != Some(&private) {
        return refuse(format!("XDG_RUNTIME_DIR is not {}", private.display()));
    }
    if !private.is_absolute() {
        return refuse(format!("{} is not an absolute path", private.display()));
    }
    let private = fs::canonicalize(&private)?;
    let sessions = fs::canonicalize(SESSIONS).unwrap_or_else(|_| PathBuf::from(SESSIONS));
    if private.starts_with(SESSIONS) || private.starts_with(&sessions) {
        return refuse(format!("{} is a session's runtime directory", private.display()));
    }
    let closed = test_tools::mode(&private)?.is_some_and(|mode| mode & 0o077 == 0);
    if !fs::metadata(&private)?.is_dir() || !closed {
        return refuse(format!("{} is not a private directory (0700)", private.display()));
    }
    Ok(private)
}

/// The evdev key code of a W3C physical key code (`linux/input-event-codes.h`).
fn evdev(code: &str) -> Option<u32> {
    const LETTERS: &str = "QWERTYUIOPASDFGHJKLZXCVBNM";
    const LETTER_CODES: [u32; 26] = [
        16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 30, 31, 32, 33, 34, 35, 36, 37, 38, 44, 45, 46, 47, 48, 49,
        50,
    ];
    if let Some(letter) = code.strip_prefix("Key").filter(|l| l.len() == 1) {
        return LETTERS.find(letter).map(|i| LETTER_CODES[i]);
    }
    if let Some(digit) = code.strip_prefix("Digit").and_then(|d| d.parse::<u32>().ok()) {
        return Some(if digit == 0 { 11 } else { digit + 1 });
    }
    if let Some(n) = code.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        return match n {
            1..=10 => Some(58 + n),
            11 => Some(87),
            12 => Some(88),
            _ => None,
        };
    }
    if let Some(digit) = code.strip_prefix("Numpad").and_then(|d| d.parse::<usize>().ok()) {
        return [82, 79, 80, 81, 75, 76, 77, 71, 72, 73].get(digit).copied();
    }
    Some(match code {
        "Escape" => 1,
        "Minus" => 12,
        "Equal" => 13,
        "Backspace" => 14,
        "Tab" => 15,
        "BracketLeft" => 26,
        "BracketRight" => 27,
        "Enter" => 28,
        "Semicolon" => 39,
        "Quote" => 40,
        "Backquote" => 41,
        "Backslash" => 43,
        "Comma" => 51,
        "Period" => 52,
        "Slash" => 53,
        "Space" => 57,
        "NumpadEnter" => 96,
        "Home" => 102,
        "ArrowUp" => 103,
        "PageUp" => 104,
        "ArrowLeft" => 105,
        "ArrowRight" => 106,
        "End" => 107,
        "ArrowDown" => 108,
        "PageDown" => 109,
        "Insert" => 110,
        "Delete" => 111,
        "ContextMenu" => 127,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use ned_platform::test_tools::{LocalListener, LocalStream};

    /// The test compositor expects the keyboard at object 3.
    pub(super) struct StandIn {
        pub(super) keyboard: Keyboard,
        pub(super) compositor: LocalStream,
        dir: PathBuf,
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    pub(super) fn stand_in(name: &str) -> Option<StandIn> {
        let dir = std::env::temp_dir().join(format!("ned-vkbd-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a directory");
        let path = dir.join("wayland-0");
        let Ok(listener) = LocalListener::bind(&path) else {
            let _ = fs::remove_dir_all(&dir);
            return None;
        };
        let socket = WaylandSocket::connect(&path).expect("the keyboard connects");
        let (compositor, _) = listener.accept().expect("the stand-in takes the connection");
        let keyboard = Keyboard {
            socket,
            keyboard: 3,
            next_id: 10,
            started: Instant::now(),
            pace: Duration::ZERO,
            input: Vec::new(),
            globals: Vec::new(),
            frames: None,
            deadline: None,
        };
        Some(StandIn {
            keyboard,
            compositor,
            dir,
        })
    }

    pub(super) type Requests = Vec<(u32, u16, Vec<u8>)>;

    pub(super) fn requests(
        stream: &mut LocalStream,
        mut answer: impl FnMut(u32, u16, &[u8]) -> Vec<u8>,
    ) -> Requests {
        let (mut input, mut seen) = (Vec::new(), Vec::new());
        let mut chunk = [0u8; 4096];
        loop {
            while let Some((object, opcode, body)) = take_event(&mut input).expect("a well-formed request") {
                let reply = answer(object, opcode, &body);
                if !reply.is_empty() && stream.write_all(&reply).is_err() {
                    return seen;
                }
                seen.push((object, opcode, body));
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return seen,
                Ok(read) => input.extend_from_slice(&chunk[..read]),
            }
        }
    }

    #[test]
    fn a_read_ends_at_its_deadline_however_the_bytes_trickle() {
        let Some(mut stand_in) = stand_in("trickle") else {
            return;
        };
        let mut compositor = stand_in.compositor.try_clone().expect("the stand-in's end");
        let trickle = thread::spawn(move || {
            for byte in encode(7, 0, &Args(vec![0; 56])) {
                if compositor.write_all(&[byte]).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let read = stand_in
            .keyboard
            .within(Instant::now() + Duration::from_millis(200), Keyboard::event);
        assert!(
            matches!(read, Ok(None)),
            "the read ends at its deadline, before the event's end: {read:?}"
        );
        drop(stand_in);
        trickle.join().expect("the trickle ends");
    }

    #[test]
    fn only_a_private_runtime_directory_is_typed_into() {
        let dir = std::env::temp_dir().join(format!("ned-vkbd-test-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("a directory");
        let named = || Some(dir.clone().into_os_string());
        if test_tools::mode(&dir).expect("its mode").is_none() {
            // No permission bits (Windows): no directory is private.
            assert!(private_runtime(named(), named()).is_err(), "never private");
        } else {
            test_tools::set_mode(&dir, 0o755).expect("its owner may");
            assert!(private_runtime(named(), named()).is_err(), "open to others");
            test_tools::set_mode(&dir, 0o700).expect("its owner may");
            let resolved = fs::canonicalize(&dir).expect("the directory");
            assert_eq!(private_runtime(named(), named()).ok(), Some(resolved.clone()));
            let link = std::env::temp_dir().join(format!("ned-vkbd-test-link-{}", std::process::id()));
            let _ = fs::remove_file(&link);
            if test_tools::symlink_or_skip(&dir, &link) {
                let linked = || Some(link.clone().into_os_string());
                assert_eq!(
                    private_runtime(linked(), linked()).ok(),
                    Some(resolved),
                    "a link is checked where it leads"
                );
                let _ = fs::remove_file(&link);
            }
        }
        assert!(private_runtime(None, named()).is_err(), "not named");
        assert!(
            private_runtime(named(), Some("/tmp".into())).is_err(),
            "another runtime directory"
        );
        let session = || Some(OsString::from("/run/user/1000"));
        assert!(private_runtime(session(), session()).is_err(), "a session's");
        let relative = || Some(OsString::from("run"));
        assert!(private_runtime(relative(), relative()).is_err(), "not absolute");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_socket_must_lie_in_the_runtime_directory() {
        let root = std::env::temp_dir().join(format!("ned-vkbd-socket-test-{}", std::process::id()));
        let (runtime, elsewhere) = (root.join("runtime"), root.join("elsewhere"));
        fs::create_dir_all(&runtime).expect("a directory");
        fs::create_dir_all(&elsewhere).expect("a directory");
        let runtime = fs::canonicalize(&runtime).expect("the directory");
        fs::write(runtime.join("wayland-1"), "").expect("a file");
        fs::write(elsewhere.join("wayland-0"), "").expect("a file");
        assert_eq!(
            socket_in(&runtime, OsStr::new("wayland-1")).ok(),
            Some(runtime.join("wayland-1"))
        );
        assert!(
            socket_in(&runtime, OsStr::new("../elsewhere/wayland-0")).is_err(),
            "by its spelling"
        );
        if test_tools::symlink_or_skip(elsewhere.join("wayland-0"), runtime.join("wayland-2")) {
            assert!(
                socket_in(&runtime, OsStr::new("wayland-2")).is_err(),
                "through a link"
            );
        }
        assert!(
            socket_in(&runtime, OsStr::new("wayland-9")).is_err(),
            "no such socket"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_message_shorter_than_its_header_is_refused() {
        let mut input = encode(5, 1, &Args::new().uint(7));
        input.extend_from_slice(&[9, 0]);
        assert_eq!(
            take_event(&mut input).ok(),
            Some(Some((5, 1, 7u32.to_ne_bytes().to_vec())))
        );
        assert_eq!(
            take_event(&mut input).ok(),
            Some(None),
            "half a header waits for the rest"
        );
        let mut short = encode(5, 1, &Args::new());
        short[4..8].copy_from_slice(&((4u32 << 16) | 1).to_ne_bytes());
        let err = take_event(&mut short).expect_err("a size below the header");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
