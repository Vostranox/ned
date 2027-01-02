// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

#![allow(
    clippy::disallowed_methods,
    reason = "the test thread prepares files and waits for the editor"
)]

use ned_api::methods::{MethodCx, MethodTable};
use ned_api::server::policy::{Caller, CallerClass};
use ned_app::headless::{Harness, HarnessOpts};
use ned_base::{CallerId, CancelToken, ErrorKind, Kinded, WireId};
use ned_core::api_registry::ApiViews;
use ned_core::diagnostics::{
    map,
    store::{DiagSource, Diagnostic, Severity},
};
use ned_rpc::{Offload, RawJson, RpcError};
use serde_json::{Value, json};

type Pending = tokio::sync::oneshot::Receiver<Result<RawJson, RpcError>>;

fn caller(class: CallerClass) -> Caller {
    Caller {
        id: CallerId::default(),
        class,
        session: None,
        pid: None,
        profile: class.name().into(),
    }
}

fn send(h: &mut Harness, class: CallerClass, name: &str, params: Value) -> Pending {
    send_with(h, class, name, params, CancelToken::detached())
}

fn send_with(h: &mut Harness, class: CallerClass, name: &str, params: Value, cancel: CancelToken) -> Pending {
    let (method, cx) = h.update(|cx| {
        let ed = cx.editor();
        let method = MethodTable::of(ed)
            .get(name)
            .unwrap_or_else(|| panic!("missing API method {name}"))
            .clone();
        let view = ed
            .ext
            .get::<ApiViews>()
            .unwrap_or_else(|| panic!("missing API views"))
            .latest();
        let caller = caller(class);
        let cx = MethodCx {
            view,
            caller,
            core: cx.services().core.clone(),
            cancel,
            offload: Offload::inline(),
        };
        (method, cx)
    });
    let params =
        RawJson::encode(&params).unwrap_or_else(|err| panic!("cannot encode arguments for {name}: {err}"));
    let (tx, rx) = tokio::sync::oneshot::channel();
    h.run(name, move |_| async move {
        let reply = method.call(cx, Some(params)).await;
        let _ = tx.send(reply);
    });
    rx
}

fn reply(h: &mut Harness, mut rx: Pending) -> Result<Value, RpcError> {
    h.wait_for(|_| !rx.is_empty(), std::time::Duration::from_secs(5))
        .unwrap_or_else(|err| panic!("waiting for the API reply: {err}"));
    let reply = rx
        .try_recv()
        .unwrap_or_else(|err| panic!("missing API reply: {err}"))?;
    Ok(reply
        .decode()
        .unwrap_or_else(|err| panic!("invalid API reply: {err}")))
}

fn call(h: &mut Harness, class: CallerClass, name: &str, params: Value) -> Result<Value, RpcError> {
    let pending = send(h, class, name, params);
    reply(h, pending)
}

/// An RPC cancellation takes precedence over a simultaneous user quit.
#[test]
fn an_rpc_cancel_is_kind_cancelled_in_both_polling_orders() {
    use ned_core::command::{CommandDef, Handler, cancellable};
    use ned_core::registry::{OwnerClass, Registrar};

    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    h.update(|cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test");
        let wait = Handler::Async(|core, inv, _| {
            Box::pin(async move {
                let later = core.services().clock.now() + std::time::Duration::from_secs(9);
                cancellable(&inv.cancel, core.sleep_until(later)).await
            })
        });
        Registrar::new(ed, unit, OwnerClass::User)
            .command(CommandDef::anywhere("test.wait", "Wait.", wait))
            .unwrap();
    });
    for (quits, cancels, kind) in [
        (false, true, ErrorKind::Cancelled),
        (true, true, ErrorKind::Cancelled),
        (true, false, ErrorKind::Quit),
    ] {
        let cancel = CancelToken::detached();
        let run = json!({"name": "test.wait"});
        let pending = send_with(&mut h, CallerClass::User, "command.run", run, cancel.clone());
        if quits {
            h.core().services().interrupt.quit.bump();
        }
        if cancels {
            cancel.cancel();
        }
        let err = reply(&mut h, pending).unwrap_err();
        assert_eq!(err.kind(), kind, "quit {quits}, cancelled {cancels}: {err}");
    }
}

