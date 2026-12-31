// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use common::TestCore;
use ned_base::{ModeId, OptionId, UnitId};
use ned_core::CmdError;
use ned_core::cx::Cx;
use ned_core::mode::def::{ModeDef, ModeKind};
use ned_core::option::store::{self, Rollback, SetRequest};
use ned_core::option::{
    DefaultValue, IntUnit, Opt, OptFlags, OptScope, OptType, OptionDef, OptionError, ScopeMask, Source, opt,
};
use ned_core::project::ProjectRoot;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::{Callback, Value};

const DEPTH: Opt<i64> = Opt {
    name: "test.depth",
    default: || -1,
};

/// The calls an applier saw: new and old value.
type Calls = Rc<RefCell<Vec<(Value, Value)>>>;

fn global(option: OptionId, value: i64) -> SetRequest {
    SetRequest {
        option,
        scope: OptScope::Global,
        value: Some(Value::Int(value)),
        source: Source::Unit {
            file: Arc::from("init.lua"),
            line: 3,
        },
    }
}

fn option(name: &str, ty: OptType, default: Value, apply: Option<Callback>) -> OptionDef {
    OptionDef {
        id: OptionId(0),
        name: Arc::from(name),
        ty,
        unit: IntUnit::Plain,
        default: DefaultValue::Value(default),
        doc: Arc::from("A test option."),
        group: Arc::from("test"),
        scopes: ScopeMask::all(),
        apply,
        flags: OptFlags::empty(),
        owner: UnitId::default(),
    }
}

fn int() -> OptType {
    OptType::Int { min: -100, max: 100 }
}

fn recorder(fail: i64) -> (Callback, Calls) {
    let calls: Calls = Rc::default();
    let seen = Rc::clone(&calls);
    let apply = Callback::Rust(Rc::new(move |_: &mut Cx<'_>, args: &[Value]| {
        let new = args.first().cloned().unwrap_or_default();
        seen.borrow_mut()
            .push((new.clone(), args.get(1).cloned().unwrap_or_default()));
        if new == Value::Int(fail) {
            return Err(CmdError::user(format!("{fail} is unlucky")));
        }
        Ok(Value::Nil)
    }));
    (apply, calls)
}

fn define(cx: &mut Cx<'_>, def: OptionDef) -> OptionId {
    let unit = cx.editor().units.open("test");
    Registrar::new(cx.editor(), unit, OwnerClass::User)
        .option(def)
        .expect("the option registers")
}

fn mode(cx: &mut Cx<'_>, name: &str, parent: ModeId, options: Vec<(OptionId, Value)>) -> ModeId {
    let unit = cx.editor().units.open("modes");
    let def = ModeDef {
        options,
        ..common::mode_def(name, ModeKind::Major, Some(parent))
    };
    Registrar::new(cx.editor(), unit, OwnerClass::User)
        .mode(def)
        .expect("the mode registers")
}

fn set(cx: &mut Cx<'_>, option: OptionId, scope: OptScope, value: Option<i64>) {
    store::set_now(
        cx,
        SetRequest {
            option,
            scope,
            value: value.map(Value::Int),
            source: Source::Session,
        },
    )
    .expect("a valid value");
}

mod option {
    use super::*;

