// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Store lists or tables with string keys. Mixing the two loses keys in JSON, so writes refuse it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use mlua::serde::SerializeOptions;
use mlua::{Function, Lua, LuaSerdeExt, Table, UserData, UserDataMethods};
use ned_base::ErrorKind;
use ned_core::registry::{RegisterError, Registrar};
use ned_store::{DocHandle, DocSchema, JournalHandle, JournalState, Record, Seen, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::field;
use crate::callable::call_without_yield;
use crate::convert::to_json;
use crate::error;

const STATE_KEY: &str = "$state";

/// Two stores can open the same document in one process.
fn session_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}-{serial}", std::process::id(), now.as_nanos())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Write {
    /// A writer's sequence continues across reopenings.
    writer_id: String,
    /// Distinguishes concurrent edits made from the same saved head.
    session: String,
    sequence: u64,
    value: Json,
}

/// A Lua document keeps unresolved values on disk until Lua can merge them, even across shutdown.
/// The store reserves `version` for its schema.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LuaDocument {
    #[serde(rename = "lua_version")]
    version: u32,
    #[serde(flatten)]
    head: Write,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<Write>,
    /// The latest write already folded from each writer. A peer can still hold older copies.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    folded: BTreeMap<String, u64>,
    #[serde(skip)]
    local: bool,
    #[serde(skip)]
    custom_merge: bool,
}

impl LuaDocument {
    fn replace(&mut self, value: Json, version: u32, custom_merge: bool) {
        if self.version != version {
            self.pending.clear();
            self.folded.clear();
        }
        if !self.local {
            self.head.session = session_id();
            if self.version != version || self.head.writer_id.is_empty() {
                self.head.writer_id = "1".to_owned();
                self.head.sequence = 0;
            } else if custom_merge {
                // A peer may still carry the head we just read from disk as a pending write.
                self.remember(self.head.writer_id.clone(), self.head.sequence);
            }
            self.local = true;
        }
        self.head.sequence = self.head.sequence.saturating_add(1);
        self.head.value = value;
        self.version = version;
        self.custom_merge = custom_merge;
    }

    fn remember(&mut self, writer: String, sequence: u64) {
        let last = self.folded.entry(writer).or_default();
        *last = (*last).max(sequence);
    }

    fn combine(&mut self, other: Self) {
        for (writer, sequence) in other.folded {
            self.remember(writer, sequence);
        }
        let mut latest = BTreeMap::new();
        let writes = std::mem::take(&mut self.pending)
            .into_iter()
            .chain(other.pending)
            .chain([other.head]);
        for write in writes {
            if self
                .folded
                .get(&write.writer_id)
                .is_some_and(|&n| n >= write.sequence)
            {
                continue;
            }
            if write.session == self.head.session {
                // A save that raced a local edit may have claimed a different writer.
                self.head.writer_id = write.writer_id;
                self.head.sequence = self.head.sequence.max(write.sequence.saturating_add(1));
                continue;
            }
            if let Some(&index) = latest.get(&write.writer_id) {
                let previous: &mut Write = &mut self.pending[index];
                if previous.sequence < write.sequence {
                    *previous = write;
                }
            } else {
                latest.insert(write.writer_id.clone(), self.pending.len());
                self.pending.push(write);
            }
        }
        // If two sessions continued the same writer, leave the peer pending. The first
        // free writer number bounds the history by the number of unresolved writers.
        let mut slot = 1;
        while latest.contains_key(&self.head.writer_id) {
            self.head.writer_id = slot.to_string();
            slot += 1;
        }
        if let Some(&last) = self.folded.get(&self.head.writer_id) {
            self.head.sequence = self.head.sequence.max(last.saturating_add(1));
        }
    }
}

impl DocSchema for LuaDocument {
    const FORMAT: &'static str = "ned.lua_document";
    const VERSION: u32 = 1;