#[test]
fn a_launcher_raises_an_unfocused_window_only() {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let frame = h.update(|cx| cx.editor().focused_frame().unwrap());
    for focused in [true, false] {
        let before = h.update(|cx| {
            let f = &mut cx.editor().frames[frame];
            f.focused = focused;
            f.raise
        });
        let answer = call(&mut h, CallerClass::User, "frame.new", json!({"if_none":true})).unwrap();
        assert_eq!(answer["status"], "existing");
        assert_eq!(h.update(|cx| cx.editor().frames[frame].raise) != before, !focused);
    }
}

#[test]
fn a_launcher_skips_a_drop_down_even_when_it_is_the_only_open_frame() {
    use ned_core::server;
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let main = h.update(|cx| cx.editor().focused_frame().unwrap());
    let quake = call(
        &mut h,
        CallerClass::User,
        "frame.new",
        json!({"options":{"frame.class":"com.local.quake"}}),
    )
    .unwrap();
    for status in ["existing", "restored"] {
        if status == "restored" {
            h.update(|cx| server::park(cx, main));
        }
        let answer = call(&mut h, CallerClass::User, "frame.new", json!({"if_none":true})).unwrap();
        assert_eq!(answer["status"], status);
        assert_eq!(answer["frame"], json!(main.to_wire()));
        assert_ne!(answer["frame"], quake["frame"]);
    }
}

#[test]
fn a_cancelled_frame_new_is_answered_and_leaves_its_restart_waiting() {
    use ned_core::server::{self, End, EndRequest};
    use ned_core::session::record;
    use std::cell::Cell;
    use std::rc::Rc;

    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let restarts = Rc::new(Cell::new(0));
    let heard = Rc::clone(&restarts);
    let restoring = h.update(|cx| {
        cx.editor().ext.insert(EndRequest(Rc::new(move |_, how| {
            assert!(matches!(how, End::Restart { .. }));
            heard.set(heard.get() + 1);
        })));
        record::pause_now(cx)
    });
    h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
        reason: "no display".into(),
    }));
    let cancel = CancelToken::detached();
    let restart = json!({"restart": true, "display": {"DISPLAY": ":2"}});
    let pending = send_with(&mut h, CallerClass::User, "frame.new", restart, cancel.clone());
    assert!(pending.is_empty(), "it waits for the restore");
    cancel.cancel();
    assert_eq!(reply(&mut h, pending).unwrap_err().kind(), ErrorKind::Cancelled);
    assert!(h.update(|cx| server::restart_underway(cx.editor())));
    drop(restoring);
    h.settle();
    assert_eq!(restarts.get(), 1);
}

