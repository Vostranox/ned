// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the tests write their fixture files; the code under test reads them off the core"
)]

mod common;

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, io};

use common::TestCore;
use futures_util::future::{BoxFuture, LocalBoxFuture};
use ned_base::{BufferId, CancelToken, Clock, PromptId, RealClock, ViewId};
use ned_core::AsyncCx;
use ned_core::command::args::Args;
use ned_core::command::dispatch::{ResolvedCall, run_outermost};
use ned_core::command::{ArgValue, CmdError, CmdResult, CommandDef, Handler, Invocation, InvokeOrigin};
use ned_core::cx::Cx;
use ned_core::files::sync;
use ned_core::files::{save, visit};
use ned_core::option::store::{self, SetRequest};
use ned_core::option::{OptScope, Source};
use ned_core::project::ask::{self, Ready, Use};
use ned_core::project::root::{cached_root, find_root};
use ned_core::project::{ProjectRoot, config, trust};
use ned_core::prompt::buffer::{self, accept};
use ned_core::prompt::{Asker, choice};
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::Value;
use ned_display::{InputOrigin, KeySeq, parse_keys};
use ned_platform::fs::{Bytes, DirEntry, LocalVfs, SaveRequest, SavedFile, Stat, Vfs};
use ned_platform::test_tools::symlink_or_skip;
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, LocalSet, spawn_local};

const TOOL: &str = "name = \"tool\"\n\n[options]\n\"files.editorconfig\" = false\n\n\
                    [[tasks]]\nname = \"build\"\ncmd = \"make\"\n";

/// A project file and the trust pin for its task command.
const RUN: &str = "[[tasks]]\nname = \"run\"\ncmd = \"make && ./exe\"\n";
const RUN_PIN: &str = "716606d756df79285545e7bfe5badd650d57517737c35ec40850abbea43c7cd6";

fn fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("project-trust-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, contents) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, contents).expect("a file");
    }
    dir
}

fn with_loop(f: impl AsyncFnOnce(&AsyncCx)) {
    common::with_loop(TestCore::new(), f);
}

