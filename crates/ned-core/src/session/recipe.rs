// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The highest-priority recipe claiming a buffer saves it. Ties go to the last defined.
//! Placeholders keep their saved entries. Unclaimed buffers are omitted.
//! Restoring a terminal may offer the saved command as input. Running an agent's resume
//! command requires validation and `session.resume_agents`.

use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ViewId};
use ned_platform::fs::rescue_format::{path_field, unfield_path};
use serde_json::Value as Json;

use crate::buffer::{Buffer, BufferKind, BufferSpec};
use crate::cx::AsyncCx;
use crate::edit::open_tx::{Caps, EditError, Origin};
use crate::editor::Editor;
use crate::files::recover;
use crate::files::visit::find_unshown_owned;
use crate::keymap::places::Wanted;
use crate::option::opt;
use crate::registry::{RegisterError, Registrar};
use crate::session::{SAVE_SCRATCH, restore};
use crate::shell::ShellKind;
use crate::value::{ScriptFn, Value};

pub const FILE: &str = "file";

pub const SCRATCH: &str = "scratch";

/// What a recipe saves of a buffer; `None` leaves the buffer out of the session.
pub type SaveFn = Rc<dyn Fn(&Editor, BufferId) -> Option<Json>>;

pub type RestoreFuture = LocalBoxFuture<'static, Result<BufferId, String>>;

/// A name clash during restore can leave the buffer with a different name.
pub type RestoreFn = Rc<dyn Fn(AsyncCx, Restoring) -> RestoreFuture>;

pub type ClaimFn = Rc<dyn Fn(&Editor, &Buffer) -> bool>;

#[derive(Clone, Debug)]
pub struct Restoring {
    /// Lua recipes and tools with one buffer take the title up front. Other recipes take it on success.
    pub(crate) placeholder: BufferId,
    pub name: Arc<str>,
    /// The title used for reset, including the original session number.
    pub automatic: Option<Arc<str>>,
    pub data: Json,
    pub cancel: CancelToken,
}

pub type PrepareFiles = fn(&Editor, BufferId, Json) -> LocalBoxFuture<'static, Result<Json, String>>;

#[derive(Clone)]
pub enum Saver {
    /// Runs while the editor is borrowed.
    Rust(SaveFn),
    /// A recipe whose saved data refers to files. A capture always sees the last completed write.
    WithFiles { current: SaveFn, prepare: PrepareFiles },
    /// A Lua function `save(buf) -> table`, called after the borrow with the buffer.
    Script(Rc<dyn ScriptFn>),
}

#[derive(Clone)]
pub struct BufferRecipe {
    pub kind: Arc<str>,
    pub priority: i32,
    pub claims: ClaimFn,
    pub save: Saver,
    pub restore: RestoreFn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RecipeId(u64);

/// Removing a definition reactivates the previous recipe of that kind.
#[derive(Clone, Default)]
struct Recipes {
    defs: Vec<Definition>,
    next: u64,
}

#[derive(Clone)]
struct Definition {
    id: RecipeId,
    recipe: BufferRecipe,
    requires_major: bool,
}

impl Recipes {
    // A mode can arrive after its recipe or disappear on a different unit's rollback.
    fn active(&self, ed: &Editor) -> impl Iterator<Item = (RecipeId, &BufferRecipe)> {
        let live = move |d: &Definition| !d.requires_major || Wanted::MajorMode.exists(ed, &d.recipe.kind);
        self.defs.iter().enumerate().filter_map(move |(i, def)| {
            let replaced = self.defs[i + 1..]
                .iter()
                .any(|later| later.recipe.kind == def.recipe.kind && live(later));
            (live(def) && !replaced).then_some((def.id, &def.recipe))
        })
    }
}

pub fn define(reg: &mut Registrar<'_>, recipe: BufferRecipe) -> RecipeId {
    register(reg, recipe, false)
}

pub fn define_for_mode(reg: &mut Registrar<'_>, recipe: BufferRecipe) -> RecipeId {
    register(reg, recipe, true)
}

fn register(reg: &mut Registrar<'_>, recipe: BufferRecipe, requires_major: bool) -> RecipeId {
    let recipes = reg.editor().ext.get_or_default::<Recipes>();
    let id = RecipeId(recipes.next);
    recipes.next += 1;
    recipes.defs.push(Definition {
        id,
        recipe,
        requires_major,
    });
    reg.record(move |cx| remove(cx.editor(), id));
    id
}

pub fn remove(ed: &mut Editor, id: RecipeId) {
    if let Some(recipes) = ed.ext.get_mut::<Recipes>() {
        recipes.defs.retain(|def| def.id != id);
    }
}

pub fn recipe_for(ed: &Editor, b: BufferId) -> Option<BufferRecipe> {
    selected(ed, b).map(|(_, recipe)| recipe.clone())
}

pub(super) fn selected(ed: &Editor, b: BufferId) -> Option<(RecipeId, &BufferRecipe)> {
    let buffer = ed.buffers.get(b)?;
    // A mode's recipe may save the entire buffer as plaintext.
    if buffer.is_decrypted() {
        return None;
    }
    let recipes = ed.ext.get::<Recipes>()?;
    recipes
        .active(ed)
        .filter(|(_, r)| (r.claims)(ed, buffer))
        .max_by_key(|(id, r)| (r.priority, id.0))
}

pub fn by_kind(ed: &Editor, kind: &str) -> Option<BufferRecipe> {
    ed.ext
        .get::<Recipes>()?
        .active(ed)
        .find(|(_, r)| &*r.kind == kind)
        .map(|(_, r)| r.clone())
}

pub fn kinds(ed: &Editor) -> Vec<Arc<str>> {
    let mut kinds: Vec<Arc<str>> = ed
        .ext
        .get::<Recipes>()
        .map(|r| r.active(ed).map(|(_, r)| Arc::clone(&r.kind)).collect())
        .unwrap_or_default();
    kinds.sort();
    kinds.dedup();
    kinds
}

pub fn value_from_json(json: &Json) -> Value {
    match json {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Num(n.as_f64().unwrap_or(0.0)), Value::Int),
        Json::String(s) => Value::Str(Arc::from(s.as_str())),
        Json::Array(items) => Value::List(items.iter().map(value_from_json).collect()),
        Json::Object(fields) => Value::Map(Rc::new(
            fields
                .iter()
                .map(|(k, v)| (Arc::from(k.as_str()), value_from_json(v)))
                .collect(),
        )),
    }
}

