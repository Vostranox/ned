// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Each check has its own `NED_APPNAME`, home and sockets. Signal only processes that
//! [`Private::owns`]. On Windows, [`Sway`] represents the desktop and [`Keyboard`] uses
//! the editor's key feed.

#![allow(dead_code, reason = "each test target uses the part it needs")]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

pub mod core;

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ned_api_proto::client::{SOCKET_ENV, TOKEN_ENV};
use ned_api_proto::methods::EXTENSION_TOKEN_ENV;
use ned_platform::DESKTOP_SESSION_VARS;
use ned_platform::ipc::{self, instance};

/// A copied target directory can retain Cargo's paths to the original tree's binaries.
fn binary(path: &str) -> PathBuf {
    let path = Path::new(path);
    profile_dir()
        .and_then(|dir| path.file_name().map(|name| dir.join(name)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| path.to_path_buf())
}

pub fn gui() -> PathBuf {
    binary(env!("CARGO_BIN_EXE_ned-editor"))
}

pub(super) fn cli() -> PathBuf {
    binary(env!("CARGO_BIN_EXE_ned"))
}

/// As with [`gui`], keep a copied target directory's scratch files in that copy.
pub fn target_tmp() -> PathBuf {
    profile_dir()
        .and_then(|dir| dir.parent().map(|target| target.join("tmp")))
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")))
}

pub(super) fn shots_dir() -> PathBuf {
    std::env::var_os("NED_SMOKE_OUT").map_or_else(|| target_tmp().join("window-smoke"), PathBuf::from)
}

fn profile_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let deps = exe.parent()?;
    if deps.file_name()? != "deps" {
        return None;
    }
    deps.parent().map(Path::to_path_buf)
}

pub fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn fonts_conf() -> PathBuf {
    workspace().join("tests/fonts/fonts.conf")
}

pub const ON_THE_DESKTOP: bool = ned_platform::RUNNING_ON_WINDOWS;

/// Windows session 0 has no desktop.
pub fn bench_missing() -> Option<&'static str> {
    if ON_THE_DESKTOP {
        return (!ned_platform::test_tools::on_a_desktop()).then_some("a desktop session");
    }
    missing_tool()
}

/// Keep this list in sync with xtask's `window_smoke::TOOLS`.
pub fn missing_tool() -> Option<&'static str> {
    ["sway", "swaymsg", "grim", "xkbcli"]
        .into_iter()
        .find(|tool| !on_path(tool))
}

