// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Flush pending edits before reads. Edits join the command's transaction for a single
//! undo step. Inside `each`, route edits through the visited selection so the executor
//! can adjust the other cursors.

use std::future::Future;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mlua::{
    AnyUserData, Function, Lua, MetaMethod, MultiValue, Table, UserData, UserDataFields, UserDataMethods,
};
use ned_base::cpu_pool::Prio;
use ned_base::{BufferId, ErrorKind, ModeId, Pos, WireId};
use ned_core::AsyncCx;
use ned_core::buffer::external;
use ned_core::buffer::kind::{Defaults, SCRATCH};
use ned_core::buffer::{BufferFlags, BufferKind, BufferProps, BufferSpec, ExternalText, Role, Visibility};
use ned_core::cx::Cx;
use ned_core::edit::commit;
use ned_core::edit::{Caps, EditError, Origin, TxRef};
use ned_core::editor::Editor;
use ned_core::event::{self, EventKind, HookErrors, Veto};
use ned_core::files::{encoding, revert as file_revert, save as file_save, visit as file_visit};
use ned_core::modal;
use ned_core::mode::def::derived_p;
use ned_core::mode::{self, ModeError, activate};
use ned_core::registry::{RegisterError, Registrar};
use ned_text::{HistoryPolicy, LiteralColors, Rgba, Selection, SpanKeys, SpanPatch, SpanProps, Sticky, Text};

use super::anchor::{self, Anchor};
use super::{path_string, refuse_unknown};
use crate::callable::call_without_yield;
use crate::convert::{self, LuaData, LuaPos, Unit};
use crate::cx::{TextEdit, edit_visited};
use crate::error::{self, Refusal, command_failed, killed, raise_refusal, refusal};
use crate::interrupt::TaskCtx;
use crate::vm::Shared;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Buffer(BufferId);

impl Buffer {
    pub fn new(id: BufferId) -> Self {
        Buffer(id)
    }

    pub fn id(&self) -> BufferId {
        self.0
    }
}

impl UserData for Buffer {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(this.0.to_wire()));
        fields.add_field_method_get("name", |lua, this| {
            read(lua, this.0, |_, b| Some(b.name().to_string()))
        });
        fields.add_field_method_set("name", |lua, this, name: String| rename(lua, this.0, &name));
        fields.add_field_method_get("path", |lua, this| {
            read(lua, this.0, |_, b| {
                Some(b.file.as_ref().map(|f| path_string(&f.path)))
            })
        });
        fields.add_field_method_get("dir", |lua, this| {
            read(lua, this.0, |ed, b| {
                let view = super::view::focused(ed).and_then(|id| ed.views.get(id));
                Some(path_string(view.map_or(b.dir.as_path(), |v| v.directory(b))))
            })
        });
        fields.add_field_method_get("role", |lua, this| {
            read(lua, this.0, |_, b| Some(b.props.role.name()))
        });
        fields.add_field_method_set("role", |lua, this, role: String| {
            // `internal` is reserved for ned's prompts, pickers and menus.
            let role = Role::named(&role)
                .filter(|role| *role != Role::Internal)
                .ok_or_else(|| unknown(lua, "role", &role))?;
            set_props(lua, this.0, |props| props.role = role)
        });
        fields.add_field_method_get("kind", |lua, this| {
            read(lua, this.0, |_, b| Some(b.props.kind.to_string()))
        });
        fields.add_field_method_set("kind", |lua, this, kind: String| {
            set_props(lua, this.0, |props| props.kind = Arc::from(kind.as_str()))
        });
        fields.add_field_method_get("visibility", |lua, this| {
            read(lua, this.0, |ed, b| {
                Some(Defaults::of(ed).visibility(&b.props).name())
            })
        });
        fields.add_field_method_set("visibility", |lua, this, visibility: Option<String>| {
            let visibility = visibility
                .map(|v| Visibility::named(&v).ok_or_else(|| unknown(lua, "visibility", &v)))
                .transpose()?;
            set_props(lua, this.0, |props| props.visibility = visibility)
        });
        fields.add_field_method_get("keep", |lua, this| read(lua, this.0, |_, b| Some(b.props.keep)));
        fields.add_field_method_set("keep", |lua, this, keep: bool| {
            set_props(lua, this.0, |props| props.keep = keep)
        });
        fields.add_field_method_get("mode", |lua, this| {
            read(lua, this.0, |ed, b| {
                Some(ed.reg.modes.get(b.major).map(|d| d.name.to_string()))
            })
        });
        fields.add_field_method_get("minors", |lua, this| {
            let id = this.0;
            read(lua, id, |ed, _| {
                Some(
                    activate::active_minors(ed, id)
                        .into_iter()
                        .filter_map(|m| ed.reg.modes.get(m).map(|d| d.name.to_string()))
                        .collect::<Vec<_>>(),
                )
            })
        });
        fields.add_field_method_get("modified", |lua, this| {
            read(lua, this.0, |_, b| Some(b.modified()))
        });
        fields.add_field_method_get("version", |lua, this| {
            read(lua, this.0, |_, b| Some(b.version().0))
        });
        fields.add_field_method_get("read_only", |lua, this| {
            read(lua, this.0, |_, b| {
                Some(b.flags.intersects(BufferFlags::READ_ONLY | BufferFlags::LOADING))
            })
        });
        fields.add_field_method_set("read_only", |lua, this, on: bool| set_read_only(lua, this.0, on));
        fields.add_field_method_get("state", |lua, this| {
            let id = this.0;
            read(lua, id, |ed, _| {
                Some(
                    modal::current(ed, id)
                        .and_then(|s| ed.reg.states.get(s))
                        .map(|d| d.name.to_string()),
                )
            })
        });
        fields.add_field_method_get("encoding", |lua, this| {
            read(lua, this.0, |_, b| {
                Some(b.meta().encoding.name().to_ascii_lowercase())
            })
        });
        fields.add_field_method_get("eol", |lua, this| {
            read(lua, this.0, |_, b| Some(encoding::eol_label(b.meta().eol)))
        });
        fields.add_field_method_get("items", |_, this| Ok(super::list::Items(this.0)));
        fields.add_field_method_get("opt", |lua, this| {
            let scope = lua.create_table()?;
            scope.set("buffer", *this)?;
            super::option::proxy(lua, None, &mlua::Value::Table(scope))
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("text", |lua, this, (a, b): (Option<LuaPos>, Option<LuaPos>)| {
            text(lua, this.0, a, b)
        });
        methods.add_async_method(
            "text_fresh",
            |lua, this, (a, b): (Option<LuaPos>, Option<LuaPos>)| text_fresh(lua, this.0, a, b),
        );
        methods.add_method("line", |lua, this, n: i64| line(lua, this.0, n));
        methods.add_method("line_count", |lua, this, ()| {
            read(lua, this.0, |_, b| Some(b.text().line_count()))
        });
        methods.add_method("len", |lua, this, ()| {
            read(lua, this.0, |_, b| Some(b.text().len()))
        });
        methods.add_method("pos", |lua, this, at: LuaPos| position(lua, this.0, at));
        methods.add_method("line_col", |lua, this, (at, unit): (LuaPos, Option<String>)| {
            line_col(lua, this.0, at, unit)
        });
        methods.add_method("insert", |lua, this, args: MultiValue| insert(lua, this.0, args));
        methods.add_method("delete", |lua, this, (a, b): (LuaPos, LuaPos)| {
            delete(lua, this.0, a, b)
        });
        methods.add_method(
            "replace",
            |lua, this, (a, b, t): (LuaPos, LuaPos, mlua::LuaString)| {
                replace(lua, this.0, a, b, &t.to_str()?)
            },
        );
        methods.add_method("transaction", |lua, this, f: Function| {
            section(lua, this.0, &f, Caps::empty())
        });
        methods.add_method("with_writable", |lua, this, f: Function| {
            section(lua, this.0, &f, Caps::WRITABLE)
        });
        methods.add_method("anchor", |lua, this, (at, gravity): (LuaPos, Option<String>)| {
            new_anchor(lua, this.0, at, gravity.as_deref())
        });
        methods.add_method("set_span", |lua, this, (a, b, props): (LuaPos, LuaPos, Table)| {
            set_span(lua, this.0, a, b, &props)
        });
        methods.add_method(
            "clear_spans",
            |lua, this, (a, b, keys): (LuaPos, LuaPos, Option<Vec<String>>)| {
                clear_spans(lua, this.0, a, b, keys)
            },
        );
        methods.add_method("span_at", |lua, this, at: LuaPos| span_at(lua, this.0, at));
        methods.add_method("spans", |lua, this, (a, b): (Option<LuaPos>, Option<LuaPos>)| {
            spans(lua, this.0, a, b)
        });
        methods.add_method("undo", |lua, this, n: Option<usize>| {
            history(lua, this.0, n, Step::Undo)
        });
        methods.add_method("redo", |lua, this, n: Option<usize>| {
            history(lua, this.0, n, Step::Redo)
        });
        methods.add_async_method("save", |lua, this, ()| save(lua, this.0));
        methods.add_async_method("revert", |lua, this, ()| revert(lua, this.0));
        methods.add_async_method("kill", |lua, this, ()| kill(lua, this.0));
        methods.add_method("set_mode", |lua, this, name: String| set_mode(lua, this.0, &name));
        methods.add_method("minor", |lua, this, (name, on): (String, Option<bool>)| {
            minor(lua, this.0, &name, on.unwrap_or(true))
        });
        methods.add_method("derived_p", |lua, this, name: String| {
            is_derived(lua, this.0, &name)
        });
        methods.add_method(
            "on",
            |lua, this, (ev, f, opts): (String, Function, Option<Table>)| subscribe(lua, *this, ev, f, opts),
        );
        methods.add_meta_method(MetaMethod::Eq, |_, this, other: mlua::Value| {
            Ok(matches!(other, mlua::Value::UserData(ud) if ud.borrow::<Buffer>().is_ok_and(|b| b.0 == this.0)))
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| {
            Ok(format!("Buffer({})", this.0.to_wire()))
        });
    }
}

/// An open prompt can have focus instead of the window.
pub(crate) fn focused(core: &AsyncCx) -> Option<BufferId> {
    core.read(|r| {
        let ed = r.editor();
        let view = super::view::focused(ed)?;
        ed.views.get(view).map(|v| v.buffer)
    })
    .ok()
    .flatten()
}

fn read<R>(
    lua: &Lua,
    b: BufferId,
    f: impl FnOnce(&Editor, &ned_core::Buffer) -> Option<R>,
) -> mlua::Result<R> {
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        f(ed, ed.buffers.get(b)?)
    })
    .map_err(|err| super::reentrant(lua, err))?
    .ok_or_else(|| raise_refusal(lua, killed()))
}