#[test]
fn a_hostname_cannot_turn_a_username_read_into_a_yes_or_no_question() {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    h.record_screens();
    let pending = send(
        &mut h,
        CallerClass::Job,
        "askpass.read",
        json!({"prompt":"Username for 'https://fingerprint.example': "}),
    );
    h.wait_for(
        |h| h.screen().contains("Username for"),
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    h.type_text("sam").keys("RET");
    assert_eq!(reply(&mut h, pending).unwrap()["answer"], "sam");
    let screens = h.screens();
    let shown = screens.iter().position(|s| s.contains("Username for")).unwrap();
    assert!(screens[shown..].iter().any(|s| s.contains("sam")));
    assert!(!h.screen().contains("Username for"));
}

#[test]
fn lua_policies_restore_only_live_settings_including_the_default() {
    use ned_api::server::policy::{Policies, Policy};
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let job = caller(CallerClass::Job);
    let vm = ned_lua::Vm::of(h.core()).unwrap();
    for (name, setting, expected) in [
        ("first", Some("'deny'"), Policy::Deny),
        ("second", Some("'prompt'"), Policy::Prompt),
        ("clear", Some("nil"), Policy::Allow),
        ("second", None, Policy::Allow),
        ("clear", None, Policy::Deny),
        ("first", None, Policy::Allow),
    ] {
        let body = setting.map_or_else(String::new, |value| {
            format!("ned.api.set_policy('job', 'extension.attach', {value})")
        });
        let code = format!("ned.config.eval([[{body}]], {{name='{name}'}})");
        vm.eval(h.core(), "test", &code).unwrap();
        if expected == Policy::Deny {
            vm.eval(
                h.core(),
                "test",
                r#"
                local ok = pcall(ned.config.eval, [[
                    ned.api.set_policy('job', 'extension.attach', 'allow')
                    error('fail after a grant')
                ]], {name = 'broken'})
                assert(not ok)
            "#,
            )
            .unwrap();
        }
        h.update(|cx| {
            let ed = cx.editor();
            let spec = MethodTable::of(ed).get("extension.attach").unwrap().spec();
            assert_eq!(ed.ext.get::<Policies>().unwrap().decide(&job, &spec), expected);
        });
    }
}

#[test]
fn cancelling_a_read_leaves_other_readers_waiting_until_the_buffer_is_killed() {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let path = h.path("notes.txt");
    let buffer = h.update(|cx| ned_core::files::visit::visit(cx, &path).0);
    let cancel = CancelToken::detached();
    let target = json!({"buffer":buffer.to_wire()});
    let first = send_with(&mut h, CallerClass::User, "buffer.read", target, cancel.clone());
    let second = send(&mut h, CallerClass::User, "buffer.read", json!({"path":path}));
    cancel.cancel();
    assert_eq!(reply(&mut h, first).unwrap_err().kind(), ErrorKind::Cancelled);
    assert!(second.is_empty());
    h.update(|cx| cx.editor().kill_buffer(buffer));
    assert_eq!(reply(&mut h, second).unwrap_err().kind(), ErrorKind::Cancelled);
}

#[test]
fn an_alias_of_an_excluded_file_is_hidden_from_all_three_agent_readers() {
    let mut h = Harness::new(HarnessOpts {
        files: vec![(".env".into(), "private\n".into())],
        ..Default::default()
    })
    .unwrap();
    let alias = h.path("settings");
    if !ned_platform::test_tools::symlink_or_skip(h.path(".env"), &alias) {
        return;
    }
    let opened = call(
        &mut h,
        CallerClass::User,
        "file.open",
        json!({"path":alias,"wait":true}),
    )
    .unwrap();
    let wire = opened["buffer"].as_u64().unwrap();
    h.update(|cx| {
        let ed = cx.editor();
        let buffer = ned_base::BufferId::from_wire(wire).unwrap();
        ed.flush(buffer);
        let view = ed.view_showing(buffer).unwrap();
        ed.views[view].sels.set(
            0,
            ned_text::Selection {
                head: 7,
                mark: Some(0),
                goal: None,
            },
        );
        ed.views[view].sels.set_region(ned_text::RegionState::Active);
        assert!(map::publish(
            cx,
            buffer,
            DiagSource::Compile,
            None,
            vec![Diagnostic::new(0..7, Severity::Error, "private", "test")]
        ));
    });
    let read = |h: &mut Harness, class| call(h, class, "buffer.read", json!({"buffer":wire}));
    assert_eq!(read(&mut h, CallerClass::User).unwrap()["text"], "private\n");
    assert_eq!(
        read(&mut h, CallerClass::Agent).unwrap_err().data_kind(),
        Some("permission_denied")
    );
    for (class, text, count) in [(CallerClass::User, "private", 1), (CallerClass::Agent, "", 0)] {
        let selection = call(&mut h, class, "selection.get", json!({})).unwrap();
        assert_eq!(selection["text"], text);
        let found = call(&mut h, class, "diagnostics.get", json!({"buffer":wire})).unwrap();
        assert_eq!(found["diagnostics"].as_array().unwrap().len(), count);
    }
}

/// Undo can restore excluded text even after a symlink points elsewhere.
#[test]
fn a_link_that_loses_an_excluded_file_stays_hidden_from_agents() {
    use ned_core::files::sync::{self, Checked};
    let hidden = |h: &mut Harness, wire: u64, text: &str| {
        let mut read = |class| call(h, class, "buffer.read", json!({"buffer":wire}));
        assert_eq!(read(CallerClass::User).unwrap()["text"], text);
        assert_eq!(
            read(CallerClass::Agent).unwrap_err().data_kind(),
            Some("permission_denied"),
            "{text}"
        );
    };
    for (retargeted, edited, expected, text) in [
        (false, false, Checked::Deleted, "private\n"),
        (true, true, Checked::Conflict, "my private\n"),
        (true, false, Checked::Reloaded, "shared text\n"),
    ] {
        let mut h = Harness::new(HarnessOpts {
            files: vec![
                (".env".into(), "private\n".into()),
                ("other".into(), "shared text\n".into()),
            ],
            ..Default::default()
        })
        .unwrap();
        let link = h.path("settings");
        if !ned_platform::test_tools::symlink_or_skip(h.path(".env"), &link) {
            return;
        }
        let open = json!({"path":link,"wait":true});
        let opened = call(&mut h, CallerClass::User, "file.open", open).unwrap();
        let wire = opened["buffer"].as_u64().unwrap();
        let buffer = ned_base::BufferId::from_wire(wire).unwrap();
        if edited {
            h.update(|cx| cx.edit(buffer).unwrap().insert(0, "my ").unwrap());
        }
        if retargeted {
            std::fs::remove_file(&link).unwrap();
            assert!(ned_platform::test_tools::symlink_or_skip(h.path("other"), &link));
        } else {
            std::fs::remove_file(h.path(".env")).unwrap();
        }
        let checked = h.run(
            "check",
            move |core| async move { sync::check(&core, buffer).await },
        );
        assert_eq!(checked.unwrap().unwrap(), expected);
        hidden(&mut h, wire, text);
        if expected == Checked::Reloaded {
            h.update(|cx| {
                let view = cx.editor().view_showing(buffer).unwrap();
                ned_core::edit::commit::undo(cx, view, 1, false).unwrap();
            });
            hidden(&mut h, wire, "private\n");
        }
    }
}

#[test]
fn a_pipe_to_a_server_without_a_display_stays_in_its_parked_workspace() {
    use ned_core::server;

    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let frame = h.update(|cx| cx.editor().focused_frame().unwrap());
    h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
        reason: "no display".into(),
    }));
    let reply = call(
        &mut h,
        CallerClass::User,
        "buffer.create",
        json!({"title": "log", "text": "piped\n"}),
    )
    .unwrap();
    assert_eq!(reply["name"], "log");
    assert_eq!(h.buffer("log"), "piped\n");
    h.update(|cx| {
        let ed = cx.editor();
        assert_eq!(server::parked(ed), Some(frame));
        assert!(server::attached(ed).is_empty());
        let view = server::client_window(ed, frame).unwrap();
        assert_eq!(ed.views[view].buffer.to_wire(), reply["buffer"].as_u64().unwrap());
    });
}