pub(super) fn on_path(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

pub(super) fn tools_present(extra: &[&str]) -> bool {
    if let Some(tool) = missing_tool().or_else(|| extra.iter().copied().find(|tool| !on_path(tool))) {
        eprintln!("window-smoke: skipped: `{tool}` is not installed");
        return false;
    }
    true
}

/// `sun_path` allows 107 bytes plus NUL. Reserve 33 for `/sway-ipc.<uid>.<pid>.sock`.
const RUNTIME_DIR_MAX: usize = 107 - 33;

/// Kept on failure for inspection.
#[derive(Debug)]
pub struct Private {
    root: PathBuf,
    /// May be outside the root if the socket path would be too long.
    run: PathBuf,
    app: String,
}

impl Private {
    pub fn new(what: &str) -> io::Result<Private> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = target_tmp().join(format!("ws-{what}-{pid}-{n}"));
        let mut run = root.join("run");
        if run.as_os_str().len() > RUNTIME_DIR_MAX {
            run = std::env::temp_dir().join(format!("ned-ws-{pid}-{n}"));
        }
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&run);
        // Children inherit the root's user-only DACL on Windows.
        ipc::prepare_private_dir(&root)?;
        for dir in ["config", "state", "data", "cache", "home", "project"] {
            fs::create_dir_all(root.join(dir))?;
        }
        ipc::prepare_private_dir(&run)?;
        Ok(Private {
            root,
            run,
            app: format!("ned-test-ws-{what}-{pid}-{n}"),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn run(&self) -> &Path {
        &self.run
    }

    pub fn app(&self) -> &str {
        &self.app
    }

    pub fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config").join(&self.app)
    }

    pub fn state(&self) -> PathBuf {
        self.root.join("state").join(&self.app)
    }

    pub fn cache(&self) -> PathBuf {
        self.root.join("cache").join(&self.app)
    }

    /// Every editor in this directory reads the same key feed.
    pub fn keys(&self) -> PathBuf {
        self.root.join("keys.txt")
    }

    pub fn feed(&self, line: &str) -> io::Result<()> {
        feed(&self.keys(), line)
    }

    pub fn file(&self, name: &str, contents: &str) -> io::Result<PathBuf> {
        let path = self.project().join(name);
        fs::write(&path, contents)?;
        Ok(path)
    }

    pub fn init_lua(&self, source: &str) -> io::Result<()> {
        fs::create_dir_all(self.config())?;
        fs::write(self.config().join("init.lua"), source)
    }

    /// Explicit `server.persistent` settings take precedence.
    pub fn ends_with_its_windows(&self) -> io::Result<()> {
        fs::create_dir_all(self.config())?;
        let path = self.config().join("settings.toml");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err),
        };
        let mut settings: toml::Table = text.parse().map_err(|err| {
            io::Error::new(io::ErrorKind::InvalidData, format!("{}: {err}", path.display()))
        })?;
        let server = settings
            .entry("server")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "`server` is not a table"))?;
        if server.contains_key("persistent") {
            return Ok(());
        }
        server.insert("persistent".to_owned(), toml::Value::Boolean(false));
        fs::write(path, settings.to_string())
    }

    pub fn with_area_keys(&self) -> io::Result<()> {
        let keys = self.config().join("keys");
        fs::create_dir_all(&keys)?;
        fs::write(
            keys.join("area-keys.lua"),
            include_str!("../../../../tests/support/area-keys.lua"),
        )?;
        fs::write(
            keys.join("test.lua"),
            r#"return { inherits = "area-keys", options = { ["cursor.shape"] = "bar" } }"#,
        )?;
        fs::write(self.config().join("settings.toml"), "[keys]\nscheme = \"test\"\n")
    }

    /// Some checks close the window without a keyboard to confirm exit.
    pub fn without_exit_confirmation(&self) -> io::Result<()> {
        fs::create_dir_all(self.config())?;
        let mut settings = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.config().join("settings.toml"))?;
        settings.write_all(b"[exit]\nconfirm = false\n")
    }

    /// A reported PID may belong to another editor or have been reused.
    pub fn owns(&self, pid: u32) -> bool {
        ned_platform::proc::inspector()
            .environ_var(pid, "NED_APPNAME")
            .is_some_and(|app| app == *self.app)
    }

    /// Keep shell history and CLI requests inside the test session.
    pub fn isolate(&self, cmd: &mut Command) {
        for var in DESKTOP_SESSION_VARS
            .iter()
            .chain(HOSTING_EDITOR_VARS)
            .chain(&["HISTFILE", "ZDOTDIR"])
        {
            cmd.env_remove(var);
        }
        cmd.env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .env("HOME", self.root.join("home"))
            .env("XDG_RUNTIME_DIR", &self.run)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("NED_APPNAME", &self.app)
            // These override XDG paths and are the only paths used on Windows.
            .env("NED_CONFIG_DIR", self.config())
            .env("NED_STATE_DIR", self.state())
            .env("NED_DATA_DIR", self.root.join("data").join(&self.app))
            .env("NED_CACHE_DIR", self.root.join("cache").join(&self.app));
        if ned_platform::RUNNING_ON_WINDOWS {
            let home = self.root.join("home");
            cmd.env("USERPROFILE", &home)
                .env("APPDATA", home.join("AppData").join("Roaming"))
                .env("LOCALAPPDATA", home.join("AppData").join("Local"));
        }
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        // Long socket paths can put both directories outside the root. Clean up even on failure.
        let _ = fs::remove_dir_all(instance::temp_dir_of(&self.app));
        if !self.run.starts_with(&self.root) {
            let _ = fs::remove_dir_all(&self.run);
        }
        if std::thread::panicking() {
            eprintln!("kept {} for a look at the failure", self.root.display());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

/// A `ned` CLI launched from an editor terminal would prefer the inherited `NED_SOCKET`.
pub const HOSTING_EDITOR_VARS: &[&str] = &[
    SOCKET_ENV,
    TOKEN_ENV,
    "NED_TERMINAL",
    "NED_AGENT",
    "NED_BIN",
    "INSIDE_NED",
    "NED_EXTENSION",
    EXTENSION_TOKEN_ENV,
];

/// `ned-editor`'s exit status when its probe file lacks lines (`probe::LINES_LOST` in `src/probe.rs`).
pub const PROBE_LINES_LOST: i32 = 3;

pub fn with_every_probe_line(status: ExitStatus) -> io::Result<ExitStatus> {
    if status.code() == Some(PROBE_LINES_LOST) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ned-editor could not write every probe line: what was measured is incomplete (see its log)",
        ));
    }
    Ok(status)
}