pub(super) fn change<R>(
    lua: &Lua,
    b: BufferId,
    f: impl FnOnce(&mut Cx<'_>, &Shared) -> Result<R, Refusal>,
) -> mlua::Result<R> {
    super::update(lua, |cx, shared| {
        if cx.editor().buffers.get(b).is_none() {
            return Err(killed());
        }
        f(cx, shared)
    })?
    .map_err(|r| raise_refusal(lua, r))
}

fn transaction<'c>(cx: &'c mut Cx<'_>, shared: &Shared, b: BufferId) -> Result<TxRef<'c>, Refusal> {
    let ed = cx.editor();
    let (unit, _) = shared.units.owner(ed);
    let caps = sections::caps(ed, b).unwrap_or_default();
    cx.edit_with(b, Origin::Lua(unit), caps)
        .map_err(|err| edit_refusal(&err))
}

fn edit_refusal(err: &EditError) -> Refusal {
    match err {
        EditError::NoBuffer => killed(),
        err => refusal(err),
    }
}

fn range(ed: &Editor, buffer: BufferId, a: LuaPos, b: LuaPos) -> Result<Range<Pos>, Refusal> {
    match (a.resolve(ed, buffer), b.resolve(ed, buffer)) {
        (Some(a), Some(b)) => Ok(a..b),
        _ => Err(killed()),
    }
}

fn pos_in(ed: &Editor, b: BufferId, at: LuaPos) -> Result<Pos, Refusal> {
    at.resolve(ed, b).ok_or_else(killed)
}

fn current(lua: &Lua, (): ()) -> mlua::Result<Option<Buffer>> {
    let core = super::core(lua)?;
    Ok(focused(&core).map(Buffer))
}

fn get(lua: &Lua, which: mlua::Value) -> mlua::Result<Option<Buffer>> {
    let core = super::core(lua)?;
    let found = core
        .read(|r| {
            let buffers = &r.editor().buffers;
            match &which {
                mlua::Value::String(name) => buffers.by_name(&name.to_string_lossy()),
                mlua::Value::Integer(_) | mlua::Value::Number(_) => convert::wire(&which)
                    .and_then(BufferId::from_wire)
                    .filter(|b| buffers.get(*b).is_some()),
                mlua::Value::UserData(ud) => ud
                    .borrow::<Buffer>()
                    .ok()
                    .map(|b| b.0)
                    .filter(|b| buffers.get(*b).is_some()),
                _ => None,
            }
        })
        .map_err(|err| super::reentrant(lua, err))?;
    Ok(found.map(Buffer))
}

fn list(lua: &Lua, opts: Option<Table>) -> mlua::Result<Vec<Buffer>> {
    let (role, kind, visibility) = match &opts {
        Some(opts) => {
            refuse_unknown(lua, opts, &["role", "kind", "visibility"], "ned.buffer.list")?;
            (
                opts.get::<Option<String>>("role")?,
                opts.get::<Option<String>>("kind")?,
                opts.get::<Option<String>>("visibility")?,
            )
        }
        None => (None, None, None),
    };
    let core = super::core(lua)?;
    core.read(|r| {
        let ed = r.editor();
        let defaults = Defaults::of(ed);
        ed.buffers
            .iter()
            .filter(|(_, b)| role.as_deref().is_none_or(|r| b.props.role.name() == r))
            .filter(|(_, b)| kind.as_deref().is_none_or(|k| *b.props.kind == *k))
            .filter(|(_, b)| {
                visibility
                    .as_deref()
                    .is_none_or(|v| defaults.visibility(&b.props).name() == v)
            })
            .map(|(id, _)| Buffer(id))
            .collect()
    })
    .map_err(|err| super::reentrant(lua, err))
}

const CREATE: [&str; 10] = [
    "name",
    "role",
    "kind",
    "visibility",
    "keep",
    "mode",
    "dir",
    "text",
    "read_only",
    "history",
];

fn create(lua: &Lua, spec: Table) -> mlua::Result<Buffer> {
    refuse_unknown(lua, &spec, &CREATE, "ned.buffer.create")?;
    let bad = |message: String| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("ned.buffer.create: {message}"),
        )
    };
    let name: String = spec
        .get::<Option<String>>("name")?
        .ok_or_else(|| bad("`name` is required".into()))?;
    let kind: Option<String> = spec.get("kind")?;
    let role = match spec.get::<Option<String>>("role")?.as_deref() {
        None if kind.as_deref().is_some_and(|k| k != SCRATCH) => Role::Tool,
        None => Role::Scratch,
        Some(name) => match Role::named(name) {
            Some(Role::File | Role::Internal) | None => {
                return Err(bad(format!("a buffer of role `{name}` cannot be created here")));
            }
            Some(role) => role,
        },
    };
    let visibility = match spec.get::<Option<String>>("visibility")? {
        Some(name) => Some(Visibility::named(&name).ok_or_else(|| bad(format!("no visibility `{name}`")))?),
        None => None,
    };
    let kind = kind.unwrap_or_else(|| role.name().to_owned());
    let props = BufferProps {
        visibility,
        keep: spec.get::<Option<bool>>("keep")?.unwrap_or(false),
        ..BufferProps::new(role, &kind)
    };
    let mode: Option<String> = spec.get("mode")?;
    let dir: Option<String> = spec.get("dir")?;
    let text: Option<mlua::LuaString> = spec.get("text")?;
    let read_only = spec.get::<Option<bool>>("read_only")?.unwrap_or(false);
    let mut buffer_spec = match (role, &*kind) {
        (Role::Scratch, _) => BufferSpec::new(&name, BufferKind::Scratch),
        // Like Messages, tool logs default to no undo history.
        (_, "log") => BufferSpec::log(&name),
        _ => BufferSpec::new(&name, BufferKind::Special),
    }
    .with_props(props);
    if let Some(text) = text {
        buffer_spec = buffer_spec.with_text(Text::from(&*text.to_str()?));
    }
    if let Some(history) = spec.get::<Option<bool>>("history")? {
        buffer_spec.history = if history {
            HistoryPolicy::Record
        } else {
            HistoryPolicy::None
        };
    }
    let errors = HookErrors::collect();
    let made = change_any(lua, |cx| {
        let ed = cx.editor();
        let dir = match &dir {
            Some(dir) => PathBuf::from(dir),
            None => super::env::default_dir(ed).unwrap_or_default(),
        };
        let mode = mode.as_deref().map(|name| major_named(ed, name)).transpose()?;
        let b = ed.create_buffer(buffer_spec.in_dir(dir));
        if let Some(buffer) = ed.buffers.get_mut(b) {
            buffer.set_read_only(read_only);
        }
        if let Some(mode) = mode
            && let Err(err) = activate::set_major_with(cx, b, mode, errors.clone())
        {
            cx.editor().kill_buffer(b);
            return Err(refusal(&err));
        }
        Ok(b)
    })?;
    // Mode hooks run after the update. Discard failed buffers before announcing creation.
    if let Some(err) = errors.take() {
        change_any(lua, |cx| {
            cx.editor().kill_buffer(made);
            Ok(())
        })?;
        return Err(error::as_lua(&err));
    }
    change_any(lua, |cx| {
        cx.emit(EventKind::BufferCreated, Some(made), Vec::new());
        Ok(())
    })?;
    Ok(Buffer(made))
}

