// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! WSL distributions act as Unix hosts. Treat their shares as `/wsl:` names so file
//! operations see Linux permissions and owners. Without registration `/wsl:` stays local.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, WeakShared};
use parking_lot::Mutex;

use crate::env::shell::{self, ShellKind};
use crate::fs::Bytes;
use crate::fs::ssh::{Hop, Method, Program, Reach, RemoteName};
use crate::path::is_wsl_server;
use crate::proc::{ProcessExit, Session, SpawnCommand};

pub const WSL: &str = "wsl";

static PROGRAM: Program = Program {
    argv,
    env: &[("WSL_UTF8", "1")],
    hosts: distros,
};

pub const METHOD: Method = Method {
    name: WSL,
    reach: Reach::Program(&PROGRAM),
    default_user: None,
};

pub fn offered() -> bool {
    stand_in().is_some() || cfg!(windows) && system_program().is_some()
}

#[cfg(feature = "test-hooks")]
static STAND_IN: Mutex<Option<OsString>> = Mutex::new(None);

#[cfg(feature = "test-hooks")]
pub fn stand_in_for_tests(program: OsString) {
    *STAND_IN.lock() = Some(program);
}

fn stand_in() -> Option<OsString> {
    #[cfg(feature = "test-hooks")]
    return STAND_IN.lock().clone();
    #[cfg(not(feature = "test-hooks"))]
    None
}

fn system_program() -> Option<std::path::PathBuf> {
    let root = std::env::var_os("SystemRoot")?;
    let path = std::path::Path::new(&root).join("System32").join("wsl.exe");
    path.is_file().then_some(path)
}

/// A bare `bash` may be a local shell or the WSL launcher. Resolve it off the core with
/// the final child environment before choosing startup arguments.
pub fn resolve_bash(cmd: &mut SpawnCommand) -> std::io::Result<()> {
    let name = Path::new(&cmd.program).file_name().unwrap_or_default();
    if cfg!(windows) && (name.eq_ignore_ascii_case("bash") || name.eq_ignore_ascii_case("bash.exe")) {
        cmd.program = crate::proc::spawn::resolve(cmd)?.program.into_os_string();
    }
    Ok(())
}

/// Windows forwards the launcher's arguments to Linux.
pub fn is_bash_launcher(program: &Path) -> bool {
    cfg!(windows)
        && std::env::var_os("SystemRoot").is_some_and(|root| bash_launcher_in(program, Path::new(&root)))
}

fn bash_launcher_in(program: &Path, windows: &Path) -> bool {
    let expected = windows.join("System32").join("bash.exe");
    crate::path::lexical(program)
        .as_os_str()
        .eq_ignore_ascii_case(crate::path::lexical(&expected).as_os_str())
}

fn program() -> OsString {
    stand_in()
        .or_else(|| system_program().map(PathBuf::into_os_string))
        .unwrap_or_else(|| OsString::from("wsl.exe"))
}

fn argv(hop: &Hop, line: &str) -> Vec<OsString> {
    argv_of(program(), hop, line)
}

