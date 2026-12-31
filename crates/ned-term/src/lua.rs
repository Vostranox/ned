// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua bindings for `ned.terminal`. Dropping a wait schedules removal of its subscription.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ned_base::BufferId;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};
use ned_display::{KeyInput, TermState};
use ned_lua::LuaModule;
use ned_lua::api::buffer::Buffer;
use ned_lua::error::from_kinded;
use ned_lua::mlua::chunk::ChunkMode;
use ned_lua::mlua::{self, Lua, Table, UserData, UserDataMethods};
use ned_lua::module::{cancellable, task_cancel};
use ned_vt::PromptKind;
use tokio::sync::Notify;

use crate::api::{self, OutputScan, Scope};
use crate::manager::{self, Placement, Subscribed, TermInput, TermKind, TermListener, TermSpec};
use crate::placement;
use crate::record::TermEvent;
use crate::state::{CHAR, CHAR_MAP, COPY, PASSTHROUGH};

const STUBS: &str = r#"
class ned.Terminal -- A terminal buffer's program (`ned.terminal.open`).
fn ned.Terminal:name(): string -- Its current buffer name.
fn ned.Terminal:rename(name: string): string -- Renames its buffer. An empty name restores automatic naming.
fn ned.Terminal:buffer(): ned.Buffer -- Its buffer.
fn ned.Terminal:send_text(text: string) -- Pastes text into the program, bracketed when it asked; no Enter.
fn ned.Terminal:send_keys(keys: string|string[]) -- Sends keys ("C-c <up> RET", or a list of them), encoded for the program's keyboard mode.
afn ned.Terminal:run(command: string, opts?: {cwd?: string, clear?: boolean, timeout_ms?: integer}): {exit?: integer, output?: string} -- Runs a command at the idle prompt (in `cwd`, on a cleared screen with `clear`) and waits for the shell's OSC 133 D; `output` is what the command printed.
afn ned.Terminal:cd(dir: string) -- Changes the directory at the idle prompt.
afn ned.Terminal:read(opts?: {source?: "visible"|"recent"|"recent-unwrapped"|"last-output"|"all", lines?: integer}): string -- The screen, the last `lines` rows (80), the last command's output or the whole history; soft wraps joined except in `recent`.
afn ned.Terminal:wait_output(opts: {text?: string, regex?: string, timeout_ms?: integer, source?: "visible"|"recent"|"recent-unwrapped"|"last-output"|"all", lines?: integer}): boolean -- Whether a line of the output shows the text within the time. The first scan reads `source` (`recent-unwrapped`, the last `lines` rows (80), by default), later scans each new or changed line; `visible` reads the live screen, also while the window shows history.
fn ned.Terminal:on(event: "exit"|"cwd"|"title"|"bell"|"prompt"|"command_done", fn: fun(ev: table)): any -- Subscribes to the terminal's events (`ned.on`).
fn ned.Terminal:state(): "char"|"copy"|"passthrough"|"exited" -- Its state.
fn ned.Terminal:activity(): {state: "idle"|"running"|"finished", command?: string, elapsed_ms?: integer, exit?: integer} -- The current shell command or retained result. Elapsed time stops at completion.
fn ned.Terminal:set_state(state: "char"|"copy"|"passthrough") -- Switches its state.
fn ned.Terminal:kill() -- Kills its buffer, ending its processes: on Unix SIGHUP, SIGTERM, SIGKILL 250 ms apart, as long as one is left.
fn ned.terminal.open(spec?: {cmd?: string[]|string, cwd?: string, name?: string, placement?: "popup"|"window"|"tab"|"hidden", env?: table<string, string>, initial_state?: "char"|"copy"|"passthrough"}): ned.Terminal -- Starts a terminal. `name` sets the whole buffer name. Omit `cmd` for a shell.
fn ned.terminal.list(): ned.Terminal[] -- Every terminal, oldest first.
fn ned.terminal.target(): ned.Terminal? -- The running terminal that `terminal.send_region`, `terminal.cd`, `terminal.insert_screen`, `terminal.insert_history` and `terminal.dir` use from the focused window while `terminal.target` is `ned`: with `terminal.default_target` set, the project's terminal launched with that name (even after a buffer rename), else `nil`; without it, one shown in the tab, else the one typed into last. Terminals started as agents are left out. A shell where you started an agent is not, but without `terminal.default_target`, `terminal.send_region` and `terminal.cd` look for another one while the agent runs. `nil` when none matches.
fn ned.terminal.of(buffer: ned.Buffer): ned.Terminal? -- The terminal of a buffer.
fn ned.terminal.keys.reserve(bindings: table<string, ned.Binding|{send: string}|{map: string}>): ned.Handle -- Makes chords ned's in char state (the `terminal-input` map): a command, keys to send instead, or a prefix map.
"#;

