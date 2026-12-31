// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal child environments, theme updates and OSC permissions.
//! The engine refuses clipboard reads. Rate-limit writes before asking for consent.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, CancelToken, TermId, ViewId, WireId};
use ned_core::clipboard;
use ned_core::face::check::ANSI_ROLES;
use ned_core::face::{self, FaceSpec, ThemeKind};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::option::{OptType, opt};
use ned_core::project::config;
use ned_core::prompt::choice;
use ned_core::prompt::notify::{Action, Level, Notification, notify};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskHandle, TaskScope};
use ned_core::value::{Callback, Value};
use ned_core::{AsyncCx, Cx, Editor};
use ned_display::{Rgba, Style};
use ned_platform::env::shell::{self, ShellKind};
use ned_proc::{ChildContext, JobIo, JobSpec, KillPolicy, Owner, PtyProfile, Session};
use ned_vt::{
    ColorScheme, DEFAULT_SCROLLBACK_BYTES, Effects, Rgb, TermColors, TermConfig, TermSize, TerminalBackend,
};

use crate::manager::{self, TermKind, TermSpec};
use crate::pty_handler::pty_size;
use crate::record::TerminalShared;

ned_core::declare_options! {
    /// The scrollback each terminal keeps, in bytes.
    /// ≈ 8.6 per cell: the default holds 100 000 lines up to ≈ 160 columns, fewer in wider terminals; a
    /// terminal created after a change gets the new cap.
    pub SCROLLBACK_BYTES: usize = "terminal.scrollback_bytes", default DEFAULT_SCROLLBACK_BYTES,
        scopes GLOBAL | MODE | PROJECT | BUFFER, unit Bytes;
    /// Choose the shell to start when you open an interactive terminal. You can include arguments
    /// and quote a path containing spaces. On Linux and macOS, the default is `$SHELL`, or `/bin/sh` if unset.
    /// On Windows, ned tries `pwsh`, Windows PowerShell, `%ComSpec%`, then `cmd.exe`.
    /// When this option is empty, `ned.env.set` can override that default (`SHELL` or `ComSpec`).
    /// In `init.lua`: `ned.opt.terminal.shell = "/usr/bin/fish"`.
    pub SHELL: Arc<str> = "terminal.shell", default Arc::from(""), scopes GLOBAL | PROJECT,
        example Arc::from("/usr/bin/fish");
    /// What OSC 52 clipboard writes from a terminal's program do: `allow`, `ask` or `deny`.
    pub OSC52: Arc<str> = "terminal.osc52", default Arc::from("allow"), scopes GLOBAL | MODE | PROJECT | BUFFER,
        type OptType::Enum(Arc::from([Arc::from("allow"), Arc::from("ask"), Arc::from("deny")]));
}

const NED_TERMINAL: &str = "NED_TERMINAL";

/// The variable that hands a terminal's children the grant ned-api issued it.
const NED_TOKEN: &str = "NED_TOKEN";

const CLIPBOARD_INTERVAL: Duration = Duration::from_millis(500);

const NOTIFY_INTERVAL: Duration = Duration::from_secs(2);

const TITLE_CHARS: usize = 80;
const BODY_CHARS: usize = 240;

const TERM_FACE: &str = "term";

/// The faces of ANSI colours 0–15 in the order of the theme's roles ([`ANSI_ROLES`]).
const ANSI_FACES: [&str; 16] = [
    "ansi-color-black",
    "ansi-color-red",
    "ansi-color-green",
    "ansi-color-yellow",
    "ansi-color-blue",
    "ansi-color-magenta",
    "ansi-color-cyan",
    "ansi-color-white",
    "ansi-color-bright-black",
    "ansi-color-bright-red",
    "ansi-color-bright-green",
    "ansi-color-bright-yellow",
    "ansi-color-bright-blue",
    "ansi-color-bright-magenta",
    "ansi-color-bright-cyan",
    "ansi-color-bright-white",
];

