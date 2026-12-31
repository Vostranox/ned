// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The Lua builder runs without an editor borrow. Keep it as the buffer's provider for
//! refreshes and deferred bodies.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use mlua::{AnyUserData, Function, Lua, Table, UserData, UserDataMethods, UserDataRef};
use ned_base::{BufferId, ErrorKind, FaceId, KeymapId};
use ned_core::CmdError;
use ned_core::buffer::{BufferProvider, Refresh};
use ned_core::cx::AsyncCx;
use ned_core::list::{editable, provider};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::task::TaskScope;
use ned_core::section::visibility::{self, VisibilitySnapshot};
use ned_core::section::{
    RenderReport, SectionDoc, SectionSpec, SectionState, SectionWriter, render_built, render_inline,
};
use ned_core::value::{ScriptError, ScriptFn, Value};

use super::buffer::Buffer;
use super::list::item_from;
use crate::callable::{Convention, Held, LuaFn};
use crate::error;
use crate::vm::Shared;

struct Writer {
    inner: RefCell<Option<SectionWriter>>,
    faces: RefCell<HashMap<String, Option<FaceId>>>,
    keymaps: RefCell<HashMap<String, Option<KeymapId>>>,
}

impl Writer {
    fn new(vis: Arc<VisibilitySnapshot>) -> Self {
        Writer {
            inner: RefCell::new(Some(SectionWriter::with_visibility(vis))),
            faces: RefCell::new(HashMap::new()),
            keymaps: RefCell::new(HashMap::new()),
        }
    }

    fn with(&self, lua: &Lua, f: impl FnOnce(&mut SectionWriter)) -> mlua::Result<()> {
        let mut inner = self.inner.borrow_mut();
        let w = inner
            .as_mut()
            .ok_or_else(|| error::raise(lua, ErrorKind::InvalidArgument, "the document is finished"))?;
        f(w);
        Ok(())
    }

    fn face(&self, lua: &Lua, name: Option<String>) -> mlua::Result<Option<FaceId>> {
        let Some(name) = name else {
            return Ok(None);
        };
        if let Some(found) = self.faces.borrow().get(&name) {
            return Ok(*found);
        }
        let found = super::core(lua)?
            .read(|r| r.editor().reg.faces.id(&name))
            .map_err(|err| super::reentrant(lua, err))?;
        self.faces.borrow_mut().insert(name, found);
        Ok(found)
    }

    /// First lookup also declares the keymap for the owning unit.
    fn keymap(&self, lua: &Lua, name: Option<String>) -> mlua::Result<Option<KeymapId>> {
        let Some(name) = name else {
            return Ok(None);
        };
        if let Some(found) = self.keymaps.borrow().get(&name) {
            return Ok(*found);
        }
        let found = super::update(lua, |cx, shared| {
            let ed = cx.editor();
            let id = ed.reg.keymaps.id(&name)?;
            let (unit, class) = shared.units.owner(ed);
            Registrar::new(ed, unit, class).declare_keymap(id);
            Some(id)
        })?;
        self.keymaps.borrow_mut().insert(name, found);
        Ok(found)
    }

    fn finish(&self) -> Option<SectionDoc> {
        self.inner.borrow_mut().take().map(SectionWriter::finish)
    }
}

/// Release the writer borrow before calling the body so it can write nested sections.
fn section(
    lua: &Lua,
    (w, ty, value, body, opts): (AnyUserData, String, String, Function, Option<Table>),
) -> mlua::Result<()> {
    let (hidden, keymap) = match &opts {
        Some(o) => (
            o.get::<Option<bool>>("hidden")?.unwrap_or(false),
            o.get::<Option<String>>("keymap")?,
        ),
        None => (false, None),
    };
    {
        let writer = w.borrow::<Writer>()?;
        let keymap = writer.keymap(lua, keymap)?;
        let mut spec = SectionSpec::new(&ty, &value).hidden(hidden);
        spec.keymap = keymap;
        writer.with(lua, |s| s.open(spec))?;
    }
    let written = body.call::<()>(w.clone());
    w.borrow::<Writer>()?.with(lua, SectionWriter::close)?;
    written
}

impl UserData for Writer {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_function("section", section);
        methods.add_method("heading", |lua, this, (text, face): (String, Option<String>)| {
            let face = this.face(lua, face)?;
            this.with(lua, |w| {
                w.heading(&text, face);
            })
        });
        methods.add_method("insert", |lua, this, (text, face): (String, Option<String>)| {
            let face = this.face(lua, face)?;
            this.with(lua, |w| {
                w.insert(&text, face);
            })
        });
        methods.add_method("line", |lua, this, (text, face): (String, Option<String>)| {
            let face = this.face(lua, face)?;
            this.with(lua, |w| {
                w.line(&text, face);
            })
        });
        methods.add_method(
            "item",
            |lua, this, (text, item, face): (String, Table, Option<String>)| {
                let shared = Shared::of(lua)?;
                let item = item_from(lua, &shared, &item)?;
                let face = this.face(lua, face)?;
                this.with(lua, |w| {
                    w.item(&text, face, item);
                })
            },
        );
        methods.add_method("keymap", |lua, this, name: String| {
            let keymap = this
                .keymap(lua, Some(name.clone()))?
                .ok_or_else(|| error::raise(lua, ErrorKind::NotFound, format!("no keymap `{name}`")))?;
            this.with(lua, |w| {
                w.keymap(keymap);
            })
        });
    }
}

