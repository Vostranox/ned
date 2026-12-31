// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua bindings for `ned.lsp` and `ned.index`.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use ned_base::{BatchLimits, CancelToken, Deferred, Prio};
use ned_core::CmdError;
use ned_core::keymap::places::Wanted;
use ned_core::registry::{RegisterError, Registrar};
use ned_lsp::{RawJson, ServerSpec};
use ned_lua::api::buffer::Buffer;
use ned_lua::error::from_kinded;
use ned_lua::mlua::chunk::ChunkMode;
use ned_lua::mlua::{self, Function, Lua, LuaSerdeExt, Table, UserDataRef};
use ned_lua::{LuaModule, module};
use serde_json::Value as Json;

use crate::attach::{self, UserServer};
use crate::log_buffer;

const STUBS: &str = r#"
fn ned.lsp.register(spec: {name: string, modes: string[], cmd: string[], root_markers?: string[], init_options?: table, settings?: table, semantic_tokens?: boolean}) -- Registers a language server for modes or languages, before the built-in ones: `cmd` is the program, then its arguments (flags); `init_options` goes in `initialize`; `settings` answers the server's requests for its settings by section (rust-analyzer asks for `rust-analyzer` and gets `settings["rust-analyzer"]`), and goes whole to the server once it has started. `semantic_tokens` overrides `lsp.semantic_tokens` for this server.
fn ned.lsp.enable(on: boolean) -- Turns language servers on or off (`lsp.enable`).
afn ned.lsp.request(buf: ned.Buffer, method: string, params?: table): any -- Sends a request about `buf` to its language server. Results over 256 KiB of JSON raise an error.
fn ned.lsp.log(name: string): ned.Buffer -- The log buffer of the running server named `name`.
fn ned.lsp.server(buf: ned.Buffer): {name: string, status: string, root: string}? -- The server of `buf`, nil when it has none.
"#;

static ALL_STUBS: LazyLock<String> = LazyLock::new(|| format!("{STUBS}{}", ned_lua::api::diagnostics::STUBS));

const REGISTER_KEYS: [&str; 7] = [
    "name",
    "modes",
    "cmd",
    "root_markers",
    "init_options",
    "settings",
    "semantic_tokens",
];

struct LspModule;

impl LuaModule for LspModule {
    fn name(&self) -> &'static str {
        "lsp"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        table.set("register", lua.create_function(register)?)?;
        table.set("enable", lua.create_function(enable)?)?;
        table.set("request", lua.create_async_function(request)?)?;
        table.set("log", lua.create_function(log)?)?;
        table.set("server", lua.create_function(server)?)?;
        let diagnostics = lua.create_table()?;
        ned_lua::api::diagnostics::build(lua, &diagnostics)?;
        table.set("diagnostics", diagnostics)
    }

    fn stubs(&self) -> &'static str {
        &ALL_STUBS
    }
}

fn bad(message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(message.to_string())
}

fn register(lua: &Lua, spec: Table) -> mlua::Result<()> {
    for pair in spec.pairs::<mlua::Value, mlua::Value>() {
        let (key, _) = pair?;
        let known = key
            .as_string()
            .is_some_and(|k| REGISTER_KEYS.contains(&&*k.to_string_lossy()));
        if !known {
            return Err(bad(format!("lsp.register: unknown key {key:?}")));
        }
    }
    let name: String = spec
        .get::<Option<String>>("name")?
        .ok_or_else(|| bad("lsp.register needs `name`"))?;
    let modes: Vec<String> = spec
        .get::<Option<Vec<String>>>("modes")?
        .filter(|m| !m.is_empty())
        .ok_or_else(|| bad("lsp.register needs `modes`"))?;
    let names: Vec<&str> = modes.iter().map(String::as_str).collect();
    module::mention(lua, Wanted::ModeOrLanguage, &names)?;
    let cmd: Vec<String> = spec.get::<Option<Vec<String>>>("cmd")?.unwrap_or_default();
    let (program, args) = cmd
        .split_first()
        .ok_or_else(|| bad("lsp.register needs a `cmd`"))?;
    let json = |key: &str| -> mlua::Result<Option<Json>> {
        match spec.get::<mlua::Value>(key)? {
            mlua::Value::Nil => Ok(None),
            value => lua.from_value(value).map(Some),
        }
    };
    let mut server = ServerSpec::new(PathBuf::from(program))
        .with_name(&name)
        .with_args(args.iter().map(String::as_str));
    if let Some(options) = json("init_options")? {
        server = server.with_initialization_options(options);
    }
    if let Some(settings) = json("settings")? {
        server = server.with_settings(settings);
    }
    server.semantic_tokens = match spec.get::<mlua::Value>("semantic_tokens")? {
        mlua::Value::Nil => None,
        mlua::Value::Boolean(on) => Some(on),
        _ => return Err(bad("lsp.register needs a boolean for `semantic_tokens`")),
    };
    let markers: Vec<String> = spec
        .get::<Option<Vec<String>>>("root_markers")?
        .unwrap_or_default();
    let user = UserServer {
        name: Arc::from(name),
        modes: modes.iter().map(|m| Arc::from(m.as_str())).collect(),
        spec: Arc::new(server),
        root_markers: markers.iter().map(|m| Arc::from(m.as_str())).collect(),
    };
    module::core(lua)?
        .update(|cx| {
            let (unit, _) = module::owner(lua, cx.editor())?;
            attach::register_user(cx, unit, user);
            Ok(())
        })
        .map_err(from_kinded)?
}