pub fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::from(*i),
        Value::Num(n) => serde_json::Number::from_f64(*n).map_or(Json::Null, Json::Number),
        Value::Str(s) => Json::String(s.to_string()),
        Value::List(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Map(fields) => Json::Object(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), value_to_json(v)))
                .collect(),
        ),
        Value::Nil | Value::Handle(_) | Value::Script(_) => Json::Null,
    }
}

pub fn text_field<'a>(data: &'a Json, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Json::as_str)
}

/// The session is the only copy of a thread's unsent work, including on an unvisited tab.
pub fn agent_draft(ed: &mut Editor, b: BufferId) -> Option<Json> {
    if &*ed.buffers.get(b)?.props.kind != crate::buffer::kind::AGENT {
        return None;
    }
    ed.flush(b);
    let data = if let Some(entry) = restore::placeholder_entry(ed, b) {
        entry.data
    } else {
        let recipe = selected(ed, b)?.1;
        if &*recipe.kind != crate::buffer::kind::AGENT {
            return None;
        }
        let Saver::Rust(save) = &recipe.save else {
            return None;
        };
        save(ed, b)?
    };
    let unsent = text_field(&data, "draft").is_some_and(|s| !s.is_empty())
        || ["attached", "recovered"]
            .iter()
            .any(|&field| data[field].as_array().is_some_and(|v| !v.is_empty()));
    (data.get("acp").is_some() && unsent).then_some(data)
}

/// Preserve non-Unicode paths separately because the display string can be lossy.
pub fn record_path(data: &mut Json, field: &str, path: &Path) {
    data[field] = Json::from(ned_platform::path::shown(path));
    if path.to_str().is_none() {
        data[EXACT] = Json::from(path_field(path));
    }
}

const EXACT: &str = "exact";

pub(super) fn recorded_path(data: &Json, field: &str) -> Option<PathBuf> {
    text_field(data, EXACT)
        .map(unfield_path)
        .or_else(|| text_field(data, field).map(ned_platform::path::typed))
}

pub fn recorded_file(data: &Json) -> Option<PathBuf> {
    recorded_path(data, "path")
}

/// The directory a listing's entry records, and whether it represents a project tree.
pub fn recorded_listing(data: &Json) -> Option<(PathBuf, bool)> {
    let dir = recorded_path(data, "dir")?;
    let side = data.get("side").and_then(Json::as_bool).unwrap_or(false);
    ned_platform::fs::ssh::is_absolute(&dir).then_some((dir, side))
}

const MAX_ARGS: usize = 64;

const MAX_ARGV_BYTES: usize = 8 * 1024;

/// A restored command may be typed into a terminal.
pub fn validate_argv(argv: &[String]) -> Result<(), &'static str> {
    let program = argv.first().ok_or("an empty command")?;
    if argv.len() > MAX_ARGS {
        return Err("more than 64 arguments");
    }
    if argv.iter().map(String::len).sum::<usize>() > MAX_ARGV_BYTES {
        return Err("longer than 8 KiB");
    }
    if argv
        .iter()
        .any(|a| a.chars().any(|c| c.is_control() || c == '\''))
    {
        return Err("a control character or an apostrophe");
    }
    let plain = !program.is_empty()
        && !program.starts_with('-')
        && program
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if plain {
        Ok(())
    } else {
        Err("the program is no plain command name")
    }
}