fn major_named(ed: &Editor, name: &str) -> Result<ModeId, Refusal> {
    let id = mode::named(ed, name).ok_or_else(|| (ErrorKind::NotFound, format!("no mode `{name}`")))?;
    match ed.reg.modes.get(id) {
        Some(def) if !def.is_major() => Err(refusal(&ModeError::NotMajor(Arc::clone(&def.name)))),
        _ => Ok(id),
    }
}

fn change_any<R>(lua: &Lua, f: impl FnOnce(&mut Cx<'_>) -> Result<R, Refusal>) -> mlua::Result<R> {
    super::update(lua, |cx, _| f(cx))?.map_err(|r| raise_refusal(lua, r))
}

/// Visiting a symlink must reuse any buffer already visiting its target.
fn visit(lua: Lua, path: String) -> impl Future<Output = mlua::Result<Buffer>> {
    let started = super::calling_task(&lua);
    async move {
        let task = started?;
        let core = &task.core;
        let path = core
            .read(|r| {
                let dir = super::env::default_dir(r.editor()).unwrap_or_default();
                file_visit::resolve_path(&dir, Path::new(&path))
            })
            .map_err(|err| super::reentrant(&lua, err))?;
        file_visit::find_noselect(core, &path, &task.cancel)
            .await
            .map(Buffer)
            .map_err(|err| command_failed(&err))
    }
}

fn rename(lua: &Lua, b: BufferId, name: &str) -> mlua::Result<()> {
    change(lua, b, |cx, _| {
        Ok(ned_core::buffer::name::rename(cx.editor(), b, name))
    })?
    .map(drop)
    .map_err(|err| command_failed(&err))
}

fn set_read_only(lua: &Lua, b: BufferId, on: bool) -> mlua::Result<()> {
    change(lua, b, |cx, _| {
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            if !on {
                file_save::check_editable(buffer)
                    .map_err(|err| (ErrorKind::PermissionDenied, err.to_string()))?;
            }
            buffer.set_read_only(on);
        }
        Ok(())
    })
}

