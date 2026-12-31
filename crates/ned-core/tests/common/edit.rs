// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{BufferId, CancelToken, CommandId, ViewId};
use ned_core::command::dispatch::ResolvedCall;
use ned_core::command::{
    Args, CmdFlags, CmdResult, CommandDef, DelSel, Handler, Invocation, InvokeOrigin, Prefix,
};
use ned_core::cx::Cx;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::select::SelCx;
use ned_display::{InputOrigin, KeySeq};
use ned_text::{RegionState, Selection, SelectionSet};
use smallvec::SmallVec;
use tokio::task::LocalSet;

use crate::common::{TestCore, update};

pub(super) fn setup(t: &TestCore, text: &str, sels: &[Selection], region: RegionState) -> (BufferId, ViewId) {
    let (b, view) = (t.scratch(), t.window());
    update(t, |cx| {
        let len = cx.editor().buffers.get(b).expect("scratch").text().len();
        cx.edit(b).expect("writable").replace(0..len, text).expect("fits");
        ned_core::edit::commit::commit_buffer(cx, b);
        let set = &mut cx.editor().views[view].sels;
        *set = SelectionSet::new(sels[0].head);
        set.update(|_, s| *s = sels[0]);
        set.extend(sels[1..].iter().copied());
        set.set_region(region);
    });
    (b, view)
}

pub(super) fn invocation(
    cx: &mut Cx<'_>,
    command: CommandId,
    view: ViewId,
    last: Option<CommandId>,
) -> Invocation {
    let ed = cx.editor();
    Invocation {
        id: ed.cmdloop.new_invocation(),
        command,
        frame: ed.focused_frame().expect("a frame"),
        view,
        buffer: ed.views[view].buffer,
        prompt: None,
        prefix: Prefix::None,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Lua,
        last,
        shift_translated: false,
        cancel: CancelToken::detached(),
        press: None,
        typed: false,
    }
}

pub(super) fn command(t: &TestCore, name: &str, flags: CmdFlags, delsel: Option<DelSel>) -> CommandId {
    fn noop(_: &mut SelCx<'_, '_>, _: &Args) -> CmdResult {
        Ok(())
    }
    update(t, |cx| {
        let ed = cx.editor();
        let unit = ed.units.open("test");
        let def = CommandDef {
            delsel,
            ..CommandDef::anywhere(name, "A test command.", Handler::Each(noop)).with_flags(flags)
        };
        Registrar::new(ed, unit, OwnerClass::User)
            .command(def)
            .expect("registers")
    })
}

pub(super) async fn run_ready() {
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
}

pub(super) fn dispatch(t: &TestCore, command: CommandId, view: ViewId) {
    let frame = t
        .core
        .read(|r| r.editor().focused_frame().expect("a frame"))
        .expect("free");
    let call = ResolvedCall {
        command,
        keys: KeySeq::Keys(SmallVec::new()),
        origin: InvokeOrigin::Key,
        input: InputOrigin::Interactive,
        args: Some(Args::default()),
        prefix: Some(Prefix::None),
        shift_translated: false,
        frame,
        view,
        press: None,
    };
    LocalSet::new().block_on(&t.rt, async {
        ned_core::command::dispatch::dispatch(&t.core, call);
        run_ready().await;
    });
}