#[test]
fn a_pipe_without_a_display_refuses_a_bare_or_exiting_daemon() {
    use ned_core::editor::StartupInfo;
    use ned_core::server;

    for bare in [true, false] {
        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        h.update(server::serve_as_daemon);
        h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
            reason: "no display".into(),
        }));
        h.update(|cx| {
            if bare {
                cx.editor().ext.insert(StartupInfo { bare, safe: false });
            } else {
                server::exit_begun(cx);
            }
        });
        let err = call(
            &mut h,
            CallerClass::User,
            "buffer.create",
            json!({"text": "input"}),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Io);
        let reason = if bare { "-Q" } else { "exiting" };
        assert!(err.to_string().contains(reason), "{err}");
        assert!(h.update(|cx| cx.editor().buffers.by_name("stdin").is_none()));
    }
}

#[test]
fn a_failed_window_does_not_silently_park_the_piped_input() {
    use ned_core::server;
    use ned_core::view::frame::WindowSink;
    use std::sync::Arc;

    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let frame = h.update(|cx| {
        cx.editor().ext.insert(WindowSink(Arc::new(|_| {})));
        server::serve_as_daemon(cx);
        server::parked(cx.editor()).unwrap()
    });
    let pending = send(
        &mut h,
        CallerClass::User,
        "buffer.create",
        json!({"text": "input"}),
    );
    h.wait_for(
        |h| h.snapshot().frames.iter().any(|f| f.id == frame),
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    assert!(pending.is_empty());
    let attachment = h.update(|cx| cx.editor().frames[frame].attachment);
    h.send(ned_display::UiMsg::FrameFailed {
        frame,
        attachment,
        reason: "no fonts".into(),
    });
    let err = reply(&mut h, pending).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Io);
    assert!(err.to_string().contains("no fonts"), "{err}");
    assert_eq!(h.update(|cx| server::parked(cx.editor())), Some(frame));
    assert!(h.update(|cx| cx.editor().buffers.by_name("stdin").is_none()));
}