fn set_props(lua: &Lua, b: BufferId, f: impl FnOnce(&mut BufferProps)) -> mlua::Result<()> {
    change(lua, b, |cx, _| {
        if let Some(buffer) = cx.editor().buffers.get_mut(b) {
            buffer.update_props(f);
        }
        Ok(())
    })
}

fn unknown(lua: &Lua, what: &str, value: &str) -> mlua::Error {
    error::raise(
        lua,
        ErrorKind::InvalidArgument,
        format!("no buffer {what} `{value}`"),
    )
}

/// For terminals this reads the last materialized text.
fn text(lua: &Lua, b: BufferId, from: Option<LuaPos>, to: Option<LuaPos>) -> mlua::Result<String> {
    let slice = read(lua, b, |ed, buffer| {
        let text = buffer.text();
        let from = from.map_or(Some(0), |p| p.resolve(ed, b))?;
        let to = to.map_or(Some(text.len()), |p| p.resolve(ed, b))?;
        Some(text.get_slice(from..to).map(|s| s.to_string()).ok_or(from..to))
    })?;
    slice.map_err(|range| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("range {range:?} is outside the text or not on character boundaries"),
        )
    })
}

fn text_fresh(
    lua: Lua,
    b: BufferId,
    from: Option<LuaPos>,
    to: Option<LuaPos>,
) -> impl Future<Output = mlua::Result<String>> {
    let started = super::calling_task(&lua);
    async move {
        let task = started?;
        materialize(&task, b)
            .await
            .map_err(|err| raise_refusal(&lua, err))?;
        text(&lua, b, from, to)
    }
}

async fn materialize(task: &TaskCtx, b: BufferId) -> Result<(), Refusal> {
    let core = &task.core;
    let source = core
        .read(|r| {
            let buffer = r.editor().buffers.get(b)?;
            let external = buffer.ext.get::<Arc<dyn ExternalText>>()?;
            Some((Arc::clone(external), buffer.text().clone(), buffer.version()))
        })
        .map_err(|err| refusal(&err))?;
    let Some((external, base, at)) = source else {
        return Ok(());
    };
    let prepared = core
        .services()
        .cpu
        .run(Prio::Interactive, task.cancel.clone(), move |tok| {
            external.materialize(&base, at, None, tok)
        })
        .await
        .map_err(|_| (ErrorKind::Cancelled, "cancelled".to_owned()))?;
    core.update(|cx| {
        // A stale change is dropped: the synchronous text is the last materialized one. A buffer killed
        // meanwhile fails the read that follows.
        let _ = external::apply(cx, b, prepared);
    })
    .map_err(|err| refusal(&err))
}

fn line(lua: &Lua, b: BufferId, n: i64) -> mlua::Result<Option<String>> {
    read(lua, b, |_, buffer| {
        let text = buffer.text();
        let last = text.line_of(text.len());
        Some(
            convert::line_index(n)
                .filter(|l| *l <= last)
                .map(|l| text.slice(text.line_range(l)).to_string()),
        )
    })
}

fn position(lua: &Lua, b: BufferId, at: LuaPos) -> mlua::Result<Pos> {
    read(lua, b, |ed, _| at.resolve(ed, b))
}

fn line_col(lua: &Lua, b: BufferId, at: LuaPos, unit: Option<String>) -> mlua::Result<Table> {
    let unit = match unit {
        Some(name) => Unit::named(&name).ok_or_else(|| {
            error::raise(
                lua,
                ErrorKind::InvalidArgument,
                format!("unknown column unit `{name}` (byte, char, utf16, display)"),
            )
        })?,
        None => Unit::Char,
    };
    let at = read(lua, b, |ed, _| {
        let p = at.resolve(ed, b)?;
        convert::line_col(ed, b, p, unit)
    })?;
    convert::position_table(lua, at, unit)
}

/// Inside `each`, point follows the visited cursor. Without a view, it defaults to EOF.
fn insert(lua: &Lua, b: BufferId, args: MultiValue) -> mlua::Result<()> {
    let (at, text): (Option<LuaPos>, mlua::LuaString) = match args.len() {
        1 => (None, lua.unpack(args.into_iter().next().unwrap_or(mlua::Nil))?),
        2 => lua
            .unpack_multi::<(LuaPos, mlua::LuaString)>(args)
            .map(|(at, text)| (Some(at), text))?,
        _ => {
            return Err(error::raise(
                lua,
                ErrorKind::InvalidArgument,
                "insert takes (pos, text) or (text)",
            ));
        }
    };
    let text = text.to_str()?;
    change(lua, b, |cx, shared| {
        let edit = match at {
            Some(at) => {
                let at = pos_in(cx.editor(), b, at)?;
                TextEdit::Replace(at..at, &text)
            }
            None => TextEdit::AtPoint(&text),
        };
        edit_text(cx, shared, b, edit).map(drop)
    })
}

fn edit_text(
    cx: &mut Cx<'_>,
    shared: &Shared,
    b: BufferId,
    edit: TextEdit<'_>,
) -> Result<Option<Arc<str>>, Refusal> {
    if let Some(done) = edit_visited(cx, b, &edit) {
        return done.map_err(|e| edit_refusal(&e));
    }
    match edit {
        TextEdit::AtPoint(text) => insert_at_point(cx, shared, b, text).map(|()| None),
        TextEdit::Replace(r, text) => transaction(cx, shared, b)?
            .replace(r, text)
            .map(|()| None)
            .map_err(|e| edit_refusal(&e)),
        TextEdit::Delete(r) => transaction(cx, shared, b)?
            .delete(r)
            .map(Some)
            .map_err(|e| edit_refusal(&e)),
    }
}