/// Use `ned.keymap` so reserved keys belong to the configuration that bound them.
const KEYS: &str = r#"
local terminal, map = ...
terminal.keys = {}
function terminal.keys.reserve(bindings)
  local spec = {}
  for chord, binding in pairs(bindings) do
    if type(binding) == "table" and binding.send ~= nil then
      spec[chord] = { cmd = "terminal.send", args = { binding.send } }
    elseif type(binding) == "table" and binding.map ~= nil then
      spec[chord] = ned.keymap.ref(binding.map)
    else
      spec[chord] = binding
    end
  end
  return ned.keymap.set_many(map, spec)
end
"#;

const DEFAULT_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Terminal(BufferId);

fn door(lua: &Lua) -> mlua::Result<AsyncCx> {
    ned_lua::module::core(lua)
}

fn update<R>(lua: &Lua, f: impl FnOnce(&mut Cx<'_>) -> Result<R, CmdError>) -> mlua::Result<R> {
    door(lua)?.update(f).map_err(from_kinded)?.map_err(from_kinded)
}

fn listen(lua: &Lua, b: BufferId, listener: TermListener) -> mlua::Result<Subscribed> {
    update(lua, |cx| Subscribed::start(cx, b, listener))
}

fn state_name(state: TermState) -> &'static str {
    match state {
        TermState::Char => CHAR,
        TermState::Copy => COPY,
        TermState::Passthrough => PASSTHROUGH,
        TermState::Exited => "exited",
    }
}

/// A state Lua can request. `exited` is reported by `t:state()` but cannot be set by name.
fn named_state(name: &str) -> mlua::Result<TermState> {
    match name {
        CHAR => Ok(TermState::Char),
        COPY => Ok(TermState::Copy),
        PASSTHROUGH => Ok(TermState::Passthrough),
        _ => Err(mlua::Error::runtime(format!("no terminal state `{name}`"))),
    }
}

fn event_name(event: &str) -> mlua::Result<&'static str> {
    Ok(match event {
        "exit" => "terminal.exited",
        "cwd" => "terminal.cwd_changed",
        "title" => "terminal.title_changed",
        "bell" => "terminal.bell",
        "prompt" => "terminal.prompt",
        "command_done" => "terminal.command_done",
        _ => return Err(mlua::Error::runtime(format!("no terminal event `{event}`"))),
    })
}

fn source(opts: Option<&Table>, default: &str) -> mlua::Result<Scope> {
    let (name, lines) = match opts {
        Some(opts) => (
            opts.get::<Option<String>>("source")?,
            opts.get::<Option<u32>>("lines")?,
        ),
        None => (None, None),
    };
    let name = name.as_deref().unwrap_or(default);
    Scope::named(name, lines).ok_or_else(|| mlua::Error::runtime(format!("no source `{name}`")))
}

fn open(lua: &Lua, spec: Option<Table>) -> mlua::Result<Terminal> {
    let spec = spec.unwrap_or(lua.create_table()?);
    let argv: Vec<OsString> = match spec.get::<mlua::Value>("cmd")? {
        mlua::Value::Nil => Vec::new(),
        mlua::Value::String(command) => {
            ned_core::shell::words("ned.terminal.open: cmd", &command.to_str()?).map_err(from_kinded)?
        }
        mlua::Value::Table(words) => words
            .sequence_values::<String>()
            .map(|w| w.map(OsString::from))
            .collect::<mlua::Result<_>>()?,
        _ => {
            return Err(mlua::Error::runtime(
                "ned.terminal.open: cmd is a string or a list",
            ));
        }
    };
    let placement = match spec.get::<Option<String>>("placement")? {
        None => Placement::Popup,
        Some(name) => {
            placement::named(&name).ok_or_else(|| mlua::Error::runtime(format!("no placement `{name}`")))?
        }
    };
    let state = match spec.get::<Option<String>>("initial_state")? {
        None => TermState::Char,
        Some(name) => named_state(&name)?,
    };
    let mut env = Vec::new();
    if let Some(vars) = spec.get::<Option<Table>>("env")? {
        for pair in vars.pairs::<String, String>() {
            let (name, value) = pair?;
            env.push((OsString::from(name), Some(OsString::from(value))));
        }
    }
    let cwd = spec.get::<Option<String>>("cwd")?.map(PathBuf::from);
    let name = spec.get::<Option<String>>("name")?;
    let kind = if argv.is_empty() {
        TermKind::Shell
    } else {
        TermKind::Command
    };
    let b = update(lua, |cx| {
        let cwd = cwd.unwrap_or_else(|| current_dir(cx));
        let name_default = manager::default_name(&argv);
        manager::spawn_named(
            cx,
            TermSpec {
                name: name_default,
                kind,
                argv,
                cwd,
                env,
                placement,
                state,
                follow: state == TermState::Copy,
            },
            name.as_deref(),
        )
    })?;
    Ok(Terminal(b))
}

