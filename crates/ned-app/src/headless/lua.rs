// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua scenarios run in a separate driver state. Editor-side Lua runs on the core's
//! `LocalSet` outside any borrow. Busy interrupts must come from another thread.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::LocalBoxFuture;
use ned_base::{InterruptState, Role, thread};
use ned_core::AsyncCx;
use ned_core::registry::OwnerClass;
use ned_core::value::Value;
use ned_lua::Vm;
use ned_lua::api::test::{PendingInterrupt, TestDriver, core::install_fixtures, run_scenario};
use ned_lua::unit::{self, UnitOptions, UnitReport};
use parking_lot::Mutex;

use super::harness::{Harness, HarnessError, HarnessOpts};
use super::{ext, keys};

/// Give up if the core never stays busy for the duration requested by the scenario.
const BUSY_WAIT: Duration = Duration::from_secs(30);

const BUSY_POLL: Duration = Duration::from_micros(100);

#[derive(Debug, thiserror::Error)]
pub enum ScenarioFailure {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Harness(#[from] HarnessError),
    #[error("{0}")]
    Extension(String),
    #[error("{message}\n--- screen ---\n{screen}")]
    Failed { message: String, screen: String },
}

pub fn run_file(path: &Path) -> Result<(), ScenarioFailure> {
    on_core(|| run_file_here(path))
}

fn run_file_here(path: &Path) -> Result<(), ScenarioFailure> {
    let source = fs::read_to_string(path).map_err(|source| ScenarioFailure::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let (area, name) = scenario_name(path);
    let goldens = golden_dir(path, &area, Path::new("tests/scenarios"));
    let opts = HarnessOpts {
        services: ext::for_scenario(&area, &source).map_err(ScenarioFailure::Extension)?,
        ..HarnessOpts::default()
    };
    run_on(Harness::new(opts)?, &name, &source, goldens).map(drop)
}

/// For both scenes and scenarios, the parent directory selects the default extension and screen goldens.
pub(crate) fn scenario_name(path: &Path) -> (String, String) {
    let area = path
        .parent()
        .and_then(Path::file_name)
        .map_or_else(String::new, |a| a.to_string_lossy().into_owned());
    let file = path
        .file_name()
        .map_or_else(String::new, |f| f.to_string_lossy().into_owned());
    let name = format!("{area}/{file}");
    (area, name)
}

pub(crate) fn golden_dir(path: &Path, area: &str, marker: &Path) -> PathBuf {
    let root = path
        .ancestors()
        .find(|dir| dir.join(marker).is_dir())
        .unwrap_or_else(|| Path::new("."));
    root.join("tests/golden/screen").join(area)
}

pub fn run_source(name: &str, source: &str, goldens: PathBuf) -> Result<(), ScenarioFailure> {
    on_core(|| run_on(Harness::new(HarnessOpts::default())?, name, source, goldens).map(drop))
}

// Build and drop the !Send harness on a core thread. The main stack can be as small as 1 MiB.
fn on_core(run: impl FnOnce() -> Result<(), ScenarioFailure> + Send) -> Result<(), ScenarioFailure> {
    crate::assemble::init_process();
    std::thread::scope(|scope| {
        let core = thread::builder()
            .name("ned-core".to_owned())
            .spawn_scoped(scope, move || {
                thread::enter_role(Role::Core);
                run()
            })
            .map_err(HarnessError::Io)?;
        core.join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

pub fn run_on(
    harness: Harness,
    name: &str,
    source: &str,
    goldens: PathBuf,
) -> Result<Harness, ScenarioFailure> {
    if let Some(vm) = Vm::of(harness.core())
        && let Err(err) = install_fixtures(&vm)
    {
        return Err(ScenarioFailure::Failed {
            message: format!("cannot install the scenario fixtures: {err}"),
            screen: harness.screen(),
        });
    }
    let driver = Rc::new(HarnessDriver {
        harness: RefCell::new(harness),
        goldens,
    });
    if let Err(err) = run_scenario(name, source, Rc::clone(&driver) as Rc<dyn TestDriver>) {
        return Err(ScenarioFailure::Failed {
            message: err.0,
            screen: driver.harness.borrow().screen(),
        });
    }
    // The scenario's Lua state, which held the other references, closed when it ended.
    Rc::into_inner(driver)
        .map(|driver| driver.harness.into_inner())
        .ok_or_else(|| ScenarioFailure::Failed {
            message: format!("{name}: its driver outlived the scenario"),
            screen: String::new(),
        })
}

struct HarnessDriver {
    harness: RefCell<Harness>,
    goldens: PathBuf,
}

impl HarnessDriver {
    fn unit(
        &self,
        run: impl FnOnce(AsyncCx) -> LocalBoxFuture<'static, Option<UnitReport>> + 'static,
    ) -> Result<(), String> {
        match self.harness.borrow_mut().run("test.unit", run).flatten() {
            Some(report) if report.ok() => Ok(()),
            Some(report) => Err(report.lines().join("\n")),
            None => Err("the load unit did not run".to_owned()),
        }
    }
}

impl TestDriver for HarnessDriver {
    fn keys(&self, spec: &str) -> Result<(), String> {
        keys::presses(spec).map_err(|e| format!("bad key description `{spec}`: {e}"))?;
        self.harness.borrow_mut().keys(spec);
        Ok(())
    }

    fn replay(&self, spec: &str) -> Result<(), String> {
        keys::presses(spec).map_err(|e| format!("bad key description `{spec}`: {e}"))?;
        self.harness.borrow_mut().replay(spec);
        Ok(())
    }

    fn type_text(&self, text: &str) {
        self.harness.borrow_mut().type_text(text);
    }

    fn settle(&self) {
        self.harness.borrow_mut().settle();
    }

    fn advance(&self, by: Duration) {
        self.harness.borrow_mut().advance(by);
    }

    fn interrupt(&self) {
        self.harness.borrow_mut().interrupt();
    }

    fn interrupt_when_busy(&self, busy: Duration) -> Box<dyn PendingInterrupt> {
        let h = self.harness.borrow();
        let key = h.core().interrupt_key().to_string();
        let interrupt = Arc::clone(&h.core().services().interrupt);
        Box::new(ArmedInterrupt::new(key, interrupt, busy))
    }

    fn config(&self, name: &str, source: &[u8]) -> Result<(), String> {
        let config = self.harness.borrow().isolation().dirs().config().to_path_buf();
        let path = config.join(name);
        super::fixtures::write_below(&path, source, &[&config])
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        let name = name.to_owned();
        self.unit(move |core| {
            Box::pin(async move {
                let _ = core.update(|cx| unit::defer_keymap_checks(cx.editor()));
                let mut report = unit::run_file(&core, &name, &path, &UnitOptions::startup()).await;
                unit::finish_startup_keymaps(&core, report.as_mut_slice()).await;
                report
            })
        })
    }

    fn scheme(&self, name: &str) -> Result<(), String> {
        let selected = ned_core::lua_syntax::string_literal(name);
        let source = format!(
            "require('ned.layouts').use({selected})\nif ned.opt.keys.scheme ~= {selected} then ned.opt.keys.scheme = {selected} end"
        );
        let name = unit::scheme_unit(name);
        let opts = UnitOptions {
            startup: false,
            class: OwnerClass::Scheme,
            ..UnitOptions::startup()
        };
        // Deliver file-discovery events before activating the scheme they describe.
        self.harness
            .borrow_mut()
            .run("read key schemes", |core| async move {
                unit::reread_user_schemes(&core).await;
            });
        self.unit(move |core| {
            Box::pin(async move { Some(unit::run_source(&core, &name, source.as_bytes(), &opts)) })
        })
    }

    fn file(&self, path: &str, contents: &[u8]) -> Result<PathBuf, String> {
        let h = self.harness.borrow();
        let written = h.fixture().path(path);
        super::fixtures::write_below(&written, contents, &[h.fixture().dir(), h.isolation().root()])
            .map_err(|e| format!("cannot write {path}: {e}"))?;
        Ok(written)
    }

    fn open(&self, path: &str) -> Result<(), String> {
        let mut harness = self.harness.borrow_mut();
        let core = harness.core();
        let chord = core
            .read(|r| ned_core::keymap::describe::KeyNames::focused(r, core).bound_key("file.find"))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "file.find has no key in this view".to_owned())?;
        harness.keys(&chord);
        harness.type_text(path);
        harness.keys("RET");
        Ok(())
    }

    fn root(&self) -> PathBuf {
        crate::headless::harness::workspace()
    }

    fn lua(&self, code: &str) -> Result<Value, String> {
        let code = code.to_owned();
        let evaluated = self.harness.borrow_mut().run("test.lua", move |core| async move {
            let vm = Vm::of(&core).ok_or_else(|| "no Lua VM".to_owned())?;
            vm.eval(&core, "t.lua", &code).map_err(|e| e.to_string())
        });
        evaluated.unwrap_or_else(|| Err("the evaluation did not run".to_owned()))
    }

    fn buffer(&self, name: &str) -> Option<String> {
        self.harness.borrow().buffer_text(name)
    }

    fn screen(&self) -> String {
        self.harness.borrow().screen()
    }

    fn echo(&self) -> Option<String> {
        self.harness.borrow().echo()
    }

    fn expect_screen(&self, name: &str) -> Result<(), String> {
        let path = self.goldens.join(format!("{name}.txt"));
        super::screen::check_golden(&path, &self.screen())
    }

    fn ext(&self, area: &str, call: &str, args: Vec<Value>) -> Result<Value, String> {
        ext::call(&mut self.harness.borrow_mut(), area, call, args)
    }

    fn hold_snapshots(&self, holding: bool) {
        self.harness.borrow_mut().hold_snapshots(holding);
    }

    fn record_cursor(&self) {
        self.harness.borrow_mut().record_cursor();
    }

    fn cursor_lines(&self) -> Vec<String> {
        self.harness.borrow_mut().cursor_lines()
    }

    fn record_screens(&self) {
        self.harness.borrow_mut().record_screens();
    }

    fn screens(&self) -> Vec<String> {
        self.harness.borrow_mut().screens()
    }

    fn record_rows(&self) {
        self.harness.borrow_mut().record_snapshots();
    }

    fn row_hashes(&self) -> Vec<Vec<i64>> {
        self.harness
            .borrow_mut()
            .snapshots()
            .iter()
            .map(|snapshot| super::screen::row_hashes(snapshot))
            .collect()
    }

    fn publishes(&self) -> u64 {
        self.harness.borrow().publishes()
    }

    fn wakeups(&self) -> u64 {
        self.harness.borrow().wakeups()
    }
}

struct ArmedInterrupt {
    key: String,
    fired: Arc<Mutex<Option<Instant>>>,
    stop: std::sync::mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ArmedInterrupt {
    fn new(key: String, interrupt: Arc<InterruptState>, busy: Duration) -> Self {
        let fired = Arc::new(Mutex::new(None));
        let at = Arc::clone(&fired);
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let armed = thread::builder()
            .name("test-interrupt".to_owned())
            .spawn(move || {
                let give_up = Instant::now() + BUSY_WAIT;
                while Instant::now() < give_up {
                    if interrupt.busy_for().is_some_and(|b| b >= busy) {
                        // Lua can stop before on_quit_key returns. Keep fired_at from
                        // observing an empty timestamp once the interrupt reaches the core.
                        let mut fired_at = at.lock();
                        let now = Instant::now();
                        if interrupt.on_quit_key().is_some() {
                            *fired_at = Some(now);
                            return;
                        }
                    }
                    if !matches!(
                        stopped.recv_timeout(BUSY_POLL),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        return;
                    }
                }
            });
        let worker = armed
            .map_err(|err| {
                tracing::error!(target: "ned_app", "cannot arm {key}: {err}");
            })
            .ok();
        Self {
            key,
            fired,
            stop,
            worker,
        }
    }
}

impl Drop for ArmedInterrupt {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl PendingInterrupt for ArmedInterrupt {
    fn key(&self) -> &str {
        &self.key
    }

    fn fired_at(&self) -> Option<Instant> {
        *self.fired.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_scenario_runs_on_the_core_thread_and_returns_its_error() {
        let caller = std::thread::current().id();
        let error = on_core(|| {
            let core = std::thread::current();
            assert_ne!(core.id(), caller);
            assert_eq!(core.name(), Some("ned-core"));
            let harness = Harness::new(Default::default())?;
            run_on(harness, "fail.lua", "error('scenario failed')", PathBuf::new()).map(drop)
        })
        .unwrap_err();
        let ScenarioFailure::Failed { message, screen } = error else {
            panic!("unexpected failure: {error}");
        };
        assert!(message.contains("scenario failed"));
        assert!(!screen.is_empty());
    }

    #[test]
    #[ignore = "needs Git and the ned client, run alone because stack overflow aborts the test process"]
    fn git_rewrites_on_a_512_kib_stack() {
        crate::assemble::init_process();
        let root = crate::headless::harness::workspace().join("tests/scenarios");
        for name in [
            "git/confirm_rewrite.lua",
            "git/rebase.lua",
            "git/rebase_one_commit.lua",
            "git/sequencer.lua",
            "git-confirmed/linked_moved.lua",
            "git-repository/commands.lua",
            "vgit2/rewrite_moved.lua",
            "vgit2/rewrite_pending.lua",
            "vgit2/spread_moved.lua",
        ] {
            eprintln!("Running {name} on 512 KiB");
            let path = root.join(name);
            thread::builder()
                .name("ned-core".to_owned())
                .stack_size(512 * 1024)
                .spawn(move || {
                    thread::enter_role(Role::Core);
                    run_file_here(&path).unwrap();
                })
                .unwrap()
                .join()
                .unwrap();
        }
    }

    #[test]
    fn dropping_a_pending_interrupt_releases_the_worker_before_more_input() {
        let interrupt = Arc::new(InterruptState::default());
        let pending = ArmedInterrupt::new("C-g".to_owned(), Arc::clone(&interrupt), BUSY_WAIT);
        assert_eq!(Arc::strong_count(&interrupt), 2, "the worker holds it");
        drop(pending);
        assert_eq!(Arc::strong_count(&interrupt), 1);
    }

    #[test]
    fn scenario_files_allow_private_absolute_names_but_reject_parent_traversal() {
        let driver = HarnessDriver {
            harness: RefCell::new(Harness::new(Default::default()).unwrap()),
            goldens: PathBuf::new(),
        };
        let path = driver
            .harness
            .borrow()
            .isolation()
            .dirs()
            .config()
            .join("keys/test.lua");
        assert_eq!(driver.file(path.to_str().unwrap(), b"keys").unwrap(), path);
        assert!(driver.file("../outside", b"bad").is_err());
    }
}