fn insert_at_point(cx: &mut Cx<'_>, shared: &Shared, b: BufferId, text: &str) -> Result<(), Refusal> {
    let ed = cx.editor();
    let view = ed.view_showing(b);
    ed.flush(b);
    let head = match view {
        Some(view) => ed.views[view].sels.primary().head,
        None => ed.buffers.get(b).map_or(0, |buffer| buffer.text().len()),
    };
    transaction(cx, shared, b)?
        .insert(head, text)
        .map_err(|e| edit_refusal(&e))?;
    if let Some(view) = view {
        let ed = cx.editor();
        ed.flush(b);
        let sels = &mut ed.views[view].sels;
        let primary = sels.primary_index();
        let moved = Selection {
            head: head + text.len(),
            ..*sels.primary()
        };
        sels.set(primary, moved);
    }
    Ok(())
}

fn delete(lua: &Lua, b: BufferId, from: LuaPos, to: LuaPos) -> mlua::Result<String> {
    change(lua, b, |cx, shared| {
        let r = range(cx.editor(), b, from, to)?;
        let removed = edit_text(cx, shared, b, TextEdit::Delete(r))?;
        Ok(removed.as_deref().unwrap_or_default().to_owned())
    })
}

fn replace(lua: &Lua, b: BufferId, from: LuaPos, to: LuaPos, text: &str) -> mlua::Result<()> {
    change(lua, b, |cx, shared| {
        let r = range(cx.editor(), b, from, to)?;
        edit_text(cx, shared, b, TextEdit::Replace(r, text)).map(drop)
    })
}

fn section(lua: &Lua, b: BufferId, f: &Function, caps: Caps) -> mlua::Result<MultiValue> {
    let (open, token) = change(lua, b, |cx, _| {
        // A transaction inside `with_writable(fn)` is writable too.
        let caps = caps | sections::caps(cx.editor(), b).unwrap_or_default();
        let open = ned_core::edit::begin_explicit(cx, b, caps).map_err(|e| edit_refusal(&e))?;
        Ok((open, sections::enter(cx.editor(), b, caps)))
    })?;
    // If Rust code called by `fn` panics, the section must give up its write access and roll back
    // its edits before the panic resumes.
    let ran = panic::catch_unwind(AssertUnwindSafe(|| {
        call_without_yield(lua, f, Buffer(b)).map_err(error::inside_transaction)
    }));
    drop(token);
    let ended = super::update(lua, |cx, _| match &ran {
        Ok(Ok(_)) => ned_core::edit::end_explicit(cx, open),
        Ok(Err(_)) | Err(_) => {
            ned_core::edit::abort_explicit(cx, open);
            Ok(())
        }
    });
    let ran = ran.unwrap_or_else(|bug| panic::resume_unwind(bug));
    ended?.map_err(|err| raise_refusal(lua, edit_refusal(&err)))?;
    ran
}

/// `transaction` and `with_writable` block undo and redo even inside a command.
mod sections {
    use std::rc::{Rc, Weak};

    use ned_base::BufferId;
    use ned_core::edit::Caps;
    use ned_core::editor::Editor;

    /// Only the section holds a strong reference so unwinding revokes write access.
    #[derive(Debug, Default)]
    struct Sections(Vec<(BufferId, Weak<Caps>)>);

    pub(super) fn enter(ed: &mut Editor, b: BufferId, caps: Caps) -> Rc<Caps> {
        let token = Rc::new(caps);
        let sections = &mut ed.ext.get_or_default::<Sections>().0;
        sections.retain(|(_, live)| live.strong_count() > 0);
        sections.push((b, Rc::downgrade(&token)));
        token
    }

    pub(super) fn caps(ed: &Editor, b: BufferId) -> Option<Caps> {
        let sections = ed.ext.get::<Sections>()?;
        sections
            .0
            .iter()
            .rev()
            .filter(|(buffer, _)| *buffer == b)
            .find_map(|(_, live)| live.upgrade().map(|caps| *caps))
    }
}

fn new_anchor(lua: &Lua, b: BufferId, at: LuaPos, gravity: Option<&str>) -> mlua::Result<Anchor> {
    let gravity = anchor::gravity(lua, gravity)?;
    let held = change(lua, b, |cx, _| {
        let at = pos_in(cx.editor(), b, at)?;
        anchor::hold(cx, b, at, gravity).ok_or_else(|| {
            (
                ErrorKind::InvalidArgument,
                format!("position {at} is outside the text or inside a character"),
            )
        })
    })?;
    Ok(Anchor::owned(b, held))
}

/// `fg` and `bg` share one property, so clearing either clears both.
const SPAN_KEYS: [(&str, SpanKeys); 10] = [
    ("read_only", SpanKeys::READ_ONLY),
    ("intangible", SpanKeys::INTANGIBLE),
    ("face", SpanKeys::FACE),
    ("fg", SpanKeys::COLOR),
    ("bg", SpanKeys::COLOR),
    ("color", SpanKeys::COLOR),
    ("keymap", SpanKeys::KEYMAP),
    ("local_map", SpanKeys::LOCAL_MAP),
    ("field", SpanKeys::FIELD),
    ("data", SpanKeys::DATA),
];

const SPAN_FIELDS: [&str; 11] = [
    "read_only",
    "intangible",
    "face",
    "fg",
    "bg",
    "keymap",
    "local_map",
    "field",
    "data",
    "front_sticky",
    "rear_nonsticky",
];

struct SpanSpec {
    keys: SpanKeys,
    props: SpanProps,
    face: Option<String>,
    keymap: Option<String>,
    local_map: Option<String>,
}