fn current_dir(cx: &mut Cx<'_>) -> PathBuf {
    let ed = cx.editor();
    ed.focused_frame()
        .and_then(|f| ed.focused_view(f))
        .map(|v| ned_core::view::buffer_dir(ed, v))
        .unwrap_or_default()
}

fn list(lua: &Lua, (): ()) -> mlua::Result<Vec<Terminal>> {
    door(lua)?
        .read(|r| {
            manager::buffers(r.editor())
                .iter()
                .map(|&b| Terminal(b))
                .collect()
        })
        .map_err(from_kinded)
}

fn target(lua: &Lua, (): ()) -> mlua::Result<Option<Terminal>> {
    door(lua)?
        .read(|r| {
            let ed = r.editor();
            let view = ed.focused_frame().and_then(|f| ed.focused_view(f))?;
            api::target(ed, view).map(Terminal)
        })
        .map_err(from_kinded)
}

fn of(lua: &Lua, buffer: mlua::UserDataRef<Buffer>) -> mlua::Result<Option<Terminal>> {
    let b = buffer.id();
    door(lua)?
        .read(|r| manager::terminal(r.editor(), b).map(|_| Terminal(b)))
        .map_err(from_kinded)
}

async fn wait_output(lua: Lua, b: BufferId, opts: Table) -> mlua::Result<bool> {
    let pattern = match (
        opts.get::<Option<String>>("text")?,
        opts.get::<Option<String>>("regex")?,
    ) {
        (_, Some(re)) => regex::Regex::new(&re).map_err(|err| mlua::Error::runtime(err.to_string()))?,
        (Some(text), None) => {
            regex::Regex::new(&regex::escape(&text)).map_err(|err| mlua::Error::runtime(err.to_string()))?
        }
        (None, None) => return Err(mlua::Error::runtime("wait_output needs `text` or `regex`")),
    };
    let scope = source(Some(&opts), "recent-unwrapped")?;
    let limit = timeout(opts.get("timeout_ms")?);
    let core = door(&lua)?;
    let cancel = task_cancel(&lua)?;
    let shared = core
        .read(|r| manager::terminal(r.editor(), b))
        .map_err(from_kinded)?
        .ok_or_else(|| from_kinded(manager::not_terminal()))?;
    let output = Rc::new(Notify::new());
    let woken = Rc::clone(&output);
    let _listening = listen(
        &lua,
        b,
        Rc::new(move |_, _, event| {
            if matches!(event, TermEvent::Output { .. } | TermEvent::Exited(_)) {
                woken.notify_one();
            }
        }),
    )?;
    let mut scan = OutputScan::new(Arc::clone(&shared), pattern, scope);
    let found = tokio::time::timeout(limit, async {
        loop {
            // An exit racing the scan still needs a last pass over its final output.
            let final_pass = shared.exited() || shared.closed.is_cancelled();
            let (matched, next) = api::scan_step(&core, scan).await.map_err(from_kinded)?;
            if matched || final_pass {
                return Ok::<bool, mlua::Error>(matched);
            }
            scan = next;
            tokio::select! {
                () = output.notified() => {}
                () = shared.closed.cancelled() => {}
            }
        }
    });
    cancellable(&cancel, found).await?.unwrap_or(Ok(false))
}

fn timeout(ms: Option<u64>) -> Duration {
    ms.map_or(DEFAULT_WAIT, Duration::from_millis)
}

/// The shell may end in the same turn that it reports the command's status.
fn completed(done: &mut Option<Option<i32>>, number: u64, event: &TermEvent) -> bool {
    if done.is_some() {
        return false;
    }
    let status = match event {
        TermEvent::Prompt(mark) => match mark.kind {
            PromptKind::CommandEnd { exit } if mark.command == number => exit,
            _ => return false,
        },
        TermEvent::Exited(_) => None,
        _ => return false,
    };
    *done = Some(status);
    true
}