async fn settle() {
    for _ in 0..20 {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

async fn until(core: &AsyncCx, what: &str, ready: impl Fn(&AsyncCx) -> bool) {
    for _ in 0..4000 {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        if ready(core) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("timed out waiting for {what}");
}

/// The exit flush can time out while the trust store writer is still running.
async fn finish_session(core: &AsyncCx) {
    until(core, "the trust store writer", |core| {
        core.services().store.is_idle()
    })
    .await;
    core.services().store.flush(Duration::from_secs(5)).await;
}

fn load_stores(session: &TestCore) {
    LocalSet::new().block_on(&session.rt, trust::stores_ready(&session.core));
}

fn open_prompts(core: &AsyncCx) -> usize {
    core.read(|r| r.editor().prompts.len()).expect("free")
}

fn question(core: &AsyncCx) -> Option<(PromptId, String)> {
    core.read(|r| {
        let ed = r.editor();
        let id = buffer::innermost(ed, ed.focused_frame()?)?;
        Some((id, buffer::label(ed, id)?))
    })
    .expect("free")
}

async fn asked(core: &AsyncCx) -> String {
    until(core, "the trust question", |core| question(core).is_some()).await;
    question(core).expect("asked").1
}

/// The question accepts keys only after it is visible and the keyboard has been idle.
async fn rest(core: &AsyncCx) {
    until(core, "the visible question", |core| {
        common::take_snapshot(core);
        core.read(|r| buffer::trust_ready_at(r.editor(), common::innermost(r.editor())?))
            .expect("free")
            .is_some()
    })
    .await;
    common::advance(core, choice::REST);
    settle().await;
}

async fn answer(core: &AsyncCx, key: &str) {
    rest(core).await;
    press(core, key).await;
}

async fn press(core: &AsyncCx, key: &str) {
    let (id, _) = question(core).expect("a question");
    let keys = parse_keys(key).expect("a key");
    core.update(|cx| accept(cx, id, ArgValue::Keys(keys)))
        .expect("free");
    settle().await;
}

async fn visit(core: &AsyncCx, dir: &Path, file: &str) {
    let view = core
        .read(|r| {
            let ed = r.editor();
            ed.focused_frame().and_then(|f| ed.focused_view(f))
        })
        .expect("free")
        .expect("a window");
    visit::find(core, view, &dir.join(file), &CancelToken::detached())
        .await
        .expect("the file loads");
    settle().await;
}

fn shown(core: &AsyncCx) -> String {
    core.read(|r| {
        let ed = r.editor();
        let view = ed.focused_frame().and_then(|f| ed.focused_view(f))?;
        let b = ed.views.get(view)?.buffer;
        Some(ed.buffers.get(b)?.name().to_string())
    })
    .expect("free")
    .unwrap_or_default()
}

/// Project name, offered task count and project option count.
fn applied(core: &AsyncCx, dir: &Path) -> (String, usize, usize) {
    core.read(|r| {
        let ed = r.editor();
        let name = cached_root(ed, dir).flatten().map(|root| root.name.to_string());
        let tasks = config::files(ed, dir).map_or(0, |files| config::offered_tasks(ed, &files).len());
        let set = store::held_ids(ed, &OptScope::Project(dir.to_path_buf())).len();
        (name.unwrap_or_default(), tasks, set)
    })
    .expect("free")
}

fn pin(core: &AsyncCx, root: &Path) -> String {
    core.read(|r| {
        let ed = r.editor();
        let files = config::files(ed, root).expect("read");
        trust::pending(ed, &files)
            .first()
            .expect("project.toml")
            .sha256
            .clone()
    })
    .expect("free")
}

fn decision(core: &AsyncCx, root: &Path, sha: &str) -> trust::TrustState {
    let files = core
        .read(|r| config::files(r.editor(), root))
        .expect("free")
        .expect("read");
    trust::decision(
        &core.services().store,
        &files.snapshot.canonical,
        config::CONFIG_FILE,
        sha,
    )
}

async fn visit_project(core: &AsyncCx, dir: &Path, file: &str) -> (PathBuf, String) {
    visit(core, dir, file).await;
    let (root, name) = root_of(core, dir).await;
    until(core, "the project's files", |core| {
        core.read(|r| config::files(r.editor(), &root).is_some())
            .expect("free")
    })
    .await;
    settle().await;
    (root, name)
}

fn selected(core: &AsyncCx) -> ViewId {
    let view = core.read(|r| common::selected(r.editor()));
    view.expect("free")
}

async fn run(core: &AsyncCx, name: &str) -> Result<(), CmdError> {
    run_in(core, selected(core), name).await
}

async fn run_in(core: &AsyncCx, view: ViewId, name: &str) -> Result<(), CmdError> {
    let (command, frame) = core
        .read(|r| {
            let ed = r.editor();
            (ed.reg.commands.id(name).expect("defined"), common::frame(ed))
        })
        .expect("free");
    let call = ResolvedCall {
        command,
        keys: KeySeq::Keys(Default::default()),
        origin: InvokeOrigin::Lua,
        input: InputOrigin::Interactive,
        args: None,
        prefix: None,
        shift_translated: false,
        frame,
        view,
        press: None,
    };
    run_outermost(core, call).await.map(|_| ())
}

async fn root_of(core: &AsyncCx, dir: &Path) -> (PathBuf, String) {
    let root = find_root(core, dir).await.expect("lookup").expect("a project");
    let name = root
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    (root.dir, name)
}

/// A trust prompt can open mid-word, so even after a pause ordinary typing must never grant trust.
#[test]
fn keys_typed_as_the_question_opens_do_not_answer_it() {
    let dir = fixture("typed", &[(".ned/project.toml", TOOL), ("main.c", "")]);
    with_loop(async |core| {
        visit(core, &dir, "main.c").await;
        let (root, dir_name) = root_of(core, &dir).await;
        asked(core).await;
        let untouched = (dir_name, 0, 0);
        common::advance(core, Duration::from_secs(10));
        settle().await;
        for key in ["M-y", "M-n", "M-v"] {
            press(core, key).await;
            assert_eq!(open_prompts(core), 1, "{key}, typed before it showed");
        }
        common::take_snapshot(core);
        settle().await;
        common::advance(core, Duration::from_millis(300));
        settle().await;
        press(core, "M-y").await;
        assert_eq!(open_prompts(core), 1, "typed on as it showed");
        for key in ["y", "Y", "n", "v", "SPC", "RET", "!", "."] {
            answer(core, key).await;
            assert_eq!(open_prompts(core), 1, "{key} says nothing, after a pause too");
        }
        rest(core).await;
        let id = question(core).expect("still asking").0;
        core.update(|cx| {
            for key in ["M-x", "a", "g", "e", "n", "t", "s", "RET", "M-y"] {
                accept(cx, id, ArgValue::Keys(parse_keys(key).expect("one key")));
                assert!(cx.editor().prompts.get(id).is_some(), "{key} closed the question");
            }
        })
        .expect("free");
        assert_eq!(applied(core, &root), untouched);
        assert_eq!(
            core.update(|cx| {
                let ed = cx.editor();
                let b = ed.buffers.by_name("main.c").expect("the file");
                ed.flush(b);
                ed.buffers.get(b).expect("open").text().len()
            })
            .expect("free"),
            0
        );
        answer(core, "M-y").await;
        assert_eq!(applied(core, &root), ("tool".to_owned(), 1, 1));
    });
}

#[test]
fn uncovering_a_question_requires_another_visible_pause() {
    with_loop(async |core| {
        let ask = |label: &'static str| {
            let core = core.clone();
            spawn_local(async move {
                let asker = Asker::for_task(&core, CancelToken::detached())
                    .expect("free")
                    .expect("frame");
                choice::trusts(&core, asker, label).await
            })
        };
        let login = ask("Log in?");
        asked(core).await;
        rest(core).await;
        let lower = question(core).expect("login").0;
        let folder = ask("Trust the folder?");
        until(core, "both questions", |core| open_prompts(core) == 2).await;
        rest(core).await;
        let upper = question(core).expect("folder").0;
        core.update(|cx| {
            for id in [upper, lower] {
                accept(cx, id, ArgValue::Keys(parse_keys("M-y").expect("yes")));
            }
        })
        .expect("free");
        assert_eq!(question(core).expect("still asking").0, lower);
        assert!(folder.await.expect("finished").expect("answered"));
        common::take_snapshot(core);
        press(core, "M-y").await;
        assert_eq!(question(core).expect("still resting").0, lower);
        answer(core, "M-y").await;
        assert!(login.await.expect("finished").expect("answered"));
    });
}

/// Disk calls run immediately. Only their replies wait for a permit.
struct HeldDisk {
    disk: LocalVfs,
    held: Mutex<Option<(&'static str, PathBuf)>>,
    nameless: Mutex<Option<(PathBuf, io::ErrorKind)>>,
    waiting: AtomicUsize,
    release: Semaphore,
}

impl HeldDisk {
    fn hold(&self, method: &'static str, dir: &Path) {
        let name = Path::new(dir.file_name().expect("a name"));
        let end = match method {
            "read" => name.join(config::CONFIG_FILE),
            _ => name.to_path_buf(),
        };
        *self.held.lock().expect("no panic") = Some((method, end));
    }

    /// Already held replies still need a permit.
    fn let_go(&self) {
        *self.held.lock().expect("no panic") = None;
    }

    fn refuse_real_path(&self, dir: &Path, error: Option<io::ErrorKind>) {
        let name = PathBuf::from(dir.file_name().expect("a name"));
        *self.nameless.lock().expect("no panic") = error.map(|error| (name, error));
    }

    /// Counts all holds, including released ones.
    async fn holds(&self, core: &AsyncCx, count: usize) {
        until(core, "the held disk", |_| {
            self.waiting.load(Ordering::SeqCst) == count
        })
        .await;
    }

    fn answer<'a, T: Send + 'a>(
        &'a self,
        method: &str,
        p: &Path,
        call: BoxFuture<'a, T>,
    ) -> BoxFuture<'a, T> {
        let held = self.held.lock().expect("no panic");
        if !held
            .as_ref()
            .is_some_and(|(m, end)| *m == method && p.ends_with(end))
        {
            return call;
        }
        Box::pin(async move {
            let answer = call.await;
            self.waiting.fetch_add(1, Ordering::SeqCst);
            self.release.acquire().await.expect("never closed").forget();
            answer
        })
    }
}

struct Shared(Arc<HeldDisk>);

impl Vfs for Shared {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        self.0.answer("read", p, self.0.disk.read(p))
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        self.0.disk.stat(p)
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        let nameless = self.0.nameless.lock().expect("no panic").clone();
        if let Some((_, error)) = nameless.filter(|(end, _)| p.ends_with(end)) {
            return Box::pin(std::future::ready(Err(error.into())));
        }
        self.0.answer("canonicalize", p, self.0.disk.canonicalize(p))
    }

    fn list_dir(&self, p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        self.0.disk.list_dir(p)
    }

    fn save(&self, p: &Path, data: Bytes, m: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.0.disk.save(p, data, m)
    }
}

fn with_held_disk(state: Option<&Path>, f: impl AsyncFnOnce(&AsyncCx, &HeldDisk)) {
    let mut disk = None;
    let vfs = |cpu| -> Arc<dyn Vfs> {
        let held = disk.insert(Arc::new(HeldDisk {
            disk: LocalVfs::new(cpu),
            held: Mutex::new(None),
            nameless: Mutex::new(None),
            waiting: AtomicUsize::new(0),
            release: Semaphore::new(0),
        }));
        Arc::new(Shared(Arc::clone(held)))
    };
    let t = TestCore::build(vfs, state.map(|dir| (dir, Arc::new(RealClock) as Arc<dyn Clock>)));
    let disk = disk.expect("made with the core");
    common::with_loop(t, async |core| f(core, &disk).await);
}

fn loading(core: &AsyncCx, project: &ProjectRoot) -> JoinHandle<Result<String, String>> {
    let (core, project) = (core.clone(), project.clone());
    spawn_local(async move {
        let read = config::load(&core, &project).await;
        read.map(|files| files.name.to_string())
            .map_err(|err| err.to_string())
    })
}

fn start(core: &AsyncCx, view: ViewId, name: &'static str) -> JoinHandle<Result<(), CmdError>> {
    let core = core.clone();
    spawn_local(async move { run_in(&core, view, name).await })
}

fn enter(core: &AsyncCx, dir: &Path) {
    core.update(|cx| {
        let ed = cx.editor();
        let shown = ed.views.get(common::selected(ed)).expect("a window").buffer;
        ed.buffers.get_mut(shown).expect("a buffer").dir = dir.to_path_buf();
    })
    .expect("free");
}

fn selected_buffer(core: &AsyncCx) -> BufferId {
    let buffer = core.read(|r| {
        r.editor()
            .views
            .get(common::selected(r.editor()))
            .map(|v| v.buffer)
    });
    buffer.expect("free").expect("a window")
}

fn retype(core: &AsyncCx, text: &str) {
    let buffer = selected_buffer(core);
    core.update(|cx| {
        cx.editor().flush(buffer);
        let len = cx.editor().buffers.get(buffer).expect("a buffer").text().len();
        let mut edit = cx.edit(buffer).expect("writable");
        edit.replace(0..len, text).expect("in the text");
    })
    .expect("free");
}

async fn save_as_text(core: &AsyncCx, text: &str) {
    retype(core, text);
    save::save(core, selected_buffer(core), &CancelToken::detached())
        .await
        .expect("saved");
    settle().await;
}

fn trust_below(core: &AsyncCx, dir: &Path) {
    core.update(|cx| {
        let options = &cx.editor().reg.options;
        let option = options.id("project.trusted_dirs").expect("declared");
        let dirs: Rc<[Value]> = Rc::from([Value::Str(Arc::from(dir.to_string_lossy().as_ref()))]);
        let request = SetRequest {
            option,
            scope: OptScope::Global,
            value: Some(Value::List(dirs)),
            source: Source::Session,
        };
        store::set_now(cx, request)
    })
    .expect("free")
    .expect("a list of directories");
}

async fn project(core: &AsyncCx, dir: &Path) -> ProjectRoot {
    find_root(core, dir).await.expect("lookup").expect("a project")
}

/// Equal lengths and coarse timestamps can hide the change from a stat check.
/// Later callers share the next read because the one in progress may already have stale text.
#[test]
fn a_load_never_answers_with_files_read_before_it_asked() {
    let file = |name: &str| format!("name = \"{name}\"\n");
    let dir = fixture("fresh", &[(".ned/project.toml", &file("one"))]);
    with_held_disk(None, async |core, disk| {
        let project = project(core, &dir).await;
        disk.hold("read", &dir);
        let first = loading(core, &project);
        disk.holds(core, 1).await;
        fs::write(dir.join(config::CONFIG_FILE), file("two")).expect("a file");
        let later = [loading(core, &project), loading(core, &project)];
        settle().await;
        disk.holds(core, 1).await;
        disk.release.add_permits(1);
        assert_eq!(first.await.expect("no panic").as_deref(), Ok("one"));
        disk.holds(core, 2).await;
        disk.release.add_permits(1);
        for load in later {
            assert_eq!(load.await.expect("no panic").as_deref(), Ok("two"));
        }
        settle().await;
        disk.holds(core, 2).await;
        let known = core.read(|r| config::files(r.editor(), &project.dir));
        assert_eq!(&*known.expect("free").expect("read").name, "two");
    });
}

#[test]
fn a_stalled_project_holds_up_no_other() {
    let stalled = fixture("stalled", &[(".ned/project.toml", TOOL)]);
    let other = fixture("other", &[(".ned/project.toml", TOOL)]);
    with_held_disk(None, async |core, disk| {
        let (stalled, other) = (project(core, &stalled).await, project(core, &other).await);
        disk.hold("read", &stalled.dir);
        let waiting = loading(core, &stalled);
        disk.holds(core, 1).await;
        assert_eq!(
            loading(core, &other).await.expect("no panic").as_deref(),
            Ok("tool")
        );
        assert!(!waiting.is_finished());
    });
}

/// Quit must win even when the disk reply is ready on the same poll.
#[test]
fn a_stopped_trust_command_changes_nothing() {
    for (held, answers_first) in [("canonicalize", false), ("read", false), ("read", true)] {
        let dir = fixture("stopped", &[(".ned/project.toml", RUN), ("main.c", "")]);
        with_held_disk(None, async |core, disk| {
            let (root, _) = visit_project(core, &dir, "main.c").await;
            asked(core).await;
            answer(core, "M-n").await;
            let changed = RUN.replace("./exe", "./exe --all");
            fs::write(dir.join(config::CONFIG_FILE), changed).expect("a file");
            disk.hold(held, &root);
            let trusting = start(core, selected(core), "project.trust");
            disk.holds(core, 1).await;
            if answers_first {
                disk.release.add_permits(1);
            }
            core.services().interrupt.quit.bump();
            settle().await;
            assert!(trusting.is_finished(), "{held}: the key ends the wait");
            let outcome = trusting.await.expect("no panic");
            assert!(matches!(outcome, Err(CmdError::Quit)), "{held}: {outcome:?}");
            disk.release.add_permits(1);
            settle().await;
            assert_eq!(pin(core, &root), RUN_PIN, "{held}: the change does not apply");
            assert_eq!(
                decision(core, &root, RUN_PIN),
                trust::TrustState::Untrusted,
                "{held}"
            );
            assert_eq!(open_prompts(core), 0, "{held}");
        });
    }
}

#[test]
fn an_older_trust_command_never_undoes_a_newer_one() {
    use trust::TrustState::{Trusted, Untrusted};
    for (first, second, left) in [
        ("project.trust", "project.revoke_trust", Untrusted),
        ("project.revoke_trust", "project.trust", Trusted),
    ] {
        let dir = fixture("overtaken", &[(".ned/project.toml", RUN)]);
        let link = fixture("overtaken-link", &[]);
        if !symlink_or_skip(&dir, &link) {
            return;
        }
        with_held_disk(None, async |core, disk| {
            let view = selected(core);
            disk.hold("canonicalize", &link);
            enter(core, &link);
            let older = start(core, view, first);
            disk.holds(core, 1).await;
            enter(core, &dir);
            let newer = start(core, view, second);
            newer.await.expect("no panic").expect("it decides");
            disk.release.add_permits(1);
            let refused = older.await.expect("no panic").expect_err("too late");
            assert!(matches!(refused, CmdError::Cancelled), "{refused}");
            assert_eq!(decision(core, &dir, RUN_PIN), left, "{first}, then {second}");
        });
    }
}

/// Two nested projects share the repository's own programs and the decision about them.
#[test]
fn repository_programs_keep_their_own_root_through_a_project_decision() {
    use trust::TrustState::{Denied, Trusted, Untrusted};

    struct Programs(PathBuf);

    fn part() -> trust::Pending {
        trust::repository_part(
            "core.fsmonitor = my-watch\n".into(),
            vec!["core.fsmonitor".into()],
        )
    }

    impl trust::RepositoryPrograms for Programs {
        fn pending(
            &self,
            _: AsyncCx,
            _: PathBuf,
        ) -> LocalBoxFuture<'static, Option<(PathBuf, trust::Pending)>> {
            Box::pin(std::future::ready(Some((self.0.clone(), part()))))
        }

        fn options(
            &self,
            _: AsyncCx,
            _: PathBuf,
            _: bool,
            _: CancelToken,
        ) -> LocalBoxFuture<'static, Result<trust::GitOptions, CmdError>> {
            unreachable!("no git command runs")
        }

        fn decided(&self, _: &mut Cx<'_>) {}
    }

    let top = fixture(
        "repository",
        &[("a/.ned/project.toml", RUN), ("b/.ned/project.toml", RUN)],
    );
    let (a, b) = (top.join("a"), top.join("b"));
    with_held_disk(None, async |core, disk| {
        let repos = trust::Repositories(Rc::new(Programs(top.clone())));
        core.update(|cx| cx.editor().ext.insert(repos)).expect("free");
        let git = || trust::decision(&core.services().store, &top, trust::GIT_CONFIG, &part().sha256);
        enter(core, &a);
        disk.hold("read", &a);
        let first = start(core, selected(core), "project.trust");
        disk.holds(core, 1).await;
        enter(core, &b);
        run(core, "project.revoke_trust").await.expect("revokes");
        disk.let_go();
        disk.release.add_permits(1);
        assert!(matches!(first.await.expect("no panic"), Err(CmdError::Cancelled)));
        assert_eq!(git(), Untrusted);
        assert_eq!(decision(core, &a, RUN_PIN), Untrusted);
        run(core, "project.trust").await.expect("trusts both parts");
        assert_eq!(git(), Trusted);
        assert_eq!(decision(core, &b, RUN_PIN), Trusted);
        run(core, "project.review_trust").await.expect("review");
        assert!(review_text(core).contains("my-watch"));
        run(core, "project.deny").await.expect("denies both parts");
        assert_eq!(git(), Denied);
        assert_eq!(decision(core, &b, RUN_PIN), Denied);
        enter(core, &b);
        run(core, "project.revoke_trust")
            .await
            .expect("forgets both parts");
        assert_eq!(git(), Untrusted);
        assert_eq!(decision(core, &b, RUN_PIN), Untrusted);
    });
}