pub const OUTPUT: (u32, u32) = (1280, 800);

/// On some Mesa setups headless GLES leaves half a window black. Use Vulkan.
#[derive(Debug)]
pub struct Sway {
    child: Option<Child>,
    socket: String,
    run: PathBuf,
}

impl Sway {
    pub fn start(private: &Private) -> io::Result<Sway> {
        Sway::start_with(private, &format!("resolution {}x{}", OUTPUT.0, OUTPUT.1))
    }

    /// Refreshing faster than headless sway's default 60 Hz shortens the wait for the next frame.
    pub fn start_at(private: &Private, hz: u32) -> io::Result<Sway> {
        Sway::start_with(
            private,
            &format!("mode --custom {}x{}@{hz}Hz", OUTPUT.0, OUTPUT.1),
        )
    }

    fn start_with(private: &Private, mode: &str) -> io::Result<Sway> {
        let run = private.run.clone();
        if ON_THE_DESKTOP {
            fs::write(private.keys(), "")?;
            return Ok(Sway {
                child: None,
                socket: String::new(),
                run,
            });
        }
        let config = private.root.join("sway.conf");
        fs::write(
            &config,
            format!("output HEADLESS-1 {mode} scale 1\ndefault_border none\nxwayland disable\n"),
        )?;
        let log = fs::File::create(private.root.join("sway.log"))?;
        let mut cmd = Command::new("sway");
        private.isolate(&mut cmd);
        cmd.arg("-c")
            .arg(&config)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "vulkan")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        let mut sway = Sway {
            child: Some(cmd.spawn()?),
            socket: String::new(),
            run,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(socket) = wayland_socket(&sway.run) {
                sway.socket = socket;
                return Ok(sway);
            }
            if let Some(Ok(Some(status))) = sway.child.as_mut().map(Child::try_wait) {
                return Err(io::Error::other(format!("sway ended at once ({status})")));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(io::Error::other("sway made no socket within 10 s"))
    }

    pub fn client(&self, private: &Private, cmd: &mut Command) {
        private.isolate(cmd);
        if self.child.is_some() {
            cmd.env("WAYLAND_DISPLAY", &self.socket);
        }
    }

    pub fn screenshot(&self, private: &Private, out: &Path) -> io::Result<()> {
        let mut grim = Command::new("grim");
        self.client(private, &mut grim);
        let status = grim.arg(out).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("grim failed ({status})")))
        }
    }

    pub fn pixel(&self, private: &Private, x: u32, y: u32) -> io::Result<[u8; 3]> {
        let mut grim = Command::new("grim");
        self.client(private, &mut grim);
        let out = grim
            .args(["-t", "ppm", "-g", &format!("{x},{y} 1x1"), "-"])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!("grim failed ({})", out.status)));
        }
        // `P6 <w> <h> <max>` and one whitespace byte, then the pixel's three bytes.
        let rgb = out.stdout.len().checked_sub(3).map(|at| &out.stdout[at..]);
        match (out.stdout.starts_with(b"P6"), rgb) {
            (true, Some(&[r, g, b])) => Ok([r, g, b]),
            _ => Err(io::Error::other("grim gave no PPM pixel")),
        }
    }

    /// Desktop checks must disable exit confirmation.
    pub fn close_focused(&self, private: &Private) -> io::Result<()> {
        if self.child.is_none() {
            return private.feed("keys C-x C-c");
        }
        self.command(private, "kill")
    }

    pub fn focus(&self, private: &Private, app_id: &str) -> io::Result<()> {
        self.command(private, &format!("[app_id=\"{app_id}\"] focus"))
    }

    pub fn workspace(&self, private: &Private, name: &str) -> io::Result<()> {
        self.command(private, &format!("workspace {name}"))
    }

    fn command(&self, private: &Private, command: &str) -> io::Result<()> {
        let mut swaymsg = Command::new("swaymsg");
        self.client(private, &mut swaymsg);
        swaymsg
            .arg("-s")
            .arg(self.ipc_socket()?)
            .arg(command)
            .stdout(Stdio::null());
        let status = swaymsg.status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("swaymsg {command} failed ({status})")))
        }
    }

    pub fn app_ids(&self, private: &Private) -> io::Result<Vec<String>> {
        Ok(self.windows(private)?.into_iter().map(|(id, _)| id).collect())
    }

    pub fn focused(&self, private: &Private) -> io::Result<Option<String>> {
        let windows = self.windows(private)?;
        Ok(windows
            .into_iter()
            .find_map(|(id, focused)| focused.then_some(id)))
    }

    fn windows(&self, private: &Private) -> io::Result<Vec<(String, bool)>> {
        let mut swaymsg = Command::new("swaymsg");
        self.client(private, &mut swaymsg);
        let out = swaymsg
            .arg("-s")
            .arg(self.ipc_socket()?)
            .args(["-t", "get_tree", "-r"])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "swaymsg get_tree failed ({})",
                out.status
            )));
        }
        let tree: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(io::Error::other)?;
        let mut windows = Vec::new();
        windows_under(&tree, &mut windows);
        Ok(windows)
    }

    pub(super) fn ipc_socket(&self) -> io::Result<PathBuf> {
        sway_ipc_socket(fs::read_dir(&self.run)?).ok_or_else(|| io::Error::other("sway has no IPC socket"))
    }
}