/// Only OSC 133 D can supply the command's exit status.
/// The timeout includes connection setup. If that uses the whole budget, send nothing.
async fn run(lua: Lua, b: BufferId, command: String, opts: Option<Table>) -> mlua::Result<Table> {
    let (cwd, clear, ms) = match &opts {
        Some(opts) => (
            opts.get::<Option<String>>("cwd")?.map(PathBuf::from),
            opts.get::<Option<bool>>("clear")?.unwrap_or(false),
            opts.get::<Option<u64>>("timeout_ms")?,
        ),
        None => (None, false, None),
    };
    let limit = timeout(ms);
    let core = door(&lua)?;
    let cancel = task_cancel(&lua)?;
    let began = std::time::Instant::now();
    // Connecting to the host may block on a password prompt.
    let sent = api::run_command(&core, b, &command, cwd.as_deref(), clear, &cancel);
    let Ok(sent) = tokio::time::timeout(limit, sent).await else {
        return lua.create_table();
    };
    let (shared, number) = sent.map_err(from_kinded)?;
    // The single write and subscription happen in the same turn of the core.
    let program = Arc::clone(&shared);
    let done: Rc<RefCell<Option<Option<i32>>>> = Rc::new(RefCell::new(None));
    let ended = Rc::new(Notify::new());
    let (slot, woken) = (Rc::clone(&done), Rc::clone(&ended));
    let listening = listen(
        &lua,
        b,
        Rc::new(move |cx, buffer, event| {
            if manager::buffer_of(cx.editor(), &program) == Some(buffer)
                && completed(&mut slot.borrow_mut(), number, event)
            {
                woken.notify_one();
            }
        }),
    )?;
    let waited = tokio::time::timeout(limit.saturating_sub(began.elapsed()), async {
        tokio::select! {
            () = ended.notified() => {}
            () = shared.closed.cancelled() => {}
        }
    });
    let waited = cancellable(&cancel, waited).await?.is_ok();
    drop(listening);
    let result = lua.create_table()?;
    let finished = *done.borrow();
    if waited && let Some(exit) = finished {
        if let Some(code) = exit {
            result.set("exit", code)?;
        }
        let output = api::capture_record(&core, shared, Scope::LastOutput, Some(number), &cancel)
            .await
            .map_err(from_kinded)?;
        result.set("output", output)?;
    }
    Ok(result)
}

fn key_presses(keys: mlua::Value) -> mlua::Result<Vec<KeyInput>> {
    let spec = match keys {
        mlua::Value::String(keys) => keys.to_str()?.to_owned(),
        mlua::Value::Table(list) => list
            .sequence_values::<String>()
            .collect::<mlua::Result<Vec<_>>>()?
            .join(" "),
        _ => return Err(mlua::Error::runtime("send_keys takes keys or a list of them")),
    };
    KeyInput::try_spec(&spec).map_err(|err| mlua::Error::runtime(err.to_string()))
}

