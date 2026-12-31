// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only published copies can run. An unfinished install may already contain the entry point.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{CancelToken, Prio};
use ned_core::command::args::{ArgSpec, ArgValue, Args, SourceSpec};
use ned_core::command::{CommandDef, Handler, Invocation};
use ned_core::event::EventKind;
use ned_core::event::bus::BufferKinds;
use ned_core::files::visit::abbreviate;
use ned_core::prompt::choice::{QuestionOrigin, confirm_when_shown};
use ned_core::prompt::{self, Asker};
use ned_core::redisplay::modeline::{RunningActivity, WorkerActivity};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits::EntryGuard;
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, Editor};
use ned_platform::dirs::Dirs;
use ned_proc::{Capture, ChildContext, JobIo, JobSpec, KillPolicy, Owner, Session, find_program};

use super::{buffer, launch};

const INSTALL: &str = "agents.install_adapter";
const CANCEL: &str = "agents.install_cancel";

pub(super) struct Package {
    pub kind: &'static str,
    pub label: &'static str,
    pub program: &'static str,
    version: &'static str,
    size: &'static str,
    script: &'static str,
    manifest: &'static str,
    lock: &'static str,
}

const PACKAGES: &[Package] = &[
    Package {
        kind: "codex",
        label: "Codex",
        program: "codex-acp",
        version: "2.15.0",
        size: "400 MB",
        script: "node_modules/@agentclientprotocol/codex-acp/dist/index.js",
        manifest: include_str!("../../../../runtime/agents/adapters/codex/package.json"),
        lock: include_str!("../../../../runtime/agents/adapters/codex/package-lock.json"),
    },
    Package {
        kind: "claude",
        label: "Claude Agent",
        program: "claude-agent-acp",
        version: "0.117.1",
        size: "330 MB",
        script: "node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js",
        manifest: include_str!("../../../../runtime/agents/adapters/claude/package.json"),
        lock: include_str!("../../../../runtime/agents/adapters/claude/package-lock.json"),
    },
];

pub(super) fn package(kind: &str) -> Option<&'static Package> {
    PACKAGES.iter().find(|p| p.kind == kind)
}

