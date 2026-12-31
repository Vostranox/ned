// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Tests drive `AsyncCx` directly unless they start a `CoreLoop` on the retained service lane.

#![allow(dead_code, reason = "each test target uses the helpers it needs")]
#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures_util::future::LocalBoxFuture;
use ned_base::{
    BufferId, Clock, CpuPool, FrameId, InputSeq, InterruptState, ItemKey, KeymapId, ManualClock, ModeId,
    PoolConfig, PromptId, RealClock, UnitId, ViewId,
};
use ned_core::AsyncCx;
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::CmdResult;
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::keymap::{Binding, map};
use ned_core::list::editable::EditTarget;
use ned_core::list::index::{ListBehavior, Visit};
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::prompt::buffer;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::runtime::{CoreLoop, PublishedViews, ServiceLane, Services, UiWaker, service_lane};
use ned_core::view::ops;
use ned_display::{
    ClipboardClient, InputEvent, InputOrigin, KeyInput, KeyboardOpts, MetricsTable, RouteEpoch, Snapshot,
    Subscriber, chord_of, input_lane, publish_channel,
};
use ned_platform::fs::{LocalVfs, Vfs};
use ned_platform::proc::NullInspector;
use ned_platform::watch::WatchHub;
use ned_proc::{EnvPolicy, Jobs};
use ned_store::{StoreConfig, StoreService};
use smallvec::SmallVec;
use tokio::runtime::Runtime;
use tokio::task::LocalSet;

/// Tests start with one 80 × 24 frame showing `scratch`.
pub struct TestCore {
    pub core: AsyncCx,
    pub rt: Runtime,
    pub lane: ServiceLane,
}

struct Stage {
    ui: Subscriber,
    clock: ManualClock,
}

/// Takes the snapshot the core published last, so it builds the next one.
pub fn take_snapshot(core: &AsyncCx) {
    core.read(|r| {
        let stage = r.editor().ext.get::<Stage>().expect("a stage");
        if stage.ui.pending()
            && let Some((_, id)) = stage.ui.take().unseen_question
            && let Some(ui) = r
                .editor()
                .ext
                .get::<ned_display::WeakInputSender>()
                .and_then(|ui| ui.upgrade())
        {
            ui.send(ned_display::UiMsg::QuestionShown(id));
        }
    })
    .expect("free");
}

pub(super) fn key_events(seq: &Cell<u64>, spec: &str) -> Vec<InputEvent> {
    KeyInput::try_spec(spec)
        .expect("valid keys")
        .into_iter()
        .map(|key| {
            let chord = chord_of(&key, &KeyboardOpts::default()).expect("a chord");
            seq.set(seq.get() + 1);
            InputEvent::Key {
                seq: InputSeq(seq.get()),
                key,
                chord,
                interrupt: None,
                bypassed: false,
                origin: InputOrigin::Interactive,
            }
        })
        .collect()
}

pub fn advance(core: &AsyncCx, by: Duration) {
    let clock = core
        .read(|r| r.editor().ext.get::<Stage>().expect("a stage").clock.clone())
        .expect("free");
    clock.advance(by);
}

impl TestCore {
    pub fn new() -> TestCore {
        Self::with_vfs(|cpu| Arc::new(LocalVfs::new(cpu)))
    }

    pub fn with_vfs(vfs: impl FnOnce(CpuPool) -> Arc<dyn Vfs>) -> TestCore {
        Self::build(vfs, None)
    }

    pub fn with_state(state: &Path) -> TestCore {
        Self::with_state_clock(state, Arc::new(RealClock))
    }

    /// Only the store uses this clock.
    pub fn with_state_clock(state: &Path, clock: Arc<dyn Clock>) -> TestCore {
        Self::build(|cpu| Arc::new(LocalVfs::new(cpu)), Some((state, clock)))
    }