impl UserData for Terminal {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(
            mlua::MetaMethod::Eq,
            |_, this, other: mlua::UserDataRef<Terminal>| Ok(this.0 == other.0),
        );
        methods.add_method("name", |lua, this, ()| {
            update(lua, |cx| {
                cx.editor()
                    .buffers
                    .get(this.0)
                    .map(|b| b.name().to_string())
                    .ok_or_else(|| CmdError::user("The terminal is gone"))
            })
        });
        methods.add_method("rename", |lua, this, name: String| {
            update(lua, |cx| {
                ned_core::buffer::name::rename(cx.editor(), this.0, &name).map(|s| s.to_string())
            })
        });
        methods.add_method("buffer", |_, this, ()| Ok(Buffer::new(this.0)));
        methods.add_method("send_text", |lua, this, text: String| {
            update(lua, |cx| {
                manager::send_in_turn(cx, this.0, TermInput::Paste(Arc::from(text)))
            })
        });
        methods.add_method("send_keys", |lua, this, keys: mlua::Value| {
            let presses = key_presses(keys)?;
            update(lua, |cx| {
                presses
                    .into_iter()
                    .try_for_each(|key| manager::send_in_turn(cx, this.0, TermInput::Key(key)))
            })
        });
        methods.add_method("state", |lua, this, ()| {
            door(lua)?
                .read(|r| manager::state(r.editor(), this.0).map(state_name))
                .map_err(from_kinded)
        });
        methods.add_method("activity", |lua, this, ()| {
            let command = door(lua)?
                .read(|r| manager::activity(r.editor(), this.0).cloned())
                .map_err(from_kinded)?;
            let info = lua.create_table()?;
            match command {
                None => info.set("state", "idle")?,
                Some(command) => {
                    let (end, code) = command
                        .finished
                        .unwrap_or_else(|| (std::time::Instant::now(), None));
                    info.set(
                        "state",
                        if command.finished.is_some() {
                            "finished"
                        } else {
                            "running"
                        },
                    )?;
                    info.set("command", command.line.as_deref())?;
                    info.set("exit", code)?;
                    if let Some(start) = command.started {
                        let elapsed = end.saturating_duration_since(start).as_millis();
                        info.set("elapsed_ms", u64::try_from(elapsed).unwrap_or(u64::MAX))?;
                    }
                }
            }
            Ok(info)
        });
        methods.add_method("set_state", |lua, this, name: String| {
            let state = named_state(&name)?;
            update(lua, |cx| manager::set_state(cx, this.0, state))
        });
        methods.add_method("kill", |lua, this, ()| {
            update(lua, |cx| {
                cx.editor().kill_buffer(this.0);
                Ok(())
            })
        });
        methods.add_method("on", |lua, this, (event, f): (String, mlua::Function)| {
            let kind = event_name(&event)?;
            let ned: Table = lua.globals().get("ned")?;
            let on: mlua::Function = ned.get("on")?;
            let opts = lua.create_table()?;
            opts.set("buffer", Buffer::new(this.0))?;
            on.call::<mlua::Value>((kind, f, opts))
        });
        methods.add_async_method("cd", |lua, this, dir: String| async move {
            let core = door(&lua)?;
            let cancel = task_cancel(&lua)?;
            api::cd(
                &core,
                this.0,
                std::path::Path::new(&dir),
                api::Evidence::NotBusy,
                &cancel,
            )
            .await
            .map_err(from_kinded)
        });
        methods.add_async_method("read", |lua, this, opts: Option<Table>| async move {
            let scope = source(opts.as_ref(), "visible")?;
            let core = door(&lua)?;
            api::capture(&core, this.0, scope, &task_cancel(&lua)?)
                .await
                .map_err(from_kinded)
        });
        methods.add_async_method("wait_output", |lua, this, opts: Table| {
            wait_output(lua, this.0, opts)
        });
        methods.add_async_method("run", |lua, this, (command, opts): (String, Option<Table>)| {
            run(lua, this.0, command, opts)
        });
    }
}

struct TerminalModule;

impl LuaModule for TerminalModule {
    fn name(&self) -> &'static str {
        "terminal"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("open", lua.create_function(open)?)?;
        table.set("list", lua.create_function(list)?)?;
        table.set("target", lua.create_function(target)?)?;
        table.set("of", lua.create_function(of)?)?;
        lua.load(KEYS)
            .set_name("@ned/terminal/keys")
            .set_mode(ChunkMode::Text)
            .call::<()>((table.clone(), CHAR_MAP))
    }

    fn stubs(&self) -> &'static str {
        STUBS
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, TerminalModule)
}

#[cfg(all(test, feature = "ghostty"))]
mod tests {
    use super::*;

    #[test]
    fn a_run_ignores_queued_completions_and_keeps_its_own_output() {
        use ned_vt::TerminalBackend;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let term = crate::record::tests::terminal(rt.handle().clone(), ned_core::term::TermWaker::inert());
        let mut events = Vec::new();
        let mut feed = |bytes: &[u8]| {
            let mut effects = ned_vt::Effects::default();
            term.with_backend(|vt| vt.feed(bytes, &mut effects));
            term.finish_feed(&mut effects, &mut Vec::new());
            events.extend(effects.prompts.drain(..).map(TermEvent::Prompt));
        };
        feed(b"\x1b]133;A\x07$ \x1b]133;B\x07old\r\n\x1b]133;C\x07first\r\n\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;B\x07");
        let number = term.command_number() + 1;
        feed(b"run\r\n\x1b]133;C\x07second\x1b]133;D;7\x07\x1b]133;A\x07$ \x1b]133;B\x07later\r\n\x1b]133;C\x07third\x1b]133;D;0\x07");
        let mut done = None;
        for event in events {
            completed(&mut done, number, &event);
        }
        assert_eq!(done, Some(Some(7)));
        assert_eq!(term.command_number(), 3);
        let text = api::read_rows(
            &term,
            Scope::LastOutput,
            Some(number),
            &ned_base::CancelToken::never(),
        )
        .unwrap();
        assert_eq!(text, "second");
    }
}