pub(super) enum Purpose<'a> {
    Installed,
    Start(Asker, &'a mut QuestionOrigin),
    Repair(Asker, &'a mut QuestionOrigin),
}

pub(super) struct Local {
    package: &'static Package,
    dir: PathBuf,
}

impl Local {
    pub(super) fn new(ed: &Editor, package: &'static Package) -> Option<Self> {
        let dir = ed.ext.get::<Dirs>()?.data().join("agents").join(package.kind);
        Some(Self { package, dir })
    }

    #[expect(clippy::disallowed_methods, reason = "called on the I/O pool")]
    fn versions(&self) -> impl Iterator<Item = PathBuf> + '_ {
        fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(move |entry| {
                let name = entry.file_name();
                let mut parts = name.to_str()?.split('.');
                let version = parts.clone().count() == 3 && parts.all(|part| part.parse::<u32>().is_ok());
                (version
                    && entry.file_type().ok()?.is_dir()
                    && entry.path().join(self.package.script).is_file())
                .then(|| entry.path())
            })
    }

    #[expect(clippy::disallowed_methods, reason = "called on the I/O pool")]
    pub(super) fn installed(&self) -> Option<PathBuf> {
        let current = self.dir.join(self.package.version);
        if current.join(self.package.script).is_file() {
            return Some(current);
        }
        self.versions().next()
    }

    /// Only explicit repair may replace this release's copy.
    pub(super) async fn resolve(
        self,
        core: &AsyncCx,
        cancel: &CancelToken,
        purpose: Purpose<'_>,
        adapter: &launch::Adapter,
    ) -> Result<Option<(PathBuf, PathBuf)>, CmdError> {
        let p = self.package;
        let checking =
            RunningActivity::begin_for(core, INSTALL, format!("Looking for {}", p.program), Some(cancel))?;
        let path = core.services().jobs.search_path(ChildContext::Job);
        let ask = !matches!(purpose, Purpose::Installed);
        let repair = matches!(purpose, Purpose::Repair(..));
        #[expect(clippy::disallowed_methods, reason = "look up node and npm on the I/O pool")]
        let (local, installed, node, npm) = core
            .services()
            .cpu
            .run(Prio::Io, cancel.clone(), move |_| {
                let installed = self.installed();
                if !ask && installed.is_none() {
                    return (self, None, None, None);
                }
                let find = |name: &str| find_program(OsStr::new(name), path.as_deref(), &self.dir).ok();
                let node = find("node").filter(|path| !launch::is_batch(path));
                let npm = (ask && (repair || installed.as_ref() != Some(&self.dir.join(p.version))))
                    .then(|| find("npm"))
                    .flatten();
                (self, installed, node, npm)
            })
            .await?;
        drop(checking);
        let (asker, origin) = match purpose {
            Purpose::Installed => return Ok(node.zip(installed.map(|dir| dir.join(p.script)))),
            Purpose::Start(asker, origin) | Purpose::Repair(asker, origin) => (asker, origin),
        };
        let missing = || {
            CmdError::user(format!(
                "Node.js with npm is needed for {} conversations, but {} runs in a terminal without it.",
                p.label, p.label
            ))
        };
        let node = node.ok_or_else(missing)?;
        let current = local.dir.join(p.version);
        if !repair && let Some(dir) = &installed {
            if *dir == current {
                return Ok(Some((node, dir.join(p.script))));
            }
            if npm.is_none() {
                core.update(|cx| {
                    cx.editor().message(format!(
                        "Using the installed {}. Updating it needs npm.",
                        p.program
                    ))
                })?;
                return Ok(Some((node, dir.join(p.script))));
            }
        }
        let npm = npm.ok_or_else(missing)?;
        if core.read(|r| r.editor().ext.get::<Installing>().is_some())? {
            return Err(busy());
        }
        let verb = match &installed {
            Some(dir) if *dir == current => "Reinstall",
            Some(_) => "Update",
            None => "Install",
        };
        cancel.check()?;
        let question = confirm_when_shown(core, asker.clone(), local.question(verb, adapter));
        if !origin.ask(core, question).await? {
            let old = installed.filter(|_| !repair).ok_or(CmdError::Cancelled)?;
            return Ok(Some((node, old.join(p.script))));
        }
        local.download(core, asker, npm).await?;
        Ok(Some((node, current.join(p.script))))
    }

    fn question(&self, verb: &str, adapter: &launch::Adapter) -> String {
        let p = self.package;
        let root = abbreviate(self.dir.parent().unwrap_or(&self.dir));
        let account = if adapter.hides_claude_auth() {
            " with an Anthropic API key or a Console account"
        } else {
            ""
        };
        format!(
            "{verb} {} {} for {} conversations{account}? npm downloads it into {root} (about {}).",
            p.program, p.version, p.label, p.size
        )
    }

    async fn download(self, core: &AsyncCx, asker: Asker, npm: PathBuf) -> CmdResult {
        let p = self.package;
        let cancel = asker.cancel.child();
        let (_guard, activity) = core.update(|cx| {
            if cx.editor().ext.get::<Installing>().is_some() {
                return Err(busy());
            }
            cx.editor().ext.insert(Installing(cancel.clone()));
            let guard = EntryGuard::new(cx, |cx| {
                if let Some(active) = cx.editor().ext.remove::<Installing>() {
                    active.0.cancel();
                }
            });
            let text = format!("Installing {} {} with npm", p.program, p.version);
            let activity = WorkerActivity::begin(cx, text, None);
            asker.cancel.detach();
            if let Some(id) = asker.inv {
                cx.gate().background(id);
            }
            Ok((guard, activity))
        })??;
        let outcome = self.run(core, &cancel, npm).await;
        if cancel.is_cancelled() {
            core.update(|cx| activity.finish(cx, &format!("Stopped installing {}", p.program)))?;
            return Err(CmdError::Cancelled);
        }
        match outcome {
            Ok(()) => {
                core.update(|cx| activity.finish(cx, &format!("Installed {} {}", p.program, p.version)))?
            }
            Err(error) => {
                core.update(|cx| {
                    cx.editor().messages.push(format!("{} installation", p.program));
                    cx.editor()
                        .messages
                        .push_continuation(buffer::multiline(&error.to_string()));
                })?;
                return Err(CmdError::user(format!(
                    "Cannot install {}. See Messages (\\[{INSTALL}] to try again)",
                    p.program
                )));
            }
        }
        Ok(())
    }

    async fn run(self, core: &AsyncCx, cancel: &CancelToken, npm: PathBuf) -> io::Result<()> {
        let cpu = &core.services().cpu;
        let p = self.package;
        let dir = self.dir.clone();
        let scratch = cpu
            .run(Prio::Io, CancelToken::never(), move |_| stage(&dir, p))
            .await
            .map_err(io::Error::other)??;
        let capture = Capture::Collect { limit: 1024 * 1024 };
        let spec = JobSpec {
            label: format!("{}: npm ci", p.program),
            program: npm.into_os_string(),
            args: ["ci", "--ignore-scripts", "--no-audit", "--no-fund"]
                .map(OsString::from)
                .into(),
            cwd: scratch.clone(),
            context: ChildContext::Job,
            // npm otherwise only warns about an unsupported Node version.
            extra_env: vec![("npm_config_engine_strict".into(), Some("true".into()))],
            io: JobIo::Pipes {
                stdin: false,
                stdout: capture,
                stderr: capture,
            },
            input: None,
            session: Session::Group,
            owner: Owner::Feature(INSTALL),
            kill: KillPolicy::immediate(),
            cancel: cancel.clone(),
            query_on_exit: false,
        };
        let result = core.services().jobs.run(spec).await;
        let cancel = cancel.clone();
        #[expect(clippy::disallowed_methods, reason = "finish and clean up on the I/O pool")]
        cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let outcome = match result {
                Ok(done) if done.exit.success() && cancel.commit() => self.publish(&scratch),
                Ok(done) => {
                    let stdout = String::from_utf8_lossy(&done.stdout);
                    let stderr = String::from_utf8_lossy(&done.stderr);
                    let mut tail: Vec<_> = stdout.lines().chain(stderr.lines()).rev().take(40).collect();
                    tail.reverse();
                    Err(io::Error::other(format!(
                        "npm ci: {:?}\n{}",
                        done.exit.status,
                        tail.join("\n")
                    )))
                }
                Err(err) => Err(io::Error::other(err)),
            };
            if outcome.is_err() {
                let _ = fs::remove_dir_all(scratch);
            }
            outcome
        })
        .await
        .map_err(io::Error::other)?
    }

    #[expect(clippy::disallowed_methods, reason = "called on the I/O pool after npm exits")]
    fn publish(&self, scratch: &Path) -> io::Result<()> {
        if !scratch.join(self.package.script).is_file() {
            return Err(io::Error::other(format!(
                "npm did not install {}",
                self.package.script
            )));
        }
        let target = self.dir.join(self.package.version);
        // Keep the previous installation until the replacement is in place.
        let backup = scratch.with_extension("old");
        let repair = target.try_exists()?;
        if repair {
            fs::rename(&target, &backup)?;
        }
        if let Err(error) = fs::rename(scratch, &target) {
            if repair {
                fs::rename(&backup, &target)?;
            }
            return Err(error);
        }
        if repair {
            let _ = fs::remove_dir_all(backup);
        }
        for old in self.versions().filter(|dir| *dir != target) {
            let _ = fs::remove_dir_all(old);
        }
        Ok(())
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "stage the locked package on the I/O pool"
)]
fn stage(dir: &Path, p: &Package) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let id = getrandom::u64().map_err(|e| io::Error::other(e.to_string()))?;
    let scratch = dir.join(format!(".install-{id:016x}"));
    fs::create_dir(&scratch)?;
    let write = fs::write(scratch.join("package.json"), p.manifest)
        .and_then(|()| fs::write(scratch.join("package-lock.json"), p.lock));
    if let Err(error) = write {
        let _ = fs::remove_dir_all(&scratch);
        return Err(error);
    }
    Ok(scratch)
}