impl Drop for Sway {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn windows_under(node: &serde_json::Value, windows: &mut Vec<(String, bool)>) {
    if let Some(id) = node["app_id"].as_str() {
        windows.push((id.to_owned(), node["focused"].as_bool().unwrap_or(false)));
    }
    for key in ["nodes", "floating_nodes"] {
        for child in node[key].as_array().into_iter().flatten() {
            windows_under(child, windows);
        }
    }
}

pub(super) fn sway_ipc_socket(entries: fs::ReadDir) -> Option<PathBuf> {
    entries.filter_map(Result::ok).map(|e| e.path()).find(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("sway-ipc."))
    })
}

fn wayland_socket(run: &Path) -> Option<String> {
    fs::read_dir(run).ok()?.filter_map(Result::ok).find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let digits = name.strip_prefix("wayland-")?;
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(name)
    })
}

/// B1 sends 160 keys 50 ms apart in one command.
const FEED_LIMIT: Duration = Duration::from_secs(60);

fn feed(keys: &Path, line: &str) -> io::Result<()> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed).to_string();
    let mut file = fs::OpenOptions::new().append(true).open(keys)?;
    writeln!(file, "{id} {line}")?;
    drop(file);
    let mut acks = keys.as_os_str().to_owned();
    acks.push(".ack");
    let deadline = Instant::now() + FEED_LIMIT;
    loop {
        let answers = fs::read_to_string(&acks).unwrap_or_default();
        let answer = answers.lines().find_map(|answer| {
            answer
                .split_once(' ')
                .filter(|(n, _)| *n == id)
                .map(|(_, a)| a.to_owned())
        });
        match answer.as_deref() {
            Some("ok") => return Ok(()),
            Some(why) => return Err(io::Error::other(format!("the key feed answered `{why}`"))),
            None if Instant::now() >= deadline => {
                return Err(io::Error::other(format!(
                    "no ned-editor typed `{line}` within {} s",
                    FEED_LIMIT.as_secs()
                )));
            }
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Register the virtual keyboard before opening any windows.
/// smithay-clipboard needs the keyboard's seat before the window gets focus.
#[derive(Debug)]
pub struct Keyboard {
    via: Via,
}

#[derive(Debug)]
enum Via {
    Wayland {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    },
    Feed(PathBuf),
}

impl Keyboard {
    pub fn start(sway: &Sway, private: &Private) -> io::Result<Keyboard> {
        if sway.child.is_none() {
            return Ok(Keyboard {
                via: Via::Feed(private.keys()),
            });
        }
        let mut cmd = Command::new(gui());
        sway.client(private, &mut cmd);
        let mut child = cmd
            .env("NED_VKBD_PRIVATE", &sway.run)
            .arg("--vkbd")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
        let stdout = BufReader::new(child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?);
        let mut keyboard = Keyboard {
            via: Via::Wayland { child, stdin, stdout },
        };
        keyboard.expect("ready")?;
        Ok(keyboard)
    }

    /// On Wayland, success means the compositor accepted the keys. The editor may still be busy.
    pub fn keys(&mut self, spec: &str) -> io::Result<()> {
        self.command(&format!("keys {spec}"))
    }

    pub fn type_text(&mut self, text: &str) -> io::Result<()> {
        self.command(&format!("type {text}"))
    }

    pub fn pace(&mut self, ms: u64) -> io::Result<()> {
        self.command(&format!("pace {ms}"))
    }

    /// Times each key to the first changed frame. `None` means a lost frame or earlier damage.
    pub fn measure(&mut self, spec: &str) -> io::Result<Vec<Option<Presented>>> {
        let Via::Wayland { stdin, stdout, .. } = &mut self.via else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the external present probe is the compositor's",
            ));
        };
        writeln!(stdin, "measure {spec}")?;
        stdin.flush()?;
        let mut keys = Vec::new();
        loop {
            let mut line = String::new();
            if stdout.read_line(&mut line)? == 0 {
                return Err(io::Error::other("the keyboard ended"));
            }
            let line = line.trim_end();
            if line == "ok" {
                return Ok(keys);
            }
            let fields = line
                .strip_prefix("latency ")
                .ok_or_else(|| io::Error::other(format!("the keyboard answered `{line}`")))?;
            keys.push(Presented::parse(fields));
        }
    }

    fn command(&mut self, line: &str) -> io::Result<()> {
        match &mut self.via {
            Via::Wayland { stdin, .. } => {
                writeln!(stdin, "{line}")?;
                stdin.flush()?;
            }
            Via::Feed(keys) => return feed(keys, line),
        }
        self.expect("ok")
    }

    fn expect(&mut self, wanted: &str) -> io::Result<()> {
        let Via::Wayland { stdout, .. } = &mut self.via else {
            return Ok(());
        };
        let mut line = String::new();
        stdout.read_line(&mut line)?;
        if line.trim_end() == wanted {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "the keyboard answered `{}`",
                line.trim_end()
            )))
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Presented {
    /// Milliseconds from key press to presentation.
    pub ms: f64,
    /// The output rows the frame's damage covered, top and bottom, when the compositor said.
    pub rows: Option<(u32, u32)>,
}