    /// Store threads can't call Lua. Defer the custom merge until the next read.
    fn merge(mut mine: Self, theirs: Self) -> Self {
        use std::cmp::Ordering;
        match mine.version.cmp(&theirs.version) {
            Ordering::Less => theirs,
            Ordering::Greater => mine,
            Ordering::Equal => {
                if mine.custom_merge {
                    mine.combine(theirs);
                }
                mine
            }
        }
    }

    fn migrate(v: Json, from: u32) -> Result<Self, StoreError> {
        serde_json::from_value(v).map_err(|err| StoreError::Corrupt {
            path: std::path::PathBuf::new(),
            reason: format!("a Lua document of version {from}: {err}"),
        })
    }
}

/// `v` is the package's record version for replay, independent of the journal format.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LuaRecord {
    v: u32,
    r: Json,
}

impl Record for LuaRecord {
    const FORMAT: &'static str = "ned.lua_journal";
    const VERSION: u32 = 1;
}

/// A compaction record replaces all earlier records with their folded state.
#[derive(Clone, Debug, Default)]
pub struct LuaJournal {
    records: Vec<LuaRecord>,
}

impl JournalState for LuaJournal {
    type Record = LuaRecord;
    const FILE: &'static str = "pkg/lua.jsonl";

    fn apply(&mut self, record: LuaRecord) -> bool {
        if snapshot_value(&record.r).is_some() {
            self.records.clear();
        }
        self.records.push(record);
        true
    }

    fn snapshot(&self) -> Vec<LuaRecord> {
        self.records.clone()
    }

    fn live_records(&self) -> usize {
        self.records.len()
    }

    fn drop_superseded(unwritten: &mut Vec<LuaRecord>, read: &[Seen<LuaRecord>]) {
        if !read.is_empty() {
            // The ordinary records still replay on the new base. The fold did not see it.
            unwritten.retain(|record| snapshot_value(&record.r).is_none());
        }
    }
}

/// The state in a compaction snapshot. A mixed record goes through normal replay.
fn snapshot_value(record: &Json) -> Option<&Json> {
    record.as_object().filter(|o| o.len() == 1)?.get(STATE_KEY)
}

fn file_name(lua: &Lua, api: &str, name: &str) -> mlua::Result<String> {
    let valid = !name.is_empty()
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !valid {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            format!("{api}: {name:?} is not a store name (letters, digits, `_`, `-`, `.`)"),
        ));
    }
    let owner = super::update(lua, |cx, shared| {
        let Some((unit, _)) = shared.units.adoption() else {
            return Ok(None);
        };
        // A command suspended across unload must never fall through to the user's files.
        if !cx.editor().units.is_open(unit) {
            return Err(error::cancelled());
        }
        Ok(crate::unit::package_name(cx.editor(), unit))
    })??;
    Ok(format!("pkg/{}/{name}", owner.as_deref().unwrap_or("user")))
}

/// JSON `null` becomes Lua `nil`, which can leave holes in lists.
fn from_json(lua: &Lua, json: &Json) -> mlua::Result<mlua::Value> {
    let options = SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false);
    lua.to_value_with(json, options)
}

struct Document {
    handle: DocHandle<LuaDocument>,
    version: u32,
    migrate: Option<Function>,
    merge: Option<Function>,
}

fn load_blocking(
    lua: &Lua,
    units: &crate::unit::UnitState,
    load: impl FnOnce() -> Result<(), StoreError>,
) -> mlua::Result<()> {
    let started = Instant::now();
    let loaded = load();
    units.account_io(started.elapsed());
    loaded.map_err(|err| error::raise_model(lua, &err))
}