/// Default theme colours when neither face nor role is set.
const FOREGROUND: Rgb = Rgb::new(0xc8, 0xc8, 0xd5);
const BACKGROUND: Rgb = Rgb::new(0x18, 0x18, 0x18);
const CURSOR: Rgb = Rgb::new(0xf0, 0xca, 0x54);

/// The default theme repeats ANSI 0–7 for 8–15.
const ANSI: [Rgb; 8] = [
    Rgb::new(0x48, 0x48, 0x48),
    Rgb::new(0xee, 0x60, 0x60),
    Rgb::new(0x87, 0xbc, 0x61),
    Rgb::new(0xf0, 0xca, 0x54),
    Rgb::new(0x96, 0xa6, 0xc8),
    Rgb::new(0x9e, 0x95, 0xc7),
    Rgb::new(0x95, 0xa9, 0x9f),
    Rgb::new(0xc8, 0xc8, 0xd5),
];

/// The 256-colour palette: the theme's ANSI colours `ansi`, then xterm's colour cube and grey ramp.
fn palette(ansi: &[Rgb; 16]) -> Box<[Rgb; 256]> {
    let mut colors = Box::new([Rgb::new(0, 0, 0); 256]);
    for (i, slot) in colors.iter_mut().enumerate() {
        *slot = match i {
            0..16 => ansi[i],
            16..232 => {
                let level = |v: usize| if v == 0 { 0 } else { 55 + 40 * v as u8 };
                let n = i - 16;
                Rgb::new(level(n / 36), level(n / 6 % 6), level(n % 6))
            }
            _ => {
                let grey = 8 + 10 * (i - 232) as u8;
                Rgb::new(grey, grey, grey)
            }
        };
    }
    colors
}

pub fn theme_colors(ed: &mut Editor) -> (TermColors, ColorScheme) {
    // Binds the configured theme if none is bound yet (a terminal started before the first frame).
    face::realizer(ed);
    let fg = |style: &Style| Some(style.fg);
    let bg = |style: &Style| style.bg;
    let mut ansi = [Rgb::new(0, 0, 0); 16];
    for (i, slot) in ansi.iter_mut().enumerate() {
        *slot = themed(ed, ANSI_FACES[i], fg, ANSI_ROLES[i], ANSI[i % 8]);
    }
    let colors = TermColors {
        foreground: Some(themed(ed, TERM_FACE, fg, "fg", FOREGROUND)),
        background: Some(themed(ed, TERM_FACE, bg, "bg", BACKGROUND)),
        cursor: Some(themed(ed, "cursor", bg, "cursor", CURSOR)),
        palette: Some(palette(&ansi)),
    };
    let scheme = match face::theme_kind(ed) {
        ThemeKind::Light => ColorScheme::Light,
        ThemeKind::Dark => ColorScheme::Dark,
    };
    (colors, scheme)
}

fn themed(ed: &mut Editor, name: &str, pick: fn(&Style) -> Option<Rgba>, role: &str, fallback: Rgb) -> Rgb {
    let faced = face::resolve_dotted(ed, name)
        .and_then(|id| face::face_style(ed, id))
        .and_then(|(style, _)| pick(&style));
    faced
        .or_else(|| face::palette_color(ed, role))
        .map_or(fallback, |c| Rgb::new(c.r, c.g, c.b))
}

#[derive(Default)]
struct Given {
    changes: Option<u64>,
    theme: Option<(TermColors, ColorScheme)>,
    failed: HashMap<BufferId, (ned_base::JobId, u64)>,
}

impl Given {
    /// For an unchanged theme, retry a failed update only after that program produces more output.
    fn apply(
        &mut self,
        same: bool,
        terminals: Vec<(BufferId, Arc<TerminalShared>)>,
        mut set: impl FnMut(&Arc<TerminalShared>) -> bool,
    ) {
        let previous = std::mem::take(&mut self.failed);
        for (b, shared) in terminals {
            let now = (shared.job(), shared.content_seq());
            let failed = previous.get(&b);
            if same && failed.is_none_or(|(job, _)| *job != now.0) {
                continue;
            }
            if (same && failed == Some(&now)) || !set(&shared) {
                self.failed.insert(b, now);
            }
        }
    }
}