#[test]
fn revoking_trust_reaches_the_project_through_a_link_too() {
    let dir = fixture(
        "linked",
        &[(".ned/project.toml", "[env]\nLEVEL = \"1\"\n"), ("main.c", "")],
    );
    let link = fixture("linked-link", &[]);
    if !symlink_or_skip(&dir, &link) {
        return;
    }
    with_loop(async |core| {
        visit(core, &dir, "main.c").await;
        asked(core).await;
        answer(core, "M-y").await;
        let project = project(core, &link).await;
        assert!(loading(core, &project).await.expect("no panic").is_ok());
        let applies = || [&dir, &link].map(|root| environment(core, root).len());
        assert_eq!(applies(), [1, 1], "trusted once for both names");
        run(core, "project.revoke_trust").await.expect("revokes");
        assert_eq!(applies(), [0, 0]);
    });
}

fn level(core: &AsyncCx, root: &Path) -> Option<String> {
    let set = environment(core, root).pop()?;
    Some(set.1?.to_string_lossy().into_owned())
}

fn level_file(level: &str) -> String {
    format!("[env]\nLEVEL = \"{level}\"\n")
}

fn relink(link: &Path, dir: &Path) {
    ned_platform::fs::ops::remove_file(link).expect("the link goes");
    assert!(symlink_or_skip(dir, link));
}