impl Document {
    async fn ensure_loaded(&self, lua: &Lua) -> mlua::Result<()> {
        if self.handle.is_loaded() {
            return Ok(());
        }
        // Package setup and configuration reload run synchronously, even after
        // startup. An adopted unit in a later callback cannot block the core.
        let (cancel, _offer) = {
            let shared = crate::vm::Shared::of(lua)?;
            if shared.units.running().is_some() && !shared.units.evaluating() {
                return load_blocking(lua, &shared.units, || self.handle.load_blocking());
            }
            let task = super::calling_task(lua)?;
            let offer = super::command_interrupt(&task.core, &task.cancel);
            (task.cancel, offer)
        };
        let loaded = crate::module::cancellable(&cancel, self.handle.read()).await?;
        cancel.check().map_err(error::from_kinded)?;
        loaded
            .map(drop)
            .map_err(|err| error::raise(lua, ErrorKind::Io, err))
    }

    fn current(&self, lua: &Lua) -> mlua::Result<Json> {
        let doc = self.handle.get();
        if doc.version > self.version {
            return Ok(doc.head.value.clone());
        }
        let migrate_value = |value: &Json| {
            if doc.version < self.version
                && !value.is_null()
                && let Some(migrate) = &self.migrate
            {
                let migrated = call_without_yield(lua, migrate, (from_json(lua, value)?, doc.version))?;
                return to_json(lua, migrated);
            }
            Ok(value.clone())
        };
        let mut value = migrate_value(&doc.head.value)?;
        if let Some(merge) = &self.merge {
            for other in &doc.pending {
                let theirs = migrate_value(&other.value)?;
                let merged =
                    call_without_yield(lua, merge, (from_json(lua, &value)?, from_json(lua, &theirs)?))?;
                value = to_json(lua, merged)?;
            }
        }
        if (doc.version < self.version && !doc.head.value.is_null())
            || (self.merge.is_some() && !doc.pending.is_empty())
        {
            // A save can publish another conflict while the Lua callback runs.
            self.handle.update(|current| {
                if *current == *doc {
                    for write in std::mem::take(&mut current.pending) {
                        current.remember(write.writer_id, write.sequence);
                    }
                    current.replace(value.clone(), self.version, self.merge.is_some());
                }
            });
        }
        Ok(value)
    }

    fn store(&self, value: Json) {
        self.handle
            .update(|doc| doc.replace(value, self.version, self.merge.is_some()));
    }

    fn writable(&self, lua: &Lua) -> mlua::Result<()> {
        let stored = self.handle.get().version;
        if stored > self.version {
            return Err(error::raise(
                lua,
                ErrorKind::ReadOnly,
                format!(
                    "ned.store: the document was written by version {stored}, newer than {}",
                    self.version
                ),
            ));
        }
        Ok(())
    }
}

impl UserData for Document {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_async_method("get", |lua, this, ()| async move {
            this.ensure_loaded(&lua).await?;
            from_json(&lua, &this.current(&lua)?)
        });
        methods.add_method("set", |lua, this, value: mlua::Value| {
            this.writable(lua)?;
            this.store(to_json(lua, value)?);
            Ok(())
        });
        methods.add_async_method("update", |lua, this, func: Function| async move {
            this.ensure_loaded(&lua).await?;
            this.writable(&lua)?;
            let copy = match this.current(&lua)? {
                Json::Null => mlua::Value::Table(lua.create_table()?),
                value => from_json(&lua, &value)?,
            };
            let returned: mlua::Value = call_without_yield(&lua, &func, &copy)?;
            let next = if returned.is_nil() { copy } else { returned };
            this.store(to_json(&lua, next)?);
            Ok(())
        });
    }
}

fn document(lua: &Lua, (name, opts): (String, Option<Table>)) -> mlua::Result<Document> {
    let file = file_name(lua, "ned.store.document", &name)?;
    let shared = crate::vm::Shared::of(lua)?;
    let handle = shared.core()?.services().store.document::<LuaDocument>(&file);
    let document = Document {
        handle,
        version: field::<u32>(opts.as_ref(), "version")?.unwrap_or(1),
        migrate: field(opts.as_ref(), "migrate")?,
        merge: field(opts.as_ref(), "merge")?,
    };
    if shared.units.startup() && !document.handle.is_loaded() {
        load_blocking(lua, &shared.units, || document.handle.load_blocking())?;
    }
    Ok(document)
}