    #[test]
    fn values_resolve_along_the_scope_chain() {
        let t = TestCore::new();
        let (buffer, view) = (t.scratch(), t.window());
        t.core
            .update(|cx| {
                let id = define(cx, option(DEPTH.name, int(), Value::Int(0), None));
                let code = ned_core::mode::named(cx.editor(), "code").expect("the built-in mode");
                let rust = mode(cx, "test-rust", code, vec![(id, Value::Int(4))]);
                let ed = cx.editor();
                let dir = ed.buffers.get(buffer).expect("scratch").dir.clone();
                let root = PathBuf::from("/project");
                ed.projects.insert(
                    dir,
                    Some(ProjectRoot {
                        dir: root.clone(),
                        name: Arc::from("project"),
                    }),
                );
                store::invalidate(ed);
                ed.buffers.get_mut(buffer).expect("scratch").major = rust;
                assert_eq!(opt(cx.editor(), DEPTH, buffer, view), 4, "the mode's definition");

                for (scope, value) in [
                    (OptScope::Global, 1),
                    (OptScope::Project(root.clone()), 2),
                    (OptScope::Mode(code), 3),
                    (OptScope::ProjectMode(root.clone(), code), 5),
                    (OptScope::EditorConfig(buffer), 6),
                    (OptScope::Buffer(buffer), 7),
                    (OptScope::View(view), 8),
                ] {
                    set(cx, id, scope, Some(value));
                }
                let read = |cx: &mut Cx<'_>| opt(cx.editor(), DEPTH, buffer, view);
                assert_eq!(read(cx), 8, "view");
                let (value, layer, provenance) = store::origin(cx.editor(), id, None, Some(view));
                assert_eq!((value, layer), (Value::Int(8), "view"));
                assert_eq!(provenance.map(|p| p.source), Some(Source::Session));
                set(cx, id, OptScope::View(view), None);
                assert_eq!(read(cx), 7, "buffer");
                set(cx, id, OptScope::Buffer(buffer), None);
                assert_eq!(read(cx), 6, ".editorconfig");
                set(cx, id, OptScope::EditorConfig(buffer), None);
                assert_eq!(read(cx), 5, "the project's section for code");
                set(cx, id, OptScope::ProjectMode(root.clone(), code), None);
                assert_eq!(read(cx), 4, "rust, the most derived mode, defines 4");
                set(cx, id, OptScope::Mode(rust), Some(9));
                assert_eq!(read(cx), 9, "a value set for rust beats its definition");
                set(cx, id, OptScope::Mode(rust), None);
                cx.editor().buffers.get_mut(buffer).expect("scratch").major = code;
                assert_eq!(read(cx), 3, "code's value, once the buffer is in code");
                set(cx, id, OptScope::Mode(code), None);
                assert_eq!(read(cx), 2, "the project");
                assert_eq!(store::origin(cx.editor(), id, Some(buffer), None).1, "project");
                set(cx, id, OptScope::Project(root), None);
                assert_eq!(read(cx), 1, "global");
                set(cx, id, OptScope::Global, None);
                assert_eq!(read(cx), 0, "the option's default");
                assert_eq!(
                    store::origin(cx.editor(), id, Some(buffer), Some(view)).1,
                    "default"
                );
            })
            .expect("free");
    }

    #[test]
    fn cached_reads_follow_every_change() {
        let t = TestCore::new();
        let (buffer, view) = (t.scratch(), t.window());
        t.core
            .update(|cx| {
                assert_eq!(
                    opt(cx.editor(), DEPTH, buffer, view),
                    -1,
                    "unknown: the key's default"
                );
                let unit = cx.editor().units.open("later");
                let id = Registrar::new(cx.editor(), unit, OwnerClass::User)
                    .option(option(DEPTH.name, int(), Value::Int(0), None))
                    .expect("registers");
                assert_eq!(
                    opt(cx.editor(), DEPTH, buffer, view),
                    0,
                    "defining the option drops what the name resolved to"
                );
                set(cx, id, OptScope::Global, Some(1));
                assert_eq!(opt(cx.editor(), DEPTH, buffer, view), 1);
                let ed = cx.editor();
                let at = ned_core::option::Provenance::now(Source::Session);
                ed.buffers
                    .get_mut(buffer)
                    .expect("scratch")
                    .opts
                    .set(id, Value::Int(2), at.clone());
                assert_eq!(opt(ed, DEPTH, buffer, view), 2, "a buffer cell's epoch");
                ed.views
                    .get_mut(view)
                    .expect("window")
                    .opts
                    .set(id, Value::Int(3), at);
                assert_eq!(opt(ed, DEPTH, buffer, view), 3, "a view cell's epoch");
                assert_eq!(
                    opt(ed, DEPTH, buffer, ned_base::ViewId::default()),
                    2,
                    "a read without a view"
                );
                for inverse in ed.units.take_inverses(unit) {
                    inverse(cx);
                }
                assert_eq!(
                    opt(cx.editor(), DEPTH, buffer, view),
                    -1,
                    "a rolled-back option reads as the key's default again"
                );
            })
            .expect("free");
    }