/// Call [`validate_argv`] before formatting the command.
pub fn command_line(kind: ShellKind, argv: &[String]) -> String {
    argv.iter()
        .map(|word| kind.quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

fn save_file(ed: &Editor, b: BufferId) -> Option<Json> {
    let buffer = ed.buffers.get(b)?;
    let path = &buffer.file.as_ref()?.path;
    let mut data = serde_json::json!({});
    record_path(&mut data, "path", path);
    save_path_title(buffer, &mut data);
    Some(data)
}

/// Keeps a user-assigned title verbatim. For managed titles only a base that could be mistaken
/// for a generated suffix needs to be recorded separately.
pub fn save_path_title(buffer: &Buffer, data: &mut Json) {
    use crate::buffer::name::{path_title, without_suffix};

    // A placeholder can be renamed or reset between captures.
    if let Some(fields) = data.as_object_mut() {
        fields.remove("buffer_title");
        fields.remove("base");
    }
    match path_title(buffer) {
        None => data["buffer_title"] = Json::from(buffer.name().as_ref()),
        Some(base) if without_suffix(buffer.name()) != base => data["base"] = Json::from(base),
        Some(_) => {}
    }
}

/// A missing file can still have unsaved text in a recovery copy. Reopen it as a new
/// file only if its parent directory still exists.
fn restore_file(core: AsyncCx, what: Restoring) -> RestoreFuture {
    Box::pin(async move {
        let path = recorded_file(&what.data)
            .filter(|p| ned_platform::fs::ssh::is_absolute(p))
            .ok_or("no file recorded")?;
        let missing = core
            .services()
            .vfs
            .stat(&path)
            .await
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        if missing
            && let Some(dir) = path.parent()
            && let Err(err) = core.services().vfs.stat(dir).await
        {
            return Err(match err.kind() {
                io::ErrorKind::NotFound => format!("directory vanished: {}", ned_platform::path::shown(dir)),
                _ => format!("{}: {err}", ned_platform::path::shown(dir)),
            });
        }
        let (buffer, created) = find_unshown_owned(&core, &path, &what.cancel)
            .await
            .map_err(|err| err.to_string())?;
        // Even an empty file read from disk has a fingerprint. Only a new file starts
        // without one, and the file may have appeared since the initial lookup.
        if missing
            && core
                .read(|r| {
                    let ed = r.editor();
                    // A restart restores its own copies. A newer one may belong to another server.
                    !what.is_restart(ed)
                        && crate::files::sync::state(ed, buffer)
                            .is_some_and(crate::files::sync::FileSync::not_on_disk)
                })
                .map_err(|err| err.to_string())?
        {
            recover::restore_newest(&core, &path).await;
        }
        if created {
            core.update(|cx| restore::take_file_props(cx.editor(), what.placeholder, buffer))
                .map_err(|err| err.to_string())?;
        }
        Ok(buffer)
    })
}

/// A terminal prompt has no guaranteed recipient after restart. Recover its text as plain notes.
fn is_scratch(_ed: &Editor, b: &Buffer) -> bool {
    (b.scratch_notes && b.file.is_none()) || (b.scratch_draft().is_some() && b.unsaved_scratch())
}

fn whole(text: &ned_text::Text) -> String {
    text.slice(0..text.len()).to_cow().into_owned()
}

/// An edit that empties the buffer must clear the recorded text too.
pub(super) fn saves_scratch_text(ed: &Editor, b: BufferId) -> bool {
    ed.buffers.get(b).is_some_and(|buffer| {
        if buffer.scratch_draft().is_some() {
            return true;
        }
        if !is_scratch(ed, buffer) {
            return false;
        }
        // Piped text and initial Lua text can be the only copy even at version zero.
        opt(ed, SAVE_SCRATCH, b, ViewId::default())
            || (crate::server::saving_restart(ed) && !ed.bare() && buffer.user_scratch())
    })
}

pub fn keeps_scratch_text(ed: &Editor, b: BufferId) -> bool {
    saves_scratch_text(ed, b)
        && ed
            .buffers
            .get(b)
            .is_some_and(|buffer| !buffer.recovery_text().is_empty())
        // A plugin can own the buffer and save its state in a different form.
        && selected(ed, b).is_some_and(|(_, r)| &*r.kind == SCRATCH && matches!(r.save, Saver::Rust(_)))
}

fn save_scratch(ed: &Editor, b: BufferId) -> Option<Json> {
    let buffer = ed.buffers.get(b)?;
    let text = saves_scratch_text(ed, b).then(|| whole(&buffer.recovery_text()));
    let mut data = serde_json::json!({});
    record_path(&mut data, "dir", &buffer.dir);
    data["text"] = Json::from(text);
    if crate::server::saving_restart(ed)
        && buffer.user_scratch()
        && !buffer.text().is_empty()
        && !buffer.unsaved_scratch()
    {
        data["user_edit"] = Json::Bool(false);
        data["modified"] = Json::Bool(buffer.modified());
    }
    Some(data)
}

/// Restore into a separate scratch buffer if reusing the live one would overwrite edits.
fn restore_scratch(core: AsyncCx, what: Restoring) -> RestoreFuture {
    Box::pin(async move {
        core.update(move |cx| {
            let dir = recorded_path(&what.data, "dir")
                .filter(|dir| ned_platform::fs::ssh::is_absolute(dir))
                .map(|dir| ned_platform::fs::ssh::as_remote(&dir).into_owned())
                .unwrap_or_default();
            let saved = text_field(&what.data, "text").filter(|text| !text.is_empty());
            let ed = cx.editor();
            let live = ed.buffers.find(SCRATCH, &what.name).filter(|b| {
                // Another entry may have claimed the startup buffer.
                !restore::taken(ed, *b)
                    && ed.buffers.get(*b).is_some_and(|buffer| {
                        is_scratch(ed, buffer)
                            && saved
                                .is_none_or(|text| buffer.text().is_empty() || whole(buffer.text()) == text)
                    })
            });
            let (b, fresh) = match live {
                Some(b) => (b, false),
                None => (
                    ed.create_buffer(BufferSpec::scratch(&what.name).in_dir(dir.clone())),
                    true,
                ),
            };
            restore::take_for(ed, b, &what);
            if let Some(buffer) = ed.buffers.get_mut(b)
                && !dir.as_os_str().is_empty()
            {
                buffer.dir = dir;
            }
            let empty = ed.buffers.get(b).is_some_and(|buffer| buffer.text().is_empty());
            if let Some(text) = saved.filter(|_| empty) {
                // A new buffer starts with the text; a live one gets it as an edit its undo takes back.
                let caps = if fresh {
                    Caps::WRITABLE | Caps::NO_UNDO
                } else {
                    Caps::WRITABLE
                };
                let refused = |err: EditError| err.to_string();
                // Restoring generated output must not turn it into a user's unsaved notes.
                let origin = if what.data["user_edit"] == Json::Bool(false) {
                    Origin::Disk
                } else {
                    Origin::User
                };
                cx.edit_with(b, origin, caps)
                    .map_err(refused)?
                    .insert(0, text)
                    .map_err(refused)?;
                if what.data["modified"] == Json::Bool(false) {
                    let ed = cx.editor();
                    crate::edit::commit::commit(ed, b).map_err(refused)?;
                    if let Some(buffer) = ed.buffers.get_mut(b) {
                        buffer.set_unmodified();
                    }
                }
            }
            Ok(b)
        })
        .map_err(|err| err.to_string())?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    define(
        reg,
        BufferRecipe {
            kind: Arc::from(FILE),
            priority: -10,
            // Save As binds a path without changing the buffer's original kind.
            claims: Rc::new(|_, b| b.file.is_some() && (b.kind == BufferKind::File || b.scratch_notes)),
            save: Saver::Rust(Rc::new(save_file)),
            restore: Rc::new(restore_file),
        },
    );
    define(
        reg,
        BufferRecipe {
            kind: Arc::from(SCRATCH),
            priority: -10,
            claims: Rc::new(is_scratch),
            save: Saver::Rust(Rc::new(save_scratch)),
            restore: Rc::new(restore_scratch),
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_command_lines_follow_herdrs_rules() {
        let words = |s: &[&str]| s.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        assert_eq!(validate_argv(&words(&["claude", "--resume", "abc-123"])), Ok(()));
        let argv = words(&["make", "-k", "a b"]);
        assert_eq!(command_line(ShellKind::Posix, &argv), "make -k 'a b'");
        assert_eq!(command_line(ShellKind::PowerShell, &argv), "make -k 'a b'");
        assert_eq!(command_line(ShellKind::Cmd, &argv), r#"make -k "a b""#);
        assert!(validate_argv(&[]).is_err());
        assert!(validate_argv(&words(&["/bin/sh"])).is_err(), "no paths");
        assert!(validate_argv(&words(&["-x"])).is_err());
        assert!(
            validate_argv(&words(&["echo", "it's"])).is_err(),
            "no apostrophes"
        );
        assert!(
            validate_argv(&words(&["echo", "a\nb"])).is_err(),
            "a newline would run it"
        );
        assert!(validate_argv(&words(&["echo", "bell\u{7}"])).is_err());
        assert!(validate_argv(&vec!["x".to_owned(); 65]).is_err());
        assert!(validate_argv(&words(&["echo", &"x".repeat(9000)])).is_err());
    }
}