struct Journal {
    handle: JournalHandle<LuaJournal>,
    version: u32,
    compact_every: Option<usize>,
    replay: Option<Function>,
}

impl Journal {
    async fn ensure_loaded(&self, lua: &Lua) -> mlua::Result<()> {
        if self.handle.is_loaded() {
            return Ok(());
        }
        let cancel = {
            let shared = crate::vm::Shared::of(lua)?;
            if shared.units.startup() {
                return load_blocking(lua, &shared.units, || self.handle.load_blocking());
            }
            // Reload, package setup and hooks cannot suspend. A snapshot read
            // requests replay on the store worker without waiting for its lock.
            let Some(task) = shared.running.task() else {
                return Ok(());
            };
            // Suspending a command here would commit its open edits and let
            // intervening input invalidate positions it has already calculated.
            if task.core.invocation().is_some() {
                return Ok(());
            }
            task.cancel
        };
        let loaded = crate::module::cancellable(&cancel, self.handle.load()).await?;
        cancel.check().map_err(error::from_kinded)?;
        loaded.map_err(|err| error::raise_model(lua, &err))
    }

    fn state(&self, lua: &Lua) -> mlua::Result<Table> {
        let records = self.handle.read(|j| j.records.clone());
        self.fold(lua, lua.create_table()?, &records)
    }

    fn fold(&self, lua: &Lua, mut state: Table, records: &[LuaRecord]) -> mlua::Result<Table> {
        for record in records {
            if let Some(saved) = snapshot_value(&record.r) {
                state = match from_json(lua, saved)? {
                    mlua::Value::Table(t) => t,
                    _ => lua.create_table()?,
                };
                continue;
            }
            if let Some(replay) = &self.replay {
                let next = call_without_yield(lua, replay, (&state, from_json(lua, &record.r)?, record.v))?;
                if let mlua::Value::Table(next) = next {
                    state = next;
                }
            }
        }
        Ok(state)
    }

    fn compact_if_due(&self, lua: &Lua) -> mlua::Result<()> {
        let Some(every) = self.compact_every else {
            return Ok(());
        };
        self.handle.read(|journal| {
            if journal.records.len() <= every {
                return Ok(());
            }
            let state = self.fold(lua, lua.create_table()?, &journal.records)?;
            let mut saved = serde_json::Map::new();
            saved.insert(STATE_KEY.to_owned(), to_json(lua, mlua::Value::Table(state))?);
            let record = LuaRecord {
                v: self.version,
                r: Json::Object(saved),
            };
            // A refresh can publish a new snapshot while Lua is folding this one.
            self.handle
                .append_if(record, |current| std::ptr::eq(current, journal));
            Ok(())
        })
    }
}

impl UserData for Journal {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("append", |lua, this, record: mlua::Value| {
            let r = to_json(lua, record)?;
            if snapshot_value(&r).is_some() {
                return Err(error::raise(
                    lua,
                    ErrorKind::InvalidArgument,
                    format!("ned.store: `{STATE_KEY}` records are the journal's own"),
                ));
            }
            this.handle.append(LuaRecord { v: this.version, r });
            this.compact_if_due(lua)
        });
        methods.add_async_method("records", |lua, this, ()| async move {
            this.ensure_loaded(&lua).await?;
            let records = this.handle.read(|j| j.records.clone());
            let list = lua.create_table_with_capacity(records.len(), 0)?;
            for record in records.iter().filter(|r| snapshot_value(&r.r).is_none()) {
                list.push(from_json(&lua, &record.r)?)?;
            }
            Ok(list)
        });
        methods.add_async_method("state", |lua, this, ()| async move {
            this.ensure_loaded(&lua).await?;
            this.state(&lua)
        });
    }
}