fn follow_theme(cx: &mut Cx<'_>) {
    let ed = cx.editor();
    if manager::buffers(ed).is_empty() {
        return;
    }
    let changes = face::changes(ed);
    if ed.ext.get::<Given>().is_some_and(|given| {
        given.changes == Some(changes)
            && given.failed.iter().all(|(&b, &(job, seq))| {
                manager::entry(ed, b)
                    .is_some_and(|entry| entry.shared.job() == job && entry.shared.content_seq() == seq)
            })
    }) {
        return;
    }
    let theme = theme_colors(ed);
    // Binding the configured theme is a change too.
    let changes = face::changes(ed);
    let given = ed.ext.get_or_default::<Given>();
    given.changes = Some(changes);
    let same = given.theme.as_ref() == Some(&theme);
    if same && given.failed.is_empty() {
        return;
    }
    let terminals = manager::terminals(ed);
    let given = ed.ext.get_or_default::<Given>();
    given.apply(same, terminals, |shared| recolor(shared, &theme));
    given.theme = Some(theme);
}

/// Mode 2031 subscribers need to hear about scheme changes.
fn recolor(shared: &Arc<TerminalShared>, (colors, scheme): &(TermColors, ColorScheme)) -> bool {
    let mut effects = Effects::default();
    let set = shared.with_backend(|vt| {
        vt.set_color_scheme(Some(*scheme), &mut effects);
        vt.set_colors(colors)
    });
    if let Err(err) = &set {
        tracing::warn!(target: "ned_term", %err, "a terminal refused the theme's colours");
    }
    shared.reply(&effects.replies);
    shared.wake_ui();
    set.is_ok()
}

pub(crate) fn engine_config(ed: &mut Editor, b: BufferId, size: TermSize) -> TermConfig {
    let (colors, scheme) = theme_colors(ed);
    TermConfig {
        size,
        scrollback_bytes: opt(ed, SCROLLBACK_BYTES, b, ViewId::default()),
        colors,
        color_scheme: Some(scheme),
        ..TermConfig::default()
    }
}

#[derive(Clone)]
pub(crate) struct Launch {
    pub(crate) program: OsString,
    args: Vec<OsString>,
    pub(crate) cwd: PathBuf,
}

impl Launch {
    pub(crate) fn resolve(cx: &mut Cx<'_>, b: BufferId, spec: &TermSpec) -> Self {
        let cwd = spec.job_dir().into_owned();
        let remote;
        let argv = if spec.user_shell() && ned_platform::remote::wsl::distro_of(&cwd).is_some() {
            remote = ned_platform::remote::process::login_shell();
            &remote
        } else {
            &spec.argv
        };
        let (program, args) = match argv.split_first() {
            Some((program, args)) => (program.clone(), args.to_vec()),
            None => shell(cx, b),
        };
        Self { program, args, cwd }
    }