    pub fn build(
        vfs: impl FnOnce(CpuPool) -> Arc<dyn Vfs>,
        state: Option<(&Path, Arc<dyn Clock>)>,
    ) -> TestCore {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (core_tx, lane) = service_lane();
        let loop_tx = core_tx.clone();
        let repaint = move || loop_tx.apply("a skipped build", |_| {});
        let (publisher, ui) = publish_channel(Snapshot::default(), Arc::new(|| {}), Arc::new(repaint));
        let manual = ManualClock::new();
        let cpu = CpuPool::new(PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        });
        let route = RouteEpoch::new();
        let store = match state {
            Some((dir, clock)) => StoreService::open(StoreConfig {
                dir: dir.to_path_buf(),
                cpu: cpu.clone(),
                clock,
                rt: rt.handle().clone(),
            }),
            None => StoreService::in_memory(),
        };
        let services = Services {
            clock: Arc::new(manual.clone()),
            interrupt: Arc::new(InterruptState::default()),
            core: core_tx,
            ui: UiWaker::none(),
            rt: rt.handle().clone(),
            cpu: cpu.clone(),
            jobs: Jobs::null(),
            env: Arc::new(EnvPolicy::from_process()),
            store,
            vfs: vfs(cpu),
            watch: WatchHub::inert(),
            inspector: Arc::new(NullInspector),
            clipboard: ClipboardClient::in_memory(),
            fonts: std::sync::Arc::new(ned_core::runtime::NoFonts),
            publisher,
            metrics: Arc::new(ArcSwap::from_pointee(MetricsTable::fixed(8, 20, 15))),
            route: route.clone(),
        };
        let mut editor = Editor::new(route);
        let unit = editor.units.open("ned-core");
        ned_core::install(&mut Registrar::new(&mut editor, unit, OwnerClass::Base))
            .expect("the core registers");
        bind_keys(&mut editor);
        editor.start(PathBuf::from("/"), (640, 480), 1.0);
        editor.ext.insert(Stage { ui, clock: manual });
        TestCore {
            core: AsyncCx::new(editor, services),
            rt,
            lane,
        }
    }

    pub fn scratch(&self) -> BufferId {
        self.core
            .read(|r| r.editor().buffers.by_name("scratch"))
            .expect("free")
            .expect("scratch exists")
    }

    pub fn window(&self) -> ViewId {
        self.core
            .read(|r| {
                let ed = r.editor();
                ed.focused_frame().and_then(|f| ed.focused_view(f))
            })
            .expect("free")
            .expect("a window exists")
    }

    /// The text of buffer `b`, or an empty string if the buffer is missing.
    pub fn text(&self, b: BufferId) -> String {
        self.core
            .read(|r| {
                let text = r
                    .editor()
                    .buffers
                    .get(b)
                    .map(|b| b.text().clone())
                    .unwrap_or_default();
                text.slice(0..text.len()).to_string()
            })
            .expect("free")
    }
}

pub(super) fn with_loop<R>(t: TestCore, body: impl AsyncFnOnce(&AsyncCx) -> R) -> R {
    let TestCore { core, rt, lane } = t;
    let (ui, input) = input_lane();
    core.update(|cx| cx.editor().ext.insert(ui.downgrade()))
        .expect("free");
    let local = LocalSet::new();
    local.spawn_local(CoreLoop::new(core.clone(), input, lane, PublishedViews::default()).run());
    local.block_on(&rt, body(&core))
}