    #[test]
    fn the_cache_follows_the_project_roots() {
        let t = TestCore::new();
        let (buffer, view) = (t.scratch(), t.window());
        t.core
            .update(|cx| {
                let id = define(cx, option(DEPTH.name, int(), Value::Int(0), None));
                let root = PathBuf::from("/project");
                set(cx, id, OptScope::Project(root.clone()), Some(7));
                assert_eq!(opt(cx.editor(), DEPTH, buffer, view), 0, "no root is known yet");
                let ed = cx.editor();
                let dir = ed.buffers.get(buffer).expect("scratch").dir.clone();
                ed.projects.insert(
                    dir,
                    Some(ProjectRoot {
                        dir: root,
                        name: Arc::from("project"),
                    }),
                );
                assert_eq!(opt(ed, DEPTH, buffer, view), 7, "the root found");
                ed.projects.clear();
                assert_eq!(opt(ed, DEPTH, buffer, view), 0, "the roots forgotten");
            })
            .expect("free");
    }

    #[test]
    fn appliers_run_on_changes_and_a_failure_restores_the_old_value() {
        let t = TestCore::new();
        t.core
            .update(|cx| {
                let (apply, calls) = recorder(13);
                let id = define(cx, option("test.lucky", int(), Value::Int(0), Some(apply)));
                set(cx, id, OptScope::Global, Some(5));
                assert_eq!(*calls.borrow(), [(Value::Int(5), Value::Int(0))]);
                set(cx, id, OptScope::Global, Some(5));
                assert_eq!(calls.borrow().len(), 1, "the effective value did not change");

                set(cx, id, OptScope::Global, Some(13));
                assert_eq!(calls.borrow().len(), 2);
                let ed = cx.editor();
                assert_eq!(
                    store::effective(ed, id, &OptScope::Global),
                    Value::Int(5),
                    "restored"
                );
                let held = store::held(ed, id, &OptScope::Global).expect("a value");
                assert_eq!(held.1.source, Source::Session);
                let reported = ed.messages.lines().last().map(ToString::to_string);
                assert_eq!(
                    reported.as_deref(),
                    Some("[ned][error] test.lucky: 13 is unlucky"),
                    "a Rust caller inside update cannot see the failure: it is reported"
                );

                let request = SetRequest {
                    option: id,
                    scope: OptScope::Global,
                    value: Some(Value::Int(13)),
                    source: Source::Session,
                };
                let pending = store::start(cx, vec![request], Rollback::Each).expect("valid");
                assert_eq!(
                    pending.result(),
                    Err(OptionError::Applier {
                        name: Arc::from("test.lucky"),
                        message: Arc::from("13 is unlucky"),
                    }),
                    "a caller that waits gets the error"
                );
                assert_eq!(
                    store::effective(cx.editor(), id, &OptScope::Global),
                    Value::Int(5)
                );
            })
            .expect("free");
    }

    #[test]
    fn bad_requests_are_refused_before_anything_is_stored() {
        let t = TestCore::new();
        let buffer = t.scratch();
        t.core
            .update(|cx| {
                let global_only = OptionDef {
                    scopes: ScopeMask::GLOBAL,
                    ..option("test.global", int(), Value::Int(0), None)
                };
                let id = define(cx, global_only);
                let size = define(
                    cx,
                    option(
                        "test.size",
                        OptType::Number { min: 1.0, max: 100.0 },
                        Value::Num(10.5),
                        None,
                    ),
                );
                let request = |option, scope, value| SetRequest {
                    option,
                    scope,
                    value: Some(value),
                    source: Source::Session,
                };
                assert_eq!(
                    store::set_now(cx, request(OptionId(9999), OptScope::Global, Value::Int(1))),
                    Err(OptionError::Unknown(Arc::from("#9999")))
                );
                assert_eq!(
                    store::set_now(cx, request(id, OptScope::Buffer(buffer), Value::Int(1))),
                    Err(OptionError::Scope(Arc::from("test.global")))
                );
                assert_eq!(
                    store::set_now(cx, request(id, OptScope::Global, Value::from("wide"))),
                    Err(OptionError::Invalid {
                        name: Arc::from("test.global"),
                        message: Arc::from("expected an integer from -100 to 100, got \"wide\""),
                    })
                );
                let batch = vec![
                    request(id, OptScope::Global, Value::Int(3)),
                    request(id, OptScope::Global, Value::Int(300)),
                ];
                assert!(store::start(cx, batch, Rollback::Each).is_err());
                assert_eq!(
                    store::effective(cx.editor(), id, &OptScope::Global),
                    Value::Int(0),
                    "nothing of a batch with an invalid value is stored"
                );
                store::set_now(cx, request(id, OptScope::Global, Value::Num(7.0))).expect("integral");
                assert_eq!(
                    store::effective(cx.editor(), id, &OptScope::Global),
                    Value::Int(7)
                );
                store::set_now(cx, request(size, OptScope::Global, Value::Int(11))).expect("a number");
                assert_eq!(
                    store::effective(cx.editor(), size, &OptScope::Global),
                    Value::Num(11.0)
                );
                cx.editor().kill_buffer(buffer);
                assert!(matches!(
                    store::set_now(cx, request(size, OptScope::Buffer(buffer), Value::Int(2))),
                    Err(OptionError::Invalid { .. })
                ));
            })
            .expect("free");
    }