#[test]
fn a_read_that_finds_the_same_text_still_overtakes_an_older_one() {
    let dir = fixture("there-and-back", &[(".ned/project.toml", &level_file("1"))]);
    let link = fixture("there-and-back-link", &[]);
    if !symlink_or_skip(&dir, &link) {
        return;
    }
    with_held_disk(None, async |core, disk| {
        trust_below(core, &dir);
        let (named, linked) = (project(core, &dir).await, project(core, &link).await);
        assert!(loading(core, &named).await.expect("no panic").is_ok());
        let toml = dir.join(config::CONFIG_FILE);
        fs::write(&toml, level_file("2")).expect("a file");
        disk.hold("read", &dir);
        let older = loading(core, &linked);
        disk.holds(core, 1).await;
        disk.let_go();
        fs::write(&toml, level_file("1")).expect("a file");
        assert!(loading(core, &named).await.expect("no panic").is_ok());
        disk.release.add_permits(1);
        assert!(older.await.expect("no panic").is_ok());
        let levels = [&dir, &link].map(|root| level(core, root));
        assert_eq!(levels, [Some("1".to_owned()), Some("1".to_owned())]);
    });
}

#[test]
fn a_denial_counts_for_the_reviewed_project_when_its_link_moved() {
    let settings = format!("{}\n{RUN}", level_file("1"));
    let dir = fixture("reviewed", &[(".ned/project.toml", &settings), ("main.c", "")]);
    let other = fixture("reviewed-other", &[(".ned/project.toml", &level_file("2"))]);
    let link = fixture("reviewed-link", &[]);
    if !symlink_or_skip(&dir, &link) {
        return;
    }
    with_loop(async |core| {
        visit(core, &dir, "main.c").await;
        asked(core).await;
        answer(core, "M-y").await;
        let linked = project(core, &link).await;
        assert!(loading(core, &linked).await.expect("no panic").is_ok());
        enter(core, &link);
        run(core, "project.review_trust").await.expect("a review");
        relink(&link, &other);
        assert!(loading(core, &linked).await.expect("no panic").is_ok());
        asked(core).await;
        answer(core, "M-n").await;
        assert_eq!(
            (level(core, &dir).as_deref(), applied(core, &dir).1),
            (Some("1"), 1)
        );
        run(core, "project.deny").await.expect("denies what it shows");
        settle().await;
        assert_eq!((level(core, &dir), applied(core, &dir).1), (None, 0));
        config::load(core, &project(core, &dir).await)
            .await
            .expect("unchanged");
        assert_eq!((level(core, &dir), applied(core, &dir).1), (None, 0));
    });
}