fn enable(lua: &Lua, on: bool) -> mlua::Result<()> {
    let option: Table = lua.globals().get::<Table>("ned")?.get("option")?;
    let set: Function = option.get("set")?;
    set.call(("lsp.enable", on))
}

/// Lua table construction must run on the core even when JSON parsing runs off it.
const MAX_REPLY: usize = 256 * 1024;

/// A byte limit still admits over a hundred thousand short values. Share one
/// batch across nested tables so a reply made of small arrays yields too.
struct Reply<'a> {
    lua: &'a Lua,
    cancel: &'a CancelToken,
    left: usize,
}

impl<'a> Reply<'a> {
    fn new(lua: &'a Lua, cancel: &'a CancelToken) -> Self {
        Self {
            lua,
            cancel,
            left: BatchLimits::ITEMS.max_weight,
        }
    }

    async fn value(&mut self, json: &Json) -> mlua::Result<mlua::Value> {
        if self.left == 0 {
            tokio::task::yield_now().await;
            self.cancel.check().map_err(from_kinded)?;
            self.left = BatchLimits::ITEMS.max_weight;
        }
        self.left -= 1;
        match json {
            Json::Array(items) => {
                let table = self.lua.create_table_with_capacity(items.len(), 0)?;
                table.set_metatable(Some(self.lua.array_metatable()))?;
                Box::pin(self.fill(table, (1..).zip(items))).await
            }
            Json::Object(fields) => {
                let table = self.lua.create_table_with_capacity(0, fields.len())?;
                let entries = fields.iter().map(|(key, item)| (key.as_str(), item));
                Box::pin(self.fill(table, entries)).await
            }
            _ => self.lua.to_value(json),
        }
    }

    async fn fill<'b, K: mlua::IntoLua>(
        &mut self,
        table: Table,
        entries: impl Iterator<Item = (K, &'b Json)>,
    ) -> mlua::Result<mlua::Value> {
        for (key, item) in entries {
            table.raw_set(key, self.value(item).await?)?;
        }
        Ok(mlua::Value::Table(table))
    }
}

fn request(
    lua: Lua,
    (buf, method, params): (UserDataRef<Buffer>, String, Option<mlua::Value>),
) -> impl Future<Output = mlua::Result<mlua::Value>> {
    let b = buf.id();
    let encoded = params
        .map(|p| -> mlua::Result<RawJson> {
            let json: Json = lua.from_value(p)?;
            RawJson::encode(&json).map_err(bad)
        })
        .transpose();
    async move {
        let params = encoded?;
        let core = module::core(&lua)?;
        let cancel = module::task_cancel(&lua)?;
        let prepared = attach::prepare(&core, b, &cancel).await.map_err(from_kinded)?;
        let _activity = attach::waiting(&core, &prepared.server, &method).map_err(from_kinded)?;
        let answer = prepared
            .server
            .request_raw(&method, params, &cancel)
            .await
            .map_err(|err| from_kinded(attach::lsp_error(&err)))?;
        let bytes = answer.len();
        if bytes > MAX_REPLY {
            return Err(bad(format!(
                "{} reply to {method} is too large for Lua ({bytes} bytes, limit 256 KiB)",
                prepared.server.name()
            )));
        }
        let json: Json = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| answer.decode())
            .await
            .map_err(from_kinded)?
            .map_err(bad)?;
        cancel.check().map_err(from_kinded)?;
        // Every JSON value takes at least one byte, so small replies fit in a single batch.
        if bytes <= BatchLimits::ITEMS.max_weight {
            return lua.to_value(&json);
        }
        let json = Deferred::new(json);
        Reply::new(&lua, &cancel).value(&json).await
    }
}