    #[test]
    fn a_rolled_back_unit_takes_its_values_with_it() {
        let t = TestCore::new();
        let buffer = t.scratch();
        t.core
            .update(|cx| {
                let (apply, calls) = recorder(99);
                let id = define(cx, option("test.unit", int(), Value::Int(0), Some(apply)));
                let other = define(cx, option("test.other", int(), Value::Int(0), None));
                set(cx, id, OptScope::Global, Some(1));
                set(cx, id, OptScope::Buffer(buffer), Some(7));
                let session = store::held(cx.editor(), id, &OptScope::Global);

                let unit = cx.editor().units.open("init.lua");
                for request in [global(id, 2), global(id, 3), global(other, 4)] {
                    let started = store::start_for_unit(cx, vec![request], Rollback::Each, unit);
                    started.expect("valid").result().expect("applied");
                }
                let reset = SetRequest {
                    value: None,
                    scope: OptScope::Buffer(buffer),
                    ..global(id, 0)
                };
                let started = store::start_for_unit(cx, vec![reset], Rollback::Each, unit);
                started.expect("valid").result().expect("applied");
                set(cx, other, OptScope::Global, Some(5));

                for inverse in cx.editor().units.take_inverses(unit) {
                    inverse(cx);
                }
                let ed = cx.editor();
                assert_eq!(
                    store::held(ed, id, &OptScope::Global),
                    session,
                    "the value and the provenance from before the unit"
                );
                assert_eq!(
                    store::held(ed, id, &OptScope::Buffer(buffer)).map(|(v, _)| v),
                    Some(Value::Int(7)),
                    "what the unit removed is back"
                );
                assert_eq!(
                    store::effective(ed, other, &OptScope::Global),
                    Value::Int(5),
                    "a later value stays"
                );
                assert_eq!(
                    calls.borrow().last(),
                    Some(&(Value::Int(1), Value::Int(2))),
                    "the appliers ran with each restored value, newest first"
                );
            })
            .expect("free");
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "wait for the editor save on the test thread"
)]
fn settings_saver(
    dirs: ned_platform::dirs::Dirs,
) -> impl Fn() -> Result<ned_core::help::SavedSettings, CmdError> {
    settings_saver_started(dirs, ned_core::editor::StartupInfo::default())
}