#[test]
fn a_yes_counts_for_the_named_project_when_its_link_moved() {
    let dir = fixture("asked-by-link", &[(".ned/project.toml", &level_file("1"))]);
    let other = fixture("asked-by-link-other", &[(".ned/project.toml", &level_file("2"))]);
    for still_named in [true, false] {
        let link = fixture("asked-by-link-link", &[]);
        if !symlink_or_skip(&dir, &link) {
            return;
        }
        with_loop(async |core| {
            let (linked, named) = (project(core, &link).await, project(core, &dir).await);
            config::load(core, &linked).await.expect("a project");
            let label = asked(core).await;
            assert!(label.contains("asked-by-link-link"), "{label}");
            if still_named {
                config::load(core, &named).await.expect("the same project");
            }
            relink(&link, &other);
            config::load(core, &linked).await.expect("the other project");
            settle().await;
            assert_eq!(open_prompts(core), 1, "a second offer waits behind the first");
            answer(core, "M-y").await;
            assert!(asked(core).await.contains("asked-by-link-link"));
            answer(core, "M-n").await;
            if !still_named {
                assert_eq!(level(core, &dir), None, "nothing applies until the next visit");
                config::load(core, &named).await.expect("the original project");
                settle().await;
            }
            assert_eq!(level(core, &dir).as_deref(), Some("1"));
            assert_eq!(level(core, &link), None);
            assert_eq!(open_prompts(core), 0);
        });
    }
}

/// The answer applies to the original project. The waiting process needs the link's new target.
#[test]
fn a_waiter_follows_its_own_link_after_an_answer() {
    let dir = fixture("joined-real", &[(config::CONFIG_FILE, &level_file("1"))]);
    let other = fixture("joined-other", &[(config::CONFIG_FILE, &level_file("2"))]);
    let link = fixture("joined-link", &[]);
    if !symlink_or_skip(&dir, &link) {
        return;
    }
    with_loop(async |core| {
        enter(core, &other);
        run(core, "project.trust")
            .await
            .expect("trusts the second project");
        fs::write(other.join(config::CONFIG_FILE), level_file("3")).expect("changed");
        let linked = project(core, &link).await;
        config::load(core, &project(core, &dir).await)
            .await
            .expect("the first project");
        asked(core).await;
        config::load(core, &linked).await.expect("the same project");
        assert!(asked_for(core, &link, Use::Process("make")).await.is_some());
        relink(&link, &other);
        config::load(core, &linked).await.expect("the second project");
        assert_eq!(open_prompts(core), 1);
        answer(core, "M-y").await;
        assert_eq!(level(core, &dir).as_deref(), Some("1"));
        assert_eq!(level(core, &link), None);
        assert!(asked(core).await.contains("make with LEVEL=3"));
        answer(core, "M-y").await;
        assert_eq!(level(core, &link).as_deref(), Some("3"));
    });
}

#[test]
fn an_external_change_waits_for_a_visit_to_ask_about_lua() {
    let dir = fixture("changed-lua", &[(config::LUA_FILE, "return 1\n"), ("main.c", "")]);
    with_loop(async |core| {
        visit_project(core, &dir, config::LUA_FILE).await;
        asked(core).await;
        answer(core, "M-y").await;
        fs::write(dir.join(config::LUA_FILE), "return 2\n").expect("changed");
        sync::check(core, selected_buffer(core)).await.expect("checked");
        until(core, "the new source", |core| {
            core.read(|r| {
                config::files(r.editor(), &dir)
                    .is_some_and(|files| files.snapshot.lua.as_deref() == Some("return 2\n"))
            })
            .expect("free")
        })
        .await;
        settle().await;
        assert_eq!(open_prompts(core), 0);
        visit(core, &dir, "main.c").await;
        assert!(asked(core).await.contains(config::LUA_FILE));
        answer(core, "M-n").await;
        visit(core, &dir, config::LUA_FILE).await;
        save_as_text(core, "return 3\n").await;
        assert!(asked(core).await.contains(config::LUA_FILE), "saving still asks");
        answer(core, "M-n").await;
    });
}

/// Only the resolved path identifies `settings.toml` as the project's configuration.
#[test]
fn a_save_through_a_link_to_the_file_reaches_the_project() {
    let dir = fixture("file-link", &[(".ned/project.toml", &level_file("1"))]);
    let outside = fixture("file-link-outside", &[("other.c", "")]);
    for (folder, saved) in [(&dir, "2"), (&outside, "3")] {
        if !symlink_or_skip(dir.join(config::CONFIG_FILE), folder.join("settings.toml")) {
            return;
        }
        with_held_disk(None, async |core, disk| {
            trust_below(core, &dir);
            let project = project(core, &dir).await;
            assert!(loading(core, &project).await.expect("no panic").is_ok());
            visit(core, folder, "settings.toml").await;
            disk.hold("read", &dir);
            let waiting = loading(core, &project);
            disk.holds(core, 1).await;
            save_as_text(core, &level_file(saved)).await;
            disk.let_go();
            disk.release.add_permits(1);
            assert!(waiting.await.expect("no panic").is_ok());
            assert_eq!(
                level(core, &dir).as_deref(),
                Some(saved),
                "who waited gets the saved text"
            );
            save_as_text(core, &level_file("9")).await;
            assert_eq!(level(core, &dir).as_deref(), Some("9"), "nobody else asked");
        });
    }
}

/// The projects share a file but cache separate snapshots.
#[test]
fn a_save_reaches_both_the_visited_and_the_real_project_file() {
    let dir = fixture("linked-settings", &[(".ned/marker", "")]);
    let real = fixture("shared-settings", &[(config::CONFIG_FILE, &level_file("1"))]);
    if !symlink_or_skip(real.join(config::CONFIG_FILE), dir.join(config::CONFIG_FILE)) {
        return;
    }
    with_loop(async |core| {
        trust_below(core, dir.parent().expect("a parent"));
        config::load(core, &project(core, &real).await)
            .await
            .expect("the target");
        visit_project(core, &dir, config::CONFIG_FILE).await;
        for root in [&dir, &real] {
            assert_eq!(level(core, root).as_deref(), Some("1"));
        }
        save_as_text(core, &level_file("2")).await;
        for root in [&dir, &real] {
            assert_eq!(level(core, root).as_deref(), Some("2"));
        }
    });
}

#[derive(Default)]
struct Compiled(Vec<String>);

fn define_compile(core: &AsyncCx) {
    fn compile(cx: &mut Cx<'_>, _: &Invocation, args: &Args) -> CmdResult {
        let [ArgValue::Value(Value::Map(map)), ArgValue::Path(_)] = args.0.as_slice() else {
            panic!("expected a table and a path: {args:?}");
        };
        let command = map.get("input").or_else(|| map.get("command"));
        let command = command.and_then(Value::as_str).expect("a command").to_owned();
        cx.editor().ext.get_or_default::<Compiled>().0.push(command);
        Ok(())
    }
    core.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("compile");
        let def = CommandDef::anywhere("compile.project", "Notes the command.", Handler::Sync(compile));
        Registrar::new(ed, unit, OwnerClass::Base).command(def)
    })
    .expect("free")
    .expect("defined");
}