/// Start in the user's home to match the SSH login assumed by shared scripts.
fn argv_of(program: OsString, hop: &Hop, line: &str) -> Vec<OsString> {
    let mut argv = vec![program, OsString::from("-d"), OsString::from(hop.host())];
    if let Some(user) = hop.user() {
        argv.extend([OsString::from("-u"), OsString::from(user)]);
    }
    argv.extend(["--cd", "~", "--exec", "/bin/sh", "-c", line].map(OsString::from));
    argv
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Feature {
    Git,
    Search,
    Lsp,
    Index,
    Compile,
    Shell,
    Terminal,
}

impl Feature {
    /// Every feature, in the order the option's documentation lists them.
    pub const ALL: [Feature; 7] = [
        Feature::Git,
        Feature::Search,
        Feature::Lsp,
        Feature::Index,
        Feature::Compile,
        Feature::Shell,
        Feature::Terminal,
    ];

    /// These tools are slow over the Windows share.
    pub const INSIDE_BY_DEFAULT: [Feature; 4] = [Feature::Git, Feature::Search, Feature::Lsp, Feature::Index];

    pub fn name(self) -> &'static str {
        match self {
            Feature::Git => "git",
            Feature::Search => "search",
            Feature::Lsp => "lsp",
            Feature::Index => "index",
            Feature::Compile => "compile",
            Feature::Shell => "shell",
            Feature::Terminal => "terminal",
        }
    }

    pub fn named(name: &str) -> Option<Feature> {
        Feature::ALL.into_iter().find(|f| f.name() == name)
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

static INSIDE: AtomicU8 = AtomicU8::new(bits(&Feature::INSIDE_BY_DEFAULT));

const fn bits(features: &[Feature]) -> u8 {
    let mut bits = 0;
    let mut i = 0;
    while i < features.len() {
        bits |= features[i].bit();
        i += 1;
    }
    bits
}

pub fn set_run_inside(features: impl IntoIterator<Item = Feature>) {
    let bits = features.into_iter().fold(0, |bits, f| bits | f.bit());
    INSIDE.store(bits, Ordering::Relaxed);
}

pub fn runs_inside(feature: Feature) -> bool {
    INSIDE.load(Ordering::Relaxed) & feature.bit() != 0
}

pub fn job_dir(feature: Feature, dir: &Path) -> Cow<'_, Path> {
    if runs_inside(feature) {
        return Cow::Borrowed(dir);
    }
    windows_dir(dir).map_or(Cow::Borrowed(dir), Cow::Owned)
}

pub(super) fn direct_hop(hops: &[Hop]) -> Option<&Hop> {
    match hops {
        [hop] if hop.method() == WSL => Some(hop),
        _ => None,
    }
}

/// Windows shares cannot represent wrapped hops. Relative paths need the probed home directory.
pub fn windows_dir(dir: &Path) -> Option<PathBuf> {
    let name = RemoteName::parse(dir)?;
    let hop = direct_hop(name.hops())?;
    let path = if crate::path::is_posix_absolute(name.path()) {
        name.path().to_path_buf()
    } else {
        let (conn, _) = crate::remote::connection_of(dir)?;
        name.host_path(&conn.probe()?.home)
    };
    Some(share_path(hop.host(), &path))
}

pub fn share_path(distro: &str, path: &Path) -> PathBuf {
    let rest = path.to_string_lossy();
    let rest = rest
        .trim_start_matches('/')
        .trim_end_matches('/')
        .replace('/', "\\");
    PathBuf::from(format!("\\\\wsl.localhost\\{distro}\\{rest}"))
}

pub fn distro_of(dir: &Path) -> Option<String> {
    let name = RemoteName::parse(dir)?;
    let hop = name.hops().first()?;
    (hop.method() == WSL).then(|| hop.host().to_owned())
}

pub async fn default_distro() -> Option<String> {
    parse_default(&DETAILS.output().await.ok()?)
}

static DEFAULT: OnceLock<String> = OnceLock::new();

pub async fn session_default() -> Option<String> {
    cached_default(&DEFAULT, default_distro()).await
}

pub(crate) fn known_default() -> Option<String> {
    DEFAULT.get().cloned()
}

async fn cached_default(
    cache: &OnceLock<String>,
    read: impl Future<Output = Option<String>>,
) -> Option<String> {
    if let Some(found) = cache.get() {
        return Some(found.clone());
    }
    let found = read.await?;
    Some(cache.get_or_init(|| found).clone())
}

/// When `line_needs_default` is true, await `session_default` first or the hint is suppressed.
pub fn line_hint(feature: Feature, dir: &Path, line: &str) -> Option<String> {
    let default = DEFAULT.get()?;
    let distro = share_distro(&job_dir(feature, dir))?;
    shell::wsl_hint(line, &distro, || Some(default.clone()))
}

pub fn line_needs_default(feature: Feature, dir: &Path, line: &str) -> bool {
    DEFAULT.get().is_none()
        && shell::plain_wsl(line)
        && share_distro(&job_dir(feature, dir)).is_some()
        && offered()
}

fn share_distro(dir: &Path) -> Option<String> {
    let folder = shell::network_folder(&dir.to_string_lossy())?;
    share_parts(&folder).map(|(distro, _)| distro)
}

/// Look up the default before submitting the job to avoid blocking the shared spawner.
pub fn spawn_needs_default(cmd: &SpawnCommand) -> bool {
    (cfg!(windows) || stand_in().is_some())
        && DEFAULT.get().is_none()
        && ShellKind::of(&cmd.program) == ShellKind::Cmd
        && share_distro(&cmd.cwd).is_some()
        && shell::cmd_needs_wsl_default(&cmd.args)
        && offered()
}

pub fn parse_default(out: &[u8]) -> Option<String> {
    text(out).lines().find_map(|line| {
        let rest = trim_listing_line(line).strip_prefix('*')?;
        rest.split_whitespace().next().map(str::to_owned)
    })
}

fn trim_listing_line(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0')
}

static NAMES: Listing = Listing::new(["-l", "-q"]);

static DETAILS: Listing = Listing::new(["-l", "-v"]);

type Listed = Result<Bytes, (std::io::ErrorKind, Arc<str>)>;

struct Listing {
    args: [&'static str; 2],
    /// Only waiters own the run so dropping the last one stops `wsl.exe`.
    running: Mutex<Option<WeakShared<BoxFuture<'static, Listed>>>>,
}

impl Listing {
    const fn new(args: [&'static str; 2]) -> Self {
        Self {
            args,
            running: Mutex::new(None),
        }
    }

    async fn output(&self) -> std::io::Result<Bytes> {
        let run = self.join();
        run.await.map_err(|(kind, why)| std::io::Error::new(kind, &*why))
    }

    fn join(&self) -> Shared<BoxFuture<'static, Listed>> {
        let mut running = self.running.lock();
        if let Some(run) = running.as_ref().and_then(WeakShared::upgrade)
            && run.peek().is_none()
        {
            return run;
        }
        let args = self.args;
        let run = async move {
            run_listing(args)
                .await
                .map_err(|err| (err.kind(), Arc::from(err.to_string())))
        }
        .boxed()
        .shared();
        *running = run.downgrade();
        run
    }
}

/// Cancel the whole process tree. The system `wsl.exe` starts the installed one as a child.
async fn run_listing(args: [&'static str; 2]) -> std::io::Result<Bytes> {
    #[cfg(windows)]
    let cwd = crate::dirs::system_drive_root()?;
    #[cfg(not(windows))]
    let cwd = PathBuf::from("/");
    let out = crate::fs::ssh::run_program(SpawnCommand {
        program: program(),
        args: args.map(OsString::from).into(),
        cwd,
        env: std::env::vars_os().collect(),
        // Avoid a console flash.
        session: Session::New,
        raw_args: false,
    })
    .await?;
    if out.success() {
        Ok(out.stdout)
    } else {
        let ended = match out.status {
            ProcessExit::Code(code) => format!("exit code: {code}"),
            ProcessExit::Signal { .. } => "stopped".to_owned(),
        };
        Err(std::io::Error::other(format!(
            "wsl.exe {} failed ({ended}): {}",
            args.join(" "),
            text(&out.stderr).trim()
        )))
    }
}

pub fn run_in(hop: &Hop, dir: &Path, argv: &[OsString]) -> (OsString, Vec<OsString>) {
    let mut args = vec![OsString::from("-d"), OsString::from(hop.host())];
    if let Some(user) = hop.user() {
        args.extend([OsString::from("-u"), OsString::from(user)]);
    }
    args.extend([
        OsString::from("--cd"),
        dir.as_os_str().to_os_string(),
        OsString::from("--exec"),
    ]);
    args.extend(argv.iter().cloned());
    (program(), args)
}

pub fn distros() -> BoxFuture<'static, std::io::Result<Vec<String>>> {
    async { NAMES.output().await.map(|out| parse_distros(&out)) }.boxed()
}

pub fn parse_distros(out: &[u8]) -> Vec<String> {
    text(out)
        .lines()
        .map(trim_listing_line)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Older `wsl.exe` may emit UTF-16LE without a BOM. UTF-8 listings contain no NUL.
pub fn text(out: &[u8]) -> String {
    let bom = out.starts_with(&[0xff, 0xfe]);
    let ascii_unit = out
        .as_chunks::<2>()
        .0
        .iter()
        .any(|pair| pair[1] == 0 && pair[0].is_ascii());
    let wide = bom || (out.len() >= 2 && out.len().is_multiple_of(2) && ascii_unit);
    if !wide {
        return String::from_utf8_lossy(out).into_owned();
    }
    let units: Vec<u16> = out[if bom { 2 } else { 0 }..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    String::from_utf16_lossy(&units)
}

pub fn share_name(text: &str) -> Option<String> {
    let (distro, path) = share_parts(text)?;
    Some(format!("/{WSL}:{distro}:{path}"))
}

pub fn share_parts(text: &str) -> Option<(String, String)> {
    let text = share_with_slashes(text);
    let rest = text.strip_prefix("//")?;
    let (server, rest) = rest.split_once('/')?;
    if !is_wsl_server(server) {
        return None;
    }
    let (distro, path) = rest.split_once('/').unwrap_or((rest, ""));
    if distro.is_empty() || distro.contains([':', '|', '@', '#']) {
        return None;
    }
    let path = path.trim_end_matches('/');
    Some((distro.to_owned(), format!("/{path}")))
}

pub fn is_share_root(text: &str) -> bool {
    let text = share_with_slashes(text);
    let Some(server) = text.strip_prefix("//").map(|rest| rest.trim_end_matches('/')) else {
        return false;
    };
    is_wsl_server(server)
}

fn share_with_slashes(text: &str) -> String {
    text.strip_prefix(r"\\?\UNC\").map_or_else(
        || text.replace('\\', "/"),
        |rest| format!("//{}", rest.replace('\\', "/")),
    )
}

#[cfg(all(test, windows))]
struct Fixture(std::path::PathBuf);

#[cfg(all(test, windows))]
impl Fixture {
    fn claim(path: std::path::PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

#[cfg(all(test, windows))]
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("{}: {err}", self.0.display())
        }
    }
}

#[cfg(test)]
#[cfg(windows)]
#[path = "wsl_timings.rs"]
mod timings;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_distributions_share_is_its_remote_name() {
        assert_eq!(
            share_name(r"\\wsl.localhost\Debian\home\me\a.rs").as_deref(),
            Some("/wsl:Debian:/home/me/a.rs")
        );
        assert_eq!(
            share_name("//wsl$/Ubuntu-24.04/etc/").as_deref(),
            Some("/wsl:Ubuntu-24.04:/etc")
        );
        assert_eq!(
            share_name("//WSL.LocalHost/Debian").as_deref(),
            Some("/wsl:Debian:/")
        );
        assert_eq!(
            share_name(r"\\?\UNC\wsl.localhost\Debian\tmp").as_deref(),
            Some("/wsl:Debian:/tmp")
        );
        assert_eq!(
            share_name("//wsl.localhost/"),
            None,
            "the share's list of distributions"
        );
        assert_eq!(share_name("//server/share/x"), None);
        assert_eq!(share_name("C:/Users/me"), None);
        assert_eq!(share_name("/wsl:Debian:/x"), None);
    }

    #[test]
    fn a_terminal_runs_through_wsl_exe_in_its_folder() {
        let (_, args) = run_in(
            &Hop::new(WSL, Some("root"), "Debian", None),
            Path::new("/home/me/p"),
            &[OsString::from("/bin/bash"), OsString::from("-l")],
        );
        assert_eq!(
            args,
            [
                "-d",
                "Debian",
                "-u",
                "root",
                "--cd",
                "/home/me/p",
                "--exec",
                "/bin/bash",
                "-l"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn the_distributions_list_reads_as_utf16_or_utf8() {
        let localized: Vec<_> = "名前 状態\r\n* Debian 実行中\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(parse_default(&localized).as_deref(), Some("Debian"));
        let wide: Vec<u8> = "Debian\r\nUbuntu-24.04\r\n\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(parse_distros(&wide), ["Debian", "Ubuntu-24.04"]);
        let mut bom = vec![0xff, 0xfe];
        bom.extend_from_slice(&wide);
        assert_eq!(parse_distros(&bom), ["Debian", "Ubuntu-24.04"]);
        assert_eq!(parse_distros(b"Debian\nAlpine\n"), ["Debian", "Alpine"]);
        assert!(parse_distros(b"").is_empty());
        assert_eq!(
            text(&"Él".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()),
            "Él"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_distribution_lists_reads_and_saves_through_wsl_exe() {
        use std::path::{Path, PathBuf};
        use std::sync::Arc;

        use crate::fs::ssh::{RemoteName, SshConfig, SshVfs, as_remote, method, program_hosts};
        use crate::fs::{Bytes, FileKind, Owner, SaveRequest, Vfs};

        let Some(distro) = std::env::var("NED_TEST_WSL_DISTRO")
            .ok()
            .filter(|d| !d.is_empty())
        else {
            eprintln!("NED_TEST_WSL_DISTRO is not set: no distribution to test");
            return;
        };
        assert!(method(WSL).is_some(), "wsl.exe is offered here");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime");
        let list = program_hosts("/wsl:").expect("a program's hosts");
        let listed = rt.block_on(list()).expect("WSL listing");
        assert!(listed.contains(&distro), "{listed:?}");
        let vfs = SshVfs::new(SshConfig {
            rt: rt.handle().clone(),
            env: Arc::new(|| std::env::vars_os().collect()),
            control_dir: std::env::temp_dir().join("ned-wslvfs-unused"),
            events: Arc::new(|_| {}),
        });
        let dir = format!("/tmp/wslvfs-{}", std::process::id());
        let at = |rest: &str| PathBuf::from(format!("/wsl:{distro}:{dir}{rest}"));
        let share = PathBuf::from(format!(r"\\wsl.localhost\{distro}{}", dir.replace('/', r"\")));
        let _fixture = Fixture::claim(share).expect("new WSL directory");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let file = at("/a b.txt");
            rt.block_on(vfs.save(&file, Bytes::from_static(b"hello\n"), &SaveRequest::default()))
                .expect("a save");
            let names: Vec<_> = rt
                .block_on(vfs.list_dir(&at("")))
                .expect("a listing")
                .into_iter()
                .map(|e| e.name.to_string_lossy().into_owned())
                .collect();
            assert_eq!(names, ["a b.txt"]);
            assert_eq!(rt.block_on(vfs.read(&file)).expect("a read"), "hello\n");
            let stat = rt.block_on(vfs.stat(&file)).expect("a stat");
            assert_eq!(stat.kind, FileKind::File);
            assert!(matches!(stat.owner, Owner::Unix { .. }), "{:?}", stat.owner);
            assert_eq!(stat.mode & 0o600, 0o600, "Linux's own mode bits: {:o}", stat.mode);
            let share = format!(r"\\wsl.localhost\{distro}{}\a b.txt", dir.replace('/', r"\"));
            let named = as_remote(Path::new(&share)).into_owned();
            assert_eq!(named, file);
            assert_eq!(
                rt.block_on(vfs.read(&named)).expect("a read by its share"),
                "hello\n"
            );
            let joined = at("").join("a b.txt");
            assert_eq!(rt.block_on(vfs.read(&joined)).expect("a joined name"), "hello\n");
            let conn = vfs.connection(&RemoteName::parse(&file).expect("a name"));
            let out = rt
                .block_on(conn.exec(&["uname".into(), "-s".into()], None, &[]))
                .expect("a command");
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Linux");
            let home = PathBuf::from(format!("/wsl:{distro}:~/"));
            let stat = rt.block_on(vfs.stat(&home)).expect("the home");
            assert_eq!(stat.kind, FileKind::Dir);
            let tilde = PathBuf::from(format!("/wsl:{distro}:~"));
            let absolute = vfs.absolute(&tilde).expect("the home's name");
            assert_eq!(vfs.absolute(&home).expect("the home's name"), absolute);
            let shown = absolute.to_string_lossy().into_owned();
            assert!(!shown.contains('\\'), "{shown}");
        }));

        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}