/// Without `replay`, compaction would discard the records and save an empty state.
fn journal(lua: &Lua, (name, opts): (String, Option<Table>)) -> mlua::Result<Journal> {
    let file = file_name(lua, "ned.store.journal", &name)?;
    let compact_every = field::<usize>(opts.as_ref(), "compact_every")?.filter(|n| *n > 0);
    let replay: Option<Function> = field(opts.as_ref(), "replay")?;
    if compact_every.is_some() && replay.is_none() {
        return Err(error::raise(
            lua,
            ErrorKind::InvalidArgument,
            "ned.store.journal: compact_every needs a replay function to fold the records with",
        ));
    }
    let store = super::core(lua)?.services().store.clone();
    Ok(Journal {
        handle: store.journal_named::<LuaJournal>(&file),
        version: field::<u32>(opts.as_ref(), "version")?.unwrap_or(1),
        compact_every,
        replay,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    super::install_with(reg, "store", |vm| {
        let store = vm.namespace("store")?;
        store.set("document", vm.lua().create_function(document)?)?;
        store.set("journal", vm.lua().create_function(journal)?)
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ned_store::{StoreConfig, StoreService};

    use super::*;

    #[test]
    fn a_foreign_append_invalidates_only_the_unwritten_fold() {
        let increment = LuaRecord {
            v: 1,
            r: Json::from(1),
        };
        let folded = LuaRecord {
            v: 1,
            r: serde_json::json!({"$state": {"count": 2}}),
        };
        let mut batch = vec![increment.clone(), folded];
        LuaJournal::drop_superseded(&mut batch, &[Seen::Record(increment)]);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].r, 1);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test thread reads the journal file once the editor is done"
    )]
    fn journal_records_and_their_compacted_state_are_written_with_sorted_keys() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("state");
        let file = dir.join("pkg/user/notes.jsonl");
        h.run("journal", move |core| async move {
            let services = core.services();
            let store = StoreService::open(StoreConfig {
                dir: dir.clone(),
                cpu: services.cpu.clone(),
                clock: services.clock.clone(),
                rt: services.rt.clone(),
            });
            store.load_all().await;
            let lua = Lua::new();
            let replay: Function = lua
                .load("return function(state, r) for k, v in pairs(r) do state[k] = v end end")
                .eval()
                .expect("replay");
            let journal = Journal {
                handle: store.journal_named::<LuaJournal>("pkg/user/notes"),
                version: 1,
                compact_every: Some(2),
                replay: Some(replay),
            };
            journal.handle.load().await.expect("journal replay");
            lua.globals().set("notes", journal).expect("journal");
            lua.load(
                "for n = 1, 3 do
                    local r = { nested = { zeta = n, alpha = n, mid = { y = 1, b = 2 } } }
                    for i = 26, 1, -1 do r[string.char(96 + i)] = i * n end
                    notes:append(r)
                end",
            )
            .exec()
            .expect("appended");
            store.flush(Duration::from_secs(5)).await;
        })
        .expect("a journal");
        let text = std::fs::read_to_string(&file).expect("the journal file");
        let records: Vec<Json> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Json>(line).ok())
            .filter_map(|line| line.get("r").cloned())
            .collect();
        assert!(
            records.iter().any(|r| snapshot_value(r).is_some()),
            "the journal was compacted: {text}"
        );
        assert!(records.len() >= 2, "{text}");
        for record in records {
            let mut sorted = record.clone();
            sorted.sort_all_objects();
            assert_eq!(
                record.to_string(),
                sorted.to_string(),
                "a record's keys are sorted as written"
            );
        }
    }

    #[test]
    fn a_concurrent_newer_schema_survives_a_save_without_another_read() {
        let mut newer = LuaDocument::default();
        newer.replace(Json::from("newer"), 3, false);
        let mut older = LuaDocument::default();
        older.replace(Json::from("older"), 1, false);
        let merged = LuaDocument::merge(newer.clone(), older.clone());
        assert_eq!(merged.head, newer.head);
        assert!(
            merged.pending.is_empty(),
            "never pass an older schema to a same-version merge"
        );
        let saved = serde_json::to_value(LuaDocument::merge(older, newer)).expect("save");
        assert_eq!(saved["lua_version"], 3);
        assert_eq!(saved["value"], "newer");
    }

    #[test]
    fn a_document_requires_its_writers_identity_and_sequence() {
        let mut doc = LuaDocument::default();
        doc.replace(serde_json::json!({"size": 14}), 2, true);
        for key in ["writer_id", "session", "sequence"] {
            let mut saved = serde_json::to_value(&doc).expect("JSON");
            saved.as_object_mut().expect("document").remove(key);
            assert!(serde_json::from_value::<LuaDocument>(saved).is_err(), "{key}");
        }
    }

    fn open_prefs(
        core: &ned_core::AsyncCx,
        dir: &std::path::Path,
        merge: Function,
    ) -> (StoreService, Document) {
        let services = core.services();
        let store = StoreService::open(StoreConfig {
            dir: dir.to_owned(),
            cpu: services.cpu.clone(),
            clock: services.clock.clone(),
            rt: services.rt.clone(),
        });
        let doc = Document {
            handle: store.document("pkg/user/prefs"),
            version: 1,
            migrate: None,
            merge: Some(merge),
        };
        (store, doc)
    }

    #[test]
    fn reopening_and_updating_prefs_keeps_the_saved_writer_history_bounded() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("state");
        h.run("stores", move |core| async move {
            let lua = Lua::new();
            let merge: Function = lua
                .load("return function(a,b) a.count=a.count+b.count return a end")
                .eval()
                .expect("merge");
            let open = || open_prefs(&core, &dir, merge.clone());
            for _ in 0..16 {
                let (store, doc) = open();
                store.load_all().await;
                lua.globals().set("prefs", doc).expect("document");
                lua.load("prefs:update(function(v) v.count=(v.count or 0)+1 end)")
                    .exec()
                    .expect("update");
                store.flush(Duration::from_secs(5)).await;
            }
            let (store, doc) = open();
            store.load_all().await;
            let saved = doc.handle.get();
            assert_eq!(saved.head.value["count"], 16);
            assert!(saved.pending.is_empty());
            assert!(saved.folded.len() <= 1, "{} past writers", saved.folded.len());
        })
        .expect("reopened prefs");
    }

    #[test]
    fn two_stores_reopening_the_same_head_keep_both_edits() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("state");
        h.run("stores", move |core| async move {
            let lua = Lua::new();
            let merge: Function = lua
                .load("return function(a,b) return a .. b end")
                .eval()
                .expect("merge");
            let open = || open_prefs(&core, &dir, merge.clone());
            let flush = Duration::from_secs(5);
            {
                let (store, doc) = open();
                store.load_all().await;
                doc.store(Json::from("base"));
                store.flush(flush).await;
            }
            for n in 1..=6 {
                let (first, a) = open();
                let (second, b) = open();
                first.load_all().await;
                second.load_all().await;
                a.store(Json::from(format!("a{n}")));
                b.store(Json::from(format!("b{n}")));
                first.flush(flush).await;
                second.flush(flush).await;
                assert_eq!(b.current(&lua).expect("both edits"), format!("b{n}a{n}"));
                second.flush(flush).await;
            }
            let (store, doc) = open();
            store.load_all().await;
            let saved = doc.handle.get();
            assert_eq!(saved.head.value, "b6a6");
            assert!(saved.pending.is_empty());
            assert!(saved.folded.len() <= 2, "{} past writers", saved.folded.len());
        })
        .expect("concurrent edits after reopening");
    }

    #[test]
    fn alternating_saves_keep_only_the_latest_value_from_each_other_writer() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("state");
        h.run("stores", move |core| async move {
            let lua = Lua::new();
            let merge: Function = lua
                .load("return function(a,b) for k,v in pairs(b) do a[k]=v end return a end")
                .eval()
                .expect("theirs wins");
            let (first, a) = open_prefs(&core, &dir, merge.clone());
            let (second, b) = open_prefs(&core, &dir, merge);
            first.load_all().await;
            second.load_all().await;
            let (left, right) = (a.handle.clone(), b.handle.clone());
            lua.globals().set("a", a).expect("first");
            lua.globals().set("b", b).expect("second");
            let flush = Duration::from_secs(5);
            for n in 1..=6 {
                lua.load("a:set({left = ...})").call::<()>(n).expect("set a");
                first.flush(flush).await;
                lua.load("b:set({right = ...})").call::<()>(n).expect("set b");
                second.flush(flush).await;
            }
            let pending = (left.get().pending.len(), right.get().pending.len());
            lua.load("local v=b:get() assert(v.left == 6 and v.right == 6)")
                .exec()
                .expect("no stale values overwrite the latest edits");
            assert_eq!(pending, (1, 1));
        })
        .expect("alternating saves");
    }

    #[test]
    fn a_third_store_cannot_send_back_an_already_folded_write() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("state");
        h.run("stores", move |core| async move {
            let lua = Lua::new();
            let merge: Function = lua
                .load("return function(a,b) return a .. b end")
                .eval()
                .expect("merge");
            let open = || open_prefs(&core, &dir, merge.clone());
            let (first, a) = open();
            let (second, b) = open();
            let (third, c) = open();
            let flush = Duration::from_secs(5);
            for (store, doc, value) in [(&first, &a, "a"), (&second, &b, "b"), (&third, &c, "c")] {
                store.load_all().await;
                doc.store(Json::from(value));
            }
            first.flush(flush).await;
            second.flush(flush).await;
            drop((second, b));
            let (second, b) = open();
            second.load_all().await;
            third.flush(flush).await;
            assert_eq!(b.current(&lua).expect("fold a"), "ba");
            second.flush(flush).await;
            let (reopened, prefs) = open();
            reopened.load_all().await;
            assert_eq!(prefs.current(&lua).expect("fold only c"), "bac");
        })
        .expect("three stores");
    }

    #[test]
    fn concurrent_saves_survive_shutdown_before_the_next_lua_read() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.path("state");
        h.run("stores", move |core| async move {
            let lua = Lua::new();
            let merge: Function = lua
                .load("return function(a,b) return a .. '+' .. b end")
                .eval()
                .expect("merge");
            let open = || open_prefs(&core, &dir, merge.clone());
            let flush = Duration::from_secs(5);
            {
                let (first, a) = open();
                let (second, b) = open();
                first.load_all().await;
                second.load_all().await;
                a.store(Json::from("one"));
                b.store(Json::from("two"));
                first.flush(flush).await;
                second.flush(flush).await;
            }
            {
                let (store, doc) = open();
                store.load_all().await;
                lua.globals().set("prefs", doc).expect("document");
                lua.load("prefs:set('three')").exec().expect("replace mine");
                store.flush(flush).await;
            }
            let (store, doc) = open();
            store.load_all().await;
            lua.globals().set("prefs", doc).expect("reopen");
            assert_eq!(
                lua.load("return prefs:get()").eval::<String>().expect("merged"),
                "three+one"
            );
            store.flush(flush).await;
            let (store, doc) = open();
            store.load_all().await;
            assert_eq!(doc.current(&lua).expect("settled"), "three+one");
        })
        .expect("saved and reopened");
    }

    #[test]
    fn tagged_arrays_keep_their_shape_and_refuse_extra_keys() {
        let lua = Lua::new();
        let json = serde_json::json!([[], {"items": ["one"]}]);
        let value = from_json(&lua, &json).expect("read");
        assert_eq!(to_json(&lua, value.clone()).expect("write"), json);
        let mlua::Value::Table(list) = &value else {
            panic!("a list")
        };
        let items = list
            .get::<Table>(2)
            .expect("map")
            .get::<Table>("items")
            .expect("items");
        items.set("version", 2).expect("extra key");
        assert!(to_json(&lua, value).is_err());
    }
}