fn compiled(core: &AsyncCx) -> Vec<String> {
    core.read(|r| r.editor().ext.get::<Compiled>().map(|c| c.0.clone()))
        .expect("free")
        .unwrap_or_default()
}

async fn pick(core: &AsyncCx, name: &str) {
    let label = asked(core).await;
    assert!(label.starts_with("Task of "), "{label}");
    let (id, _) = question(core).expect("the picker");
    core.update(|cx| accept(cx, id, ArgValue::Text(Arc::from(name))))
        .expect("free");
    settle().await;
}

/// A task can keep its name while its command changes under an open picker.
#[test]
fn only_tasks_of_the_current_trusted_file_run() {
    let dir = fixture("task-text", &[(".ned/project.toml", RUN), ("main.c", "")]);
    let changed = RUN.replace("./exe", "./exe --all");
    with_loop(async |core| {
        define_compile(core);
        trusted_then_changed(core, &dir, &changed).await;
        let project = project(core, &dir).await;
        let read = async |text: &str| {
            fs::write(dir.join(config::CONFIG_FILE), text).expect("a file");
            config::load(core, &project).await.expect("read again");
            settle().await;
        };
        let view = selected(core);
        let running = start(core, view, "project.run_task");
        assert!(asked(core).await.starts_with("Trust the changed "));
        read(RUN).await;
        answer(core, "n").await;
        pick(core, "run").await;
        running.await.expect("no panic").expect("the trusted task");
        assert_eq!(compiled(core), ["make && ./exe"]);

        let running = start(core, view, "project.run_task");
        assert!(asked(core).await.starts_with("Task of "));
        read(&changed).await;
        pick(core, "run").await;
        let refused = running.await.expect("no panic").expect_err("another text");
        assert!(matches!(refused, CmdError::Cancelled), "{refused}");
        assert_eq!(compiled(core), ["make && ./exe"]);
    });
}

/// Accepting a stale prompt trusts neither version.
#[test]
fn a_yes_counts_only_for_the_text_it_was_about() {
    let dir = fixture("asked-before", &[(".ned/project.toml", RUN), ("main.c", "")]);
    with_loop(async |core| {
        let (root, _) = visit_project(core, &dir, "main.c").await;
        asked(core).await;
        let changed = RUN.replace("./exe", "./exe --all");
        fs::write(dir.join(config::CONFIG_FILE), changed).expect("a file");
        config::load(core, &project(core, &dir).await)
            .await
            .expect("read");
        settle().await;
        let now = pin(core, &root);
        answer(core, "M-y").await;
        assert_eq!(decision(core, &root, RUN_PIN), trust::TrustState::Untrusted);
        assert_eq!(decision(core, &root, &now), trust::TrustState::Untrusted);
        assert_eq!(open_prompts(core), 0);
        assert!(asked_for(core, &root, Use::Tasks).await.is_some());
        answer(core, "M-y").await;
        assert_eq!(decision(core, &root, &now), trust::TrustState::Trusted);
    });
}

#[test]
fn a_no_stands_against_an_older_yes_that_still_reads() {
    let dir = fixture("refused", &[(".ned/project.toml", RUN), ("main.c", "")]);
    with_held_disk(None, async |core, disk| {
        let view = selected(core);
        let (root, dir_name) = visit_project(core, &dir, "main.c").await;
        asked(core).await;
        disk.hold("read", &root);
        let trusting = start(core, view, "project.trust");
        disk.holds(core, 1).await;
        answer(core, "M-n").await;
        disk.release.add_permits(1);
        let refused = trusting.await.expect("no panic").expect_err("too late");
        assert!(matches!(refused, CmdError::Cancelled), "{refused}");
        assert_eq!(decision(core, &root, RUN_PIN), trust::TrustState::Untrusted);
        assert_eq!(applied(core, &root), (dir_name, 0, 0));
    });
}

/// Refusing a changed command still lets revocation clear trust in the previous one.
#[test]
fn a_no_does_not_stop_an_older_revocation() {
    let dir = fixture("revoked-too", &[(".ned/project.toml", RUN), ("main.c", "")]);
    with_held_disk(None, async |core, disk| {
        let view = selected(core);
        let changed = RUN.replace("./exe", "./exe --all");
        let root = trusted_then_changed(core, &dir, &changed).await;
        assert!(asked_for(core, &root, Use::Tasks).await.is_some());
        disk.hold("read", &root);
        let revoking = start(core, view, "project.revoke_trust");
        disk.holds(core, 1).await;
        answer(core, "n").await;
        assert_eq!(open_prompts(core), 0);
        assert!(asked_for(core, &root, Use::Tasks).await.is_none());
        assert_eq!(decision(core, &root, RUN_PIN), trust::TrustState::Trusted);
        disk.release.add_permits(1);
        revoking.await.expect("no panic").expect("it revokes");
        assert_eq!(decision(core, &root, RUN_PIN), trust::TrustState::Untrusted);
    });
}

/// `Unsupported` permits trust by the given path. A timeout must leave trust unchanged.
#[test]
fn a_failed_lookup_of_the_root_changes_no_trust() {
    let dir = fixture(
        "nameless",
        &[(".ned/project.toml", &level_file("1")), ("main.c", "")],
    );
    let link = fixture("nameless-link", &[]);
    if !symlink_or_skip(&dir, &link) {
        return;
    }
    with_held_disk(None, async |core, disk| {
        disk.refuse_real_path(&dir, Some(io::ErrorKind::Unsupported));
        visit(core, &dir, "main.c").await;
        asked(core).await;
        answer(core, "M-y").await;
        assert_eq!(level(core, &dir).as_deref(), Some("1"), "by the root as found");
        disk.refuse_real_path(&dir, None);
        let linked = project(core, &link).await;
        assert!(loading(core, &linked).await.expect("no panic").is_ok());
        disk.refuse_real_path(&link, Some(io::ErrorKind::TimedOut));
        enter(core, &link);
        for command in ["project.revoke_trust", "project.trust"] {
            let failed = run(core, command).await.expect_err("whose trust?");
            assert!(
                failed.to_string().contains("cannot be read"),
                "{command}: {failed}"
            );
        }
        assert!(loading(core, &linked).await.expect("no panic").is_err());
        let levels = || [&dir, &link].map(|root| level(core, root));
        assert_eq!(levels(), [Some("1".to_owned()), Some("1".to_owned())]);
        disk.refuse_real_path(&link, None);
        run(core, "project.revoke_trust").await.expect("it revokes");
        assert_eq!(levels(), [None, None]);
    });
}