pub(super) fn update<R>(t: &TestCore, f: impl FnOnce(&mut Cx<'_>) -> R) -> R {
    t.core.update(f).expect("the editor is free")
}

pub(super) fn frame(ed: &Editor) -> FrameId {
    ed.focused_frame().expect("a frame")
}

pub(super) fn selected(ed: &Editor) -> ViewId {
    ops::selected(ed, frame(ed)).expect("a selected window")
}

pub(super) fn innermost(ed: &Editor) -> Option<PromptId> {
    buffer::innermost(ed, ed.focused_frame()?)
}

pub(super) fn special(t: &TestCore, name: &str) -> BufferId {
    t.core
        .update(|cx| {
            cx.editor()
                .create_buffer(BufferSpec::new(name, BufferKind::Special).with_flags(BufferFlags::READ_ONLY))
        })
        .expect("free")
}

pub(super) struct Editable(pub(super) Rc<dyn EditTarget>);

impl ListBehavior for Editable {
    fn visit(&self, _: AsyncCx, _: BufferId, _: ItemKey, _: Visit) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async { Ok(()) })
    }

    fn editable(&self) -> Option<Rc<dyn EditTarget>> {
        Some(Rc::clone(&self.0))
    }
}

pub(super) fn mode_def(name: &str, kind: ModeKind, parent: Option<ModeId>) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(name),
        kind,
        parent,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from("A test mode."),
    }
}

/// The test core runs without Lua, so these bindings mirror `runtime/lua/ned/keys/*.lua`.
/// `ned-app`'s `integration_keys` and the keymap goldens check the Lua files themselves.
const KEYS: &[(&str, &str, &str, Option<&str>)] = &[
    ("global", "C-u", "prefix.universal", None),
    ("global", "M--", "prefix.negative", None),
    ("global", "[printable]", "edit.self_insert", None),
    ("command-count", "-", "prefix.negative", Some("prefix.no_digits")),
    ("command-count", "C-u", "prefix.universal", None),
    ("prompt", "C-g", "prompt.abort", None),
    ("prompt", "RET", "prompt.submit", None),
    ("question", "C-g", "prompt.abort", None),
    ("question", "[printable]", "prompt.read_key", None),
    ("question", "[t]", "prompt.read_key", None),
    ("question:yes-no-all", "!", "question.all", None),
    ("question:yes-no-all", ".", "question.last", None),
    ("question:yes-no-all", "RET", "question.stop", None),
    ("question:yes-no-all", "SPC", "question.yes", None),
    ("question:yes-no-all", "Y", "question.yes", None),
    ("question:yes-no-all", "n", "question.no", None),
    ("question:yes-no-all", "y", "question.yes", None),
    ("question:offer", "M-y", "question.yes", None),
    ("question:offer", "M-n", "question.no", None),
    ("question:offer", "M-v", "project.trust_view", None),
    ("question:trust-project", "M-y", "question.yes", None),
    ("question:trust-project", "SPC", "prompt.read_key", None),
    ("question:trust-project", "Y", "prompt.read_key", None),
    ("question:trust-project", "v", "project.trust_view", None),
    ("question:trust-project", "y", "prompt.read_key", None),
    ("yes-or-no", "n", "prompt.answer_no", None),
    ("yes-or-no", "y", "prompt.answer_yes", None),
];

fn bind_keys(editor: &mut Editor) {
    let unit = editor.units.open("keys (the core's tests)");
    let mut reg = Registrar::new(editor, unit, OwnerClass::Base);
    // Reserve the command from `ned-edit` so pages can suppress self-insertion.
    reg.command_id("edit.self_insert").expect("an id");
    reg.bind("page", "<remap> <edit.self_insert>", Binding::Undefined)
        .expect("the remap of page");
    for (map, keys, command, when) in KEYS {
        let mut binding = Binding::command(command);
        if let Some(name) = when {
            let predicate = map::named_predicate(reg.editor(), name).expect("a key predicate");
            binding = Binding::when(binding, predicate);
        }
        map::bind(&mut reg, map, keys, binding).expect("a key file's row");
    }
    for digit in 0..=9 {
        for mods in ["C-", "M-", "C-M-"] {
            map::bind(
                &mut reg,
                "global",
                &format!("{mods}{digit}"),
                Binding::command("prefix.digit"),
            )
            .expect("a digit chord");
        }
        map::bind(
            &mut reg,
            "command-count",
            &digit.to_string(),
            Binding::command("prefix.digit"),
        )
        .expect("a digit");
    }
}