#[test]
fn a_pipe_does_not_replace_a_parked_drop_down() {
    use ned_core::option::{OptScope, SetRequest, Source, store::set_now};
    use ned_core::server;

    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let frame = h.update(|cx| {
        let frame = cx.editor().focused_frame().unwrap();
        let option = cx.editor().reg.options.id("frame.class").unwrap();
        set_now(
            cx,
            SetRequest {
                option,
                scope: OptScope::Frame(frame),
                value: Some(ned_core::value::Value::Str("com.local.quake".into())),
                source: Source::Session,
            },
        )
        .unwrap();
        frame
    });
    h.send(ned_display::UiMsg::Display(ned_display::DisplayEvent::Missing {
        reason: "no display".into(),
    }));
    assert_eq!(h.update(|cx| server::parked(cx.editor())), Some(frame));
    let err = call(
        &mut h,
        CallerClass::User,
        "buffer.create",
        json!({"text": "input"}),
    )
    .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Io);
    assert!(h.update(|cx| cx.editor().buffers.by_name("stdin").is_none()));
}

#[test]
fn a_minor_mode_leaves_no_stdin_buffer() {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let params = json!({"text":"x", "title":"unwanted", "mode":"opened-by-program"});
    let err = call(&mut h, CallerClass::User, "buffer.create", params).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidArgument);
    assert!(h.update(|cx| cx.editor().buffers.by_name("unwanted").is_none()));
}

#[test]
fn an_edit_refused_by_read_only_text_changes_nothing() {
    use ned_core::edit::open_tx::{Caps, Origin};
    use ned_text::span::{SpanKeys, SpanPatch, SpanProps};
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let created = call(
        &mut h,
        CallerClass::User,
        "buffer.create",
        json!({"text":"abcdef"}),
    )
    .unwrap();
    let wire = created["buffer"].as_u64().unwrap();
    h.update(|cx| {
        let buffer = ned_base::BufferId::from_wire(wire).unwrap();
        let mut tx = cx
            .edit_with(buffer, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .unwrap();
        let props = SpanProps {
            read_only: Some(true),
            ..SpanProps::default()
        };
        tx.set_span(
            0..2,
            SpanPatch {
                keys: SpanKeys::READ_ONLY,
                props,
            },
        )
        .unwrap();
    });
    // Inside the higher edit's deletion: an anchor and a window's cursor.
    let buffer = ned_base::BufferId::from_wire(wire).unwrap();
    let (anchor, window) = h.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().unwrap();
        let window = ed.show_buffer(ed.focused_view(frame).unwrap(), buffer);
        ed.views[window].sels = ned_text::SelectionSet::new(4);
        let anchor = ed
            .buffers
            .get_mut(buffer)
            .unwrap()
            .derived()
            .anchors
            .create(4, ned_text::Gravity::Left);
        (anchor, window)
    });
    let read = |h: &mut Harness| call(h, CallerClass::User, "buffer.read", json!({"buffer":wire})).unwrap();
    let before = read(&mut h);
    let at = |character: u32| json!({"line":0,"character":character});
    let edit = json!({"buffer":wire,"base_revision":before["revision"],"edits":[
        {"range":{"start":at(0),"end":at(1)},"text":"X"},
        {"range":{"start":at(3),"end":at(5)},"text":"Y"}]});
    let error = call(&mut h, CallerClass::User, "buffer.edit", edit).unwrap_err();
    assert!(error.to_string().contains("read-only"), "{error}");
    let after = read(&mut h);
    assert_eq!(after["text"], "abcdef");
    assert_eq!(after["revision"], before["revision"]);
    let (anchored, head) = h.update(|cx| {
        let ed = cx.editor();
        let head = ed.views[window].sels.primary().head;
        let b = ed.buffers.get_mut(buffer).unwrap();
        (b.derived().anchors.pos(anchor), head)
    });
    assert_eq!(anchored, Some(4), "the anchor stays");
    assert_eq!(head, 4, "the window's cursor stays");
}

#[test]
fn connection_methods_cannot_be_shadowed_by_lua() {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    h.run("define", |core| async move {
        let vm = ned_lua::Vm::of(&core).unwrap();
        for name in ["instance.info", "events.subscribe", "events.unsubscribe"] {
            let code = format!("ned.api.method('{name}', {{}}, function() end)");
            let error = vm.eval(&core, "test", &code).unwrap_err();
            assert!(error.to_string().contains("method of the editor"), "{error}");
        }
    })
    .unwrap();
}