#[allow(
    clippy::disallowed_methods,
    reason = "wait for the editor save on the test thread"
)]
fn settings_saver_started(
    dirs: ned_platform::dirs::Dirs,
    info: ned_core::editor::StartupInfo,
) -> impl Fn() -> Result<ned_core::help::SavedSettings, CmdError> {
    use ned_core::help::{SettingChange, save_settings};
    let t = TestCore::new();
    t.core
        .update(|cx| {
            cx.editor().ext.insert(dirs);
            cx.editor().ext.insert(info);
        })
        .expect("free");
    let changes = [SettingChange {
        option: Arc::from("font.size"),
        previous: None,
        value: Value::Num(13.0),
        reset: false,
    }];
    move || tokio::task::LocalSet::new().block_on(&t.rt, save_settings(&t.core, &changes))
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test owns the settings and state directories"
)]
fn saving_settings_locks_in_state_even_when_the_config_directory_is_read_only() {
    use ned_platform::{dirs::Dirs, test_tools};
    use std::fs;
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settings-lock-{}", std::process::id()));
    let dirs = Dirs::under(&root, "ned-settings").expect("dirs");
    let save = settings_saver(dirs.clone());
    let path = dirs.config().join("settings.toml");
    fs::create_dir_all(dirs.config()).expect("config");
    fs::write(&path, "[font]\nsize = 10\n").expect("settings");
    let mode = test_tools::mode(dirs.config()).expect("directory mode");
    if mode.is_some() {
        test_tools::set_mode(dirs.config(), 0o500).expect("deny directory writes");
    }
    let result = save();
    if let Some(mode) = mode {
        test_tools::set_mode(dirs.config(), mode).expect("restore directory mode");
    }
    assert_eq!(result.expect("save writable settings").path, path);
    assert!(
        fs::read_to_string(path)
            .expect("settings")
            .contains("size = 13.0")
    );
    assert_eq!(fs::read_dir(dirs.config()).expect("config").count(), 1);
    assert!(fs::read_dir(dirs.state()).expect("state").any(|entry| {
        entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .ends_with(".lock")
    }));
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test owns the settings and state directories"
)]
fn saving_settings_under_q_writes_nothing_in_the_state_directory() {
    use ned_platform::dirs::Dirs;
    use std::fs;
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settings-bare-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let dirs = Dirs::under(&root, "ned-settings").expect("dirs");
    let bare = ned_core::editor::StartupInfo {
        safe: false,
        bare: true,
    };
    let save = settings_saver_started(dirs.clone(), bare);
    let path = dirs.config().join("settings.toml");
    assert_eq!(save().expect("save").path, path);
    assert!(
        fs::read_to_string(path)
            .expect("settings")
            .contains("size = 13.0")
    );
    assert!(!dirs.state().exists(), "-Q leaves no state behind");
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test owns the settings, state and runtime directories"
)]
fn a_bare_and_a_normal_editor_lock_settings_saves_in_the_same_file() {
    use ned_platform::dirs::Dirs;
    use std::fs;
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settings-shared-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let dirs = Dirs::under(&root, "ned-settings").expect("dirs");
    let locks = |dir: &std::path::Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| entries.map(|entry| entry.expect("entry").path()).collect())
            .unwrap_or_default()
    };
    settings_saver(dirs.clone())().expect("normal save");
    let shared = locks(dirs.runtime());
    assert_eq!(shared.len(), 1, "a normal save locks in the runtime directory");
    assert_eq!(locks(dirs.state()).len(), 1);
    let bare = ned_core::editor::StartupInfo {
        safe: false,
        bare: true,
    };
    settings_saver_started(dirs.clone(), bare)().expect("bare save");
    assert_eq!(locks(dirs.runtime()), shared, "both lock the same file");
    fs::remove_dir_all(root).expect("clean up");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test owns this configuration directory"
)]
fn saving_an_option_keeps_each_broken_file_and_refuses_a_newer_format() {
    use ned_platform::dirs::Dirs;
    use std::fs;
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("settings-{}", std::process::id()));
    let dirs = Dirs::under(&root, "ned-settings").expect("dirs");
    let path = dirs.config().join("settings.toml");
    fs::create_dir_all(dirs.config()).expect("config");
    let save = settings_saver(dirs);
    let future = "version = 99\n[font]\nsize = 15\n";
    fs::write(&path, future).expect("settings");
    assert!(save().is_err());
    assert_eq!(fs::read_to_string(&path).expect("untouched"), future);
    let mut kept = Vec::new();
    for text in ["[broken", "[other"] {
        fs::write(&path, text).expect("broken");
        kept.push(save().expect("saved").kept_broken.expect("backup"));
    }
    assert_eq!(fs::read_to_string(&kept[0]).expect("first backup"), "[broken");
    assert_eq!(fs::read_to_string(&kept[1]).expect("second backup"), "[other");
    fs::remove_dir_all(root).expect("clean up");
}