impl Presented {
    /// `<µs> <top>-<bottom>` uses `-` for unknown rows. `stale` and `lost` lack a usable time.
    fn parse(fields: &str) -> Option<Presented> {
        let mut fields = fields.split(' ');
        let us: f64 = fields.next()?.parse().ok()?;
        let rows = fields.next().and_then(|rows| {
            let (top, bottom) = rows.split_once('-')?;
            Some((top.parse().ok()?, bottom.parse().ok()?))
        });
        Some(Presented { ms: us / 1e3, rows })
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        let Via::Wayland { child, stdin, .. } = &mut self.via else {
            return;
        };
        let _ = writeln!(stdin, "quit");
        let _ = stdin.flush();
        let _ = wait_until(child, Duration::from_secs(2));
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[derive(Debug)]
pub struct Gui {
    child: Child,
    probe: PathBuf,
}

impl Gui {
    pub fn start(sway: &Sway, private: &Private, args: &[&str], env: &[(&str, &str)]) -> io::Result<Gui> {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let run = RUNS.fetch_add(1, Ordering::Relaxed);
        let probe = private.root.join(format!("probe-{run}.txt"));
        let _ = fs::remove_file(&probe);
        let log = fs::File::create(private.root.join(format!("ned-editor-{run}.log")))?;
        let mut cmd = Command::new(gui());
        sway.client(private, &mut cmd);
        cmd.args(args)
            .current_dir(private.project())
            .env("NED_PROBE", &probe)
            .env("FONTCONFIG_FILE", fonts_conf())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        if sway.child.is_none() {
            cmd.env("NED_PROBE_KEYS", private.keys());
        }
        for (name, value) in env {
            cmd.env(name, value);
        }
        Ok(Gui {
            child: cmd.spawn()?,
            probe,
        })
    }

    /// The process id of `ned-editor`, which is also its UI thread's on Linux.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn probe(&self) -> Vec<String> {
        self.read_probe().unwrap_or_default()
    }

    fn read_probe(&self) -> io::Result<Vec<String>> {
        match fs::read_to_string(&self.probe) {
            Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(io::Error::new(
                err.kind(),
                format!("the probe file {}: {err}", self.probe.display()),
            )),
        }
    }

    pub fn wait_for(
        &mut self,
        limit: Duration,
        found: impl Fn(&[String]) -> bool,
    ) -> io::Result<Vec<String>> {
        let deadline = Instant::now() + limit;
        loop {
            let lines = self.probe();
            if found(&lines) {
                return Ok(lines);
            }
            if let Some(status) = self.child.try_wait()? {
                return Err(io::Error::other(format!(
                    "ned-editor ended ({status}) before the probe saw it:\n{}",
                    lines.join("\n")
                )));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "not within {} ms; the probe says:\n{}",
                    limit.as_millis(),
                    lines.join("\n")
                )));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// A stable frame count signals quiet only while the editor runs and the probe stays readable.
    pub fn wait_quiet(&mut self, quiet: Duration, limit: Duration) -> io::Result<Vec<String>> {
        let deadline = Instant::now() + limit;
        let mut seen = frames(&self.read_probe()?);
        let mut since = Instant::now();
        loop {
            thread::sleep(Duration::from_millis(10));
            if let Some(status) = self.child.try_wait()? {
                return Err(io::Error::other(format!(
                    "ned-editor ended ({status}) while its window was to settle"
                )));
            }
            let lines = self.read_probe()?;
            let now = frames(&lines);
            if now != seen {
                (seen, since) = (now, Instant::now());
            } else if since.elapsed() >= quiet {
                return Ok(lines);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "frames did not stop within {} ms",
                    limit.as_millis()
                )));
            }
        }
    }

    pub fn wait_echo(&mut self, limit: Duration, text: &str) -> io::Result<Vec<String>> {
        self.wait_for(limit, |lines| {
            lines
                .iter()
                .rev()
                .find_map(|l| l.strip_prefix("echo "))
                .is_some_and(|echo| echo.contains(text))
        })
    }

    pub fn wait_exit_question(&mut self, limit: Duration) -> io::Result<Vec<String>> {
        self.wait_for(limit, |lines| {
            lines
                .iter()
                .rev()
                .find_map(|l| l.strip_prefix("echo "))
                .is_some_and(|echo| {
                    echo.contains(self::core::confirm_exit()) || echo.contains("exit anyway?")
                })
        })
    }

    pub fn signal(&self, name: &str) -> io::Result<()> {
        let status = Command::new("kill")
            .args([format!("-{name}"), self.child.id().to_string()])
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!("kill -{name}: {status}")))
        }
    }

    pub fn wait_exit(&mut self, limit: Duration) -> io::Result<ExitStatus> {
        let status = wait_until(&mut self.child, limit)?
            .ok_or_else(|| io::Error::other("ned-editor did not exit in time"))?;
        with_every_probe_line(status)
    }

    pub fn kill(&mut self) -> io::Result<()> {
        self.child.kill()?;
        self.child.wait().map(drop)
    }
}