impl SpanSpec {
    fn read(lua: &Lua, t: &Table) -> mlua::Result<SpanSpec> {
        refuse_unknown(lua, t, &SPAN_FIELDS, "span properties")?;
        let mut keys = SpanKeys::empty();
        let mut props = SpanProps::default();
        let mut given = |key: SpanKeys, present: bool| {
            if present {
                keys |= key;
            }
        };
        props.read_only = t.get("read_only")?;
        given(SpanKeys::READ_ONLY, props.read_only.is_some());
        props.intangible = t.get("intangible")?;
        given(SpanKeys::INTANGIBLE, props.intangible.is_some());
        let face: Option<String> = t.get("face")?;
        given(SpanKeys::FACE, face.is_some());
        let (fg, bg) = (color(lua, t, "fg")?, color(lua, t, "bg")?);
        if fg.is_some() || bg.is_some() {
            props.color = Some(LiteralColors { fg, bg });
        }
        given(SpanKeys::COLOR, props.color.is_some());
        let keymap: Option<String> = t.get("keymap")?;
        given(SpanKeys::KEYMAP, keymap.is_some());
        let local_map: Option<String> = t.get("local_map")?;
        given(SpanKeys::LOCAL_MAP, local_map.is_some());
        props.field = t.get::<Option<String>>("field")?.map(Arc::from);
        given(SpanKeys::FIELD, props.field.is_some());
        props.data = match t.get::<mlua::Value>("data")? {
            mlua::Nil => None,
            value => Some(LuaData::payload(lua, value)?),
        };
        given(SpanKeys::DATA, props.data.is_some());
        props.sticky = Sticky {
            front: span_keys(lua, t.get("front_sticky")?)?,
            rear_nonsticky: span_keys(lua, t.get("rear_nonsticky")?)?,
        };
        Ok(SpanSpec {
            keys,
            props,
            face,
            keymap,
            local_map,
        })
    }

    fn patch(mut self, cx: &mut Cx<'_>, shared: &Shared) -> Result<SpanPatch, Refusal> {
        let ed = cx.editor();
        if let Some(name) = &self.face {
            self.props.face = Some(
                convert::face_id(ed, name)
                    .ok_or_else(|| (ErrorKind::NotFound, format!("no face `{name}`")))?,
            );
        }
        let (unit, class) = shared.units.owner(ed);
        let mut reg = Registrar::new(ed, unit, class);
        self.props.keymap = self.keymap.as_deref().map(|name| reg.keymap(name));
        self.props.local_map = self.local_map.as_deref().map(|name| reg.keymap(name));
        Ok(SpanPatch {
            keys: self.keys,
            props: self.props,
        })
    }
}

fn color(lua: &Lua, t: &Table, field: &str) -> mlua::Result<Option<Rgba>> {
    let Some(hex) = t.get::<Option<String>>(field)? else {
        return Ok(None);
    };
    Rgba::from_hex(&hex).map(Some).ok_or_else(|| {
        error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("`{field}` is not a colour (#rrggbb): {hex}"),
        )
    })
}

fn span_keys(lua: &Lua, value: mlua::Value) -> mlua::Result<SpanKeys> {
    match value {
        mlua::Nil | mlua::Value::Boolean(false) => Ok(SpanKeys::empty()),
        mlua::Value::Boolean(true) => Ok(SpanKeys::all()),
        mlua::Value::Table(names) => {
            names
                .sequence_values::<String>()
                .try_fold(SpanKeys::empty(), |keys, name| {
                    let name = name?;
                    SPAN_KEYS
                        .iter()
                        .find(|(known, _)| *known == name)
                        .map(|&(_, key)| keys | key)
                        .ok_or_else(|| {
                            error::raise(
                                lua,
                                ErrorKind::InvalidArgument,
                                format!("unknown span property `{name}`"),
                            )
                        })
                })
        }
        other => Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("span property names are a list, not a {}", other.type_name()),
        )),
    }
}

fn set_span(lua: &Lua, b: BufferId, from: LuaPos, to: LuaPos, props: &Table) -> mlua::Result<()> {
    let spec = SpanSpec::read(lua, props)?;
    change(lua, b, |cx, shared| {
        let r = range(cx.editor(), b, from, to)?;
        let patch = spec.patch(cx, shared)?;
        transaction(cx, shared, b)?
            .set_span(r, patch)
            .map_err(|e| edit_refusal(&e))
    })
}

fn clear_spans(
    lua: &Lua,
    b: BufferId,
    from: LuaPos,
    to: LuaPos,
    names: Option<Vec<String>>,
) -> mlua::Result<()> {
    let keys = match names {
        Some(names) => span_keys(lua, mlua::Value::Table(lua.create_sequence_from(names)?))?,
        None => SpanKeys::all(),
    };
    change(lua, b, |cx, shared| {
        let r = range(cx.editor(), b, from, to)?;
        let patch = SpanPatch {
            keys,
            props: SpanProps::default(),
        };
        transaction(cx, shared, b)?
            .set_span(r, patch)
            .map_err(|e| edit_refusal(&e))
    })
}

/// Span properties read under the borrow, made into Lua after it.
struct SpanView {
    range: Range<Pos>,
    read_only: Option<bool>,
    intangible: Option<bool>,
    face: Option<Arc<str>>,
    color: Option<LiteralColors>,
    keymap: Option<Arc<str>>,
    local_map: Option<Arc<str>>,
    field: Option<Arc<str>>,
    data: Option<ned_base::Payload>,
}

impl SpanView {
    fn of(ed: &Editor, range: Range<Pos>, props: &SpanProps) -> SpanView {
        let map_name = |id: Option<ned_base::KeymapId>| {
            id.and_then(|id| ed.reg.keymaps.get(id))
                .map(|m| Arc::clone(&m.name))
        };
        SpanView {
            range,
            read_only: props.read_only,
            intangible: props.intangible,
            face: props.face.and_then(|f| convert::face_name(ed, f)),
            color: props.color,
            keymap: map_name(props.keymap),
            local_map: map_name(props.local_map),
            field: props.field.clone(),
            data: props.data.clone(),
        }
    }

    fn into_lua(self, lua: &Lua) -> mlua::Result<Table> {
        // Omit absent properties to keep per-cursor reads cheap.
        let t = lua.create_table_with_capacity(0, 4)?;
        t.raw_set("from", self.range.start)?;
        t.raw_set("to", self.range.end)?;
        let flags = [("read_only", self.read_only), ("intangible", self.intangible)];
        for (key, value) in flags.into_iter().filter_map(|(k, v)| Some((k, v?))) {
            t.raw_set(key, value)?;
        }
        let colors = self.color.map_or([None, None], |c| [c.fg, c.bg]);
        for (key, color) in ["fg", "bg"].into_iter().zip(colors) {
            if let Some(color) = color {
                t.raw_set(key, color.to_string())?;
            }
        }
        let names = [
            ("face", &self.face),
            ("keymap", &self.keymap),
            ("local_map", &self.local_map),
            ("field", &self.field),
        ];
        for (key, name) in names.into_iter().filter_map(|(k, v)| Some((k, v.as_deref()?))) {
            t.raw_set(key, name)?;
        }
        if let Some(data) = &self.data {
            t.raw_set("data", LuaData::value(lua, data)?)?;
        }
        Ok(t)
    }
}