#[test]
fn rolling_back_a_definition_releases_its_captures() {
    use ned_lua::unit::{UnitOptions, run_source_unit};
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    h.run("define", |core| async move {
        let (report, unit) = run_source_unit(
            &core,
            "method",
            br#"
            local captured = {}
            method_refs = setmetatable({captured}, {__mode="v"})
            ned.api.method("x.test.held", {}, function() return captured end)
        "#,
            &UnitOptions::evaluation(),
        );
        assert!(report.ok(), "{report:?}");
        core.update(|cx| ned_core::unit::rollback(cx, unit.unwrap()))
            .unwrap();
        let vm = ned_lua::Vm::of(&core).unwrap();
        vm.eval(
            &core,
            "test",
            "collectgarbage(); collectgarbage(); assert(method_refs[1] == nil)",
        )
        .unwrap();
    })
    .unwrap();
}

#[test]
fn rolling_back_a_shadowed_redefinition_leaves_nothing_of_it() {
    use ned_lua::unit::{UnitOptions, run_source_unit};
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    h.run("define", |core| async move {
        let define = |name: &str, agent: &str| {
            let source = format!(
                "ned.api.method('x.test.layered', {{ agent = '{agent}' }}, function() return '{name}' end)"
            );
            run_source_unit(&core, name, source.as_bytes(), &UnitOptions::evaluation())
                .1
                .expect("the unit stays")
        };
        define("first", "deny");
        let second = define("second", "allow");
        let third = define("third", "allow");
        core.update(|cx| {
            ned_core::unit::rollback(cx, second);
            ned_core::unit::rollback(cx, third);
        })
        .unwrap();
    })
    .unwrap();
    let result = call(&mut h, CallerClass::User, "x.test.layered", json!({})).unwrap();
    assert_eq!(result, "first");
    let policy = h.update(|cx| {
        MethodTable::of(cx.editor())
            .get("x.test.layered")
            .map(|method| method.spec().agent)
    });
    assert_eq!(
        policy,
        Some(ned_api::server::policy::Policy::Deny),
        "the first definition's policy"
    );
}

#[test]
fn a_call_cancelled_before_the_core_runs_it_changes_nothing() {
    let mut h = Harness::new(HarnessOpts::default()).unwrap();
    let created = call(&mut h, CallerClass::User, "buffer.create", json!({"text":"abc"})).unwrap();
    let wire = created["buffer"].as_u64().unwrap();
    let at = json!({"line":0,"character":0});
    let file = h.path("written.txt");
    let buffers = h.update(|cx| cx.editor().buffers.iter().count());
    let calls = [
        (
            "buffer.edit",
            json!({"buffer":wire,"edits":[{"range":{"start":at,"end":at},"text":"X"}]}),
        ),
        ("file.write", json!({"path":file,"text":"X"})),
        ("kill.new", json!({"text":"cancelled kill"})),
        ("buffer.create", json!({"text":"X"})),
        (
            "locations.show",
            json!({"title":"T","items":[{"path":"/a","line":0}]}),
        ),
        ("frame.new", json!({})),
    ];
    for (name, params) in calls {
        let (method, cx) = h.update(|cx| {
            let ed = cx.editor();
            let method = MethodTable::of(ed).get(name).unwrap().clone();
            let cx = MethodCx {
                view: ed.ext.get::<ApiViews>().unwrap().latest(),
                caller: caller(CallerClass::User),
                core: cx.services().core.clone(),
                cancel: CancelToken::detached(),
                offload: Offload::inline(),
            };
            (method, cx)
        });
        let params = RawJson::encode(&params).unwrap();
        let reply = h
            .run(name, move |_| async move {
                let cancel = cx.cancel.clone();
                let mut calling = method.call(cx, Some(params));
                assert!(
                    futures_util::poll!(&mut calling).is_pending(),
                    "queued for the core"
                );
                cancel.cancel();
                calling.await
            })
            .expect("answered");
        let error = reply.expect_err(name);
        assert_eq!(error.data_kind(), Some("cancelled"), "{name}: {error}");
    }
    h.update(|cx| {
        let ed = cx.editor();
        let buffer = ned_base::BufferId::from_wire(wire).unwrap();
        assert_eq!(
            ed.buffers.get(buffer).unwrap().text(),
            &ned_text::Text::from("abc")
        );
        assert_eq!(ed.buffers.iter().count(), buffers, "no buffer was made");
        assert_eq!(ed.frames.len(), 1, "no window opened");
        assert!(ed.kill.iter().next().is_none(), "nothing was killed");
    });
    assert!(!file.exists());
}