fn build(
    shared: &Rc<Shared>,
    core: &AsyncCx,
    f: &Rc<dyn ScriptFn>,
    vis: Arc<VisibilitySnapshot>,
) -> Result<SectionDoc, ScriptError> {
    let internal = |err: mlua::Error| ScriptError::Raised {
        kind: ErrorKind::Internal,
        message: Arc::from(err.to_string()),
        traceback: None,
    };
    let lua = shared.lua().map_err(internal)?;
    let writer = lua.create_userdata(Writer::new(vis)).map_err(internal)?;
    let held = shared
        .held
        .insert(Held::Value(mlua::Value::UserData(writer.clone())));
    f.call(core, vec![Value::Script(held)])?;
    writer
        .borrow::<Writer>()
        .ok()
        .and_then(|w| w.finish())
        .ok_or_else(|| ScriptError::Raised {
            kind: ErrorKind::InvalidArgument,
            message: Arc::from("the section writer was finished twice"),
            traceback: None,
        })
}

struct LuaSections {
    shared: Rc<Shared>,
    f: Rc<dyn ScriptFn>,
}

impl LuaSections {
    fn build(&self, core: &AsyncCx, buf: BufferId) -> Result<SectionDoc, CmdError> {
        let vis = core.read(|r| {
            let ed = r.editor();
            if ed.buffers.get(buf).is_some_and(|b| b.file.is_some()) {
                return Err(CmdError::user("Cannot render sections in a file buffer"));
            }
            Ok(visibility::snapshot(ed, buf))
        })??;
        Ok(build(&self.shared, core, &self.f, vis)?)
    }
}

impl BufferProvider for LuaSections {
    fn refresh(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        _why: Refresh,
    ) -> LocalBoxFuture<'static, Result<(), CmdError>> {
        let generation = cx.read(|r| provider::current(r.editor(), buf));
        let doc = self.build(&cx, buf);
        Box::pin(async move { render_built(&cx, buf, generation?, doc?).await.map(drop) })
    }

    fn describe(&self) -> Cow<'static, str> {
        Cow::Borrowed("sections rendered by Lua")
    }
}

/// Without an identity table, render inline and return the report. Otherwise `None` means
/// a task will diff on the CPU pool.
pub(crate) fn render_built_doc(
    core: &AsyncCx,
    buf: BufferId,
    doc: SectionDoc,
) -> Result<Option<RenderReport>, CmdError> {
    let first = core.read(|r| {
        let ed = r.editor();
        if editable::is_editing(ed, buf) {
            return Err(CmdError::user(
                "The list is being edited; commit or abort the edits first",
            ));
        }
        let buffer = ed
            .buffers
            .get(buf)
            .ok_or_else(|| CmdError::user("The buffer was killed"))?;
        Ok(SectionState::table_for(buffer).is_empty())
    })??;
    if first {
        // A render without a table to diff against still supersedes the renders in flight.
        let report = core
            .update(|cx| {
                let generation = provider::begin(cx.editor(), buf).map(|(generation, _)| generation);
                let report = render_inline(cx, buf, doc);
                if let Some(generation) = generation {
                    provider::end(cx.editor(), buf, generation);
                }
                report
            })?
            .map_err(|err| err.on_stale(|| CmdError::user("The buffer changed while it was rendered")))?;
        return Ok(Some(report));
    }
    let generation = core.update(|cx| provider::begin(cx.editor(), buf).map(|(generation, _)| generation))?;
    let task_core = core.clone();
    core.spawn(TaskScope::Detached, "section.render", async move {
        match render_built(&task_core, buf, generation, doc).await {
            Ok(_) | Err(CmdError::Cancelled) => {}
            Err(err) => {
                if let Err(reentrant) =
                    task_core.update(|cx| cx.editor().report_error("section.render", &err))
                {
                    tracing::error!(target: "ned_lua", "{reentrant}");
                }
            }
        }
        if let Some(generation) = generation {
            let _ = task_core.update(|cx| provider::end(cx.editor(), buf, generation));
        }
    });
    Ok(None)
}

fn render(lua: &Lua, (buf, f): (UserDataRef<Buffer>, Function)) -> mlua::Result<Option<Table>> {
    let buf = buf.id();
    let shared = Shared::of(lua)?;
    let core = super::core(lua)?;
    let provider = Rc::new(LuaSections {
        f: Rc::new(LuaFn::new(&shared, f, Convention::Plain)),
        shared,
    });
    let rendered = provider
        .build(&core, buf)
        .and_then(|doc| render_built_doc(&core, buf, doc))
        .map_err(|err| error::raise_model(lua, &err))?;
    super::update(lua, |cx, _| {
        if let Some(b) = cx.editor().buffers.get_mut(buf) {
            b.provider = Some(provider);
        }
    })?;
    let Some(report) = rendered else {
        return Ok(None);
    };
    let t = lua.create_table()?;
    t.set("version", report.version.0)?;
    t.set("inserted", report.inserted)?;
    t.set("kept", report.kept)?;
    t.set("items", report.items)?;
    Ok(Some(t))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "section", |vm| {
        let section = vm.namespace("section")?;
        section.set("render", vm.lua().create_function(render)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.SectionWriter -- Writes a section document.
fn ned.SectionWriter:section(type: string, value: string, fn: fun(w: ned.SectionWriter), opts?: {hidden?: boolean, keymap?: string}) -- A section and its body.
fn ned.SectionWriter:heading(text: string, face?: string) -- The section's heading.
fn ned.SectionWriter:insert(text: string, face?: string) -- Text.
fn ned.SectionWriter:line(text: string, face?: string) -- A line of text.
fn ned.SectionWriter:item(text: string, item: table, face?: string) -- A line that is an item.
fn ned.SectionWriter:keymap(name: string) -- The section's keymap.
fn ned.section.render(buf: ned.Buffer, fn: fun(w: ned.SectionWriter)): table|nil -- Renders a section document; the first render's report.
"#;