impl Drop for Gui {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

/// Panic on unreadable directories so an unreadable copy never looks missing.
pub fn recovery_sessions(state: &Path) -> Vec<PathBuf> {
    let root = state.join("recover");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => panic!("{}: {err}", root.display()),
    };
    entries
        .map(|entry| {
            entry
                .unwrap_or_else(|err| panic!("{}: {err}", root.display()))
                .path()
        })
        .collect()
}

pub fn recovered(private: &Private) -> Vec<String> {
    let mut texts = Vec::new();
    for session in recovery_sessions(&private.state()) {
        let manifest = read_text(&session.join("MANIFEST"));
        for copy in ned_platform::fs::rescue_format::parse_manifest(&manifest) {
            let path = session.join(copy.name);
            if path.is_file() {
                texts.push(read_text(&path));
            }
        }
    }
    texts.sort();
    texts
}

pub fn read_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// Variables inherited from a git hook could make a fixture commit into another repository.
const GIT_REPOSITORY_VARS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// Stop Git from finding a parent repository if the fixture has no `.git`.
pub fn fixture_git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    let inherited = std::env::vars_os().map(|(name, _)| name).filter(|name| {
        name.to_str()
            .is_some_and(|n| n.to_ascii_uppercase().starts_with("GIT_"))
    });
    for name in inherited {
        cmd.env_remove(name);
    }
    for name in GIT_REPOSITORY_VARS {
        cmd.env_remove(name);
    }
    cmd.current_dir(dir);
    if let Some(parent) = dir.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    cmd
}