#[test]
fn a_text_that_a_save_replaced_is_not_applied() {
    let file = |name: &str| format!("name = \"{name}\"\n");
    let dir = fixture("replaced", &[(".ned/project.toml", &file("one"))]);
    let link = fixture("replaced-link", &[]);
    let names = if symlink_or_skip(&dir, &link) {
        vec![&dir, &link]
    } else {
        vec![&dir]
    };
    for first_reader in names {
        with_held_disk(None, async |core, disk| {
            fs::write(dir.join(config::CONFIG_FILE), file("one")).expect("a file");
            trust_below(core, dir.parent().expect("a parent"));
            let (root, _) = visit_project(core, &dir, ".ned/project.toml").await;
            save_as_text(core, &file("two")).await;
            let reader = project(core, first_reader).await;
            disk.hold("read", &root);
            let waiting = loading(core, &reader);
            disk.holds(core, 1).await;
            save_as_text(core, &file("three")).await;
            disk.release.add_permits(1);
            settle().await;
            assert!(!waiting.is_finished(), "it read the text of before");
            assert_ne!(applied(core, &reader.dir).0, "three");
            disk.let_go();
            disk.release.add_permits(2);
            let read = waiting.await.expect("no panic");
            assert_eq!(read.as_deref(), Ok("three"));
            settle().await;
            assert_eq!(applied(core, &root).0, "three");
        });
    }
}

/// If the read fails, the previous environment still applies but tasks stay hidden.
#[test]
fn a_program_started_after_a_save_waits_for_the_saved_settings() {
    let with_task = |level: &str| format!("{}\n{RUN}", level_file(level));
    let dir = fixture("saved-env", &[(".ned/project.toml", &with_task("1"))]);
    with_held_disk(None, async |core, disk| {
        trust_below(core, &dir);
        let (root, _) = visit_project(core, &dir, ".ned/project.toml").await;
        let started = Rc::new(RefCell::new(Vec::new()));
        let start_program = || {
            let (started, at) = (Rc::clone(&started), root.clone());
            core.update(|cx| match ask::ready(cx, &root, &Use::Process("make")) {
                Ready::Now => panic!("the files are out of date"),
                Ready::Asking(asking) => asking.then(cx, move |cx| {
                    let set = config::environment(cx.editor(), &at);
                    started
                        .borrow_mut()
                        .extend(set.into_iter().filter_map(|(_, level)| level));
                }),
            })
            .expect("free");
        };
        disk.hold("read", &root);
        save_as_text(core, &with_task("2")).await;
        start_program();
        settle().await;
        assert!(started.borrow().is_empty(), "it waits");
        assert_eq!(applied(core, &root).1, 0, "no task of the text of before");
        assert_eq!(level(core, &root).as_deref(), Some("1"), "what applied goes on");
        disk.let_go();
        disk.release.add_permits(1);
        until(core, "the program", |_| started.borrow().len() == 1).await;

        disk.hold("canonicalize", &root);
        save_as_text(core, &with_task("3")).await;
        let toml = dir.join(config::CONFIG_FILE);
        fs::remove_file(&toml).expect("removed");
        fs::create_dir(&toml).expect("a directory, which no read opens");
        start_program();
        disk.let_go();
        disk.release.add_permits(1);
        until(core, "the program", |_| started.borrow().len() == 2).await;
        assert_eq!(*started.borrow(), ["2", "2"].map(OsString::from));
        assert_eq!(applied(core, &root).1, 0);
    });
}

async fn asked_for(core: &AsyncCx, root: &Path, wants: Use<'static>) -> Option<String> {
    let asking = core
        .update(|cx| match ask::ready(cx, root, &wants) {
            Ready::Asking(asking) => {
                asking.then(cx, |_| {});
                true
            }
            Ready::Now => false,
        })
        .expect("free");
    if asking { Some(asked(core).await) } else { None }
}

fn environment(core: &AsyncCx, root: &Path) -> Vec<(OsString, Option<OsString>)> {
    core.read(|r| config::environment(r.editor(), root))
        .expect("free")
}

#[test]
fn a_changed_task_alone_keeps_the_trusted_env_in_the_next_session_too() {
    let toml = format!("{TOOL}\n[env]\nLEVEL = \"2\"\n");
    let dir = fixture(
        "changed-task-env",
        &[(".ned/project.toml", &toml), ("main.c", "")],
    );
    let state = fixture("changed-task-env-state", &[]);
    let level = [(OsString::from("LEVEL"), Some(OsString::from("2")))];
    common::with_loop(TestCore::with_state(&state), async |core| {
        visit_project(core, &dir, "main.c").await;
        asked(core).await;
        answer(core, "M-y").await;
        finish_session(core).await;
    });
    fs::write(
        dir.join(".ned/project.toml"),
        toml.replace("cmd = \"make\"", "cmd = \"make install\""),
    )
    .expect("a file");
    common::with_loop(TestCore::with_state(&state), async |core| {
        let (root, dir_name) = visit_project(core, &dir, "main.c").await;
        assert_eq!(
            open_prompts(core),
            0,
            "the changed file asks nothing as it applies"
        );
        assert_eq!(environment(core, &root), level, "its unchanged [env] applies");
        assert_eq!(applied(core, &root), ("tool".to_owned(), 0, 1), "its task waits");
        assert_eq!(asked_for(core, &root, Use::Process("make")).await, None);
        assert_eq!(
            asked_for(core, &root, Use::Tasks).await,
            Some(format!(
                "Trust the changed .ned/project.toml of {dir_name}? (M-y, n, v view) "
            ))
        );
        answer(core, "n").await;
        assert_eq!(
            environment(core, &root),
            level,
            "`n` refuses the changed task alone"
        );
    });
}

#[test]
fn a_changed_env_asks_as_a_process_would_start() {
    let toml = format!("{TOOL}\n[env]\nLEVEL = \"2\"\n");
    let dir = fixture("changed-env", &[(".ned/project.toml", &toml), ("main.c", "")]);
    with_loop(async |core| {
        let (root, _) = visit_project(core, &dir, "main.c").await;
        asked(core).await;
        answer(core, "M-y").await;
        let project = find_root(core, &dir).await.expect("lookup").expect("a project");
        fs::write(dir.join(".ned/project.toml"), toml.replace("\"2\"", "\"3\"")).expect("a file");
        config::load(core, &project).await.expect("read again");
        settle().await;
        assert_eq!(open_prompts(core), 0, "the save asks nothing");
        assert_eq!(environment(core, &root), [], "the changed [env] waits");
        let asked = asked_for(core, &root, Use::Process("make")).await;
        assert!(
            asked.as_deref().is_some_and(|q| q.contains("wants to run make")),
            "{asked:?}"
        );
        answer(core, "M-y").await;
        let level = [(OsString::from("LEVEL"), Some(OsString::from("3")))];
        assert_eq!(environment(core, &root), level);
    });
}