fn span_at(lua: &Lua, b: BufferId, at: LuaPos) -> mlua::Result<Option<Table>> {
    let found = read(lua, b, |ed, buffer| {
        let p = at.resolve(ed, b)?;
        let run = buffer
            .spans()
            .runs(p..p.saturating_add(1))
            .find(|(r, _)| r.contains(&p));
        Some(run.map(|(r, props)| SpanView::of(ed, r, props)))
    })?;
    found.map(|view| view.into_lua(lua)).transpose()
}

fn spans(lua: &Lua, b: BufferId, from: Option<LuaPos>, to: Option<LuaPos>) -> mlua::Result<Vec<Table>> {
    let runs = read(lua, b, |ed, buffer| {
        let from = from.map_or(Some(0), |p| p.resolve(ed, b))?;
        let to = to.map_or(Some(buffer.text().len()), |p| p.resolve(ed, b))?;
        Some(
            buffer
                .spans()
                .runs(from..to)
                .map(|(r, props)| SpanView::of(ed, r, props))
                .collect::<Vec<_>>(),
        )
    })?;
    runs.into_iter().map(|view| view.into_lua(lua)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Undo,
    Redo,
}

fn history(lua: &Lua, b: BufferId, n: Option<usize>, step: Step) -> mlua::Result<()> {
    let n = n.unwrap_or(1);
    if n == 0 {
        return Ok(());
    }
    let done = change(lua, b, |cx, _| {
        if sections::caps(cx.editor(), b).is_some() {
            return Err((
                ErrorKind::Conflict,
                "Cannot undo or redo inside a transaction".to_owned(),
            ));
        }
        let view = cx
            .editor()
            .view_showing(b)
            .ok_or_else(|| (ErrorKind::NotFound, "no window shows the buffer".to_owned()))?;
        let stepped = match step {
            Step::Undo => commit::undo(cx, view, n, true),
            Step::Redo => commit::redo(cx, view, n),
        };
        Ok(stepped)
    })?;
    done.map_err(|err| command_failed(&err))
}

/// Commit the running command's edits first so the saved version includes them.
fn save(lua: Lua, b: BufferId) -> impl Future<Output = mlua::Result<()>> {
    let started = super::calling_task(&lua);
    async move {
        let task = started?;
        task.core
            .update(|cx| commit::commit_buffer(cx, b))
            .map_err(|err| super::reentrant(&lua, err))?;
        file_save::save(&task.core, b, &task.cancel)
            .await
            .map(drop)
            .map_err(|err| command_failed(&err))
    }
}

fn revert(lua: Lua, b: BufferId) -> impl Future<Output = mlua::Result<()>> {
    let started = super::calling_task(&lua);
    async move {
        let task = started?;
        file_revert::revert_or_refresh(&task.core, b, &task.cancel)
            .await
            .map_err(|err| command_failed(&err))
    }
}

/// A buffer already dead raises `not_found`. A veto or a concurrent kill returns `false`.
fn kill(lua: Lua, b: BufferId) -> impl Future<Output = mlua::Result<bool>> {
    let started = super::calling_task(&lua).and_then(|task| read(&lua, b, |_, _| Some(())).map(|()| task));
    async move {
        let task = started?;
        match event::query(&task.core, EventKind::BufferKillQuery, Some(b), Vec::new()).await {
            Ok(()) => {}
            Err(Veto::By(_)) => return Ok(false),
            Err(Veto::Quit) => return Err(error::interrupted()),
        }
        task.core
            .update(|cx| {
                let ed = cx.editor();
                let live = ed.buffers.get(b).is_some();
                ed.kill_buffer(b);
                live
            })
            .map_err(|err| super::reentrant(&lua, err))
    }
}

fn set_mode(lua: &Lua, b: BufferId, name: &str) -> mlua::Result<()> {
    let errors = HookErrors::collect();
    change(lua, b, |cx, _| {
        let mode = mode::named(cx.editor(), name)
            .ok_or_else(|| (ErrorKind::NotFound, format!("no mode `{name}`")))?;
        activate::set_major_with(cx, b, mode, errors.clone()).map_err(|err| refusal(&err))
    })?;
    super::modal::raise_hook_error(&errors)
}

fn minor(lua: &Lua, b: BufferId, name: &str, on: bool) -> mlua::Result<()> {
    let errors = HookErrors::collect();
    change(lua, b, |cx, _| {
        let ed = cx.editor();
        let mode = mode::named(ed, name).ok_or_else(|| (ErrorKind::NotFound, format!("no mode `{name}`")))?;
        let global = ed
            .reg
            .modes
            .get(mode)
            .is_some_and(|d| d.kind == mode::ModeKind::Minor { global: true });
        let switched = if global {
            activate::set_global_minor(cx, mode, on, errors.clone())
        } else {
            activate::set_minor(cx, b, mode, on, errors.clone())
        };
        switched.map_err(|err| refusal(&err))
    })?;
    super::modal::raise_hook_error(&errors)
}

fn is_derived(lua: &Lua, b: BufferId, name: &str) -> mlua::Result<bool> {
    read(lua, b, |ed, buffer| {
        Some(mode::named(ed, name).is_some_and(|ancestor| derived_p(&ed.reg.modes, buffer.major, ancestor)))
    })
}

/// Copy `opts` before adding the buffer so the caller can reuse it.
fn subscribe(
    lua: &Lua,
    buf: Buffer,
    event: String,
    f: Function,
    opts: Option<Table>,
) -> mlua::Result<AnyUserData> {
    let scoped = lua.create_table()?;
    if let Some(opts) = opts {
        for pair in opts.pairs::<mlua::Value, mlua::Value>() {
            let (key, value) = pair?;
            scoped.raw_set(key, value)?;
        }
    }
    scoped.raw_set("buffer", buf)?;
    let handle = super::on::on(lua, (event, f, Some(scoped)))?;
    lua.create_userdata(handle)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "buffer", |vm| {
        let lua = vm.lua();
        let buffer: Table = vm.namespace("buffer")?;
        buffer.set("current", lua.create_function(current)?)?;
        buffer.set("get", lua.create_function(get)?)?;
        buffer.set("list", lua.create_function(list)?)?;
        buffer.set("create", lua.create_function(create)?)?;
        buffer.set("visit", lua.create_async_function(visit)?)?;
        buffer.set("save_batch", lua.create_function(super::save_batch::open)?)
    })
}