    pub(crate) fn command_line(&self) -> String {
        std::iter::once(&self.program)
            .chain(&self.args)
            .map(|word| word.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(crate) fn direct_wsl(&self) -> Option<shell::WslShell> {
        if ned_platform::RUNNING_ON_WINDOWS
            && !ned_platform::fs::ssh::is_remote(&self.cwd)
            && shell::program_name(&self.program.to_string_lossy()).eq_ignore_ascii_case("wsl")
        {
            return shell::wsl_shell(&self.args);
        }
        None
    }
}

pub fn shell(cx: &mut Cx<'_>, b: BufferId) -> (OsString, Vec<OsString>) {
    let configured = opt(cx.editor(), SHELL, b, ViewId::default());
    match ned_platform::env::shell::split(&configured) {
        Ok(words) => {
            let mut words = words.into_iter();
            if let Some(shell) = words.next().map(OsString::from) {
                // cmd reads its command line as is (`ShellKind::raw_args`), so an argument with
                // whitespace needs quotes again after splitting.
                let raw = ShellKind::of(&shell).raw_args();
                let arg = |word: String| {
                    if raw && word.contains(char::is_whitespace) {
                        OsString::from(format!("\"{}\"", word.replace('"', "\"\"")))
                    } else {
                        OsString::from(word)
                    }
                };
                return (shell, words.map(arg).collect());
            }
        }
        Err(err) => cx.editor().message(format!(
            "terminal.shell: {err}, so the terminal runs the default shell"
        )),
    }
    (ned_core::shell::terminal_from_env(&cx.services().env), Vec::new())
}

fn context(kind: &TermKind) -> ChildContext {
    match kind {
        TermKind::Agent(_) => ChildContext::Agent,
        TermKind::AsyncShell => ChildContext::Job,
        TermKind::Shell | TermKind::Command => ChildContext::Term,
        TermKind::Login => ChildContext::Login,
    }
}

/// Rebuild on restart to pick up the current environment and grid size.
pub(crate) fn job_spec(
    cx: &mut Cx<'_>,
    b: BufferId,
    id: TermId,
    spec: &TermSpec,
    launch: &Launch,
    size: TermSize,
    token: Option<&str>,
) -> JobSpec {
    let mut extra_env = Vec::new();
    if spec.kind == TermKind::Shell {
        // NED_AGENT names a launched job. An editor started by an agent must not
        // pass that agent's identity to every command in a new interactive shell.
        extra_env.push((OsString::from(crate::manager::AGENT_HINT), None));
    }
    extra_env.extend(config::environment(cx.editor(), &spec.cwd));
    extra_env.push((
        OsString::from(NED_TERMINAL),
        Some(OsString::from(format!("t{}", id.to_wire()))),
    ));
    if let Some(token) = token {
        extra_env.push((OsString::from(NED_TOKEN), Some(OsString::from(token))));
    }
    extra_env.extend_from_slice(&spec.env);
    JobSpec {
        program: launch.program.clone(),
        args: launch.args.clone(),
        cwd: launch.cwd.clone(),
        context: context(&spec.kind),
        extra_env,
        io: JobIo::Pty {
            size: pty_size(size),
            profile: PtyProfile::Xterm256,
        },
        input: None,
        label: launch.command_line(),
        session: Session::New,
        owner: Owner::Buffer(b),
        kill: KillPolicy::terminal(),
        cancel: CancelToken::detached(),
        query_on_exit: false,
    }
}

#[derive(Default)]
struct Limits(HashMap<BufferId, Limit>);

#[derive(Default)]
struct Limit {
    clipboard: Option<Instant>,
    notification: Option<Instant>,
    pending_copy: Option<TaskHandle>,
}

pub(crate) fn forget(ed: &mut Editor, b: BufferId) {
    if let Some(limits) = ed.ext.get_mut::<Limits>()
        && let Some(limit) = limits.0.remove(&b)
        && let Some(pending) = limit.pending_copy
    {
        pending.cancel();
    }
}

fn admit(cx: &mut Cx<'_>, b: BufferId, notifying: bool) -> bool {
    let now = cx.services().clock.now();
    let limits = cx.editor().ext.get_or_default::<Limits>();
    let limit = limits.0.entry(b).or_default();
    let (last, interval) = if notifying {
        (&mut limit.notification, NOTIFY_INTERVAL)
    } else {
        (&mut limit.clipboard, CLIPBOARD_INTERVAL)
    };
    if last.is_some_and(|at| now < at + interval) {
        return false;
    }
    *last = Some(now);
    true
}

pub(crate) fn clipboard_write(cx: &mut Cx<'_>, b: BufferId, text: &Arc<str>) {
    let policy = opt(cx.editor(), OSC52, b, ViewId::default());
    if &*policy != "deny" && !admit(cx, b, false) {
        return;
    }
    // Consent belongs to one write. Even equal-sized replacements need a fresh display and key.
    if let Some(limit) = cx.editor().ext.get_or_default::<Limits>().0.get_mut(&b)
        && let Some(previous) = limit.pending_copy.take()
    {
        previous.cancel();
    }
    if &*policy == "deny" {
        return;
    }
    let name = manager::buffer_label(cx.editor(), b);
    let text = Arc::clone(text);
    if &*policy == "ask" {
        let pending = cx.spawn(TaskScope::Detached, "terminal-osc52-ask", move |core| {
            Box::pin(async move {
                let allowed = confirm_copy(&core, &name, &text).await;
                let _ = core.update(|cx| {
                    if let Some(limit) = cx.editor().ext.get_or_default::<Limits>().0.get_mut(&b) {
                        limit.pending_copy = None;
                        if allowed && &*opt(cx.editor(), OSC52, b, ViewId::default()) != "deny" {
                            accept_copy(cx, name, text);
                        }
                    }
                });
            })
        });
        cx.editor()
            .ext
            .get_or_default::<Limits>()
            .0
            .entry(b)
            .or_default()
            .pending_copy = Some(pending);
    } else {
        accept_copy(cx, name, text);
    }
}

/// Queues the read and write in the same turn. Only the Undo action needs the old clipboard's reply.
fn accept_copy(cx: &mut Cx<'_>, name: Arc<str>, text: Arc<str>) {
    let previous = clipboard::read_for_undo(cx);
    kill_new(cx, KillEntry::text(Arc::clone(&text)));
    cx.spawn(TaskScope::Detached, "terminal-osc52", move |core| {
        Box::pin(async move {
            let previous = previous.await;
            let _ = core.update(|cx| notify(cx, copied(&name, &text, previous)));
        })
    });
}

async fn confirm_copy(core: &AsyncCx, name: &str, text: &str) -> bool {
    let question = format!(
        "{name} wants to copy {} to the clipboard; allow? ",
        size_label(text)
    );
    let cancel = core.work_cancel().unwrap_or_else(CancelToken::detached);
    choice::ask_when_idle(core, &cancel, "terminal-osc52-ask", async |asker| {
        choice::trusts(core, asker, &question).await
    })
    .await
    .unwrap_or(false)
}

fn copied(name: &str, text: &str, previous: Option<clipboard::ClipboardUndo>) -> Notification {
    let actions = previous
        .into_iter()
        .map(|previous| Action {
            label: Arc::from("undo"),
            run: Callback::Rust(Rc::new(move |cx, _| {
                previous.restore(cx);
                Ok(Value::Nil)
            })),
        })
        .collect();
    Notification {
        text: Arc::from(format!("{name} copied {} to the clipboard", size_label(text))),
        level: Level::Info,
        actions,
        sticky: false,
        echo_once: false,
    }
}

fn size_label(text: &str) -> String {
    let bytes = text.len();
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// ConEmu also uses OSC 9 for commands. Only notification text belongs here.
pub(crate) fn notification(cx: &mut Cx<'_>, b: BufferId, title: &str, body: &str) {
    if !admit(cx, b, true) {
        return;
    }
    let name = manager::buffer_label(cx.editor(), b);
    let (title, body) = (clean(title, TITLE_CHARS), clean(body, BODY_CHARS));
    let text = match (title.is_empty(), body.is_empty()) {
        (true, _) => format!("{name}: {body}"),
        (false, true) => format!("{name}: {title}"),
        (false, false) => format!("{name}: {title} — {body}"),
    };
    notify(cx, Notification::info(&text));
}

fn clean(text: &str, limit: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(limit).collect()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    let default = reg.editor().reg.faces.id("default");
    reg.face(
        TERM_FACE,
        FaceSpec {
            inherit: default.into_iter().collect(),
            ..FaceSpec::default()
        },
    );
    reg.background("term.theme", follow_theme);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_terminal_runs_outside_the_context_of_terminals_and_agents() {
        assert_eq!(context(&TermKind::Login), ChildContext::Login);
        assert_eq!(context(&TermKind::Agent("codex".into())), ChildContext::Agent);
    }

    #[test]
    fn a_later_clipboard_write_replaces_the_request_and_uses_the_current_policy() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_core::option::{OptScope, SetRequest, Source, store};
        use ned_core::prompt::buffer::innermost;

        let b = BufferId::default();
        let policy = |h: &mut Harness, name: &str| {
            h.update(|cx| {
                let option = cx.editor().reg.options.id(OSC52.name).expect("clipboard policy");
                store::set_now(
                    cx,
                    SetRequest {
                        option,
                        scope: OptScope::Global,
                        value: Some(Value::from(name)),
                        source: Source::Session,
                    },
                )
            })
            .expect("set policy");
        };
        let question = |h: &mut Harness| {
            h.update(|cx| {
                let ed = cx.editor();
                innermost(ed, ed.focused_frame()?)
            })
        };
        for next in ["ask", "allow", "deny"] {
            let mut h = Harness::new(HarnessOpts::default()).expect("editor");
            policy(&mut h, "ask");
            h.update(|cx| clipboard_write(cx, b, &Arc::from("A")));
            let first = question(&mut h).expect("first request");
            h.update(|cx| clipboard_write(cx, b, &Arc::from("too soon")));
            assert_eq!(question(&mut h), Some(first));
            h.advance(CLIPBOARD_INTERVAL + Duration::from_millis(1));
            policy(&mut h, next);
            h.update(|cx| clipboard_write(cx, b, &Arc::from("B")));
            if next == "ask" {
                assert_ne!(question(&mut h).expect("new request"), first);
                h.keys("M-y");
                assert!(h.update(|cx| cx.editor().kill.is_empty()));
                h.advance(choice::REST).keys("M-y");
            }
            assert_eq!(question(&mut h), None);
            let ring = h.update(|cx| cx.editor().kill.iter().map(KillEntry::joined).collect::<Vec<_>>());
            if next == "deny" {
                assert!(ring.is_empty());
            } else {
                assert_eq!(ring, [Arc::from("B")]);
            }
        }
    }

    #[test]
    fn a_late_clipboard_reply_cannot_overwrite_a_later_copy() {
        use ned_app::headless::{Harness, HarnessOpts};
        use ned_display::{ClipRequest, ClipSelection, UiMsg, clipboard_channel};

        let mut h = Harness::new(HarnessOpts::default()).expect("editor");
        let (client, requests) = clipboard_channel();
        h.send(UiMsg::Clipboard(client));
        h.update(|cx| clipboard_write(cx, BufferId::default(), &Arc::from("agent")));
        let Some(ClipRequest::Read {
            before_write: true,
            reply,
            ..
        }) = requests.try_recv()
        else {
            panic!("the copy must snapshot the clipboard before writing");
        };
        h.update(|cx| kill_new(cx, KillEntry::text("later")));
        reply.send(Ok("before".to_owned())).expect("read is pending");
        h.wait_for(
            |h| h.buffer("Messages").contains("copied 5 B"),
            Duration::from_secs(5),
        )
        .expect("the reply reached the copy notification");

        let mut writes = Vec::new();
        while let Some(request) = requests.try_recv() {
            if let ClipRequest::Write {
                selection: ClipSelection::Clipboard,
                text,
                ..
            } = request
            {
                writes.push(text);
            }
        }
        assert_eq!(writes, [Arc::from("agent"), Arc::from("later")]);
        let ring = h.update(|cx| cx.editor().kill.iter().map(KillEntry::joined).collect::<Vec<_>>());
        assert_eq!(ring, [Arc::from("later"), Arc::from("agent")]);
    }
}