struct Installing(CancelToken);

fn busy() -> CmdError {
    CmdError::user("An adapter is being installed")
}

pub(crate) fn cancel(ed: &Editor) -> bool {
    let Some(active) = ed.ext.get::<Installing>() else {
        return false;
    };
    active.0.cancel();
    true
}

async fn command(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    let kind = match args.get(0) {
        Some(ArgValue::Text(name) | ArgValue::Value(Value::Str(name))) => Arc::clone(name),
        _ => {
            let spec = ArgSpec::Choose {
                prompt: "Install adapter for: ".into(),
                source: SourceSpec::Static(PACKAGES.iter().map(|p| Arc::from(p.kind)).collect()),
            };
            let ArgValue::Text(name) = prompt::ask(&core, Asker::of(&inv), &spec, None).await? else {
                return Err(CmdError::Quit);
            };
            name
        }
    };
    let p = package(&kind).ok_or_else(|| CmdError::user(format!("No adapter to install for {kind}")))?;
    let adapter = core.read(|r| {
        let ed = r.editor();
        if !ned_core::option::opt(ed, launch::USE_ACP, inv.buffer, inv.view).contains(&kind) {
            return Err(CmdError::user(format!("Add {kind} to agents.use_acp first")));
        }
        launch::adapter(ed, &kind)
    })??;
    let local = core
        .read(|r| Local::new(r.editor(), p))?
        .ok_or_else(|| CmdError::user("No data directory"))?;
    let mut origin = core.read(|r| QuestionOrigin::now(r.editor()))?;
    let purpose = Purpose::Repair(Asker::of(&inv), &mut origin);
    local.resolve(&core, &inv.cancel, purpose, &adapter).await?;
    Ok(())
}

pub(super) fn register(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    crate::subscribe_global(reg, EventKind::Exit, BufferKinds::all(), |cx, _| {
        cancel(cx.editor());
        Ok(Value::Nil)
    });
    reg.command(CommandDef::anywhere(
        INSTALL,
        "Install or repair an agent's ACP adapter with npm. To remove ned's copy, delete the agent's folder under agents/ in ned's data directory (agents/codex for Codex).",
        Handler::Async(|core, inv, args| Box::pin(command(core, inv, args))),
    ))?;
    reg.command(CommandDef::anywhere(
        CANCEL,
        "Stop the adapter installation without interrupting the current agent.",
        Handler::Sync(|cx, _, _| {
            cancel(cx.editor());
            Ok(())
        }),
    ))?;
    Ok(())
}