pub(crate) const STUBS: &str = r#"
class ned.Buffer -- A buffer: a generational handle (`==` compares ids; a killed buffer raises `not_found`).
field ned.Buffer.id: integer
field ned.Buffer.name: string -- Its name; setting it renames the buffer.
field ned.Buffer.path?: string
field ned.Buffer.dir?: string
field ned.Buffer.role: "file"|"scratch"|"tool"|"internal" -- What it is for; it can be set to `file`, `scratch` or `tool` (`internal` is ned's own prompts, pickers and menus, never listed).
field ned.Buffer.kind: string -- Its kind (`file`, `scratch`, `help`, `grep`, `terminal` …); it can be set.
field ned.Buffer.visibility: "listed"|"hidden" -- Where it is listed (`buffers.visibility`); setting it gives the buffer its own, `nil` takes it back.
field ned.Buffer.keep: boolean -- Whether `buffer.kill_others` and `buffer.kill_matching` keep it; it can be set.
field ned.Buffer.mode: string -- Its major mode.
field ned.Buffer.minors: string[] -- Its active minor modes.
field ned.Buffer.modified: boolean
field ned.Buffer.version: integer -- Its text's version: it grows with every change.
field ned.Buffer.read_only: boolean -- Whether it refuses edits; it can be set.
field ned.Buffer.state?: string -- Its modal state.
field ned.Buffer.encoding: string -- Its file's encoding (`utf-8`).
field ned.Buffer.eol: "LF"|"CRLF"|"CR" -- Its file's line ending, as `files.eol` names it.
field ned.Buffer.opt: table -- Its options (`buf.opt.editing.tab_width = 4`).
fn ned.Buffer:text(a?: ned.Pos, b?: ned.Pos): string -- Its text from `a` to `b` (all of it by default).
afn ned.Buffer:text_fresh(a?: ned.Pos, b?: ned.Pos): string -- Its text, after materializing a terminal's.
fn ned.Buffer:line(n: integer): string|nil -- Line `n` (from 1) without its line break.
fn ned.Buffer:line_count(): integer -- Its number of lines.
fn ned.Buffer:len(): integer -- Its length in bytes.
fn ned.Buffer:pos(at: ned.Pos): integer -- The byte offset of a position.
fn ned.Buffer:line_col(at: ned.Pos, unit?: "byte"|"char"|"utf16"|"display"): ned.LineCol -- A position's line and column.
fn ned.Buffer:insert(at: ned.Pos|string, text?: string) -- Inserts `text` at `at`, or the text at point.
fn ned.Buffer:delete(a: ned.Pos, b: ned.Pos): string -- Deletes the text between `a` and `b`; returns it.
fn ned.Buffer:replace(a: ned.Pos, b: ned.Pos, text: string) -- Replaces the text between `a` and `b`.
fn ned.Buffer:transaction(fn: fun(buf: ned.Buffer): any): any -- Runs `fn` as one transaction; it may not yield.
fn ned.Buffer:with_writable(fn: fun(buf: ned.Buffer): any): any -- `transaction`, editing a read-only buffer too.
fn ned.Buffer:anchor(at: ned.Pos, gravity?: "left"|"right"): ned.Anchor -- A position that follows edits.
fn ned.Buffer:set_span(a: ned.Pos, b: ned.Pos, props: table) -- Sets span properties (`face`, `fg`, …) over `a..b`.
fn ned.Buffer:clear_spans(a: ned.Pos, b: ned.Pos, names?: string[]) -- Clears span properties over `a..b`.
fn ned.Buffer:span_at(at: ned.Pos): table|nil -- The span run at `at`: `{from, to, …}`.
fn ned.Buffer:spans(a?: ned.Pos, b?: ned.Pos): table[] -- The span runs over `a..b`.
fn ned.Buffer:undo(n?: integer) -- Undoes `n` steps (1 by default).
fn ned.Buffer:redo(n?: integer) -- Redoes `n` steps (1 by default).
afn ned.Buffer:save() -- Writes it to its file.
afn ned.Buffer:revert() -- Reads its file again, or refreshes a listing from its provider.
afn ned.Buffer:kill(): boolean -- Kills it unless a `buffer.kill_query` subscriber vetoes; whether it did.
fn ned.Buffer:set_mode(name: string) -- Switches its major mode.
fn ned.Buffer:minor(name: string, on?: boolean) -- Turns a minor mode on (by default) or off.
fn ned.Buffer:derived_p(name: string): boolean -- Whether its major mode is or derives from `name`.
fn ned.Buffer:on(event: ned.EventName, fn: fun(ev: ned.Event), opts?: table): ned.Handle -- `ned.on` for this buffer.
class ned.Anchor -- A position that follows its buffer's edits until it is removed (`<close>` removes it too).
field ned.Anchor.id: integer
field ned.Anchor.pos: integer -- Where it is now.
field ned.Anchor.buffer: ned.Buffer
fn ned.Anchor:set(at: ned.Pos) -- Moves it.
fn ned.Anchor:remove() -- Releases it.
fn ned.buffer.current(): ned.Buffer|nil -- The focused view's buffer, including a focused prompt.
fn ned.buffer.create(spec: {name: string, role?: "scratch"|"tool", kind?: string, visibility?: "listed"|"hidden", keep?: boolean, mode?: string, dir?: string, text?: string, read_only?: boolean, history?: boolean}): ned.Buffer -- Makes a buffer: `{name = "Notes", kind = "notes"}` a tool's; without a kind, scratch text, hidden unless `visibility = "listed"`.
fn ned.buffer.get(name: string|integer|ned.Buffer): ned.Buffer|nil -- Looks up a buffer by name, ID or handle.
fn ned.buffer.list(filter?: {role?: string, kind?: string, visibility?: string}): ned.Buffer[] -- The buffers, in creation order, of a role, kind or visibility.
afn ned.buffer.visit(path: string): ned.Buffer -- Visits a file.
fn ned.buffer.save_batch(): ned.SaveBatch -- Opens a save batch: the saves made until it closes count as one group, so the project checker runs once for them (`local batch <close> = ned.buffer.save_batch()`).
class ned.SaveBatch -- An open save batch (`ned.buffer.save_batch`); collecting it closes it too.
fn ned.SaveBatch:close() -- Ends the batch (`<close>` ends it too).
field ned.Buffer.items: ned.Items -- Its list items (`ned.list.items(buf)`).
"#;