#[test]
fn another_editors_unrelated_decision_cannot_restore_revoked_trust() {
    let dir = fixture("revoke", &[(".ned/project.toml", RUN), ("main.c", "")]);
    for revoke_first in [true, false] {
        let state = fixture(&format!("revoke-{revoke_first}"), &[]);
        common::with_loop(TestCore::with_state(&state), async |core| {
            visit_project(core, &dir, "main.c").await;
            asked(core).await;
            answer(core, "M-y").await;
            finish_session(core).await;
        });
        let other = TestCore::with_state(&state);
        load_stores(&other);
        let unrelated = || {
            let store = &other.core.services().store;
            trust::decide(
                store,
                &state,
                &[trust::Pending {
                    file: ".ned/project.lua",
                    sha256: "abc".into(),
                    content: Arc::from(""),
                    items: Vec::new(),
                }],
                trust::Decision::Denied,
                1,
            );
            other.rt.block_on(finish_session(&other.core));
        };
        let revoker = TestCore::with_state(&state);
        load_stores(&revoker);
        if !revoke_first {
            unrelated();
        }
        common::with_loop(revoker, async |core| {
            visit_project(core, &dir, "main.c").await;
            assert_eq!(open_prompts(core), 0);
            run(core, "project.revoke_trust").await.expect("revoke");
            finish_session(core).await;
        });
        if revoke_first {
            unrelated();
        }
        common::with_loop(TestCore::with_state(&state), async |core| {
            let (root, _) = visit_project(core, &dir, "main.c").await;
            assert_eq!(
                trust::decision(&core.services().store, &root, ".ned/project.toml", RUN_PIN),
                trust::TrustState::Untrusted
            );
            asked(core).await;
            answer(core, "M-n").await;
        });
    }
}

#[test]
fn a_trusted_project_asks_nothing_in_the_next_session_until_a_command_changes() {
    let dir = fixture("restart", &[(".ned/project.toml", RUN), ("main.c", "")]);
    let state = fixture("restart-state", &[]);
    common::with_loop(TestCore::with_state(&state), async |core| {
        let (root, _) = visit_project(core, &dir, "main.c").await;
        asked(core).await;
        assert_eq!(pin(core, &root), RUN_PIN);
        answer(core, "M-y").await;
        finish_session(core).await;
    });
    let saved = fs::read_to_string(state.join("trust.json")).expect("the decision is saved");
    assert!(saved.contains(RUN_PIN), "{saved}");
    common::with_loop(TestCore::with_state(&state), async |core| {
        let (root, dir_name) = visit_project(core, &dir, "main.c").await;
        assert_eq!(pin(core, &root), RUN_PIN, "the same pin in every session");
        assert_eq!(open_prompts(core), 0, "trusted in the session before");
        assert_eq!(applied(core, &root), (dir_name, 1, 0), "its task is offered");
        let project = find_root(core, &dir).await.expect("lookup").expect("a project");
        fs::write(dir.join(".ned/project.toml"), RUN.replace("./exe", "./exe --all")).expect("a file");
        config::load(core, &project).await.expect("read again");
        settle().await;
        assert_eq!(
            open_prompts(core),
            0,
            "a change of a trusted file asks nothing as it applies"
        );
        assert!(
            asked_for(core, &root, Use::Tasks).await.is_some(),
            "the changed task asks when it would run"
        );
    });
}

#[test]
fn a_denial_in_the_review_holds_in_the_next_session_until_a_command_changes() {
    let dir = fixture("denied", &[(".ned/project.toml", RUN), ("main.c", "")]);
    let state = fixture("denied-state", &[]);
    common::with_loop(TestCore::with_state(&state), async |core| {
        let (root, dir_name) = visit_project(core, &dir, "main.c").await;
        asked(core).await;
        answer(core, "M-v").await;
        until(core, "the review", |core| {
            shown(core).starts_with("project trust:")
        })
        .await;
        run(core, "project.deny")
            .await
            .expect("denies what the review shows");
        assert_eq!(applied(core, &root), (dir_name, 0, 0));
        finish_session(core).await;
    });
    common::with_loop(TestCore::with_state(&state), async |core| {
        let (root, dir_name) = visit_project(core, &dir, "main.c").await;
        assert_eq!(
            decision(core, &root, RUN_PIN),
            trust::TrustState::Denied,
            "the new session loaded the denial for this command"
        );
        assert_eq!(open_prompts(core), 0, "denied in the session before");
        assert_eq!(applied(core, &root), (dir_name, 0, 0), "nothing of it applies");
        let project = find_root(core, &dir).await.expect("lookup").expect("a project");
        fs::write(dir.join(".ned/project.toml"), RUN.replace("./exe", "./exe --all")).expect("a file");
        config::load(core, &project).await.expect("read again");
        asked(core).await;
    });
}

fn review_text(core: &AsyncCx) -> String {
    core.read(|r| {
        let ed = r.editor();
        let view = ed
            .focused_frame()
            .and_then(|f| ed.focused_view(f))
            .expect("a window");
        let buffer = ed
            .buffers
            .get(ed.views.get(view).expect("shown").buffer)
            .expect("a buffer");
        let text = buffer.text();
        text.slice(0..text.len()).to_string()
    })
    .expect("free")
}

async fn review(core: &AsyncCx) {
    run(core, "project.review_trust").await.expect("a review");
    until(core, "the review", |core| {
        shown(core).starts_with("project trust:")
    })
    .await;
}

async fn trusted_then_changed(core: &AsyncCx, dir: &Path, changed: &str) -> PathBuf {
    let (root, _) = visit_project(core, dir, "main.c").await;
    asked(core).await;
    answer(core, "M-y").await;
    let project = find_root(core, dir).await.expect("lookup").expect("a project");
    fs::write(dir.join(config::CONFIG_FILE), changed).expect("a file");
    config::load(core, &project).await.expect("read again");
    settle().await;
    root
}

#[test]
fn trust_in_the_review_trusts_the_content_it_shows() {
    let dir = fixture("shown", &[(".ned/project.toml", RUN), ("main.c", "")]);
    with_loop(async |core| {
        let changed = RUN.replace("./exe", "./exe ");
        let root = trusted_then_changed(core, &dir, &changed).await;
        let shown_pin = pin(core, &root);
        review(core).await;
        assert!(review_text(core).ends_with(&changed));
        let project = find_root(core, &dir).await.expect("lookup").expect("a project");
        let again = RUN.replace("./exe", "./exe --all");
        fs::write(dir.join(config::CONFIG_FILE), &again).expect("a file");
        config::load(core, &project).await.expect("read again");
        settle().await;
        run(core, "project.trust")
            .await
            .expect("trusts what the review shows");
        let decided = |sha: &str| decision(core, &root, sha);
        assert_eq!(decided(&shown_pin), trust::TrustState::Trusted, "what it showed");
        let now = pin(core, &root);
        assert_ne!(now, shown_pin);
        assert_eq!(
            decided(&now),
            trust::TrustState::Untrusted,
            "not what changed behind it"
        );
    });
}