pub(super) fn wait_for_file(path: &Path, limit: Duration, done: impl Fn(&str) -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if fs::read_to_string(path).is_ok_and(|text| done(&text)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Drain output while the child runs. On timeout, kill and reap it.
pub fn output_within(cmd: &mut Command, limit: Duration) -> io::Result<std::process::Output> {
    use std::io::Read;
    fn drain(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let Some(status) = wait_or_kill(&mut child, limit)? else {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "{:?} still ran after {} s",
                cmd.get_program(),
                limit.as_secs_f32()
            ),
        ));
    };
    Ok(std::process::Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

pub fn wait_or_kill(child: &mut Child, limit: Duration) -> io::Result<Option<ExitStatus>> {
    let ended = wait_until(child, limit);
    if !matches!(ended, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    ended
}

pub(super) fn wait_until(child: &mut Child, limit: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn frames(lines: &[String]) -> usize {
    lines.iter().filter(|l| l.starts_with("frame ")).count()
}

pub fn has(lines: &[String], prefix: &str) -> bool {
    lines.iter().any(|l| l.starts_with(prefix))
}

pub fn values(lines: &[String], prefix: &str) -> Vec<f64> {
    lines
        .iter()
        .filter_map(|l| l.strip_prefix(prefix))
        .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
        .collect()
}

/// The `p`-th percentile of `samples` (nearest rank), to the microsecond when they are milliseconds.
pub fn percentile(samples: &[f64], p: f64) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    (sorted[rank.min(sorted.len()) - 1] * 1e3).round() / 1e3
}