fn log(lua: &Lua, name: String) -> mlua::Result<Buffer> {
    let made = module::core(lua)?
        .update(|cx| {
            let server = attach::servers(cx.editor())
                .into_iter()
                .find(|s| s.name() == name)
                .ok_or_else(|| CmdError::user(format!("No language server named {name}")))?;
            log_buffer::log_buffer(cx, &server)
        })
        .map_err(from_kinded)?;
    made.map(Buffer::new).map_err(from_kinded)
}

fn server(lua: &Lua, buf: UserDataRef<Buffer>) -> mlua::Result<Option<Table>> {
    let b = buf.id();
    let found = module::core(lua)?
        .read(|r| attach::server_for(r.editor(), b))
        .map_err(from_kinded)?;
    let Some(server) = found else {
        return Ok(None);
    };
    let table = lua.create_table_with_capacity(0, 3)?;
    table.set("name", server.name())?;
    table.set("status", format!("{:?}", server.phase()).to_lowercase())?;
    table.set("root", server.root().display().to_string())?;
    Ok(Some(table))
}

const INDEX_STUBS: &str = r#"
afn ned.index.files(spec: {paths?: string[], command?: string, dir?: string}) -- Indexes the files a list gives as `index.files` does: `paths` (relative to the project's root) or the lines the shell `command` prints in the root, for the project of `dir` (the current buffer's directory by default).
afn ned.index.reload() -- Indexes the current buffer's project again from the files it was given, its cache first (`index.reload`).
afn ned.index.forget() -- Drops the index of the current buffer's project and deletes its cache (`index.forget`).
"#;

const INDEX_LUA: &str = r#"
local index = ...
function index.files(spec)
  return ned.command.run("index.files", { spec })
end
function index.reload()
  return ned.command.run("index.reload")
end
function index.forget()
  return ned.command.run("index.forget")
end
"#;

struct IndexModule;

impl LuaModule for IndexModule {
    fn name(&self) -> &'static str {
        "index"
    }

    fn build(&self, lua: &Lua, table: &Table) -> mlua::Result<()> {
        lua.load(INDEX_LUA)
            .set_name("@ned/index")
            .set_mode(ChunkMode::Text)
            .call::<()>(table.clone())
    }

    fn stubs(&self) -> &'static str {
        INDEX_STUBS
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    ned_lua::module::register(reg, LspModule)?;
    ned_lua::module::register(reg, IndexModule)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_replies_yield_and_can_be_cancelled_between_batches() {
        use ned_app::headless::{Harness, HarnessOpts};

        let mut h = Harness::new(HarnessOpts::default()).unwrap();
        h.run("dense reply", |core| async move {
            let vm = ned_lua::Vm::of(&core).unwrap();
            let lua = vm.lua();
            let cancel = CancelToken::detached();
            let batch = BatchLimits::ITEMS.max_weight;
            let json = serde_json::json!({"items": vec![serde_json::json!([1, null, [], {}]); batch]});
            let mut reply = Reply::new(lua, &cancel);
            let mut converting = Box::pin(reply.value(&json));
            assert!(futures_util::poll!(converting.as_mut()).is_pending());
            let value = converting.await.unwrap();
            assert_eq!(lua.from_value::<Json>(value).unwrap(), json);

            let mut retry = Reply::new(lua, &cancel);
            let mut converting = Box::pin(retry.value(&json));
            assert!(futures_util::poll!(converting.as_mut()).is_pending());
            cancel.cancel();
            let err = converting.await.unwrap_err();
            assert_eq!(
                err.downcast_ref::<ned_lua::error::ApiError>().map(|e| e.kind),
                Some(ned_base::ErrorKind::Cancelled)
            );
        })
        .unwrap();
    }
}
