// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Completion sessions match a prompt's input against a source and return the choice.
//! To avoid flicker, the previous run's rows normally stay shown until the new one has an answer.
//! A nested prompt suspends the session it covers and stops any running asynchronous search.
//! A command can arrive before the last edit's change event. Follow the input before acting on a row.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::LocalBoxFuture;
use ned_base::{
    BufferId, CancelToken, ColumnUnit, CommandId, FaceId, FrameId, InvocationId, KeymapId, PickerId,
    PromptId, SubId, UnitId, ViewId,
};
use ned_core::command::invocation::InvokeOrigin;
use ned_core::command::{
    ArgSpec, ArgValue, Args, ChoicePreview, CmdResult, CommandDef, Handler, Initial, Invocation,
    MANY_SEPARATOR, SourceSpec,
};
use ned_core::event::bus::{Scope, Subscription};
use ned_core::event::kinds::EventKind;
use ned_core::files::visit::abbreviate;
use ned_core::keymap::describe::{BindingContext, KeyNames};
use ned_core::keymap::map::{self, Predicate};
use ned_core::list::header::Place;
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::list::line_targets::Searched;
use ned_core::option::{OptScope, OptType, OptValue, store};
use ned_core::prompt::buffer::file_of;
use ned_core::prompt::history::HistoryView;
use ned_core::prompt::launch::Carry;
use ned_core::prompt::{self, Asker, PromptCompleter, echo};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskHandle, TaskScope};
use ned_core::value::{Callback, Value};
use ned_core::view::buffer_dir;
use ned_core::view::frame::ECHO_MAX_PERCENT;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_display::CorePhase;
use ned_match::{MatchPool, MatchSnapshot, PatternConfig, PostRules};
use ned_platform::path::{PromptRoot, Style};
use ned_text::{
    CursorRel, DecorKind, DecorScope, Decoration, EolStyle, Gravity, ProseStyle, Side, StyledText,
};
use slotmap::SlotMap;
use tokio::sync::oneshot;

use crate::input::{self, ParsedInput};
use crate::pickers::{fd::FileSelection, hosts};
use crate::pivot::{CarryMode, PivotInput};
use crate::presenter::list::ListPosition;
use crate::presenter::picker::text_room;
use crate::presenter::render::{self, GroupOrder, GroupTitles, Rows};
use crate::presenter::style::{self, PreviewAt};
use crate::presenter::{self, Layout, Model, Presenter, inline, text_card};
use crate::preview::{self, Preview, PreviewState};
use crate::source::builtin;
use crate::source::feed::{Feed, FeedShared};
use crate::source::fixed::StaticSource;
use crate::source::inproc::{InProcSource, ProduceFn};
use crate::source::{
    Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest, joined, partial,
};
use crate::{history, pivot};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortOrder {
    Store,
    /// Keep each file’s hits together, in first arrival order.
    Groups,
    /// Rank by history and pick frequency, breaking ties in source order.
    #[default]
    History,
    /// By path depth, shallowest first, each depth sorted by name once the source ends.
    Depth,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchPlace {
    Buffer(Arc<str>),
    Dirs(Vec<PathBuf>),
}

impl SearchPlace {
    pub fn as_place(&self) -> Place<'_> {
        match self {
            SearchPlace::Buffer(name) => Place::Buffer(name),
            SearchPlace::Dirs(dirs) => Place::Dirs(dirs),
        }
    }
}

/// Rebuilds the source of a picker whose rows describe the invoking view's key bindings.
pub type KeyedSource = Rc<dyn Fn(&AsyncCx) -> Option<Rc<dyn Source>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyInput {
    Preselect,
    First,
    /// Offer external destinations only after typing or explicitly narrowing.
    RequireQuery,
}

/// The current position of a byte in a picker's original buffer text.
pub type PickerPosition = Rc<dyn Fn(&ned_core::buffer::Buffer, usize) -> Option<usize>>;

#[derive(Clone)]
pub struct SessionSpec {
    pub prompt: Arc<str>,
    pub source: Rc<dyn Source>,
    /// Rebuild a scoped source with the choices made when the prompt opened.
    pub refresh: Option<PickerFn>,
    /// Rebuilds annotations when the invoking view reads different keys.
    pub keyed_source: Option<KeyedSource>,
    pub layout: Option<Layout>,
    pub history: Option<Arc<str>>,
    /// Also record answers in this list of recent targets shared with non-prompt actions.
    pub recent_history: Option<Arc<str>>,
    pub min_query_chars: usize,
    pub initial: Initial,
    /// Relative paths use the origin buffer's directory by default.
    pub dir: Option<PathBuf>,
    /// Search scope for the export header when the directory alone is insufficient.
    pub place: Option<SearchPlace>,
    /// Whether only a candidate may be chosen (`prompt.submit` still submits the input as typed).
    pub require_match: bool,
    /// Expressions in the active field that take precedence over an automatic match.
    /// A manual selection wins until the input changes.
    pub prefer_input: Option<fn(&str) -> bool>,
    /// The first submit of an untouched inline menu without a default only selects its first row.
    pub reveal_on_submit: bool,
    /// Delay preselection and preview until the first edit or motion. The first project symbol
    /// may be in a different buffer.
    pub starts_unselected: bool,
    pub icons: bool,
    pub group_paths: bool,
    /// Prepend these options only in the inline layout. Keep them out of history.
    pub inline_options: Vec<Arc<str>>,
    pub sort: SortOrder,
    /// `None` uses the candidate's target for preview.
    pub preview: Option<Rc<dyn Preview>>,
    /// Maps a buffer location through edits before preview and acceptance.
    pub position: Option<PickerPosition>,
    pub empty_input: EmptyInput,
    pub default: Option<Arc<str>>,
    /// By default, carry search terms and filter, adapt file names to [`Self::paths`],
    /// and copy other input verbatim.
    pub carry: Option<CarryMode>,
    /// Whether a file name can end in a line, column or line range.
    pub file_locations: bool,
    /// How to carry a file into this picker. With `None`, file rows use paths relative to
    /// [`Self::dir`] and other rows use just the name.
    pub paths: Option<PathForm>,
    /// Project pickers read paths under their directory as relative names.
    pub history_view: Option<HistoryView>,
    /// Entries `prompt.history_next` offers past the prompt's own input, in order.
    pub future: Vec<Arc<str>>,
    /// A replacement keymap should inherit [`SESSION_MAP`].
    pub keymap: Option<Arc<str>>,
    /// Records which accept command submitted the answer.
    pub alternate_accept: Option<Rc<Cell<bool>>>,
    /// Only the value after the last separator is matched and replaced.
    pub separator: Option<char>,
    /// Count initial text as typed so `prompt.inline_reveal = typing` shows matches immediately.
    pub typed_initial: bool,
    /// Disable for project-relative names to keep them out of absolute file history.
    pub history_adds: bool,
    /// Show file annotations in the list as well as the preview.
    pub file_details: bool,
}

impl SessionSpec {
    pub fn new(prompt: impl Into<Arc<str>>, source: Rc<dyn Source>) -> SessionSpec {
        SessionSpec {
            prompt: prompt.into(),
            source,
            keyed_source: None,
            refresh: None,
            layout: None,
            history: None,
            recent_history: None,
            min_query_chars: ASYNC_MIN_INPUT,
            initial: Initial::Empty,
            dir: None,
            place: None,
            require_match: false,
            prefer_input: None,
            reveal_on_submit: false,
            starts_unselected: false,
            icons: false,
            group_paths: false,
            inline_options: Vec::new(),
            sort: SortOrder::default(),
            preview: None,
            position: None,
            empty_input: EmptyInput::Preselect,
            default: None,
            carry: None,
            file_locations: false,
            paths: None,
            history_view: None,
            future: Vec::new(),
            keymap: None,
            alternate_accept: None,
            separator: None,
            typed_initial: false,
            history_adds: true,
            file_details: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathForm {
    Abbreviated,
    Absolute,
}

#[derive(Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "a prompt's one result, returned once and taken apart at once: boxing would only add an allocation"
)]
pub enum Choice {
    Candidate(Candidate),
    Input(Arc<str>),
}

#[derive(Clone, Debug)]
pub struct PickerContext {
    pub default: Option<Arc<str>>,
    pub buffer: BufferId,
    pub view: ViewId,
    pub dir: PathBuf,
    /// The active region's text, the seed of the input.
    pub seed: Option<Arc<str>>,
}

pub type PickerFn = Rc<dyn Fn(&mut Cx<'_>, &PickerContext) -> Result<SessionSpec, CmdError>>;

#[derive(Clone)]
pub struct PickerDef {
    pub name: Arc<str>,
    pub build: PickerFn,
}

/// `prompt.export` saves this recipe for `list.refresh`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRecipe {
    pub picker: Arc<str>,
    pub input: Arc<str>,
    pub dir: PathBuf,
    /// Empty for a single search directory.
    pub dirs: Vec<PathBuf>,
    /// Taken by the exporter. Refresh creates new snapshots with the new source.
    pub searched: Option<Searched>,
}

impl SessionRecipe {
    pub fn place(&self) -> Place<'_> {
        if self.dirs.is_empty() {
            Place::Dir(&self.dir)
        } else {
            Place::Dirs(&self.dirs)
        }
    }
}

#[derive(Clone)]
pub struct SessionInfo {
    pub id: PickerId,
    pub prompt: PromptId,
    pub picker: Option<Arc<str>>,
    /// Only the filter when a query is frozen.
    pub input: Arc<str>,
    /// The query `prompt.refine` froze into the chip at the input's left, if any.
    pub frozen: Option<Arc<str>>,
    /// The filter `prompt.refine` keeps while the query is edited again, if any.
    pub kept_filter: Option<Arc<str>>,
    pub current: Option<Candidate>,
    pub dir: PathBuf,
    pub category: Category,
    pub narrow: Option<char>,
    pub shown_as: &'static str,
}

pub const SESSION_MAP: &str = prompt::CANDIDATES_MAP;

pub const ASYNC_DEBOUNCE: Duration = Duration::from_millis(100);

pub const ASYNC_MIN_INPUT: usize = 3;

/// Delay the running indicator past the debounce so quick searches don't make it flicker.
pub const SLOW_SEARCH: Duration = Duration::from_millis(100);

/// Give matcher threads and the watch hub time to release their allocations before trimming.
pub const TRIM_DELAY: Duration = Duration::from_secs(1);

/// `prompt.trim_min_rows`' default: rows of 450–710 B (an fd or a grep row) free 22–35 MB.
const TRIM_MIN_ROWS: usize = 50_000;

ned_core::declare_options! {
    /// Set the layout of prompts and pickers. The default, `auto`, keeps text and path prompts
    /// inline and floats pickers.
    /// Your `prompt.command_layouts` entries win, and the Live and agent switchers and send
    /// targets keep floating unless you name them there.
    ///
    /// `inline` shows matches beside the input, `list` below it and `float` in a card near the top
    /// of the frame. Use `\<picker>\[prompt.layout_toggle]` to switch between the card and
    /// the list. Single-key questions and incremental search stay in the echo area.
    pub PROMPT_LAYOUT: Arc<str> = "prompt.layout", default Arc::from(AUTO_LAYOUT), scopes GLOBAL | FRAME,
        flags PERSIST, type layout_type(), example Arc::from("float");
    /// Size multiplier for floating prompts and their previews. A float follows the font's cell size and
    /// display scale, and grows with wide frames. Set a multiplier from 0.25 to 4.0, for example 1.3. A command's scale in
    /// `prompt.command_layouts` overrides this value. The float always fits within the frame.
    pub PROMPT_FLOAT_SCALE: f64 = "prompt.float_scale", default 1.0, scopes GLOBAL, flags PERSIST,
        type scale_type(), example 1.3;
    /// Your command entries override `prompt.layout`, which overrides the built-in floats except for
    /// the Live and agent switchers and send targets. Shell commands default to `echo`.
    ///
    /// Map command names to `inline`, `list`, `float` or `echo`. For example, `{ ["command.execute"] = "inline" }`
    /// puts the command picker beside the input. `echo` follows `prompt.layout` but uses `list` under `float`.
    /// Nested prompts inherit their parent's layout. A command run by name uses its own entry.
    ///
    /// To change a card's size or preview, use `{ ["dir.zoxide"] = { layout = "float", scale = 1.3,
    /// preview = true } }`. Omit `scale` or `preview` to keep the usual setting.
    pub PROMPT_COMMAND_LAYOUTS: BTreeMap<Arc<str>, CommandLayout> = "prompt.command_layouts",
        default default_command_layouts().map(|(name, layout)| (Arc::from(name), CommandLayout::named(layout))).collect(),
        scopes GLOBAL, flags PERSIST,
        example BTreeMap::from([
            (Arc::from("command.execute"), CommandLayout::named("list")),
            (Arc::from("compile.here"), CommandLayout::named("float")),
            (Arc::from("compile.project"), CommandLayout::named("float")),
            (Arc::from("compile.recompile"), CommandLayout::named("float")),
        ]),
        apply check_command_layouts;
    /// Override `picker.preview` for individual commands in floating pickers. Map a command name from
    /// `\[command.execute]` to `right`, `below` or `off`. For example, `{ ["buffer.switch"] = "below" }`
    /// shows the selected buffer under the list. Send-target pickers default to a preview on the right.
    /// Use `\<picker>\[picker.preview_toggle]` to show or hide the open picker's preview.
    ///
    /// Help pickers show the selected name's page only when their command has a preview in this table.
    /// For example, `{ ["help.describe_option"] = "right" }` shows the option's help beside the list.
    /// `project.run_task` previews the task's table in `project.toml`. `isearch.expand` previews the
    /// selected match's line.
    pub PICKER_COMMAND_PREVIEWS: BTreeMap<Arc<str>, PreviewAt> = "picker.command_previews",
        default SEND_PICKERS.into_iter().map(|n| (Arc::from(n), PreviewAt::Right)).collect(),
        scopes GLOBAL, flags PERSIST,
        example BTreeMap::from([
            (Arc::from("help.describe_option"), PreviewAt::Right),
            (Arc::from("buffer.switch"), PreviewAt::Right),
        ]),
        apply check_command_names;
    /// What a completing prompt selects when its candidates change: `first` the first candidate, but the
    /// input in a file prompt whose input is a directory typed there or the start of a prompt that reads a
    /// directory or a directory buffer's target; `directory` the input in a file prompt whose input is a
    /// directory, else the first; `prompt` the input whenever it may be submitted. `\<picker>\[completion.previous]` reaches the input
    /// from the first candidate, and `\<picker>\[prompt.submit]` submits the input as typed. A picker that starts with nothing
    /// selected (`symbol.pick_project`, whose first item may be in another buffer) applies it after the
    /// first edit or move. A switcher with empty input selects its first eligible destination.
    pub PROMPT_PRESELECT: Arc<str> = "prompt.preselect", default Arc::from("first"), scopes GLOBAL,
        flags PERSIST, type preselect_type();
    /// Remove the old path when you restart it at the end of a file prompt with `//` or `/~/`.
    /// For example, `~/a/b//` becomes `/` and `/a/b/~/` becomes `~/`. Undo restores the full input.
    pub PROMPT_FILE_TIDY: bool = "prompt.file_tidy", default true, scopes GLOBAL, flags PERSIST;
    /// Limit the candidates shown in a prompt. The minimum is one. In `list` layout,
    /// `prompt.list_max_height` also limits the rows. In `float` layout, a list beside a preview
    /// fills the card's height.
    pub PROMPT_MAX_ROWS: usize = "prompt.max_rows", default 25, scopes GLOBAL, flags PERSIST | CLAMP_MIN,
        type ned_core::option::OptType::Int { min: 1, max: i64::MAX };
    /// The most of the frame the `list` layout takes with the prompt's line, in percent of its rows (25 by
    /// default): its list shows that share less the prompt's
    /// line, at most `prompt.max_rows` rows (the smaller wins) and at least three, and the echo area grows
    /// to that share while the list is in it. Every prompt in the `list` layout follows it, isearch's
    /// list of lines too; an open prompt's list from its next growth. The `float` layout's card keeps
    /// its own size.
    pub PROMPT_LIST_MAX_HEIGHT: usize = "prompt.list_max_height", default 25, scopes GLOBAL,
        flags PERSIST, type ned_core::option::OptType::Int { min: 10, max: 90 }, example 50;
    /// The most lines the `inline` layout takes with the input's last row: the candidates wrap onto them and
    /// the echo area grows by them, the rest cut with `…`. One by default: the input and the candidates that
    /// fit after it. The label's tag and the count take a row more when the input leaves them too few cells.
    /// The echo area still takes at most a quarter of the frame, which bounds them too.
    pub PROMPT_INLINE_MAX_LINES: usize = "prompt.inline_max_lines", default inline::MAX_LINES, scopes GLOBAL,
        flags PERSIST, type ned_core::option::OptType::Int { min: 1, max: 20 }, example 3;
    /// When the `list` layout and the picker title the candidates' groups: `never` (the default), `auto`
    /// only while the rows in view span two groups or more, `always` whenever the candidates are grouped.
    /// Grep's rows, which leave their file to its title, keep their titles. A title starts where its rows
    /// do, or after the square picker's rule, while its theme draws one
    /// (`completion-group-separator`).
    pub PROMPT_GROUP_TITLES: Arc<str> = "prompt.group_titles", default Arc::from("never"), scopes GLOBAL,
        flags PERSIST, type group_titles_type(), example Arc::from("auto");
    /// When the `inline` layout shows the candidates: `always`, or `typing`, from the first change of the
    /// input or the first selection key on (as fd's and rg's prompts show nothing before the input); until
    /// then `\<prompt>\[prompt.submit]` answers with the input as typed. The first change shows the rows of the input as typed,
    /// never the whole list before them. Input typed in a prompt counts as typed in the one it pivots to
    /// (such as `file.find` to `file.recent`) and in `\<prompt>\[complete.at_point]`'s list of matches.
    /// Prefilled input such as the directory in `file.find` still waits. Switchers with empty input show
    /// the previous eligible item immediately. Fixed menus with at most `prompt.max_rows` choices
    /// open with their rows visible. The completion popup uses `completion.popup_reveal`.
    pub PROMPT_INLINE_REVEAL: Arc<str> = "prompt.inline_reveal", default Arc::from("always"), scopes GLOBAL,
        flags PERSIST, type inline_reveal_type(), example Arc::from("typing");
    /// Where the `list` layout's list goes: `below` the prompt line, in rows the echo area grows by;
    /// `above` it, the prompt line staying on the frame's last row and the echo area growing
    /// by the list's rows over it; `over`, above the prompt line over the
    /// windows' last rows and their mode line, the echo area one line and the windows unchanged.
    pub PROMPT_LIST_POSITION: Arc<str> = "prompt.list_position", default Arc::from("below"),
        scopes GLOBAL, flags PERSIST, type list_position_type();
    /// The order of the `list` layout's rows: `top_down`, the first (best) candidate on the list's top
    /// row, or `bottom_up`, on its bottom row and the others above it, nearest a prompt line under the
    /// list; the motions then move as the rows show, `\<picker>\[completion.previous]` to the next candidate.
    pub PROMPT_LIST_ORDER: Arc<str> = "prompt.list_order", default Arc::from("top_down"), scopes GLOBAL,
        flags PERSIST, type list_order_type();
    /// Whether ned hands the memory a closed prompt freed back to the system when the prompt held
    /// `prompt.trim_min_rows` rows or more (glibc's `malloc_trim`, a second after the close, on a background
    /// thread; also when a kept fd listing that large goes, `files.listing_keep_ms`). glibc otherwise keeps
    /// it for later allocations, and ned's memory stays near the prompt's peak: 395 MB instead of 51 MB after
    /// a grep of 567 000 lines. A trim takes 30–40 ms, during which other threads wait to allocate. Only
    /// glibc builds trim. `false` keeps the memory for the next search.
    pub PROMPT_TRIM_MEMORY: bool = "prompt.trim_memory", default true, scopes GLOBAL, flags PERSIST;
    /// The fewest rows a closed prompt held for `prompt.trim_memory` to hand their memory back (`0`: after
    /// every prompt).
    pub PROMPT_TRIM_MIN_ROWS: usize = "prompt.trim_min_rows", default TRIM_MIN_ROWS, scopes GLOBAL,
        flags PERSIST, example 200000;
}

pub(crate) fn trim_freed(cx: &mut Cx<'_>, rows: usize) {
    let ed = cx.editor();
    let wanted = option::<bool>(ed, PROMPT_TRIM_MEMORY.name).unwrap_or(true)
        && rows >= option::<usize>(ed, PROMPT_TRIM_MIN_ROWS.name).unwrap_or(TRIM_MIN_ROWS);
    if !wanted || rows == 0 || !ned_platform::mem::SUPPORTED {
        return;
    }
    let at = cx.services().clock.now() + TRIM_DELAY;
    cx.spawn(TaskScope::Detached, "prompt.trim_memory", move |core| {
        Box::pin(async move {
            core.sleep_until(at).await;
            ned_platform::mem::trim_after_drops();
        })
    });
}

fn list_position_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([
        Arc::from("below"),
        Arc::from("above"),
        Arc::from("over"),
    ]))
}

fn list_order_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([Arc::from("top_down"), Arc::from("bottom_up")]))
}

fn group_titles_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([
        Arc::from("auto"),
        Arc::from("always"),
        Arc::from("never"),
    ]))
}

fn inline_reveal_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([Arc::from("always"), Arc::from("typing")]))
}

fn layout_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([
        Arc::from(AUTO_LAYOUT),
        Arc::from("inline"),
        Arc::from("list"),
        Arc::from(FLOAT_LAYOUT),
    ]))
}

const AUTO_LAYOUT: &str = "auto";
const FLOAT_LAYOUT: &str = "float";

#[derive(Clone, Debug)]
pub struct CommandLayout {
    layout: Arc<str>,
    scale: Option<f64>,
    preview: Option<bool>,
}

impl CommandLayout {
    fn named(name: &str) -> Self {
        Self {
            layout: Arc::from(name),
            scale: None,
            preview: None,
        }
    }
}

fn scale_type() -> OptType {
    OptType::Number { min: 0.25, max: 4.0 }
}

impl OptValue for CommandLayout {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Str(name) => Some(Self::named(name)),
            Value::Map(fields) => Some(Self {
                layout: Arc::from(fields.get("layout")?.as_str()?),
                scale: fields.get("scale").and_then(f64::from_value),
                preview: fields.get("preview").and_then(bool::from_value),
            }),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        if self.scale.is_none() && self.preview.is_none() {
            return self.layout.to_value();
        }
        let mut fields = BTreeMap::from([(Arc::from("layout"), self.layout.to_value())]);
        if let Some(scale) = self.scale {
            fields.insert(Arc::from("scale"), scale.to_value());
        }
        if let Some(preview) = self.preview {
            fields.insert(Arc::from("preview"), preview.to_value());
        }
        Value::Map(Rc::new(fields))
    }

    fn opt_type() -> OptType {
        OptType::Either(
            Box::new(command_layout_type()),
            Box::new(OptType::Record(Arc::from([
                (Arc::from("layout"), command_layout_type()),
                (Arc::from("scale"), OptType::Optional(Box::new(scale_type()))),
                (Arc::from("preview"), OptType::Optional(Box::new(OptType::Bool))),
            ]))),
        )
    }
}

fn check_command_layouts(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Map(table)) = args.first()
        && let Some((name, _)) = table
            .iter()
            .find(|(_, entry)| CommandLayout::from_value(entry).is_none())
    {
        return Err(CmdError::user(format!("{name}: missing layout")));
    }
    check_command_names(cx, args)
}

fn command_layout_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([
        Arc::from("inline"),
        Arc::from("list"),
        Arc::from(FLOAT_LAYOUT),
        Arc::from(ECHO_LAYOUT),
    ]))
}

const ECHO_LAYOUT: &str = "echo";

const ECHO_COMMANDS: [&str; 14] = [
    "act.async_shell_command",
    "act.shell_command",
    "compile.here",
    "compile.project",
    "compile.recompile",
    "dir.async_shell_command",
    "dir.shell_command",
    "git.bisect_run",
    "git.run_shell",
    "git.submodule_foreach",
    "index.files",
    "shell.async_here",
    "shell.async_project",
    "terminal.edit_input",
];

const SEND_PICKERS: [&str; 4] = [
    "agents.send",
    "agents.send_target",
    "terminal.send",
    "terminal.send_target",
];

const PICKER_COMMANDS: &[&str] = &[
    "command.execute",
    "command.history_pick",
    "help.describe_command",
    "help.describe_face",
    "help.describe_function",
    "help.describe_keymap",
    "help.describe_minor_mode",
    "help.describe_option",
    "help.describe_package",
    "help.search",
    "help.where_is",
    "man.open",
    "buffer.switch",
    "buffer.switch_other_window",
    "dir.jump_dwim",
    "dir.zoxide",
    "file.find_here",
    "file.find_project",
    "file.locate",
    "file.recent",
    "project.find_file",
    "project.run_task",
    "project.switch",
    "grep.here",
    "grep.project",
    "isearch.expand",
    "lsp.diagnostics_pick",
    "mark.pick",
    "mark.pick_global",
    "outline.pick",
    "pin.list",
    "symbol.definition",
    "symbol.pick_project",
    "symbol.references",
    "symbol.search",
    "compare.with_revision",
    "git.branches_pick",
    "git.stash_pick",
    "git.status_pick",
    "git.switch_repo",
    "agents.resume",
    "agents.select",
    "space.switch",
    "tab.switch",
    "terminal.switch",
    "checkpoint.list",
    "edit.yank_pop",
    "font.select",
    "lookup.env",
    "lookup.executable",
    "mode.set_major",
    "session.restore_snapshot",
    "settings.change",
    "theme.select",
];

fn default_command_layouts() -> impl Iterator<Item = (&'static str, &'static str)> {
    fixed_command_layouts().chain(PICKER_COMMANDS.iter().map(|&name| (name, FLOAT_LAYOUT)))
}

/// Command defaults that still apply when the user sets `prompt.layout`.
fn fixed_command_layouts() -> impl Iterator<Item = (&'static str, &'static str)> {
    ECHO_COMMANDS.into_iter().map(|name| (name, ECHO_LAYOUT)).chain(
        ["agents.switch", "live.switch"]
            .into_iter()
            .chain(SEND_PICKERS)
            .map(|name| (name, FLOAT_LAYOUT)),
    )
}

/// `settings.toml` runs before `init.lua`, which can define commands. Defer name checks until startup ends.
fn check_command_names(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(Value::Map(table)) = args.first() else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    if ed.phase() == CorePhase::Starting {
        check_names_at_startup(ed);
        return Ok(Value::Nil);
    }
    match table.keys().find(|name| ed.reg.commands.id(name).is_none()) {
        Some(name) => Err(CmdError::user(unknown_command(name))),
        None => Ok(Value::Nil),
    }
}

fn unknown_command(name: &str) -> String {
    format!("no command named `{name}` (\\[command.execute] lists them)")
}

fn check_names_at_startup(ed: &mut Editor) {
    if std::mem::replace(&mut sessions(ed).names_checked, true) {
        return;
    }
    let owner = ed.units.open("prompt.command_layouts");
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::StartupDone,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        callback: Callback::Rust(Rc::new(warn_unknown_commands)),
        owner,
    });
}

fn warn_unknown_commands(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let layouts =
        option::<BTreeMap<Arc<str>, CommandLayout>>(ed, PROMPT_COMMAND_LAYOUTS.name).unwrap_or_default();
    let previews =
        option::<BTreeMap<Arc<str>, PreviewAt>>(ed, PICKER_COMMAND_PREVIEWS.name).unwrap_or_default();
    let tables = [
        (
            PROMPT_COMMAND_LAYOUTS.name,
            layouts.into_keys().collect::<Vec<_>>(),
        ),
        (PICKER_COMMAND_PREVIEWS.name, previews.into_keys().collect()),
    ];
    let unknown: Vec<String> = tables
        .iter()
        .flat_map(|(option, names)| {
            names
                .iter()
                .filter(|name| ed.reg.commands.id(name).is_none())
                .map(move |name| format!("{option}: {}", unknown_command(name)))
        })
        .collect();
    for why in unknown {
        ed.message(format!("[ned][warning] {why}"));
    }
    Ok(Value::Nil)
}

fn preselect_type() -> ned_core::option::OptType {
    ned_core::option::OptType::Enum(Arc::from([
        Arc::from("first"),
        Arc::from("directory"),
        Arc::from("prompt"),
    ]))
}

#[derive(Default)]
struct Pickers(HashMap<Arc<str>, Vec<(UnitId, PickerDef)>>);

/// A second picker of the same name replaces the first while its unit lives.
pub fn define_picker(reg: &mut Registrar<'_>, def: PickerDef) -> Result<(), RegisterError> {
    if def.name.is_empty() {
        return Err(RegisterError::Invalid(Arc::from("a picker needs a name")));
    }
    let unit = reg.unit();
    let name = Arc::clone(&def.name);
    let ed = reg.editor();
    ed.ext
        .get_or_default::<Pickers>()
        .0
        .entry(Arc::clone(&name))
        .or_default()
        .push((unit, def));
    ed.units.record(
        unit,
        Box::new(move |cx| {
            if let Some(defs) = cx
                .editor()
                .ext
                .get_mut::<Pickers>()
                .and_then(|p| p.0.get_mut(&name))
            {
                defs.retain(|(owner, _)| *owner != unit);
            }
        }),
    );
    Ok(())
}

pub fn picker_defined(ed: &Editor, name: &str) -> bool {
    picker_def(ed, name).is_some()
}

pub(crate) fn picker_def(ed: &Editor, name: &str) -> Option<PickerDef> {
    ed.ext
        .get::<Pickers>()?
        .0
        .get(name)?
        .iter()
        .rev()
        .find(|(unit, _)| ed.units.is_open(*unit))
        .map(|(_, def)| def.clone())
}

/// The asker's input gate opens while waiting. Multi-value prompts return the whole input.
pub async fn pick(core: &AsyncCx, asker: Asker, spec: SessionSpec) -> Result<Choice, CmdError> {
    pick_as(core, asker, spec, None, Answer::Text).await
}

/// Read comma-separated paths from a plain source. Keep intact completions separate from
/// the typed portions so an offered name cannot absorb a neighbouring choice.
pub async fn pick_paths(
    core: &AsyncCx,
    asker: Asker,
    mut spec: SessionSpec,
) -> Result<(Arc<str>, Vec<std::ops::Range<usize>>), CmdError> {
    spec.separator = Some(MANY_SEPARATOR);
    let paths = CompletedPaths::default();
    let input = match pick_as(core, asker, spec, None, Answer::Files(paths.clone())).await? {
        Choice::Input(input) => input,
        Choice::Candidate(row) => row.text,
    };
    let completed = paths.ranges(&input);
    Ok((input, completed))
}

/// Picks a row from a fixed list and returns its original index, including when labels repeat.
pub async fn pick_row(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    rows: Vec<Candidate>,
) -> Result<usize, CmdError> {
    pick_row_with_default(core, asker, prompt, rows, None).await
}

/// An explicit default can answer an untouched prompt before a row is selected.
pub async fn pick_row_with_default(
    core: &AsyncCx,
    asker: Asker,
    prompt: &str,
    mut rows: Vec<Candidate>,
    default: Option<Arc<str>>,
) -> Result<usize, CmdError> {
    for (index, row) in rows.iter_mut().enumerate() {
        row.target = Some(Target::Custom(Arc::new(index)));
    }
    let source = StaticSource::choices(prompt, Category::Text, rows);
    let spec = SessionSpec {
        sort: SortOrder::Store,
        require_match: true,
        reveal_on_submit: default.is_none(),
        default,
        ..SessionSpec::new(prompt, Rc::new(source))
    };
    match pick(core, asker, spec).await? {
        Choice::Candidate(Candidate {
            target: Some(Target::Custom(index)),
            ..
        }) => index.downcast_ref::<usize>().copied().ok_or(CmdError::Quit),
        _ => Err(CmdError::Quit),
    }
}

pub async fn pick_named(core: &AsyncCx, asker: Asker, name: &str) -> Result<Choice, CmdError> {
    pick_named_with(core, asker, name, |_| ()).await
}

pub async fn pick_named_with(
    core: &AsyncCx,
    asker: Asker,
    name: &str,
    adjust: impl FnOnce(&mut SessionSpec),
) -> Result<Choice, CmdError> {
    let mut spec = core.update(|cx| build_named(cx, asker.origin, name))??;
    adjust(&mut spec);
    pick_as(core, asker, spec, Some(Arc::from(name)), Answer::Text).await
}

async fn pick_as(
    core: &AsyncCx,
    asker: Asker,
    spec: SessionSpec,
    picker: Option<Arc<str>>,
    answer: Answer,
) -> Result<Choice, CmdError> {
    let label = Arc::clone(&spec.prompt);
    let several = spec.separator.is_some();
    let key = core.update(|cx| sessions(cx.editor()).stash(Pending { spec, picker, answer }))?;
    let arg = ArgSpec::Choose {
        prompt: label,
        source: SourceSpec::Named(Arc::clone(&key)),
    };
    let answer = prompt::ask(core, asker, &arg, None).await;
    let choice = core.update(|cx| sessions(cx.editor()).take_answer(&key))?;
    let answer = answer?;
    // A candidate completes only the last value. The prompt returns all of them.
    if let Some(choice) = choice.filter(|_| !several) {
        return Ok(choice);
    }
    match answer {
        ArgValue::Text(text) => Ok(Choice::Input(text)),
        ArgValue::Path(path) => Ok(Choice::Input(Arc::from(ned_platform::path::shown(&path)))),
        _ => Err(CmdError::user("The picker's prompt gave no text")),
    }
}

pub(crate) fn build_named(cx: &mut Cx<'_>, origin: ViewId, name: &str) -> Result<SessionSpec, CmdError> {
    let context = picker_context(cx.editor(), origin);
    build_in(cx, name, &context)
}

fn build_in(cx: &mut Cx<'_>, name: &str, context: &PickerContext) -> Result<SessionSpec, CmdError> {
    let def =
        picker_def(cx.editor(), name).ok_or_else(|| CmdError::user(format!("No picker named {name}")))?;
    (def.build)(cx, context)
}

fn picker_context(ed: &mut Editor, origin: ViewId) -> PickerContext {
    let buffer = ed.views.get(origin).map(|v| v.buffer).unwrap_or_default();
    ed.flush(buffer);
    PickerContext {
        default: None,
        buffer,
        view: origin,
        dir: buffer_dir(ed, origin),
        seed: region_seed(ed, origin),
    }
}

fn region_seed(ed: &Editor, origin: ViewId) -> Option<Arc<str>> {
    ned_core::prompt::region_text(ed, origin).map(Arc::from)
}

pub struct Rerun {
    pub failure: Arc<std::sync::OnceLock<String>>,
    pub searched: Option<Searched>,
}

pub fn rerun(
    cx: &mut Cx<'_>,
    recipe: &SessionRecipe,
    sink: CandidateSink,
    cancel: CancelToken,
) -> Result<Rerun, CmdError> {
    let source = picker_source(cx, &recipe.picker, &recipe.dir, &recipe.dirs)?;
    let failure = run_source(cx, &source, &recipe.input, &recipe.dir, None, sink, cancel)?;
    Ok(Rerun {
        failure,
        searched: source.searched_buffers(),
    })
}

/// An export must search the original directories again, even when they share a parent.
pub fn picker_source(
    cx: &mut Cx<'_>,
    picker: &str,
    dir: &Path,
    dirs: &[PathBuf],
) -> Result<Rc<dyn Source>, CmdError> {
    let origin = cx
        .editor()
        .focused_frame()
        .and_then(|f| cx.editor().focused_view(f))
        .unwrap_or_default();
    let mut context = picker_context(cx.editor(), origin);
    context.dir = dir.to_path_buf();
    picker_source_in(cx, picker, &context, dirs)
}

pub(crate) fn picker_source_in(
    cx: &mut Cx<'_>,
    picker: &str,
    context: &PickerContext,
    dirs: &[PathBuf],
) -> Result<Rc<dyn Source>, CmdError> {
    let origin = context.view;
    if !dirs.is_empty() {
        crate::pickers::search_several(cx.editor(), origin, picker, dirs.to_vec());
    }
    let spec = build_in(cx, picker, context);
    crate::pickers::forget_several(cx.editor(), origin, picker);
    Ok(spec?.source)
}

pub fn run_source(
    cx: &mut Cx<'_>,
    source: &Rc<dyn Source>,
    input: &str,
    dir: &Path,
    narrow: Option<char>,
    sink: CandidateSink,
    cancel: CancelToken,
) -> Result<Arc<std::sync::OnceLock<String>>, CmdError> {
    let parsed = source_input(source.as_ref(), input);
    let failure = Arc::new(std::sync::OnceLock::new());
    let req = SourceRequest {
        all_files: true,
        failure: Some(failure.clone()),
        pending_files: None,
        picker: None,
        input: Arc::clone(&parsed.async_part),
        options: parsed.options.iter().cloned().collect(),
        dir: dir.to_path_buf(),
        paths: vec![dir.to_path_buf()].into(),
        ignore: ignore_mode(&parsed.options),
        cancel,
    };
    let sink = crate::source::relay::filtered(cx, sink, &parsed.filter);
    sessions(cx.editor()).starting = narrow;
    let started = source.start(cx, req, sink);
    sessions(cx.editor()).starting = None;
    started.map(|()| failure)
}

/// The source query and local filter, preserving a literal source's query exactly.
fn source_input(source: &dyn Source, input: &str) -> ParsedInput {
    if source.literal_query() {
        let (query, filter) = input::refined(input);
        ParsedInput {
            async_part: Arc::from(query),
            filter: Arc::from(filter.unwrap_or_default()),
            options: Vec::new(),
        }
    } else {
        input::parse(input, source.is_async())
    }
}

/// Preserve the input and follow a manually selected candidate across the rebuild.
pub fn rebuild(cx: &mut Cx<'_>, name: &str) {
    let open: Vec<PickerId> = cx
        .editor()
        .ext
        .get::<Sessions>()
        .map(|sessions| {
            sessions
                .map
                .iter()
                .filter(|(_, s)| {
                    s.as_ref().is_some_and(|s| {
                        s.picker.as_deref() == Some(name)
                            || (name == crate::pickers::buffers::NAMES
                                && s.picker.is_none()
                                && s.answer == Answer::Buffer)
                    })
                })
                .map(|(id, _)| id)
                .collect()
        })
        .unwrap_or_default();
    for id in open {
        if let Some(Err(err)) = with_session(cx, id, |cx, s| s.refresh_rows(cx)) {
            cx.editor().report_error("completion", &err);
        }
    }
}

pub fn session(ed: &Editor, prompt: PromptId) -> Option<SessionInfo> {
    Some(session_for_prompt(ed, prompt)?.info(ed))
}

pub(crate) fn picker_at_prompt(ed: &Editor, prompt: PromptId) -> Option<&str> {
    let session = session_for_prompt(ed, prompt)?;
    Some(
        session
            .picker
            .as_deref()
            .or(session.command_view.map(|_| crate::pickers::mx::NAME))
            .unwrap_or_else(|| session.spec.source.name()),
    )
}

/// Attach the history a source discovered while opening, before it delivers its first rows.
pub fn set_history(cx: &mut Cx<'_>, id: PickerId, name: Arc<str>, recent: Option<Arc<str>>) {
    with_session(cx, id, |cx, s| {
        if prompt::buffer::set_history(cx.editor(), s.prompt, &name, recent.clone()) {
            s.spec.history = Some(Arc::clone(&name));
            s.spec.recent_history = recent;
            s.own_history = Some(name);
        }
    });
}

pub fn redraw(cx: &mut Cx<'_>, prompt: PromptId) {
    if let Some(id) = of_prompt(cx.editor(), prompt) {
        with_session(cx, id, |cx, s| s.render(cx));
    }
}

/// Wait for the selected row, or the whole filtered list when `all` is set.
/// Actions that write to a target must never fall back to the previous query.
/// Cancels if the picker or its input changes. A full search also reports its errors.
pub async fn matching_candidates(
    core: &AsyncCx,
    id: PickerId,
    cancel: &CancelToken,
    all: bool,
) -> Result<Vec<Candidate>, CmdError> {
    use futures_util::future::Either;
    use ned_core::command::cancellable;

    let (revision, wait) = core
        .update(|cx| {
            with_session(cx, id, |cx, s| {
                s.follow_input(cx);
                let wait = if all {
                    Either::Left(s.when_settled(cx))
                } else {
                    Either::Right(s.when_answered(WaitFor::Selection))
                };
                (s.action_revision(), wait)
            })
        })?
        .ok_or(CmdError::Cancelled)?;
    let rows = match wait {
        Either::Left(answer) => {
            let answer = cancellable(cancel, answer)
                .await?
                .map_err(|_| CmdError::Cancelled)??;
            if answer.cut {
                return Err(CmdError::Cancelled);
            }
            Some(answer.rows.candidates(core, cancel).await?)
        }
        Either::Right(wait) => {
            if let Some(wait) = wait {
                cancellable(cancel, wait.answer)
                    .await?
                    .map_err(|_| CmdError::Cancelled)?;
            }
            None
        }
    };
    cancel.check()?;
    core.update(|cx| {
        with_session(cx, id, |cx, s| {
            if !s.ready_for_action(cx, revision, all) {
                return None;
            }
            Some(rows.unwrap_or_else(|| s.current().cloned().into_iter().collect()))
        })
        .flatten()
    })?
    .ok_or(CmdError::Cancelled)
}

pub fn set_narrow(cx: &mut Cx<'_>, prompt: PromptId, key: Option<char>) -> Result<(), CmdError> {
    let id = of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    with_session(cx, id, |cx, s| s.narrow_to(cx, key)).ok_or_else(no_session)?
}

/// Follow the input immediately, before its change event arrives.
pub fn follow(cx: &mut Cx<'_>, prompt: PromptId) -> Result<(), CmdError> {
    let id = of_prompt(cx.editor(), prompt).ok_or_else(no_session)?;
    with_session(cx, id, |cx, s| s.follow_input(cx)).ok_or_else(no_session)
}

/// The matcher may have answered before the core applies the result.
pub fn is_answered(ed: &Editor, prompt: PromptId) -> bool {
    session_for_prompt(ed, prompt).is_some_and(Session::matcher_answered)
}

pub(crate) fn start_source(
    cx: &mut Cx<'_>,
    source: &Rc<dyn Source>,
    narrow: Option<char>,
    req: SourceRequest,
    sink: CandidateSink,
) {
    sessions(cx.editor()).starting = narrow;
    let token = req.cancel.clone();
    let started = source.start(cx, req, sink);
    sessions(cx.editor()).starting = None;
    if let Err(err) = started {
        report(&cx.services().core, &token, SearchReport::Failed(err.to_string()));
        cx.editor().report_error(source.name(), &err);
    }
}

pub(crate) fn no_session() -> CmdError {
    CmdError::user("No completion session here")
}

#[derive(Default)]
pub struct CompletionSessions;

impl PromptCompleter for CompletionSessions {
    fn command_places(&self, ed: &Editor, here: &mut ned_core::command::CommandContext) {
        let _ = crate::pickers::mx::command_places(ed, here, &ned_core::command::CommandQuery::Here);
    }

    fn redraw_label(&self, cx: &mut Cx<'_>, prompt: PromptId) {
        if let Some(id) = of_prompt(cx.editor(), prompt) {
            with_session(cx, id, |cx, s| s.render(cx));
        } else if let Some(buffer) = cx.editor().prompts.get(prompt).map(|p| p.buffer) {
            text_card::follow(cx, buffer);
        }
    }

    fn label_changed(&self, cx: &mut Cx<'_>, prompt: PromptId, label: &str) {
        if let Some(id) = of_prompt(cx.editor(), prompt) {
            with_session(cx, id, |cx, s| {
                s.spec.prompt = Arc::from(label);
                s.buffer_label = s.spec.prompt.clone();
                s.render(cx);
            });
        }
    }

    fn rename_target(&self, ed: &Editor, prompt: PromptId) -> Option<Result<ned_base::BufferId, CmdError>> {
        let info = session(ed, prompt)?;
        if info.category != Category::Buffer && info.picker.as_deref() != Some("buffers") {
            return None;
        }
        Some(match info.current.and_then(|c| c.target) {
            Some(ned_core::list::Target::Buffer(b)) => Ok(b),
            _ => Err(CmdError::user("Choose a buffer first")),
        })
    }

    fn attach(&self, cx: &mut Cx<'_>, prompt: PromptId, spec: &ArgSpec) -> Result<(), CmdError> {
        let mut opening = Opening::of(cx, prompt, spec)?;
        // Keep the prompt's own bindings from `ask_with_map`.
        if opening.spec.keymap.is_none() {
            opening.spec.keymap = prompt::buffer::asked_map(cx.editor(), prompt);
        }
        open(cx, prompt, opening).map(drop)
    }

    fn detach(&self, cx: &mut Cx<'_>, prompt: PromptId) {
        close(cx, prompt);
        text_card::close(cx, prompt);
    }

    fn suspend(&self, cx: &mut Cx<'_>, prompt: PromptId) {
        if let Some(id) = of_prompt(cx.editor(), prompt) {
            with_session(cx, id, |cx, s| s.suspend(cx));
        }
        text_card::suspend(cx, prompt);
    }

    fn resume(&self, cx: &mut Cx<'_>, prompt: PromptId) {
        if let Some(id) = of_prompt(cx.editor(), prompt) {
            with_session(cx, id, |cx, s| s.resume(cx));
        }
        text_card::resume(cx, prompt);
    }

    fn card(&self, cx: &mut Cx<'_>, parent: Option<PromptId>) -> bool {
        prompt_layout(cx, parent) == Layout::Float
    }

    fn annotates(&self, ed: &Editor, prompt: PromptId) -> bool {
        session_for_prompt(ed, prompt)
            .is_some_and(|s| s.suspended.is_none() && s.shows_rows() && s.shows_annotations())
    }

    fn host(&self, cx: &mut Cx<'_>, prompt: PromptId, card: bool) {
        text_card::host(cx, prompt, card);
    }

    fn whole_input(&self, ed: &Editor, prompt: PromptId) -> Option<String> {
        let s = session_for_prompt(ed, prompt)?;
        let typed = prompt::buffer::input(ed, prompt)?;
        s.refine.is_some().then(|| s.whole_input(&typed))
    }

    fn set_whole_input(&self, cx: &mut Cx<'_>, prompt: PromptId, input: &str) -> bool {
        set_whole_input(cx, prompt, input).is_some()
    }
}

/// A history entry without a filter starts a new query even if the current query is frozen.
pub(crate) fn set_whole_input(cx: &mut Cx<'_>, prompt: PromptId, input: &str) -> Option<()> {
    let id = of_prompt(cx.editor(), prompt)?;
    with_session(cx, id, |cx, s| {
        s.refine = None;
        s.set_own_input(cx, input);
    })
}

#[derive(Default)]
struct SeveralFiles(HashMap<ViewId, CompletedPaths>);

/// A comma in a completed directory belongs to its name while the completion is intact.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletedPath {
    start: usize,
    text: String,
    path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompletedPaths(Rc<RefCell<Vec<CompletedPath>>>);

impl CompletedPaths {
    fn remember(&self, start: usize, text: &str, candidate: &Candidate, mode: Mode) {
        let mut paths = self.0.borrow_mut();
        paths.retain(|p| p.start < start && text.starts_with(&p.text));
        let path = match (mode, &candidate.target) {
            (Mode::Plain, _) => None,
            (_, Some(Target::Dir(path))) if text[start..].contains(MANY_SEPARATOR) => Some(path.clone()),
            _ => return,
        };
        paths.push(CompletedPath {
            start,
            text: text.to_owned(),
            path,
        });
    }

    fn ranges(&self, input: &str) -> Vec<std::ops::Range<usize>> {
        self.0
            .borrow()
            .iter()
            .filter_map(|p| {
                let tail = input.strip_prefix(&p.text)?.trim_start();
                (tail.is_empty() || tail.starts_with(MANY_SEPARATOR)).then_some(p.start..p.text.len())
            })
            .collect()
    }

    fn separators<'a>(&'a self, input: &'a str) -> impl DoubleEndedIterator<Item = usize> + 'a {
        let paths = self.0.borrow();
        input.match_indices(MANY_SEPARATOR).filter_map(move |(at, _)| {
            let inside = paths
                .iter()
                .any(|p| p.start <= at && at < p.text.len() && input.starts_with(&p.text));
            (!inside).then_some(at)
        })
    }

    pub(crate) fn parts<'a>(&'a self, input: &'a str) -> impl Iterator<Item = (&'a str, Option<PathBuf>)> {
        let mut start = 0;
        self.separators(input)
            .chain(std::iter::once(input.len()))
            .map(move |end| {
                let part = input[start..end].trim();
                let paths = self.0.borrow();
                let selected = paths
                    .iter()
                    .find(|p| p.text == input[..end].trim_end())
                    .and_then(|p| p.path.clone());
                start = end + MANY_SEPARATOR.len_utf8();
                (part, selected)
            })
    }
}

/// Call [`forget_several_files`] if the prompt never opens.
pub(crate) fn several_files_next(ed: &mut Editor, view: ViewId) -> CompletedPaths {
    let paths = CompletedPaths::default();
    ed.ext
        .get_or_default::<SeveralFiles>()
        .0
        .insert(view, paths.clone());
    paths
}

pub(crate) fn forget_several_files(ed: &mut Editor, view: ViewId) {
    take_several_files(ed, view);
}

fn take_several_files(ed: &mut Editor, view: ViewId) -> Option<CompletedPaths> {
    ed.ext.get_mut::<SeveralFiles>()?.0.remove(&view)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    File,
    Files(CompletedPaths),
    Buffer,
    Command,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The whole input filters one run of the source.
    Plain,
    /// The input is the query that runs the source, until a refine freezes it ([`Refine`]).
    Async,
    /// A file name: the directory before the last `/` is listed, the rest filters.
    File {
        dir_only: bool,
        /// The initial directory can itself answer the prompt.
        seed_answers: bool,
    },
}

pub(crate) struct Opening {
    pub(crate) spec: SessionSpec,
    pub(crate) picker: Option<Arc<str>>,
    pub(crate) answer: Answer,
    pub(crate) mode: Mode,
    /// The key of the `pick` waiting for the choice.
    pub(crate) key: Option<Arc<str>>,
    /// Whether the session records its spec's history itself and gives it to the prompt on opening.
    pub(crate) own_history: bool,
    /// Let `prompt.submit` validate unmatched input even when the session requires a match.
    pub(crate) checks_input: bool,
}

impl Opening {
    fn of(cx: &mut Cx<'_>, prompt: PromptId, spec: &ArgSpec) -> Result<Opening, CmdError> {
        let (origin, buffer) = cx
            .editor()
            .prompts
            .get(prompt)
            .map(|p| (p.origin, p.buffer))
            .ok_or_else(|| CmdError::user("The prompt is gone"))?;
        let plain = |spec: SessionSpec, answer: Answer| Opening {
            spec,
            picker: None,
            answer,
            mode: Mode::Plain,
            key: None,
            own_history: false,
            checks_input: true,
        };
        let mut opening = match spec {
            ArgSpec::Choose {
                prompt: label,
                source: SourceSpec::Many { each, initial },
            } => {
                let one = ArgSpec::Choose {
                    prompt: Arc::clone(label),
                    source: (**each).clone(),
                };
                let mut opening = Opening::of(cx, prompt, &one)?;
                // An asynchronous source needs the whole query, even after a separator.
                if opening.mode != Mode::Plain {
                    return Err(CmdError::user(
                        "A prompt of several values needs a source that lists its candidates once",
                    ));
                }
                opening.spec.separator = Some(MANY_SEPARATOR);
                // The combined answer needn't match any one candidate.
                opening.spec.require_match = false;
                if let Some(initial) = initial {
                    opening.spec.initial = Initial::Text(Arc::clone(initial));
                }
                return Ok(Opening {
                    checks_input: false,
                    ..opening
                });
            }
            ArgSpec::Choose {
                prompt: label,
                source: SourceSpec::Named(name),
            } => {
                if let Some(pending) = sessions(cx.editor()).pending.remove(name) {
                    Opening {
                        spec: pending.spec,
                        picker: pending.picker,
                        answer: pending.answer,
                        mode: Mode::Plain,
                        key: Some(Arc::clone(name)),
                        own_history: true,
                        checks_input: false,
                    }
                } else {
                    let mut context = picker_context(cx.editor(), origin);
                    context.default = prompt::buffer::default(cx.editor(), prompt);
                    let mut spec = build_in(cx, name, &context)?;
                    spec.prompt = Arc::clone(label);
                    Opening {
                        picker: Some(Arc::clone(name)),
                        own_history: true,
                        checks_input: false,
                        ..plain(spec, Answer::Text)
                    }
                }
            }
            ArgSpec::Choose {
                prompt: label,
                source: SourceSpec::Buffers { rows, other },
            } => {
                let (rows, other, label) = (rows.clone(), other.clone(), label.clone());
                let build: PickerFn = Rc::new(move |cx, _| {
                    let ed = cx.editor();
                    let candidates = rows
                        .iter()
                        .filter_map(|(id, annotation)| {
                            let b = ed.buffers.get(*id)?;
                            Some(
                                Candidate::new(b.name().clone())
                                    .with_target(Target::Buffer(*id))
                                    .with_annotation(annotation.clone()),
                            )
                        })
                        .chain(other.iter().cloned().map(Candidate::new))
                        .collect();
                    Ok(choices(&label, candidates))
                });
                let ctx = picker_context(cx.editor(), origin);
                let mut spec = build(cx, &ctx)?;
                spec.refresh = Some(build);
                plain(spec, Answer::Buffer)
            }
            ArgSpec::Choose {
                prompt: label,
                source: SourceSpec::Static(items),
            } => {
                let candidates = items.iter().map(|i| Candidate::new(Arc::clone(i))).collect();
                plain(choices(label, candidates), Answer::Text)
            }
            ArgSpec::Choose {
                prompt: label,
                source:
                    source @ (SourceSpec::Annotated(items)
                    | SourceSpec::Ordered(items)
                    | SourceSpec::Live { choices: items, .. }),
            } => {
                let candidates = items
                    .iter()
                    .map(|choice| {
                        let candidate = Candidate::new(Arc::clone(&choice.name))
                            .with_fields(Arc::clone(&choice.annotation));
                        match choice.preview.as_ref().map(choice_target) {
                            Some(target) => candidate.with_target(target),
                            None => candidate,
                        }
                    })
                    .collect();
                let mut spec = choices(label, candidates);
                spec.preview = match items.iter().find_map(|choice| choice.preview.as_ref()) {
                    Some(ChoicePreview::Help(_)) => Some(Rc::new(preview::HelpPreview::new(origin))),
                    Some(ChoicePreview::Lines { .. }) => Some(Rc::new(preview::LinesPreview)),
                    None => match source {
                        SourceSpec::Live { preview, .. } => Some(Rc::new(preview::LiveChoice {
                            prompt,
                            preview: *preview,
                        })),
                        _ => None,
                    },
                };
                // fontconfig can resolve aliases and spellings missing from its list.
                if matches!(source, SourceSpec::Ordered(_)) {
                    spec.sort = SortOrder::Store;
                    spec.require_match = false;
                }
                plain(spec, Answer::Text)
            }
            ArgSpec::Choose {
                prompt: label,
                source: SourceSpec::Script(script),
            } => {
                let source = builtin::ScriptSource::new(script.clone());
                Opening {
                    checks_input: false,
                    ..plain(SessionSpec::new(Arc::clone(label), Rc::new(source)), Answer::Text)
                }
            }
            ArgSpec::File { prompt: label, .. } | ArgSpec::VisitFile { prompt: label, .. } => {
                let dir_only = matches!(spec, ArgSpec::File { dir_only: true, .. });
                let locations = matches!(spec, ArgSpec::VisitFile { .. });
                let files = hosts::FilesOrHosts::new(cx, builtin::FileSource::new(dir_only));
                let source: Rc<dyn Source> = match prompt::buffer::joined(cx.editor(), prompt) {
                    Some(name) => {
                        let joined = build_named(cx, origin, &name)?.source;
                        Rc::new(joined::Joined::new(files, joined))
                    }
                    None => Rc::new(files),
                };
                let spec = SessionSpec {
                    history: Some(Arc::from(prompt::history::FILES)),
                    dir: cx.editor().buffers.get(buffer).map(|b| b.dir.clone()),
                    file_locations: locations,
                    // The source sorts the listing by frecency off the core.
                    sort: SortOrder::Store,
                    ..SessionSpec::new(Arc::clone(label), source)
                };
                let seed_answers = dir_only || prompt::buffer::seed_answers(cx.editor(), prompt);
                let several = take_several_files(cx.editor(), origin);
                if several.is_some() {
                    prompt::buffer::read_file_list(cx.editor(), prompt);
                }
                Opening {
                    mode: Mode::File {
                        dir_only,
                        seed_answers,
                    },
                    ..plain(spec, several.map_or(Answer::File, Answer::Files))
                }
            }
            ArgSpec::Buffer {
                prompt: label,
                must_exist,
            } => {
                let ed = cx.editor();
                let source = builtin::BufferSource::of(ed, origin);
                let spec = SessionSpec {
                    history: Some(Arc::from(prompt::history::BUFFERS)),
                    require_match: *must_exist,
                    default: prompt::buffer::default(ed, prompt)
                        .or_else(|| builtin::other_buffer(ed, origin)),
                    ..SessionSpec::new(Arc::clone(label), Rc::new(source))
                };
                plain(spec, Answer::Buffer)
            }
            ArgSpec::Command { prompt: label, query } => {
                let spec = crate::pickers::mx::reader(cx, prompt, origin, query, label)?;
                plain(spec, Answer::Command)
            }
            other => return Err(CmdError::user(format!("No completion for {other:?}"))),
        };
        if opening.spec.default.is_none()
            && let Some(default) = prompt::buffer::default(cx.editor(), prompt)
        {
            // A shared source can also be used for a different action, such as killing
            // the current space. Keep that asker's explicit default.
            opening.spec.empty_input = EmptyInput::Preselect;
            opening.spec.default = Some(default);
        }
        let mode = match opening.mode {
            Mode::File { .. } => opening.mode,
            _ if opening.spec.source.is_async() => Mode::Async,
            _ => Mode::Plain,
        };
        Ok(Opening { mode, ..opening })
    }
}

fn choice_target(preview: &ChoicePreview) -> Target {
    match preview {
        ChoicePreview::Help(help) => Target::Help(help.clone()),
        ChoicePreview::Lines { file, lines } => {
            let line = |line| LocPos::LineCol {
                line,
                col: 0,
                unit: ColumnUnit::Byte,
            };
            Target::Location {
                file: FileRef::Path(file.clone()),
                at: line(lines.0),
                end: Some(line(lines.1)),
            }
        }
    }
}

fn choices(label: &Arc<str>, candidates: Vec<Candidate>) -> SessionSpec {
    let source = StaticSource::choices("choices", Category::Text, candidates);
    SessionSpec {
        require_match: true,
        ..SessionSpec::new(Arc::clone(label), Rc::new(source))
    }
}

#[derive(Default)]
pub(crate) struct Sessions {
    map: SlotMap<PickerId, Option<Session>>,
    by_prompt: HashMap<PromptId, PickerId>,
    by_buffer: HashMap<BufferId, PickerId>,
    /// The prompt whose close key the file listing activity shows.
    listing_keys: Option<BindingContext>,
    pending: HashMap<Arc<str>, Pending>,
    answers: HashMap<Arc<str>, Choice>,
    next_key: u64,
    /// The narrowing of the session whose source is starting (a multi source's parts read it).
    starting: Option<char>,
    pool: Option<Arc<MatchPool>>,
    unit: Option<UnitId>,
    names_checked: bool,
}

struct Pending {
    spec: SessionSpec,
    picker: Option<Arc<str>>,
    answer: Answer,
}

impl Sessions {
    fn stash(&mut self, pending: Pending) -> Arc<str> {
        self.next_key += 1;
        // The control character distinguishes these keys from ordinary picker names.
        let key: Arc<str> = Arc::from(format!("\u{1}pick:{}", self.next_key));
        self.pending.insert(Arc::clone(&key), pending);
        key
    }

    fn take_answer(&mut self, key: &Arc<str>) -> Option<Choice> {
        self.pending.remove(key);
        self.answers.remove(key)
    }

    pub(crate) fn record_answer(&mut self, key: Arc<str>, choice: Choice) {
        self.answers.insert(key, choice);
    }
}

pub(crate) fn sessions(ed: &mut Editor) -> &mut Sessions {
    ed.ext.get_or_default::<Sessions>()
}

pub fn starting_narrow(ed: &Editor) -> Option<char> {
    ed.ext.get::<Sessions>().and_then(|s| s.starting)
}

pub(crate) fn of_prompt(ed: &Editor, prompt: PromptId) -> Option<PickerId> {
    ed.ext.get::<Sessions>()?.by_prompt.get(&prompt).copied()
}

pub(crate) fn session_for_prompt(ed: &Editor, prompt: PromptId) -> Option<&Session> {
    by_id(ed, of_prompt(ed, prompt)?)
}

pub(crate) fn by_id(ed: &Editor, id: PickerId) -> Option<&Session> {
    ed.ext.get::<Sessions>()?.map.get(id)?.as_ref()
}

/// Treat input from a prompt without a session as typed so the child shows matches immediately.
pub(crate) fn typed_input(ed: &Editor, prompt: PromptId, current: &str) -> bool {
    session_for_prompt(ed, prompt).is_none_or(|s| s.typed_in(current))
}

/// A motion outside the prompt targets its window's popup. Only windowless commands fall back
/// to the frame's innermost prompt.
pub(crate) fn prompt_of(ed: &Editor, inv: &Invocation) -> Option<PromptId> {
    if ed.views.get(inv.view).is_some() {
        return prompt::buffer::of_view(ed, inv.view);
    }
    prompt::buffer::innermost(ed, inv.frame)
}

pub(crate) fn of_invocation(ed: &Editor, inv: &Invocation) -> Option<PickerId> {
    of_prompt(ed, prompt_of(ed, inv)?)
}

pub(crate) fn listing_in(ed: &Editor, view: ViewId) -> Option<PickerId> {
    let sessions = ed.ext.get::<Sessions>()?;
    let presenter = |id: PickerId| sessions.map.get(id)?.as_ref()?.presenter.as_ref();
    if let Some(prompt) = prompt::buffer::of_view(ed, view) {
        let id = *sessions.by_prompt.get(&prompt)?;
        return presenter(id)?.lists().then_some(id);
    }
    sessions
        .map
        .keys()
        .find(|&id| presenter(id).is_some_and(|p| p.lists_in(view)))
}

pub(crate) fn session_layout(ed: &Editor, id: PickerId) -> Option<Layout> {
    ed.ext
        .get::<Sessions>()
        .and_then(|s| s.map.get(id))
        .and_then(Option::as_ref)
        .and_then(|s| s.presenter.as_ref())
        .map(Presenter::layout)
}

pub fn selected_candidate(ed: &Editor, id: PickerId) -> Option<&Candidate> {
    by_id(ed, id)?.current()
}

/// Re-entry sees a busy session as `None`. If it closes during `f`, disposal waits for `f` to return.
pub(crate) fn with_session<R>(
    cx: &mut Cx<'_>,
    id: PickerId,
    f: impl FnOnce(&mut Cx<'_>, &mut Session) -> R,
) -> Option<R> {
    let mut session = sessions(cx.editor()).map.get_mut(id)?.take()?;
    let result = f(cx, &mut session);
    match sessions(cx.editor()).map.get_mut(id) {
        Some(slot) => *slot = Some(session),
        None => session.dispose(cx, None),
    }
    Some(result)
}

fn pool(cx: &mut Cx<'_>) -> Result<Arc<MatchPool>, CmdError> {
    if let Some(pool) = &sessions(cx.editor()).pool {
        return Ok(Arc::clone(pool));
    }
    let budget = cx.services().cpu.budget();
    let pool = Arc::new(
        MatchPool::new(budget).map_err(|err| CmdError::user(format!("The matcher cannot start: {err}")))?,
    );
    sessions(cx.editor()).pool = Some(Arc::clone(&pool));
    Ok(pool)
}

/// Changing any field restarts the source.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RunKey {
    async_part: Arc<str>,
    options: Vec<Arc<str>>,
    /// Exact file in the switcher and the byte where its location suffix starts.
    location_buffer: Option<(BufferId, usize)>,
    /// Put the run's working directory first.
    paths: Vec<PathBuf>,
    narrow: Option<char>,
}

impl RunKey {
    fn dir(&self) -> PathBuf {
        self.paths.first().cloned().unwrap_or_default()
    }
}

/// Moving the selection locks it across row changes. Rotating the groups or losing the candidate
/// releases the lock.
enum Lock {
    Input,
    Candidate {
        /// A refresh preserves the highlight only while the query stays the same.
        until_edit: bool,
        text: Arc<str>,
        item: Option<(Rc<FeedShared>, u32)>,
        buffer: Option<BufferId>,
        row: usize,
    },
}

/// Navigation can use the rows already shown. Inserting a candidate needs a stable selection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitFor {
    Rows,
    Selection,
}

/// During a refresh the user can still choose a visible row. A new default
/// must not inherit that action, even if it reuses the same terminal buffer.
pub(crate) struct ActionRevision {
    input: u64,
    key: Option<Arc<str>>,
    buffer: Option<BufferId>,
    clicked: Option<render::RowId>,
}

fn target_buffer(row: &Candidate) -> Option<BufferId> {
    match row.target {
        Some(Target::Buffer(b)) => Some(b),
        _ => None,
    }
}

/// A final answer may still be truncated by the source.
pub(crate) struct Settled {
    pub(crate) rows: Matching,
    pub(crate) cut: bool,
}

pub enum Matching {
    Candidates(Vec<Candidate>),
    Files(FileSelection),
}

impl Matching {
    async fn candidates(self, core: &AsyncCx, cancel: &CancelToken) -> Result<Vec<Candidate>, CmdError> {
        match self {
            Self::Candidates(rows) => Ok(rows),
            Self::Files(files) => {
                core.services()
                    .cpu
                    .run(ned_base::Prio::Interactive, cancel.clone(), move |tok| {
                        files.candidates(tok)
                    })
                    .await?
            }
        }
    }
}

pub(crate) struct Waiting {
    pub(crate) answer: oneshot::Receiver<()>,
    /// How long to wait for an asynchronous source before acting on the visible rows.
    pub(crate) limit: Option<Duration>,
}

/// Give a tool search one frame at 60 Hz past its debounce before using the visible rows.
const FRAME: Duration = Duration::from_millis(16);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reveal {
    Hidden,
    /// Show a fixed menu without preselecting a row or changing what Enter accepts.
    RowsOnly,
    Active,
}

pub(crate) struct Session {
    id: PickerId,
    prompt: PromptId,
    buffer: BufferId,
    view: ViewId,
    frame: FrameId,
    origin: ViewId,
    /// The buffer that was current before a window preview borrowed the origin.
    origin_buffer: BufferId,
    question: Option<Question>,
    /// Overrides preview options for this session only.
    preview_toggled: Option<PreviewAt>,
    window_preview: Option<Rc<preview::WindowPreview>>,
    picker: Option<Arc<str>>,
    spec: SessionSpec,
    answer: Answer,
    mode: Mode,
    category: Category,
    dir: PathBuf,
    narrow: Option<char>,
    input: Option<String>,
    /// The untouched seed affects directory preselection.
    seed: Option<String>,
    /// The input before `prompt.file_tidy` replaced it. Undo and redo can restore it verbatim.
    untidied: Option<String>,
    refine: Option<Refine>,
    query: String,
    run: Option<RunKey>,
    /// The active run's path limit is independent of the local filter.
    run_all_paths: bool,
    command_view: Option<ViewId>,
    command_keys: Option<BindingContext>,
    feed: Option<Feed>,
    previous: Option<Feed>,
    /// Switch to depth order only if the user hasn't moved the selection.
    ordered: Option<Feed>,
    shown: Option<Arc<MatchSnapshot>>,
    shown_previous: bool,
    /// The visible rows still answer this input while their source refreshes.
    refreshing: bool,
    selected: Option<usize>,
    /// The row handed to the next mouse submission, before any command hooks run.
    pub(crate) clicked: Option<ActionRevision>,
    first: usize,
    /// Keep the rotated group first across edits and incoming batches.
    lead: Option<Arc<str>>,
    order: Option<GroupOrder>,
    lock: Option<Lock>,
    presenter: Option<Presenter>,
    /// Children of a square picker inherit the placement before the spec's layout override.
    placed: Layout,
    base_layout: Layout,
    pub(crate) preview: PreviewState,
    restart: Option<TaskHandle>,
    /// Skip the debounce for initial input, region seeds and pivots.
    eager: bool,
    buffer_label: Arc<str>,
    progress_label: Option<Arc<str>>,
    partial: Option<String>,
    subscription: Option<SubId>,
    key: Option<Arc<str>>,
    accepting: bool,
    waiters: Vec<(WaitFor, oneshot::Sender<()>)>,
    submit: Option<oneshot::Sender<()>>,
    /// Covers edits, source refreshes and suspension, even after a waiter was woken.
    input_revision: u64,
    whole_waiters: Vec<oneshot::Sender<Result<Settled, CmdError>>>,
    checks_input: bool,
    own_history: Option<Arc<str>>,
    suspended: Option<Layout>,
    restore_first: Option<usize>,
    resumed: Option<Resumed>,
    state: SearchState,
    /// Keep the previous error visible until the next search answers.
    failed_before: Option<Arc<str>>,
    listing_failed: Option<(CancelToken, Arc<str>)>,
    /// While a WSL prefix lists its candidates, the previous folder's rows and count are withheld.
    wsl_listing: Option<hosts::WslListing>,
    /// Keep the current run's state in case the user undoes the edit during the debounce.
    debouncing: bool,
    slow: bool,
    slow_timer: Option<TaskHandle>,
    frame_held: bool,
    reveal: Reveal,
    reveal_waits: bool,
    unselected: bool,
    /// Selection motion also counts as typing when a child inherits the input.
    touched: bool,
    pivot_take: PivotTake,
    /// Peak row count for `prompt.trim_min_rows`.
    held: usize,
}

#[derive(Clone, Copy, Debug, Default)]
struct PivotTake {
    /// Carry the file in the form used by the child's rows.
    file: bool,
    typed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Refine {
    /// The query is frozen: the input filters its results.
    Frozen(String),
    /// The input edits the query while this filter still applies.
    Editing(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchState {
    Idle,
    Running,
    Finished,
    Empty,
    Failed(Arc<str>),
}

/// A slow search takes precedence over a previous error that is still visible.
fn count_face(failed: bool, slow: bool) -> &'static str {
    if slow {
        render::PROMPT_COUNT_RUNNING_FACE
    } else if failed {
        render::PROMPT_COUNT_FAILED_FACE
    } else {
        render::PROMPT_COUNT_FACE
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchReport {
    Failed(String),
    Cut,
}

pub(crate) fn listing_changed(cx: &mut Cx<'_>) {
    let ids: Vec<_> = sessions(cx.editor())
        .map
        .iter()
        .filter_map(|(id, session)| {
            (session.as_ref()?.spec.source.name() == crate::pickers::fd::NAME).then_some(id)
        })
        .collect();
    for id in ids {
        with_session(cx, id, |cx, s| {
            if s.suspended.is_none() {
                s.decorate(cx, s.file_shadow());
            }
        });
    }
    listing_activity(cx.editor());
}

/// The walk can be waiting for a directory while the prompt's bindings change.
fn listing_activity(ed: &mut Editor) {
    use ned_core::redisplay::modeline::{Activity, set_activity};
    let view = sessions(ed).map.values().flatten().find_map(|s| {
        (s.suspended.is_none()
            && s.spec.source.name() == crate::pickers::fd::NAME
            && s.spec.source.listing_files().is_some())
        .then_some(s.view)
    });
    let context = view.and_then(|v| BindingContext::capture(ed, v));
    if sessions(ed).listing_keys == context {
        return;
    }
    sessions(ed).listing_keys = context;
    let activity = view.map(|view| {
        let close = KeyNames::in_view(ed, view)
            .bound_key("prompt.abort")
            .unwrap_or_else(|| "prompt.abort".to_owned());
        Activity {
            text: format!("Listing files   {close} to close"),
            running: true,
            failed: false,
            command: None,
        }
    });
    set_activity(ed, "files.listing", activity);
}

fn listing_label(files: usize) -> String {
    let mut digits = files.to_string();
    let mut at = digits.len();
    while at > 3 {
        at -= 3;
        digits.insert(at, ' ');
    }
    format!("listing… {digits} files")
}

/// Keep the old rows usable until the matcher answers with the new listing.
pub(crate) fn replace_listing(cx: &mut Cx<'_>, id: PickerId, token: &CancelToken, rows: CandidateBatch) {
    with_session(cx, id, |cx, s| {
        if !s.feed.as_ref().is_some_and(|f| f.cancel().same(token)) {
            return;
        }
        let Some((mut feed, sink)) = s.new_feed(cx) else {
            return;
        };
        if s.lock.is_none()
            && let Some(row) = s.selected
        {
            s.lock = s.lock_on(row, false);
        }
        if let Some(Lock::Candidate { text, .. }) = &s.lock {
            feed.watch(Arc::clone(text));
        }
        crate::source::deliver(cx, sink, rows);
        s.replace_feed(Some(feed));
        s.send_query();
    });
}

/// Offers the completed walk's normal order. The old feed remains usable while the new one fills.
/// A motion throws the proposed order away, including one made during the final filter.
pub(crate) fn offer_order(core: &ned_core::runtime::CoreSender, req: SourceRequest, produce: ProduceFn) {
    core.apply("complete.order", move |cx| {
        if let Some(id) = req.picker {
            with_session(cx, id, |cx, s| {
                if s.spec.source.name() != crate::pickers::fd::NAME
                    || s.lock.is_some()
                    || !s.feed.as_ref().is_some_and(|f| f.cancel().same(&req.cancel))
                {
                    return;
                }
                let Some((feed, sink)) = s.new_feed(cx) else {
                    return;
                };
                let req = SourceRequest {
                    cancel: feed.cancel(),
                    pending_files: None,
                    ..req
                };
                let source = InProcSource::new(s.spec.source.name(), s.category.clone(), produce, true);
                if source.start(cx, req, sink).is_ok() {
                    feed.set_query(
                        &s.query,
                        PostRules::input_first(&s.query, false, s.spec.default.as_deref()),
                    );
                    s.ordered = Some(feed);
                }
            });
        }
    });
}

pub fn report(core: &ned_core::runtime::CoreSender, token: &CancelToken, report: SearchReport) {
    let token = token.clone();
    core.apply("complete.report", move |cx| {
        let ids: Vec<PickerId> = cx
            .editor()
            .ext
            .get::<Sessions>()
            .map(|s| s.map.keys().collect())
            .unwrap_or_default();
        for id in ids {
            with_session(cx, id, |cx, s| s.reported(cx, &token, &report));
        }
    });
}

/// A late default must preserve a manual selection or the row restored by `picker.resume`.
pub fn set_default(core: &ned_core::runtime::CoreSender, token: &CancelToken, default: Arc<str>) {
    let token = token.clone();
    core.apply("complete.default", move |cx| {
        if let Some(id) = listing_session(cx.editor(), &token) {
            with_session(cx, id, |_, s| {
                if let Some(resumed) = &mut s.resumed {
                    resumed.fresh = Some(default);
                } else {
                    s.change_default(Some(default));
                }
            });
        }
    });
}

pub(crate) fn listing_session(ed: &Editor, token: &CancelToken) -> Option<PickerId> {
    ed.ext.get::<Sessions>()?.map.iter().find_map(|(id, session)| {
        let feed = session.as_ref()?.feed.as_ref()?;
        feed.cancel().same(token).then_some(id)
    })
}

/// After these names arrive, resolving a link can only add a trailing slash.
pub(crate) fn expect_file_names(cx: &mut Cx<'_>, token: &CancelToken, names: usize) {
    if let Some(id) = listing_session(cx.editor(), token) {
        with_session(cx, id, |_, s| {
            if let Some(feed) = &mut s.feed {
                feed.file_names = Some(names);
            }
        });
    }
}

pub(crate) fn retry_listing(cx: &mut Cx<'_>, token: &CancelToken) -> Result<Value, CmdError> {
    let id =
        listing_session(cx.editor(), token).ok_or_else(|| CmdError::user("The file prompt has moved on"))?;
    with_session(cx, id, |cx, session| {
        if let Some(key) = session.planned(cx.editor()) {
            session.start_run(cx, key);
            session.send_query();
            session.render(cx);
        }
    });
    Ok(Value::Nil)
}

pub(crate) fn relayout(cx: &mut Cx<'_>) {
    let ids: Vec<PickerId> = cx
        .editor()
        .ext
        .get::<Sessions>()
        .map(|s| s.map.keys().collect())
        .unwrap_or_default();
    if !ids.is_empty() {
        listing_activity(cx.editor());
    }
    for id in ids {
        with_session(cx, id, |cx, s| {
            // A covered picker has no presenter. Check its bindings when it is visible again.
            if s.suspended.is_some() {
                return;
            }
            if let Some(make) = s.spec.keyed_source.clone() {
                let context = BindingContext::capture(cx.editor(), s.command_view.unwrap_or(s.origin));
                if context != s.command_keys {
                    s.command_keys = context;
                    cx.spawn(TaskScope::QuitScoped, "complete.refresh_keys", move |core| {
                        Box::pin(async move {
                            let Some(source) = make(&core) else { return };
                            let _ = core.update(|cx| {
                                with_session(cx, id, |cx, s| {
                                    if s.spec
                                        .keyed_source
                                        .as_ref()
                                        .is_some_and(|current| Rc::ptr_eq(current, &make))
                                        && let Some(run) = s.run.clone()
                                    {
                                        s.spec.source = source;
                                        s.start_run(cx, run);
                                        s.send_query();
                                        s.preview.invalidate();
                                        s.preview_current(cx);
                                    }
                                })
                            });
                        })
                    });
                }
            }
            if s.presenter.as_ref().is_some_and(|p| p.resized(cx)) {
                s.render(cx);
            }
        });
    }
}

pub(crate) fn open(cx: &mut Cx<'_>, prompt: PromptId, mut opening: Opening) -> Result<PickerId, CmdError> {
    let question = Question::opening(cx, opening.spec.source.name());
    let mut resumed = None;
    if let Some(seed) = question.as_ref().and_then(|q| take_resume(cx.editor(), q)) {
        opening.spec.typed_initial = seed.typed;
        opening.spec.initial = Initial::Text(Arc::from(seed.input));
        if let Some(current) = seed.current {
            let fresh = opening.spec.default.replace(current);
            resumed = Some(Resumed { key: seed.key, fresh });
        }
    }
    let ed = cx.editor();
    let p = ed
        .prompts
        .get(prompt)
        .cloned()
        .ok_or_else(|| CmdError::user("The prompt is gone"))?;
    let frame = ed
        .frames
        .iter()
        .find(|(_, f)| f.echo.prompts.contains(&prompt))
        .map(|(id, _)| id)
        .ok_or_else(|| CmdError::user("The prompt's frame is gone"))?;
    let map = opening
        .spec
        .keymap
        .as_deref()
        .and_then(|name| ed.reg.keymaps.id(name))
        .or_else(|| ed.reg.keymaps.id(SESSION_MAP));
    if let Some(map) = map {
        prompt::buffer::set_local_map(ed, prompt, map);
        if ed.reg.keymaps.id(presenter::chips::MAP) == Some(map) {
            presenter::chips::claim(ed, prompt, p.origin);
        }
    }
    let placed = place_prompt(cx, &p);
    let base_layout = layout_for(&opening.spec, placed);
    let origin_dir = buffer_dir(cx.editor(), p.origin);
    let dir = opening.spec.dir.clone().unwrap_or(origin_dir);
    let subscription = subscribe(cx.editor(), p.buffer);
    let category = opening.spec.source.category();
    let opening_preview = question.as_ref().and_then(|q| {
        let name = &q.command;
        let enabled = command_entry(cx.editor(), name)?.preview?;
        Some(if enabled {
            PreviewAt::Off.next(command_previews(cx.editor(), name))
        } else {
            PreviewAt::Off
        })
    });
    let command_view = cx
        .editor()
        .buffers
        .get(p.buffer)
        .and_then(|b| b.ext.get::<ned_core::command::CommandContext>())
        .map(|here| here.view);
    let session = Session {
        id: PickerId::default(),
        prompt,
        buffer: p.buffer,
        view: p.view,
        frame,
        origin: p.origin,
        origin_buffer: cx
            .editor()
            .views
            .get(p.origin)
            .map(|v| v.buffer)
            .unwrap_or_default(),
        question,
        picker: opening.picker,
        answer: opening.answer,
        mode: opening.mode,
        category,
        dir,
        narrow: None,
        input: None,
        seed: None,
        untidied: None,
        refine: None,
        query: String::new(),
        run: None,
        run_all_paths: false,
        command_view,
        command_keys: opening
            .spec
            .keyed_source
            .as_ref()
            .and_then(|_| BindingContext::capture(cx.editor(), command_view.unwrap_or(p.origin))),
        feed: None,
        previous: None,
        ordered: None,
        shown: None,
        shown_previous: false,
        refreshing: false,
        selected: None,
        clicked: None,
        first: 0,
        lead: None,
        order: None,
        lock: None,
        presenter: None,
        placed,
        base_layout,
        preview: PreviewState::default(),
        restart: None,
        eager: true,
        preview_toggled: opening_preview,
        window_preview: None,
        buffer_label: Arc::clone(&opening.spec.prompt),
        progress_label: None,
        partial: None,
        subscription: Some(subscription),
        key: opening.key,
        accepting: false,
        waiters: Vec::new(),
        submit: None,
        input_revision: 0,
        whole_waiters: Vec::new(),
        checks_input: opening.checks_input,
        own_history: opening
            .own_history
            .then(|| opening.spec.history.clone())
            .flatten(),
        suspended: None,
        restore_first: None,
        resumed,
        state: SearchState::Idle,
        failed_before: None,
        listing_failed: None,
        wsl_listing: None,
        debouncing: false,
        slow: false,
        slow_timer: None,
        frame_held: false,
        reveal: if base_layout == Layout::Inline
            && option::<Arc<str>>(cx.editor(), PROMPT_INLINE_REVEAL.name).as_deref() == Some("typing")
        {
            Reveal::Hidden
        } else {
            Reveal::Active
        },
        reveal_waits: false,
        unselected: opening.spec.starts_unselected,
        touched: false,
        pivot_take: PivotTake::default(),
        held: 0,
        spec: opening.spec,
    };
    if let Some(name) = &session.own_history {
        prompt::buffer::set_history(cx.editor(), prompt, name, session.spec.recent_history.clone());
    }
    if !session.spec.history_adds {
        ned_core::prompt::buffer::set_history_adds(cx.editor(), prompt, false);
    }
    if session.spec.history_view.is_some() || !session.spec.future.is_empty() {
        let future = session.spec.future.iter().cloned().collect();
        let view = session.spec.history_view.clone();
        ned_core::prompt::buffer::set_history_view(cx.editor(), prompt, view, future);
    }
    let s = sessions(cx.editor());
    let id = s.map.insert(Some(session));
    s.by_prompt.insert(prompt, id);
    s.by_buffer.insert(p.buffer, id);
    with_session(cx, id, |cx, s| {
        s.id = id;
        let previews = s.previews(cx.editor());
        s.presenter = Some(Presenter::open(cx, base_layout, frame, p.view, previews));
        if matches!(base_layout, Layout::Inline | Layout::List)
            && opening_preview.is_some_and(|p| p != PreviewAt::Off)
        {
            s.toggle_window_preview(cx);
        }
        s.seed_input(cx);
        s.carry_input(cx);
        s.follow_input(cx);
        s.hold_frame(cx);
        s.eager = false;
    });
    if sessions(cx.editor())
        .map
        .get(id)
        .and_then(Option::as_ref)
        .is_some_and(|s| s.spec.source.listing_files().is_some())
    {
        listing_changed(cx);
    }
    Ok(id)
}

pub(crate) fn close(cx: &mut Cx<'_>, prompt: PromptId) {
    presenter::chips::detach(cx.editor(), prompt);
    let typed = prompt::buffer::input(cx.reader().editor(), prompt);
    let s = sessions(cx.editor());
    let Some(id) = s.by_prompt.remove(&prompt) else {
        return;
    };
    s.by_buffer.retain(|_, v| *v != id);
    if let Some(Some(session)) = s.map.remove(id) {
        remember(cx.editor(), &session, typed.as_deref());
        let listed = session.spec.source.listing_files().is_some();
        session.dispose(cx, typed.as_deref());
        if listed {
            listing_changed(cx);
        }
    }
}

/// Labels can contain changing defaults. Count uses of each source within the invoking command.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Question {
    command: Arc<str>,
    source: Arc<str>,
    occurrence: usize,
}

impl Question {
    fn opening(cx: &mut Cx<'_>, source: &str) -> Option<Self> {
        let inv = cx.core().invocation()?;
        let command = cx.editor().reg.commands.name_of(inv.command)?.clone();
        let source = Arc::<str>::from(source);
        let mut counts = std::mem::take(&mut cx.editor().ext.get_or_default::<Resumes>().counts);
        counts.retain(|(id, _, _), _| cx.is_running(*id));
        let count = counts
            .entry((inv.id, inv.command, Arc::clone(&source)))
            .or_default();
        *count += 1;
        let occurrence = *count;
        cx.editor().ext.get_or_default::<Resumes>().counts = counts;
        Some(Self {
            command,
            source,
            occurrence,
        })
    }
}

#[derive(Clone, Debug)]
struct Resume {
    question: Question,
    input: String,
    typed: bool,
    current: Option<Arc<str>>,
    /// The candidate's key if the source can use it again ([`Source::has_stable_keys`]).
    key: Option<Arc<str>>,
}

#[derive(Debug)]
struct Resumed {
    /// Finds the same row even if its label changed.
    key: Option<Arc<str>>,
    /// Fallback if the saved row never arrives.
    fresh: Option<Arc<str>>,
}

#[derive(Default)]
struct Resumes {
    counts: HashMap<(InvocationId, CommandId, Arc<str>), usize>,
    last: Option<Resume>,
    pending: Option<Resume>,
}

pub const RESUME_COMMAND: &str = "picker.resume";

/// Skip the launcher itself. Replaying an agent decision could answer a different request directly.
const NOT_RESUMED: &[&str] = &[
    RESUME_COMMAND,
    "command.execute",
    "agents.answer",
    "agents.allow",
    "agents.allow_always",
    "agents.deny",
];

fn remember(ed: &mut Editor, session: &Session, typed: Option<&str>) {
    let Some(question) = session
        .question
        .as_ref()
        .filter(|q| !NOT_RESUMED.contains(&q.command.as_ref()))
    else {
        return;
    };
    let shown = typed.unwrap_or_default();
    // On acceptance the prompt already contains the joined query and filter for history.
    let input = if session.accepting && session.mode == Mode::Async {
        shown.to_owned()
    } else {
        session.whole_input(shown)
    };
    let current = session.current();
    let key = current
        .and_then(|c| c.key.clone())
        .filter(|_| session.spec.source.has_stable_keys());
    let current = current.map(default_of);
    ed.ext.get_or_default::<Resumes>().last = Some(Resume {
        question: question.clone(),
        typed: !input.is_empty() && session.typed_in(shown),
        input,
        current,
        key,
    });
}

fn default_of(c: &Candidate) -> Arc<str> {
    if c.prefix_len == 0 {
        Arc::clone(&c.text)
    } else {
        Arc::from(c.completion_text())
    }
}

fn take_resume(ed: &mut Editor, question: &Question) -> Option<Resume> {
    let resumes = ed.ext.get_mut::<Resumes>()?;
    if resumes.pending.as_ref().is_some_and(|r| &r.question == question) {
        resumes.pending.take()
    } else {
        None
    }
}

/// Seed only a command that can actually be invoked. Its owner may have unloaded.
fn prepare_resume(ed: &mut Editor) -> Option<ned_base::CommandId> {
    let resumes = ed.ext.get_or_default::<Resumes>();
    let last = resumes.last.clone()?;
    let command = ed.reg.commands.id(&last.question.command)?;
    resumes.pending = Some(last);
    Some(command)
}

fn resume(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let command = core.update(|cx| prepare_resume(cx.editor()))?;
        let Some(command) = command else {
            return Err(CmdError::user("No picker to resume"));
        };
        let ran =
            ned_core::command::dispatch::run_nested(&core, &inv, command, InvokeOrigin::MetaX, None).await;
        // A command that opened no session leaves nothing for a later one.
        core.update(|cx| {
            if let Some(resumes) = cx.editor().ext.get_mut::<Resumes>() {
                resumes.pending = None;
            }
        })?;
        ran
    })
}

fn layout_for(spec: &SessionSpec, placed: Layout) -> Layout {
    match (spec.layout, placed) {
        (Some(Layout::Picker), Layout::Float) => Layout::Float,
        (Some(layout), _) | (None, layout) => layout,
    }
}

/// Nested prompts inherit the parent's layout unless a command run by name has its own layout.
pub(crate) fn prompt_layout(cx: &mut Cx<'_>, parent: Option<PromptId>) -> Layout {
    placement(cx, parent).0
}

#[derive(Clone, Copy)]
pub(crate) struct FloatScale(pub f64);

fn placement(cx: &mut Cx<'_>, parent: Option<PromptId>) -> (Layout, Option<FloatScale>) {
    let invocation = cx.core().invocation();
    let ed = cx.editor();
    let frame = invocation
        .as_ref()
        .map(|inv| inv.frame)
        .or_else(|| ed.focused_frame());
    let configured = configured_layout(ed, frame);
    let fallback = configured.unwrap_or_default();
    let by_name = invocation
        .as_ref()
        .is_some_and(|inv| inv.origin == InvokeOrigin::MetaX);
    let command = invocation
        .filter(|_| parent.is_none() || by_name)
        .and_then(|inv| ed.reg.commands.name_of(inv.command))
        .map(Arc::as_ref);
    let own = command.and_then(|name| command_entry(ed, name));
    match (own, parent) {
        (Some(entry), _) => {
            let layout = if &*entry.layout == ECHO_LAYOUT {
                echo_layout(fallback)
            } else {
                layout_named(&entry.layout)
            };
            (layout, entry.scale.map(FloatScale))
        }
        (None, _) if command.is_some_and(|name| PICKER_COMMANDS.contains(&name)) => {
            (configured.unwrap_or(Layout::Float), None)
        }
        (None, Some(parent)) => {
            let scale = ed
                .prompts
                .get(parent)
                .and_then(|p| ed.buffers.get(p.buffer)?.ext.get::<FloatScale>())
                .copied();
            (shown_layout(ed, parent, fallback), scale)
        }
        (None, None) => (fallback, None),
    }
}

pub(crate) fn float_scale(ed: &Editor) -> f64 {
    option(ed, PROMPT_FLOAT_SCALE.name).unwrap_or(1.0)
}

/// Longer input scrolls without any indication that part of it is hidden.
pub fn shows_whole(cx: &mut Cx<'_>, frame: FrameId, input: &str) -> bool {
    let room = match placement(cx, None) {
        (Layout::Float, scale) => {
            let scale = scale.map_or_else(|| float_scale(cx.editor()), |s| s.0);
            Some(text_room(cx, frame, scale))
        }
        _ => echo::prompt_room(cx, frame),
    };
    room.is_some_and(|(cols, rows)| echo::wrapped_rows(&format!("{input} "), cols, rows + 1) <= rows)
}

fn command_entry(ed: &Editor, command: &str) -> Option<CommandLayout> {
    let id = ed.reg.options.id(PROMPT_COMMAND_LAYOUTS.name)?;
    if let Some((Value::Map(entries), _)) = store::held(ed, id, &OptScope::Global)
        && let Some(entry) = entries.get(command)
    {
        return CommandLayout::from_value(entry);
    }
    fixed_command_layouts()
        .find(|(name, _)| *name == command)
        .map(|(_, layout)| CommandLayout::named(layout))
}

pub(crate) fn place_prompt(cx: &mut Cx<'_>, p: &prompt::Prompt) -> Layout {
    let (layout, scale) = placement(cx, p.parent);
    if let Some(scale) = scale
        && let Some(buffer) = cx.editor().buffers.get_mut(p.buffer)
    {
        buffer.ext.insert(scale);
    }
    layout
}

fn configured_layout(ed: &Editor, frame: Option<FrameId>) -> Option<Layout> {
    let id = ed.reg.options.id(PROMPT_LAYOUT.name)?;
    let (value, _) = frame
        .and_then(|frame| store::held(ed, id, &OptScope::Frame(frame)))
        .or_else(|| store::held(ed, id, &OptScope::Global))?;
    let name = value.as_str()?;
    (name != AUTO_LAYOUT).then(|| layout_named(name))
}

fn layout_named(name: &str) -> Layout {
    match name {
        "list" => Layout::List,
        FLOAT_LAYOUT => Layout::Float,
        _ => Layout::Inline,
    }
}

fn echo_layout(layout: Layout) -> Layout {
    match layout {
        Layout::Inline => Layout::Inline,
        _ => Layout::List,
    }
}

pub(crate) fn in_echo_area(ed: &Editor, view: ViewId, layout: Layout) -> Layout {
    match layout {
        Layout::Inline | Layout::List => layout,
        Layout::Picker | Layout::Float => {
            echo_layout(configured_layout(ed, ed.frame_showing(view)).unwrap_or_default())
        }
    }
}

/// Children inherit the visible layout after toggles. A square picker passes on its original placement.
fn shown_layout(ed: &Editor, prompt: PromptId, fallback: Layout) -> Layout {
    match session_for_prompt(ed, prompt) {
        Some(s) => match s.suspended.unwrap_or_else(|| s.layout()) {
            Layout::Picker => s.placed,
            layout => layout,
        },
        None => text_card::layout(ed, prompt).unwrap_or_else(|| echo_layout(fallback)),
    }
}

fn command_preview(ed: &Editor, command: &str) -> Option<PreviewAt> {
    option::<BTreeMap<Arc<str>, PreviewAt>>(ed, PICKER_COMMAND_PREVIEWS.name)
        .and_then(|mut set| set.remove(command))
}

pub(crate) fn command_previews(ed: &Editor, command: &str) -> PreviewAt {
    command_preview(ed, command).unwrap_or_else(|| style::preview_at(ed))
}

pub(crate) fn toggle_preview(ed: &mut Editor, id: PickerId) -> Option<PreviewAt> {
    let (shown, place) = {
        let session = ed.ext.get::<Sessions>()?.map.get(id)?.as_ref()?;
        let place = session
            .question
            .as_ref()
            .map_or_else(|| style::preview_at(ed), |q| command_previews(ed, &q.command));
        (session.previews(ed)?, place)
    };
    let next = shown.next(place);
    let session = ed.ext.get_mut::<Sessions>()?.map.get_mut(id)?.as_mut()?;
    session.preview_toggled = Some(next);
    Some(next)
}

pub(crate) fn max_rows(ed: &Editor) -> usize {
    option::<usize>(ed, PROMPT_MAX_ROWS.name).unwrap_or(25)
}

pub(crate) fn list_max_height(ed: &Editor) -> u8 {
    option::<usize>(ed, PROMPT_LIST_MAX_HEIGHT.name)
        .and_then(|percent| u8::try_from(percent).ok())
        .unwrap_or(ECHO_MAX_PERCENT)
}

pub(crate) fn inline_max_lines(ed: &Editor) -> usize {
    option::<usize>(ed, PROMPT_INLINE_MAX_LINES.name)
        .unwrap_or(inline::MAX_LINES)
        .max(1)
}

pub(crate) fn list_position(ed: &Editor) -> ListPosition {
    let name = option::<Arc<str>>(ed, PROMPT_LIST_POSITION.name);
    ListPosition::named(name.as_deref().unwrap_or("below"))
}

pub(crate) fn lists_bottom_up(ed: &Editor) -> bool {
    option::<Arc<str>>(ed, PROMPT_LIST_ORDER.name).as_deref() == Some("bottom_up")
}

pub(crate) fn option<T: ned_core::option::OptValue>(ed: &Editor, name: &str) -> Option<T> {
    let id = ed.reg.options.id(name)?;
    T::from_value(&ned_core::option::store::value(ed, id, None, None))
}

pub(crate) fn subscribe(ed: &mut Editor, buffer: BufferId) -> SubId {
    let unit = match sessions(ed).unit {
        Some(unit) => unit,
        None => {
            let unit = ed.units.open("completion sessions");
            sessions(ed).unit = Some(unit);
            unit
        }
    };
    ed.subscribe(Subscription {
        id: SubId::default(),
        kind: EventKind::BufferChanged,
        priority: 0,
        scope: Scope::Buffer(buffer),
        once: false,
        is_async: false,
        callback: Callback::Rust(Rc::new(input_changed)),
        owner: unit,
    })
}

fn input_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let buffers: Vec<BufferId> = args
        .iter()
        .filter_map(|arg| match arg {
            Value::Handle(ned_core::value::Handle::Payload(p)) => p
                .downcast_ref::<ned_core::edit::commit::BufferChange>()
                .map(|c| c.buffer),
            _ => None,
        })
        .collect();
    for buffer in buffers {
        let id = cx
            .editor()
            .ext
            .get::<Sessions>()
            .and_then(|s| s.by_buffer.get(&buffer).copied());
        if let Some(id) = id {
            with_session(cx, id, |cx, s| s.follow_input(cx));
        } else {
            text_card::follow(cx, buffer);
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn feed_arrived(
    cx: &mut Cx<'_>,
    id: PickerId,
    shared: &Rc<FeedShared>,
    mut batch: CandidateBatch,
) {
    with_session(cx, id, |cx, s| {
        let ed = cx.editor();
        if let Some(here) = s.command_context(ed) {
            crate::pickers::mx::filter(ed, here, &mut batch.0);
        }
        if let Some((id, _)) = s.run.as_ref().and_then(|run| run.location_buffer)
            && s.feed.as_ref().is_some_and(|feed| feed.owns(shared))
        {
            batch.0.retain(|c| match c.target {
                Some(Target::Buffer(b)) => b == id || ned_core::session::restore::live(ed, b) == Some(id),
                _ => false,
            });
        }
        if let Some(feed) = s.feed_of(shared) {
            feed.push(batch);
        }
        s.find_resumed(shared);
    });
}

pub(crate) fn feed_ended(cx: &mut Cx<'_>, id: PickerId, shared: &Rc<FeedShared>) {
    with_session(cx, id, |_, s| {
        if let Some(feed) = s.feed_of(shared) {
            feed.end();
        }
        s.give_up_resumed(shared);
    });
}

pub(crate) fn feed_matched(cx: &mut Cx<'_>, id: PickerId, shared: &Rc<FeedShared>) {
    with_session(cx, id, |cx, s| s.matched(cx, shared));
}

impl Session {
    pub(crate) fn command_context<'a>(
        &self,
        ed: &'a Editor,
    ) -> Option<&'a ned_core::command::CommandContext> {
        self.command_view?;
        ed.buffers.get(self.buffer)?.ext.get()
    }

    fn info(&self, ed: &Editor) -> SessionInfo {
        SessionInfo {
            id: self.id,
            prompt: self.prompt,
            picker: self.picker.clone(),
            input: Arc::from(prompt::buffer::input(ed, self.prompt).unwrap_or_default()),
            frozen: match &self.refine {
                Some(Refine::Frozen(query)) => Some(Arc::from(query.as_str())),
                Some(Refine::Editing(_)) | None => None,
            },
            kept_filter: match &self.refine {
                Some(Refine::Editing(filter)) => Some(Arc::from(filter.as_str())),
                Some(Refine::Frozen(_)) | None => None,
            },
            current: self.current().and_then(|c| self.resolved(ed, c)),
            dir: self.dir.clone(),
            category: self.category.clone(),
            narrow: self.narrow,
            shown_as: self.presenter.as_ref().map_or("none", Presenter::name),
        }
    }

    pub(crate) fn prompt(&self) -> PromptId {
        self.prompt
    }

    pub(crate) fn picker(&self) -> Option<&Arc<str>> {
        self.picker.as_ref()
    }

    pub(crate) fn spec(&self) -> &SessionSpec {
        &self.spec
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn category(&self) -> &Category {
        &self.category
    }

    /// File prompts list entries with native paths. Their other rows can be hosts or methods.
    pub(crate) fn is_file_prompt(&self) -> bool {
        matches!(self.mode, Mode::File { .. })
    }

    /// Help pages require an explicit preview setting so `command.execute` can show just the list.
    fn previews(&self, ed: &Editor) -> Option<PreviewAt> {
        if !self.has_previews() || self.live_choice() {
            return None;
        }
        if let Some(toggled) = self.preview_toggled {
            return Some(toggled);
        }
        let own = self
            .question
            .as_ref()
            .and_then(|q| command_preview(ed, &q.command));
        Some(own.unwrap_or_else(|| {
            if self.previews_by_command() {
                PreviewAt::Off
            } else {
                style::preview_at(ed)
            }
        }))
    }

    fn live_choice(&self) -> bool {
        self.spec.preview.as_ref().is_some_and(|p| !p.uses_pane())
    }

    pub(crate) fn toggle_in_place(&mut self, cx: &mut Cx<'_>) -> bool {
        let in_window = matches!(self.layout(), Layout::Inline | Layout::List)
            && self.spec.preview.as_ref().is_some_and(|p| p.in_place());
        if !self.live_choice() && !in_window {
            return false;
        }
        if self.preview_toggled == Some(PreviewAt::Off) {
            self.preview_toggled = Some(PreviewAt::Right);
            self.preview_current(cx);
        } else {
            self.preview_toggled = Some(PreviewAt::Off);
            self.preview.clear(cx, self.id, self.active_preview());
        }
        true
    }

    fn active_preview(&self) -> Option<Rc<dyn Preview>> {
        self.window_preview
            .clone()
            .map(|p| p as Rc<dyn Preview>)
            .or_else(|| self.spec.preview.clone())
    }

    pub(crate) fn toggle_window_preview(&mut self, cx: &mut Cx<'_>) -> Option<bool> {
        let own = self.spec.preview.as_ref();
        if !self.has_previews() || own.is_some_and(|p| p.in_place() || p.by_command()) {
            return None;
        }
        if let Some(window) = self.window_preview.take() {
            self.preview.clear(cx, self.id, Some(window));
            return Some(false);
        }
        // Preview in the main window but return focus to the side tree that opened the prompt.
        let origin = ned_core::view::side::kept(cx.editor(), self.origin).unwrap_or(self.origin);
        self.window_preview = Some(Rc::new(preview::WindowPreview::new(origin)));
        self.preview_current(cx);
        Some(true)
    }

    fn previews_by_command(&self) -> bool {
        self.spec.preview.as_ref().is_some_and(|p| p.by_command())
    }

    fn has_previews(&self) -> bool {
        self.spec.preview.is_some()
            || matches!(
                self.category,
                Category::File
                    | Category::Directory
                    | Category::Buffer
                    | Category::Location
                    | Category::Bookmark
            )
            || self.category == Category::Custom(Arc::from("multi"))
    }

    pub(crate) fn is_async(&self) -> bool {
        self.mode == Mode::Async
    }

    pub(crate) fn origin(&self) -> ViewId {
        self.origin
    }

    /// A preview may have changed the window's buffer by the time the user exports the rows.
    pub(crate) fn export_context(&self) -> PickerContext {
        PickerContext {
            view: self.origin,
            buffer: self.origin_buffer,
            dir: self.dir.clone(),
            seed: None,
            default: None,
        }
    }

    pub(crate) fn pivot_takes(&mut self, cx: &mut Cx<'_>, input: &PivotInput, current: &str) {
        // Dispatch captures the origin before the child's prompt suspends this session.
        if let Some(window) = self.window_preview.clone() {
            self.preview.clear(cx, self.id, Some(window));
        }
        self.pivot_take = PivotTake {
            file: matches!(self.mode, Mode::File { .. })
                && matches!(input, PivotInput::Keep | PivotInput::Carry(CarryMode::AsyncTerms)),
            typed: matches!(input, PivotInput::Text(_)) || self.typed_in(current),
        };
    }

    /// The key asking for the input may arrive before its change event.
    fn typed_in(&self, current: &str) -> bool {
        self.touched || self.input.as_deref() != Some(current)
    }

    fn file_rows(&self) -> FileRows<'_> {
        match (self.spec.paths, self.mode) {
            (Some(form), _) => FileRows::Paths(form),
            (None, Mode::File { .. }) => FileRows::Relative(&self.dir),
            (None, Mode::Plain) if self.category == Category::File => FileRows::Relative(&self.dir),
            (None, _) => FileRows::Names,
        }
    }

    fn run_rows(&self) -> usize {
        [&self.feed, &self.previous, &self.ordered]
            .into_iter()
            .flatten()
            .map(Feed::len)
            .sum()
    }

    fn feed_of(&mut self, shared: &Rc<FeedShared>) -> Option<&mut Feed> {
        if self.feed.as_ref().is_some_and(|f| f.owns(shared)) {
            return self.feed.as_mut();
        }
        if self.ordered.as_ref().is_some_and(|f| f.owns(shared)) {
            return self.ordered.as_mut();
        }
        self.previous.as_mut().filter(|f| f.owns(shared))
    }

    fn shown_feed(&self) -> Option<&Feed> {
        if self.shown_previous {
            self.previous.as_ref()
        } else {
            self.feed.as_ref()
        }
    }

    pub(crate) fn rows(&self) -> Rows<'_> {
        if self.spec.empty_input == EmptyInput::RequireQuery
            && self.narrow.is_none()
            && self.input.as_deref().unwrap_or_default().is_empty()
        {
            return Rows::new(None, None, None);
        }
        Rows::new(self.shown.as_deref(), self.shown_feed(), self.order.as_ref())
    }

    pub(crate) fn current(&self) -> Option<&Candidate> {
        self.rows().get(self.selected?)
    }

    /// Resolve only the chosen row, keeping the source's original offset for the next visit.
    pub(crate) fn resolved(&self, ed: &Editor, candidate: &Candidate) -> Option<Candidate> {
        let mut row = candidate.clone();
        if let Some(position) = &self.spec.position
            && let Some(Target::Location {
                file: FileRef::Buffer(buffer),
                at: LocPos::Byte(at),
                ..
            }) = &mut row.target
        {
            if self.shown_previous {
                return None;
            }
            *at = position(ed.buffers.get(*buffer)?, *at)?;
        }
        Some(row)
    }

    pub(crate) fn insertion_candidate(&self) -> Option<&Candidate> {
        self.current().or_else(|| self.rows().get(0))
    }

    pub(crate) fn initial_default(&self) -> Option<&Candidate> {
        if self.reveal == Reveal::Active || !self.input.as_deref().unwrap_or_default().is_empty() {
            return None;
        }
        self.default_candidate()
    }

    /// With empty input, the matcher puts an exact match for a nonempty default first.
    fn default_candidate(&self) -> Option<&Candidate> {
        let first = self.rows().get(0)?;
        match self.spec.default.as_deref() {
            Some(default) => (self.spec.source.completion(first) == default).then_some(first),
            None => self.spec.source.first_is_default().then_some(first),
        }
    }

    fn change_default(&mut self, default: Option<Arc<str>>) {
        if self.lock.is_some() {
            return;
        }
        self.spec.default = default;
        if self.input.as_deref().unwrap_or_default().is_empty()
            || (self.resumed.is_some() && self.input == self.seed)
        {
            self.send_query();
        }
    }

    fn find_resumed(&mut self, shared: &Rc<FeedShared>) {
        let Some(key) = self.resumed.as_ref().and_then(|r| r.key.as_deref()) else {
            return;
        };
        let feed = self.feed.as_ref().filter(|f| f.owns(shared));
        if let Some(now) = feed.and_then(|f| f.keyed(key)).map(default_of)
            && self.spec.default.as_ref() != Some(&now)
        {
            self.change_default(Some(now));
        }
    }

    fn give_up_resumed(&mut self, shared: &Rc<FeedShared>) {
        let Some(key) = self.resumed.as_ref().and_then(|r| r.key.as_deref()) else {
            return;
        };
        let gone = self
            .feed
            .as_ref()
            .is_some_and(|f| f.owns(shared) && f.keyed(key).is_none());
        if gone && let Some(resumed) = self.resumed.take() {
            self.change_default(resumed.fresh);
        }
    }

    /// A single file listing has no groups to rotate, so its snapshot is already in display order.
    fn matching(&self) -> Matching {
        let rows = self.rows();
        if !rows.is_empty()
            && let Some(snapshot) = &self.shown
            && let Some(files) = self.shown_feed().and_then(|f| f.file_selection(snapshot))
        {
            return Matching::Files(files);
        }
        let mut candidates = Vec::with_capacity(rows.len());
        candidates.extend((0..rows.len()).filter_map(|k| rows.get(k).cloned()));
        Matching::Candidates(candidates)
    }

    /// Escape a region seed before using it as an fd or rg pattern.
    fn seed_input(&mut self, cx: &mut Cx<'_>) {
        let ed = cx.editor();
        let escape_region = self.mode == Mode::Async && !self.spec.source.literal_query();
        let seed = match &self.spec.initial {
            Initial::Empty | Initial::Masked => None,
            Initial::Text(text) => Some(text.to_string()),
            Initial::Region => region_seed(ed, self.origin).map(|region| {
                if escape_region {
                    input::seed_for(&region, input::regex_syntax(ed))
                } else {
                    region.to_string()
                }
            }),
        };
        let Some(input) = seed else {
            return;
        };
        match prompt::buffer::set_input(cx, self.prompt, &input) {
            Ok(()) if self.spec.typed_initial => self.count_as_typed(),
            Ok(()) => {}
            Err(err) => tracing::warn!(target: "ned_complete", "a session cannot seed its prompt: {err}"),
        }
    }

    fn count_as_typed(&mut self) {
        self.reveal = Reveal::Active;
        self.unselected = false;
        self.touched = true;
    }

    /// Input typed in the parent or given by a pivot reveals matches immediately. Untouched seeds wait.
    fn carry_input(&mut self, cx: &mut Cx<'_>) {
        let Some((parent, carry)) = prompt::buffer::take_carry(cx.editor(), self.prompt) else {
            return;
        };
        let session = of_prompt(cx.editor(), parent);
        let (text, typed) = match carry {
            Carry::Text(text) => {
                let take =
                    session.and_then(|id| with_session(cx, id, |_, p| (p.pivot_take, p.mode, p.dir.clone())));
                let typed = take.as_ref().is_none_or(|(take, ..)| take.typed);
                let file = take
                    .filter(|(take, ..)| take.file)
                    .map(|(_, mode, dir)| (mode, dir));
                let text = match file {
                    Some(from) => carried(&text, Some(from), self.spec.carry, (self.mode, self.file_rows())),
                    // Only search prompts understand the separator between query and filter.
                    None if self.mode != Mode::Async => text.replace(input::REFINE, " "),
                    None => text.to_string(),
                };
                (text, typed)
            }
            Carry::Input => {
                let Some(current) = prompt::buffer::input(cx.editor(), parent) else {
                    return;
                };
                let from = session.and_then(|id| {
                    with_session(cx, id, |_, p| {
                        (
                            p.whole_input(&current),
                            p.mode,
                            p.dir.clone(),
                            p.typed_in(&current),
                        )
                    })
                });
                match from {
                    Some((input, mode, dir, typed)) => {
                        let rows = (self.mode, self.file_rows());
                        (carried(&input, Some((mode, dir)), self.spec.carry, rows), typed)
                    }
                    None => (current, true),
                }
            }
        };
        if text.is_empty() {
            return;
        }
        let input = match self.mode {
            Mode::File { .. } if !text.starts_with(['/', '~']) => {
                let dir = prompt::buffer::input(cx.editor(), self.prompt).unwrap_or_default();
                format!("{dir}{text}")
            }
            _ => text,
        };
        match prompt::buffer::set_input(cx, self.prompt, &input) {
            Ok(()) if typed => self.count_as_typed(),
            Ok(()) => {}
            Err(err) => {
                let why = "a child prompt cannot take its parent's input";
                tracing::warn!(target: "ned_complete", "{why}: {err}");
            }
        }
    }

    fn reveal_empty(&self, ed: &Editor) -> Reveal {
        if self.spec.empty_input != EmptyInput::Preselect {
            return Reveal::Active;
        }
        if self.spec.require_match
            && self.spec.refresh.is_none()
            && !self.live_choice()
            && let Some(count) = self.spec.source.choice_count()
            && (1..=max_rows(ed)).contains(&count)
        {
            Reveal::RowsOnly
        } else {
            Reveal::Hidden
        }
    }

    pub(crate) fn follow_input(&mut self, cx: &mut Cx<'_>) {
        if self.accepting {
            return;
        }
        cx.editor().flush(self.buffer);
        let Some(mut input) = prompt::buffer::input(cx.editor(), self.prompt) else {
            return;
        };
        if self.input.as_deref() == Some(input.as_str()) {
            return;
        }
        if self.spec.prefer_input.is_some() && matches!(self.lock, Some(Lock::Candidate { .. })) {
            self.lock = None;
        }
        self.invalidate_input();
        if let Some(tidied) = self.tidy(cx, &input) {
            input = tidied;
        }
        if let Some(filter) = self.take_refined(cx, &input) {
            input = filter;
        }
        let revealing = !self.eager && self.reveal == Reveal::Hidden;
        if self.eager {
            if self.reveal == Reveal::Hidden && input.is_empty() {
                self.reveal = self.reveal_empty(cx.editor());
            }
            self.seed = Some(input.clone());
        } else {
            self.count_as_typed();
            if self.narrowing_typed(cx, &input) {
                return;
            }
        }
        self.input = Some(input.clone());
        let (key, query, forced) = self.plan(cx.editor(), &input);
        self.query = query;
        match key {
            Some(key) if self.run.as_ref() != Some(&key) => self.schedule_run(cx, key, forced),
            // The input returned to the current query during the debounce. Keep that run's result or error.
            Some(_) => {
                self.cancel_restart();
                if !self.searching() {
                    self.stop_slow();
                }
            }
            None => {
                self.stop_run(cx);
                self.wait_for_input();
            }
        }
        if !self.expand_paths(cx) {
            self.send_query();
        }
        if revealing || self.reveal_waits || (self.shown.is_some() && !self.keep_page_on_edit()) {
            self.withhold_revealed_rows(cx);
        } else if self.shown.is_some() {
            // Give a local filter the usual chance to paint with the edit. If it
            // takes longer, the prompt still has a full page to display.
            self.hold_frame(cx);
        }
        self.render(cx);
    }

    /// Filtering the same feed and re-ranking a cached index can leave the last
    /// page painted until its replacement arrives. A new directory or debounced
    /// search must hide unrelated results. Only current rows can be acted on.
    fn keep_page_on_edit(&self) -> bool {
        !self.debouncing
            && (!self.shown_previous || self.mode == Mode::Async && self.spec.source.debounce().is_zero())
    }

    /// Withhold both the rows and their count until the first answer.
    fn withhold_revealed_rows(&mut self, cx: &mut Cx<'_>) {
        self.reveal_waits = self.debouncing || self.feed.as_ref().is_some_and(|feed| !feed.answered());
        if self.reveal_waits {
            self.hold_frame(cx);
        }
    }

    fn shows_rows(&self) -> bool {
        self.reveal != Reveal::Hidden && !self.reveal_waits
    }

    fn take_refined(&mut self, cx: &mut Cx<'_>, input: &str) -> Option<String> {
        if self.mode != Mode::Async {
            return None;
        }
        let (query, filter) = input::refined(input);
        let filter = filter?.to_owned();
        self.refine = Some(Refine::Frozen(query.to_owned()));
        if let Err(err) = prompt::buffer::set_input(cx, self.prompt, &filter) {
            tracing::warn!(target: "ned_complete", "a refined search cannot show its filter: {err}");
        }
        Some(filter)
    }

    pub(crate) fn whole_input(&self, typed: &str) -> String {
        match &self.refine {
            Some(Refine::Frozen(query)) => input::joined(query, typed),
            Some(Refine::Editing(filter)) => input::joined(typed, filter),
            None => typed.to_owned(),
        }
    }

    /// Search history records the query and filter together. Other prompts record the choice.
    pub(crate) fn recorded_input(&self, typed: &str, chosen: &str) -> String {
        match self.mode {
            Mode::Async => self.whole_input(typed),
            Mode::Plain | Mode::File { .. } => chosen.to_owned(),
        }
    }

    /// Thawing keeps the filter so the edited query can run under it again.
    pub(crate) fn refine(&mut self, cx: &mut Cx<'_>) -> Result<(), CmdError> {
        if self.mode != Mode::Async {
            return Err(CmdError::user("Only a search refines its query"));
        }
        let typed = prompt::buffer::input(cx.editor(), self.prompt).unwrap_or_default();
        let (refine, input) = match self.refine.take() {
            Some(Refine::Frozen(query)) => ((!typed.is_empty()).then_some(Refine::Editing(typed)), query),
            kept => {
                if typed.trim().is_empty() {
                    self.refine = kept;
                    return Err(CmdError::user("No query to refine"));
                }
                let filter = match kept {
                    Some(Refine::Editing(filter)) => filter,
                    _ => String::new(),
                };
                (Some(Refine::Frozen(typed)), filter)
            }
        };
        self.refine = refine;
        self.set_own_input(cx, &input);
        Ok(())
    }

    pub(crate) fn thaw(&mut self, cx: &mut Cx<'_>) -> bool {
        let input = match self.refine.take() {
            Some(Refine::Frozen(query)) => query,
            Some(Refine::Editing(_)) => prompt::buffer::input(cx.editor(), self.prompt).unwrap_or_default(),
            None => return false,
        };
        self.set_own_input(cx, &input);
        true
    }

    fn set_own_input(&mut self, cx: &mut Cx<'_>, input: &str) {
        if let Err(err) = prompt::buffer::set_input(cx, self.prompt, input) {
            tracing::warn!(target: "ned_complete", "a session cannot take its input: {err}");
        }
        // The input's own change finds the session busy.
        self.input = None;
        self.follow_input(cx);
    }

    fn wait_for_input(&mut self) {
        if self.mode != Mode::Async {
            return;
        }
        self.state = SearchState::Idle;
        self.failed_before = None;
        self.stop_slow();
    }

    fn path_split<'a>(&self, input: &'a str) -> (&'a str, &'a str) {
        let Answer::Files(paths) = &self.answer else {
            return ("", input);
        };
        let Some(at) = paths.separators(input).next_back() else {
            return ("", input);
        };
        let path = input[at + MANY_SEPARATOR.len_utf8()..].trim_start();
        input.split_at(input.len() - path.len())
    }

    fn tidy(&mut self, cx: &mut Cx<'_>, input: &str) -> Option<String> {
        if !matches!(self.mode, Mode::File { .. }) {
            return None;
        }
        let (before, path) = self.path_split(input);
        let old = self.input.as_deref().map(|old| self.path_split(old).1);
        let untidied = self
            .untidied
            .as_deref()
            .map(|untidied| self.path_split(untidied).1);
        let tidied = format!(
            "{before}{}",
            typed_tidy(old, untidied, path, self.spec.file_locations)?
        );
        if !option::<bool>(cx.editor(), PROMPT_FILE_TIDY.name).unwrap_or(true) {
            return None;
        }
        prompt::buffer::set_input(cx, self.prompt, &tidied).ok()?;
        self.untidied = Some(input.to_owned());
        Some(tidied)
    }

    fn field<'a>(&self, input: &'a str) -> (&'a str, &'a str) {
        if matches!(self.answer, Answer::Files(_)) {
            return self.path_split(input);
        }
        let (before, value) = values_split(input, self.spec.separator);
        input.split_at(before.len() + self.spec.source.field_start(value))
    }

    /// Return the run key, local filter and whether a frozen query bypasses the usual minimum length.
    fn plan(&self, ed: &Editor, full: &str) -> (Option<RunKey>, String, bool) {
        let (input, suffix) = self.location_parts(full);
        // Project rows are relative to the search directory. A pasted absolute location matches them too.
        let path = Path::new(input);
        let location_buffer = if !suffix.is_empty()
            && self.spec.source.name() == crate::pickers::buffers::NAME
            && path.parent().is_some_and(|dir| !dir.as_os_str().is_empty())
        {
            crate::pickers::buffers::location_buffer(ed, &self.dir, full)
        } else {
            None
        };
        let name = if location_buffer.is_some() {
            Cow::Borrowed("")
        } else if suffix.is_empty() {
            Cow::Borrowed(input)
        } else if matches!(self.spec.paths, Some(PathForm::Abbreviated)) && path.is_absolute() {
            Cow::Owned(abbreviate(path))
        } else if self.spec.source.name() == crate::pickers::fd::NAME {
            match path.strip_prefix(&self.dir) {
                // Quote a pasted filename before fd interprets it as a search pattern.
                Ok(relative) => Cow::Owned(input::seed(&ned_platform::path::shown(relative))),
                Err(_) => ned_platform::path::shown(path),
            }
        } else if self.mode == Mode::Plain {
            let path = if self.spec.paths.is_none() {
                path.strip_prefix(&self.dir).unwrap_or(path)
            } else {
                path
            };
            ned_platform::path::shown(path)
        } else {
            Cow::Borrowed(input)
        };
        let input = name.as_ref();
        let key = |async_part: Arc<str>, options: Vec<Arc<str>>, paths: Vec<PathBuf>| RunKey {
            async_part,
            options,
            location_buffer,
            paths,
            narrow: self.narrow,
        };
        match self.mode {
            Mode::Plain => (
                Some(key(Arc::from(""), Vec::new(), vec![self.dir.clone()])),
                self.field(input).1.to_owned(),
                false,
            ),
            Mode::File { .. } => {
                let file = FileInput::parse(self.path_split(input).1, Style::HOST);
                let dir = file_of(file.directory, &self.dir);
                // Keep the spelling in the key. `/` offers remote methods even when `C:/` lists the same folders.
                (
                    Some(key(Arc::from(file.directory), Vec::new(), vec![dir])),
                    file.field.to_owned(),
                    false,
                )
            }
            Mode::Async => {
                let forced = matches!(self.refine, Some(Refine::Frozen(_)));
                let source = self.spec.source.as_ref();
                let parsed = source_input(source, &self.whole_input(input));
                let minimum = if forced { 1 } else { self.spec.min_query_chars };
                let ready = source.literal_query()
                    || parsed.async_part.chars().take(minimum).count() == minimum
                    || source.runs_on_options(&parsed.options);
                let run = ready.then(|| {
                    key(
                        Arc::clone(&parsed.async_part),
                        self.run_options(&parsed.options),
                        vec![self.dir.clone()],
                    )
                });
                (run, parsed.filter.to_string(), forced)
            }
        }
    }

    fn run_options(&self, typed: &[Arc<str>]) -> Vec<Arc<str>> {
        let implied = match self.layout() {
            Layout::Inline => self.spec.inline_options.as_slice(),
            Layout::List | Layout::Picker | Layout::Float => &[],
        };
        implied.iter().chain(typed).cloned().collect()
    }

    fn planned(&self, ed: &Editor) -> Option<RunKey> {
        self.plan(ed, self.input.as_deref().unwrap_or_default()).0
    }

    fn schedule_run(&mut self, cx: &mut Cx<'_>, key: RunKey, forced: bool) {
        self.cancel_restart();
        // Cancel literal queries immediately to avoid queuing server requests. Keep tool searches
        // running through the debounce in case the edit is undone.
        if self.mode == Mode::Async
            && self.spec.source.literal_query()
            && self.feed.as_ref().is_some_and(|feed| !feed.ended())
        {
            self.replace_feed(None);
            self.run = None;
        }
        let debounce = self.spec.source.debounce();
        let immediate = self.mode != Mode::Async || self.eager || forced || debounce.is_zero();
        let wait = if immediate { Duration::ZERO } else { debounce };
        self.watch_slow(cx, wait + SLOW_SEARCH);
        if immediate {
            self.start_run(cx, key);
            return;
        }
        self.debouncing = true;
        let at = cx.services().clock.now() + debounce;
        let id = self.id;
        self.restart = Some(cx.spawn(TaskScope::Detached, "complete.debounce", move |core| {
            Box::pin(async move {
                core.sleep_until(at).await;
                let _ = core.update(|cx| {
                    with_session(cx, id, |cx, s| {
                        s.restart = None;
                        s.debouncing = false;
                        // The user may have undone the edit during the debounce.
                        if s.planned(cx.editor()).as_ref() == Some(&key) {
                            s.start_run(cx, key);
                            s.send_query();
                        }
                        // A cancelled restart can leave no run to wake waiting commands.
                        s.release();
                        s.render(cx);
                    })
                });
            })
        }));
    }

    fn cancel_restart(&mut self) {
        self.debouncing = false;
        if let Some(task) = self.restart.take() {
            task.cancel();
        }
    }

    fn searching(&self) -> bool {
        self.debouncing || self.state == SearchState::Running
    }

    fn start_run(&mut self, cx: &mut Cx<'_>, key: RunKey) {
        self.cancel_restart();
        self.partial = None;
        let Some((mut feed, sink)) = self.new_feed(cx) else {
            self.stop_run(cx);
            return;
        };
        if let Some(Lock::Candidate { text, .. }) = &self.lock {
            feed.watch(Arc::clone(text));
        }
        self.run_all_paths = self.needs_all_paths();
        let req = SourceRequest {
            all_files: self.run_all_paths,
            failure: None,
            pending_files: (self.spec.source.name() == crate::pickers::fd::NAME
                && self.spec.sort == SortOrder::Store)
                .then(|| feed.pending_files()),
            picker: Some(self.id),
            input: Arc::clone(&key.async_part),
            options: key.options.iter().cloned().collect(),
            dir: key.dir(),
            paths: key.paths.iter().cloned().collect(),
            ignore: ignore_mode(&key.options),
            cancel: feed.cancel(),
        };
        let source = Rc::clone(&self.spec.source);
        if self.mode == Mode::Async || source.reading().is_some() {
            if let SearchState::Failed(why) = &self.state {
                self.failed_before = Some(Arc::clone(why));
            }
            self.state = SearchState::Running;
            if self.slow_timer.is_none() {
                // Runs started without typing have no debounce.
                self.watch_slow(cx, SLOW_SEARCH);
            }
        }
        self.wsl_listing = match self.mode {
            Mode::File { .. } => hosts::WslListing::at(&req.dir),
            _ => None,
        };
        if self.command_view.is_some() {
            crate::pickers::mx::start(cx, self.prompt, source, self.narrow, req, sink);
        } else {
            start_source(cx, &source, self.narrow, req, sink);
        }
        self.replace_feed(Some(feed));
        self.run = Some(key);
        if self.wsl_listing.is_some() {
            self.withhold_revealed_rows(cx);
        }
    }

    /// A one-shot listing normally waits for the source to finish before answering.
    fn new_feed(&self, cx: &mut Cx<'_>) -> Option<(Feed, CandidateSink)> {
        let pool = match pool(cx) {
            Ok(pool) => pool,
            Err(err) => {
                cx.editor().report_error("completion", &err);
                return None;
            }
        };
        let sort = self.spec.sort;
        let ranks = (sort == SortOrder::History).then(|| history::frecency_ranks(&cx.services().store));
        let paths = matches!(self.category, Category::File | Category::Directory);
        let parts = !self.spec.source.narrowing().is_empty();
        let config = PatternConfig {
            // A switcher's files and file buffers are paths among its candidates.
            paths: paths || parts || self.category == Category::Buffer,
            ranked_buckets: sort == SortOrder::Depth,
            ..input::pattern_config(cx.editor())
        };
        // A stream can be caught up with no hits while it waits for the next batch.
        // Selection readiness is decided separately, when the user accepts a row.
        let streaming = self.mode == Mode::Async || self.spec.source.streams_rows();
        let one_shot = !streaming && self.spec.source.reading().is_none();
        match Feed::start(cx, self.id, pool, config, sort, ranks, one_shot) {
            Ok((feed, sink)) => Some((feed.of(paths, parts, !streaming), sink)),
            Err(err) => {
                cx.editor().report_error("completion", &err);
                None
            }
        }
    }

    fn replace_feed(&mut self, feed: Option<Feed>) {
        self.progress_label = None;
        self.ordered = None;
        let old = std::mem::replace(&mut self.feed, feed);
        if self.mode == Mode::Async
            && let Some(old) = &old
        {
            old.cancel().cancel();
        }
        // Keep the feed that owns the visible rows even if several runs start before one answers.
        if !self.shown_previous {
            self.previous = old.filter(|_| self.shown.is_some());
            self.shown_previous = self.previous.is_some();
        }
    }

    /// If the directory lists nothing, try each component as a prefix (`~/s/l/` → `~/src/lib/`).
    fn start_partial(&mut self, cx: &mut Cx<'_>) {
        let Mode::File { dir_only, .. } = self.mode else {
            return;
        };
        let input = self.input.clone().unwrap_or_default();
        let dir_part = FileInput::parse(self.path_split(&input).1, Style::HOST)
            .directory
            .to_owned();
        let Some((feed, sink)) = self.new_feed(cx) else {
            return;
        };
        let req = SourceRequest {
            all_files: true,
            failure: None,
            pending_files: None,
            picker: Some(self.id),
            input: Arc::from(""),
            options: Arc::from([]),
            dir: self.dir.clone(),
            paths: Arc::from([self.dir.clone()]),
            ignore: ned_search::walk::IgnoreMode::Standard,
            cancel: feed.cancel(),
        };
        let source: Rc<dyn Source> = Rc::new(partial::PartialSource::new(&dir_part, dir_only));
        start_source(cx, &source, None, req, sink);
        self.replace_feed(Some(feed));
        self.partial = Some(dir_part);
        self.send_query();
    }

    fn needs_partial(&self) -> bool {
        matches!(self.mode, Mode::File { .. })
            && self.wsl_listing.is_none()
            && self.partial.is_none()
            && self
                .feed
                .as_ref()
                .is_some_and(|f| f.ended() && f.shared().pushed.get() == 0)
            && self.run.as_ref().is_some_and(|run| {
                !run.async_part.is_empty()
                    && ned_platform::path::prompt_root_in(&run.async_part, Style::HOST).is_none()
            })
    }

    fn stop_run(&mut self, cx: &mut Cx<'_>) {
        self.cancel_restart();
        self.reveal_waits = false;
        self.stop_slow();
        self.progress_label = None;
        self.run = None;
        self.feed = None;
        self.ordered = None;
        self.previous = None;
        self.partial = None;
        self.shown = None;
        self.shown_previous = false;
        self.refreshing = false;
        self.failed_before = None;
        self.listing_failed = None;
        self.selected = None;
        self.lock = None;
        self.order = None;
        self.first = 0;
        self.release();
        self.preview_current(cx);
    }

    /// Keep the previous folder's filter until the new listing arrives. Applying an empty field
    /// after `//wsl.localhost/` would briefly show the entire previous folder.
    fn send_query(&self) {
        let file = matches!(self.mode, Mode::File { .. });
        let rules = if !file && let Some(input) = self.location_input() {
            let names = ned_core::files::location::interpretations(Path::new(input)).flat_map(|(name, _)| {
                let absolute = ned_core::files::visit::resolve_path(&self.dir, name);
                [
                    ned_platform::path::relative(&self.dir, &absolute),
                    abbreviate(&absolute),
                    ned_platform::path::shown(name).into_owned(),
                ]
            });
            PostRules::front(names.chain(self.spec.default.as_deref().map(str::to_owned)))
        } else {
            PostRules::input_first(&self.query, file, self.spec.default.as_deref())
        }
        .before(self.spec.source.description_delimiter())
        .keep_duplicates(self.category == Category::Location);
        if let Some(feed) = &self.feed {
            feed.set_query(&self.query, rules.clone());
        }
        if let Some(feed) = &self.ordered {
            feed.set_query(&self.query, rules.clone());
        }
        if self.shown_previous
            && !self.refreshing
            && !file
            && !self.keep_page_on_edit()
            && self.run.as_ref().is_none_or(|run| run.location_buffer.is_none())
            && let Some(previous) = &self.previous
        {
            previous.set_query(&self.query, rules);
        }
    }

    fn matched(&mut self, cx: &mut Cx<'_>, shared: &Rc<FeedShared>) {
        self.held = self.held.max(self.run_rows());
        let settling = self.ordered.as_ref().is_some_and(|f| f.owns(shared));
        let current = settling || self.feed.as_ref().is_some_and(|f| f.owns(shared));
        let snapshot = match self.feed_of(shared) {
            Some(feed) => feed.fresh_snapshot(),
            None => return,
        };
        let Some(snapshot) = snapshot else {
            self.release();
            return;
        };
        // Replace a complete page in one step, even if its source delivers several batches.
        if self.refreshing && (!current || !snapshot.is_complete()) {
            return;
        }
        if settling {
            if !snapshot.is_complete() {
                return;
            }
            self.feed = self.ordered.take();
        }
        if current {
            // Indexed paths carry the cut flag on the final batch instead of a separate report.
            if self.expand_paths(cx) {
                self.render(cx);
                return;
            }
            if (self.wsl_listing.is_some() || self.command_view.is_some()) && !shared.answered() {
                return;
            }
            // A new search or a new filter on a running search may only match a later batch.
            // Leave the old page visible and non-actionable until then or a final empty result.
            if snapshot.is_empty()
                && !snapshot.is_complete()
                && (self.shown_previous
                    || self.is_async() && self.shown.as_ref().is_some_and(|s| s.epoch() != snapshot.epoch()))
            {
                self.release();
                return;
            }
            // The source can close while the matcher is still filtering its rows.
            if snapshot.is_complete() {
                self.search_ended();
            }
            let failed = self
                .listing_failed
                .as_ref()
                .is_some_and(|(token, _)| self.feed.as_ref().is_some_and(|f| f.cancel().same(token)));
            if failed && snapshot.is_empty() && self.shown_previous {
                // A failed replacement cannot validate a submit against the old page.
                self.reveal_waits = false;
                if std::mem::take(&mut self.refreshing) {
                    self.submit = None;
                }
                self.release();
                self.render(cx);
                return;
            }
            if !failed {
                self.listing_failed = None;
            }
            self.previous = None;
            let keep_page = std::mem::take(&mut self.refreshing)
                || !self.shown_previous && self.shown.as_ref().is_some_and(|s| s.epoch() == snapshot.epoch());
            self.shown_previous = false;
            self.failed_before = None;
            // During the debounce these rows still answer an earlier input.
            self.reveal_waits &= self.debouncing;
            presenter::chips::publish_counts(cx.editor(), self.prompt);
            self.show(cx, snapshot, keep_page);
            if !failed && self.needs_partial() {
                self.start_partial(cx);
            }
            self.release();
        } else if self.shown_previous && !self.keep_page_on_edit() {
            let same = self.shown.as_ref().is_some_and(|s| s.epoch() == snapshot.epoch());
            self.show(cx, snapshot, same);
        }
    }

    pub(crate) fn when_answered(&mut self, need: WaitFor) -> Option<Waiting> {
        if self.can_act() && (need == WaitFor::Rows || self.selection_ready()) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        self.waiters.push((need, tx));
        // Navigation can fall back to visible rows. A selection must answer this input.
        let limit = match (
            need,
            self.mode,
            self.spec.source.literal_query(),
            self.spec.require_match,
        ) {
            (WaitFor::Rows, Mode::Async, true, true) => Some(self.spec.source.debounce() + SLOW_SEARCH),
            (WaitFor::Rows, Mode::Async, false, _) => Some(self.spec.source.debounce() + FRAME),
            _ => None,
        };
        Some(Waiting { answer: rx, limit })
    }

    /// Recheck the prompt and its rows after a wait, including a timeout or a new batch.
    pub(crate) fn ready_for_action(&mut self, cx: &mut Cx<'_>, revision: ActionRevision, all: bool) -> bool {
        if !self.focused(cx.editor()) {
            return false;
        }
        self.follow_input(cx);
        self.input_revision == revision.input
            && !self.shown_previous
            && self.error().is_none()
            && !self.awaiting_search()
            && self.can_act()
            && if all {
                self.settled()
            } else {
                self.selection_ready() && self.same_selection(&revision)
            }
    }

    /// A later batch can promote an exact value ahead of an automatic partial match.
    fn selection_ready(&self) -> bool {
        if self.awaiting_search() {
            return false;
        }
        let file = matches!(self.mode, Mode::File { .. });
        if (!file && !self.spec.source.streams_rows())
            || self.query.is_empty()
            || self.lock.is_some()
            || self.settled()
        {
            return true;
        }
        if file {
            if let Some(names) = self.feed.as_ref().and_then(|feed| feed.file_names)
                && self.shown.as_ref().is_some_and(|rows| rows.items() == names)
            {
                return true;
            }
            return self.insertion_candidate().is_some_and(|candidate| {
                let name = self.spec.source.completion(candidate);
                name.strip_suffix('/').unwrap_or(name) == self.query
            });
        }
        // The query omits the suffix. A later Git status row can match the full name literally.
        let exact = match self.location_input() {
            Some(input) => input,
            None if self.category == Category::File || self.spec.source.description_delimiter().is_some() => {
                &self.query
            }
            None => return true,
        };
        self.current()
            .is_some_and(|c| self.spec.source.completion(c) == exact)
    }

    fn can_act(&self) -> bool {
        !self.debouncing
            && !self.refreshing
            && self.feed.as_ref().is_none_or(|feed| {
                (feed.answered()
                    && (feed.ended()
                        || !self.spec.source.streams_rows()
                        || !self.rows().is_empty()
                        || self.query.is_empty()))
                    || (!self.shown_previous
                        && self.spec.source.listing_files().is_some()
                        && self
                            .shown
                            .as_ref()
                            .is_some_and(|s| !s.is_empty() && s.epoch() == feed.shared().waiting.get()))
            })
    }

    /// The first match can answer a submission, but an empty batch is conclusive only at the end.
    pub(crate) fn awaiting_search(&self) -> bool {
        self.mode == Mode::Async
            && (self.debouncing
                || self.feed.as_ref().is_some_and(|feed| {
                    self.shown_previous
                        || self.shown.as_ref().is_none_or(|rows| {
                            !feed.matches_epoch(rows) || (rows.is_empty() && !rows.is_complete())
                        })
                }))
    }

    pub(crate) fn input_revision(&self) -> u64 {
        self.input_revision
    }

    pub(crate) fn action_revision(&self) -> ActionRevision {
        // After an edit, Return intentionally waits for the *new* input's answer.
        let row = if self.refreshing { self.current() } else { None };
        ActionRevision {
            input: self.input_revision,
            key: row.and_then(|c| c.key.clone()),
            buffer: row.and_then(target_buffer),
            clicked: None,
        }
    }

    pub(crate) fn click_revision(&self, row: render::RowId) -> ActionRevision {
        let mut revision = self.action_revision();
        // A refresh replaces the feed. Only a stable target can follow it to a new row.
        if revision.key.is_none() && revision.buffer.is_none() {
            revision.clicked = Some(row);
        }
        revision
    }

    fn same_selection(&self, revision: &ActionRevision) -> bool {
        let row = self.current();
        revision
            .key
            .as_ref()
            .is_none_or(|key| row.and_then(|c| c.key.as_ref()) == Some(key))
            && revision
                .buffer
                .is_none_or(|b| row.and_then(target_buffer) == Some(b))
    }

    pub(crate) fn can_accept(&self, revision: &ActionRevision) -> bool {
        self.input_revision == revision.input
            && self.can_submit()
            && self.same_selection(revision)
            && revision
                .clicked
                .is_none_or(|row| self.selected == Some(row.index) && self.current_row(row))
    }

    fn focused(&self, ed: &Editor) -> bool {
        !self.accepting
            && self.suspended.is_none()
            && ed.focused_frame() == Some(self.frame)
            && prompt::buffer::innermost(ed, self.frame) == Some(self.prompt)
            && ed.focused_view(self.frame) == Some(self.view)
    }

    pub(crate) fn export_current(&mut self, cx: &mut Cx<'_>, revision: u64) -> bool {
        if !self.focused(cx.editor()) {
            return false;
        }
        self.follow_input(cx);
        self.input_revision == revision
            && !self.debouncing
            && self.settled()
            && self.feed.as_ref().is_none_or(|f| !f.cancel().is_cancelled())
    }

    fn invalidate_input(&mut self) {
        self.refreshing = false;
        self.input_revision += 1;
        if matches!(self.lock, Some(Lock::Candidate { until_edit: true, .. })) {
            self.lock = None;
        }
        self.submit = None;
        self.waiters.retain(|(need, _)| *need == WaitFor::Rows);
        self.whole_waiters.clear();
    }

    fn can_submit(&self) -> bool {
        if self.is_async() {
            return !self.awaiting_search();
        }
        // A typed path can be submitted without waiting for a better match.
        let typed_path = matches!(self.mode, Mode::File { .. }) && self.selected.is_none();
        self.can_act() && (typed_path || self.selection_ready())
    }

    pub(crate) fn when_selectable(&mut self, revision: &ActionRevision) -> Option<oneshot::Receiver<()>> {
        if revision.input != self.input_revision || self.can_submit() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        self.submit = Some(tx);
        Some(rx)
    }

    pub(crate) fn when_settled(&mut self, cx: &mut Cx<'_>) -> oneshot::Receiver<Result<Settled, CmdError>> {
        let (tx, rx) = oneshot::channel();
        self.whole_waiters.push(tx);
        if self.expand_paths(cx) {
            self.render(cx);
        }
        self.release();
        rx
    }

    fn paged_files(&self) -> bool {
        matches!(
            self.spec.source.name(),
            crate::pickers::fd::NAME | crate::pickers::locate::NAME
        )
    }

    pub(crate) fn export_needs_wait(&self) -> bool {
        self.paged_files()
            && (self.debouncing
                || !self.settled()
                || self.feed.as_ref().is_some_and(|f| f.shared().cut.get()))
    }

    fn needs_all_paths(&self) -> bool {
        self.paged_files() && (self.refine.is_some() || !self.whole_waiters.is_empty())
    }

    /// Keep an uncut run across filter edits. Bulk readers can request an uncapped
    /// search while the first page is still arriving.
    fn expand_paths(&mut self, cx: &mut Cx<'_>) -> bool {
        if !self.run_all_paths
            && self.needs_all_paths()
            && !self.debouncing
            && self
                .feed
                .as_ref()
                .is_some_and(|f| f.shared().cut.get() || (!self.whole_waiters.is_empty() && !f.ended()))
            && !matches!(self.state, SearchState::Failed(_))
            && let Some(run) = self.run.clone()
        {
            self.start_run(cx, run);
            self.send_query();
            return true;
        }
        false
    }

    /// A failed search can leave the previous query's rows on screen.
    pub(crate) fn settled_answer(&self) -> Result<Settled, CmdError> {
        if self.suspended.is_some() || self.feed.as_ref().is_some_and(|f| f.cancel().is_cancelled()) {
            return Err(CmdError::Cancelled);
        }
        if self.debouncing || !self.settled() {
            return Err(CmdError::user("The search is still running"));
        }
        if let Some(why) = self.error() {
            return Err(CmdError::user(why.clone()));
        }
        if self.shown_previous {
            return Err(CmdError::user("The file listing is incomplete"));
        }
        Ok(Settled {
            rows: self.matching(),
            cut: self.shown_feed().is_some_and(|f| f.shared().cut.get()),
        })
    }

    fn matcher_answered(&self) -> bool {
        self.feed.as_ref().is_none_or(Feed::matcher_answered)
    }

    fn release(&mut self) {
        if self.submit.is_some()
            && self.can_submit()
            && let Some(waiter) = self.submit.take()
        {
            let _ = waiter.send(());
        }
        if !self.whole_waiters.is_empty() && !self.debouncing && self.settled() {
            for waiter in std::mem::take(&mut self.whole_waiters) {
                let _ = waiter.send(self.settled_answer());
            }
        }
        if !self.waiters.is_empty() && self.can_act() {
            let ready = self.selection_ready();
            for (_, waiter) in self
                .waiters
                .extract_if(.., |(need, _)| ready || *need == WaitFor::Rows)
            {
                let _ = waiter.send(());
            }
        }
    }

    fn show(&mut self, cx: &mut Cx<'_>, snapshot: Arc<MatchSnapshot>, keep: bool) {
        if !keep {
            // A search restarted after suspension should reopen at the same scroll position.
            self.first = self.restore_first.take().unwrap_or(0);
        }
        if let Some(old) = self.shown.replace(snapshot) {
            ned_base::defer_drop(old);
        }
        self.reorder();
        self.selected = match self.relocate() {
            Some(selected) => selected,
            None => {
                // Wait for the full result before releasing a `show_more` lock.
                let waits = matches!(self.lock, Some(Lock::Candidate { item: None, .. }))
                    && (self.shown_previous
                        || !self.shown.as_deref().is_some_and(MatchSnapshot::is_complete));
                if !waits {
                    self.lock = None;
                }
                let preselect = option::<Arc<str>>(cx.editor(), PROMPT_PRESELECT.name);
                self.preselect(cx.editor(), preselect.as_deref())
            }
        };
        self.render(cx);
    }

    /// `Some(None)` locks the input. `None` means no lock or a missing candidate.
    fn relocate(&mut self) -> Option<Option<usize>> {
        let (text, item, hint, buffer, until_edit) = match self.lock.as_ref()? {
            Lock::Input => return self.input_ok().then_some(None),
            Lock::Candidate {
                until_edit,
                text,
                item,
                row,
                buffer,
            } => (Arc::clone(text), item.clone(), *row, *buffer, *until_edit),
        };
        let feed = self.shown_feed()?;
        let snapshot = self.shown.as_deref()?;
        let id = match item {
            Some((shared, id)) if feed.owns(&shared) => id,
            _ if buffer.is_some() => feed.buffer_item(buffer?)?,
            // Try the old `… more` row first. Its replacement can have the same text as an earlier row.
            None => match snapshot.row(hint) {
                Some(at) if !self.shown_previous && at.text == &*text => at.id,
                _ if self.shown_previous || !snapshot.is_complete() => return None,
                _ => feed.watched(&text)?,
            },
            Some(_) => feed.watched(&text)?,
        };
        let candidate = feed.candidate(id)?;
        let text = Arc::clone(&candidate.text);
        let in_order = feed.in_item_order();
        let row = if self.spec.sort == SortOrder::Groups || candidate.bucket != u32::MAX {
            if snapshot.row(hint).is_some_and(|r| r.id == id) {
                Some(hint)
            } else {
                (0..snapshot.len()).find(|&k| snapshot.row(k).is_some_and(|r| r.id == id))
            }
        } else {
            render::row_of(snapshot, (id, &text), hint, in_order).or_else(|| {
                // Paths whose names match come before those that match by path: each part keeps store order.
                snapshot.runs().find_map(|(first, run)| {
                    render::row_of(&run, (id, &text), hint.saturating_sub(first), in_order).map(|k| first + k)
                })
            })
        }?;
        let shared = Rc::clone(feed.shared());
        let shown = self.order.map_or(row, |order| order.position(row));
        self.lock = Some(Lock::Candidate {
            until_edit,
            text,
            buffer,
            item: Some((shared, id)),
            row,
        });
        Some(Some(shown))
    }

    /// A rotation of 0 restores the original order.
    pub(crate) fn rotate(&mut self, cx: &mut Cx<'_>, n: isize, reverse: bool) {
        let (Some(snapshot), Some(feed)) = (self.shown.as_deref(), self.shown_feed()) else {
            return;
        };
        let rows = Rows::new(Some(snapshot), Some(feed), None);
        let start = self.order.map_or(0, |order| order.offset());
        let Some(next) = render::rotate_group(&rows, feed, start, n, reverse) else {
            return;
        };
        self.lead = rows.get(next).filter(|_| n != 0).and_then(|c| c.group.clone());
        self.reorder();
        self.lock = None;
        self.unselected = false;
        self.selected = Some(0);
        self.first = 0;
        self.render(cx);
    }

    fn reorder(&mut self) {
        self.order = match (&self.lead, self.shown.as_deref(), self.shown_feed()) {
            (Some(lead), Some(snapshot), Some(feed)) => {
                let start = render::lead_start(snapshot, feed, lead);
                (start > 0).then(|| GroupOrder::new(start, snapshot.len()))
            }
            _ => None,
        };
    }

    /// A typed directory can answer the prompt. An untouched starting directory may only tell us where to look.
    fn preselect(&self, ed: &Editor, how: Option<&str>) -> Option<usize> {
        if self.reveal != Reveal::Active || self.unselected {
            return None;
        }
        let len = self.rows().len();
        if self.spec.empty_input != EmptyInput::Preselect
            && self.input.as_deref().unwrap_or_default().is_empty()
        {
            return (len > 0).then_some(0);
        }
        if self.default_missing() {
            return None;
        }
        if self.submits_input(ed, None) {
            return None;
        }
        if self.spec.source.first_is_default() && self.input.as_deref().unwrap_or_default().is_empty() {
            return (len > 0).then_some(0);
        }
        let directory = matches!(self.mode, Mode::File { .. }) && self.query.is_empty();
        let input = match how {
            Some("prompt") => self.input_ok(),
            Some("directory") => directory,
            _ => directory && (self.seed_answers() || self.input != self.seed),
        };
        (len > 0 && !input).then_some(0)
    }

    fn seed_answers(&self) -> bool {
        matches!(
            self.mode,
            Mode::File {
                seed_answers: true,
                ..
            }
        )
    }

    pub(crate) fn input_ok(&self) -> bool {
        !self.spec.require_match || self.default_missing()
    }

    /// Leave the input selected so accepting an empty prompt can use a default outside the list.
    fn default_missing(&self) -> bool {
        self.input.as_deref().unwrap_or_default().is_empty()
            && self.spec.default.as_ref().is_some_and(|d| !d.is_empty())
            && self.default_candidate().is_none()
    }

    pub(crate) fn reveal_choices(&mut self, cx: &mut Cx<'_>) -> bool {
        if self.reveal == Reveal::Active || !self.spec.reveal_on_submit {
            return false;
        }
        self.select(cx, Some(0));
        prompt::buffer::require_display(cx.editor(), self.prompt);
        true
    }

    /// `prompt.submit` can validate names omitted from the list, such as a hidden command.
    pub(crate) fn input_decides(&self) -> bool {
        self.input_ok() || self.reveal != Reveal::Active || self.checks_input && self.rows().is_empty()
    }

    pub(crate) fn select(&mut self, cx: &mut Cx<'_>, selected: Option<usize>) {
        self.ordered = None;
        self.count_as_typed();
        let len = self.rows().len();
        self.selected = selected.filter(|_| len > 0).map(|k| k.min(len - 1));
        self.lock = match self.selected {
            Some(k) => self.lock_on(k, false),
            None => self.input_ok().then_some(Lock::Input),
        };
        self.render(cx);
    }

    fn lock_on(&mut self, k: usize, until_edit: bool) -> Option<Lock> {
        let row = self.order.map_or(k, |order| order.row(k));
        let feed = self.shown_feed()?;
        let id = self.shown.as_deref()?.row(row)?.id;
        let candidate = feed.candidate(id)?;
        let text = Arc::clone(&candidate.text);
        let buffer = target_buffer(candidate);
        let shared = Rc::clone(feed.shared());
        if self.shown_previous
            && let Some(current) = &mut self.feed
        {
            current.watch(Arc::clone(&text));
        }
        Some(Lock::Candidate {
            until_edit,
            text,
            buffer,
            item: Some((shared, id)),
            row,
        })
    }

    pub(crate) fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub(crate) fn rows_current(&self) -> bool {
        self.shows_rows()
            && (!self.shown_previous || self.refreshing)
            && !self.debouncing
            && self
                .shown_feed()
                .zip(self.shown.as_deref())
                .is_some_and(|(feed, rows)| feed.matches_epoch(rows))
    }

    pub(crate) fn current_row(&self, row: render::RowId) -> bool {
        self.rows_current() && self.rows().entry(row.index).is_some_and(|(id, _)| id == row)
    }

    pub(crate) fn shows_bottom_up(&self, ed: &Editor) -> bool {
        self.layout() == Layout::List && lists_bottom_up(ed)
    }

    pub(crate) fn page(&self, cx: &mut Cx<'_>) -> usize {
        self.presenter
            .as_ref()
            .map_or(1, |p| p.measure(cx, self.narrowed_name().as_deref()).0)
            .max(1)
    }

    pub(crate) fn render(&mut self, cx: &mut Cx<'_>) {
        if self.suspended.is_some() {
            return;
        }
        // Lay out the prompt first so the list leaves room for wrapped input.
        let shadow = self.file_shadow();
        self.decorate(cx, shadow.clone());
        let layout = self.layout();
        let narrowed = self.narrowed_name();
        let (height, card) = self
            .presenter
            .as_ref()
            .map_or((1, None), |p| p.measure(cx, narrowed.as_deref()));
        let groups = self.presenter.as_ref().is_some_and(Presenter::groups);
        let titles = option::<Arc<str>>(cx.editor(), PROMPT_GROUP_TITLES.name);
        let titles = if self.spec.source.titles_sections() {
            GroupTitles::Always
        } else {
            GroupTitles::named(titles.as_deref().unwrap_or("never"))
        };
        let strip = self.category == Category::Location;
        let footer = match layout {
            Layout::Inline => Vec::new(),
            _ => self.spec.source.footer(cx.editor(), self.current()),
        };
        let height = render::candidate_height(height, footer.len(), !self.rows().is_empty());
        let titled = groups && self.scroll_titled(height, strip, titles);
        let count = self.count();
        let annotate = self.shows_annotations();
        let note = self.note();
        let count_face = self.count_face_id(cx.editor());
        let retained = self.shows_rows() && self.shown.is_some() && !self.rows_current();
        let waiting =
            self.awaiting_search() || (self.slow && (self.shown_previous || self.failed_before.is_some()));
        let dimmed = (waiting && !self.refreshing && (self.slow || !retained)) || self.stale_rows().is_some();
        let mut presenter = self.presenter.take();
        if let Some(presenter) = &mut presenter {
            let rows = if self.shows_rows() {
                self.rows()
            } else {
                Rows::new(None, None, None)
            };
            let model = Model {
                footer,
                keep_label: self.progress_label.is_some(),
                rows: rows.titled(titled).dimmed(dimmed).noted(note.as_deref()),
                selected: self.selected,
                first: self.first,
                count: &count,
                count_face,
                label: self.label(),
                input: self.input.as_deref().unwrap_or_default(),
                shadow,
                narrowed: narrowed.as_deref(),
                annotate,
                strip_groups: strip,
                group_paths: self.spec.group_paths,
                category: &self.category,
                icons: self.spec.icons,
                settled: self.settled(),
            };
            presenter.render(cx, &model, card);
        }
        self.presenter = presenter;
        // Keep the preview too. A previous feed's positions cannot be resolved
        // against the new run, which would clear the pane between keystrokes.
        if !retained {
            self.preview_current(cx);
        }
        if self.feed.as_ref().is_none_or(Feed::answered) {
            self.release_frame(cx);
        }
    }

    /// Hold the frame so the input and first rows appear together. The timeout starts at the end of this turn.
    fn hold_frame(&mut self, cx: &mut Cx<'_>) {
        if self.mode == Mode::Async
            || self.frame_held
            || self.reveal == Reveal::Hidden
            || self.feed.as_ref().is_none_or(Feed::answered)
        {
            return;
        }
        cx.gate().hold_frame(self.prompt, SLOW_SEARCH);
        self.frame_held = true;
    }

    fn settled(&self) -> bool {
        self.feed
            .as_ref()
            .is_none_or(|feed| feed.ended() && feed.answered())
    }

    fn release_frame(&mut self, cx: &mut Cx<'_>) {
        if std::mem::take(&mut self.frame_held) {
            cx.gate().release_frame(self.prompt);
        }
    }

    /// Recheck automatic titles after scrolling. The space taken by titles can leave only one group visible.
    fn scroll_titled(&mut self, height: usize, strip: bool, titles: GroupTitles) -> bool {
        let rows = self.rows();
        let len = rows.len();
        let untitled = presenter::scroll(self.first, self.selected, len, height, |from, to| to - from);
        if !render::shows_titles(&rows, untitled..untitled + height, strip, titles) {
            self.first = untitled;
            return false;
        }
        let rows = rows.titled(true);
        let first = presenter::scroll(self.first, self.selected, len, height, |from, to| {
            rows.lines(from, to)
        });
        let titled = render::shows_titles(
            &rows,
            first..first + render::fitting(&rows, first, height),
            strip,
            titles,
        );
        self.first = first;
        titled
    }

    fn layout(&self) -> Layout {
        self.presenter
            .as_ref()
            .map_or(self.base_layout, Presenter::layout)
    }

    /// In a picker, the preview supplies details for files, buffers and multi sources.
    fn shows_annotations(&self) -> bool {
        match self.layout() {
            Layout::Inline => false,
            Layout::List => true,
            Layout::Picker | Layout::Float => {
                self.spec.file_details
                    || (!matches!(self.category, Category::File | Category::Buffer)
                        && self.category != Category::Custom(Arc::from("multi")))
            }
        }
    }

    /// `None` lets the presenter supply its own message.
    fn note(&self) -> Option<String> {
        if !self.shows_rows() {
            return Some(String::new());
        }
        if let Some(why) = self.error() {
            return Some(format!("error: {why}"));
        }
        if self.mode != Mode::Async
            && self.searching()
            && let Some(note) = self.spec.source.reading()
        {
            return Some(note.to_owned());
        }
        let waiting = self.command_view.is_some() && self.shown.is_none();
        (waiting || self.mode == Mode::Async && self.state != SearchState::Finished).then(String::new)
    }

    /// Rows left after a listing failure belong to the previous folder. Never complete them under the new one.
    pub(crate) fn stale_rows(&self) -> Option<&Arc<str>> {
        self.listing_failed
            .as_ref()
            .filter(|_| self.shown_previous)
            .map(|(_, why)| why)
    }

    fn error(&self) -> Option<&Arc<str>> {
        if let Some((_, why)) = &self.listing_failed {
            return Some(why);
        }
        match &self.state {
            SearchState::Failed(why) => Some(why),
            SearchState::Running => self.failed_before.as_ref(),
            SearchState::Idle | SearchState::Finished | SearchState::Empty => None,
        }
    }

    fn file_shadow(&self) -> Option<std::ops::Range<usize>> {
        if !matches!(self.mode, Mode::File { .. }) {
            return None;
        }
        let (before, path) = self.path_split(self.input.as_deref().unwrap_or_default());
        let end = FileInput::parse(path, Style::HOST).shadow;
        (end > 0).then(|| before.len()..before.len() + end)
    }

    fn decorate(&self, cx: &mut Cx<'_>, shadow: Option<std::ops::Range<usize>>) {
        let counted = self.presenter.as_ref().is_some_and(Presenter::counts);
        let count = (!counted && self.shows_rows()).then(|| self.count());
        let status = match (self.spec.source.listing_files(), count) {
            (Some(files), Some(count)) => Some(format!("{}{STATUS_GAP}{count}", listing_label(files))),
            (Some(files), None) => Some(listing_label(files)),
            (None, count) => count,
        };
        let face = self.count_face_id(cx.editor());
        let narrowed = self.narrowed_name();
        let chip = match &self.refine {
            Some(Refine::Frozen(query)) => {
                Some(format!("{}: {query}", self.picker.as_deref().unwrap_or("query")))
            }
            Some(Refine::Editing(filter)) => Some(format!("filter: {filter}")),
            None if matches!(self.wsl_listing, Some(hosts::WslListing::Distros { .. }))
                && self.reveal_waits =>
            {
                Some(
                    ned_core::keymap::describe::substitute_keys(
                        cx.editor(),
                        self.buffer,
                        r"Listing WSL distributions… \<prompt>\[prompt.abort] to close",
                    )
                    .into_owned(),
                )
            }
            None => self
                .listing_failed
                .as_ref()
                .map(|(_, why)| format!("error: {why}")),
        };
        let options = match (&self.refine, self.mode) {
            (Some(Refine::Editing(_)) | None, Mode::Async) if !self.spec.source.literal_query() => {
                input::options_span(self.input.as_deref().unwrap_or_default())
            }
            _ => None,
        };
        let label = self.label();
        let decor = PromptDecor {
            count: status.as_deref().map(|text| (text, face)),
            fill: self.presenter.as_ref().and_then(|p| p.prompt_fill(cx.editor())),
            narrowed: narrowed.as_deref(),
            relabel: (self.buffer_label.as_ref() != label).then_some((&*self.buffer_label, label)),
            chip: chip.as_deref(),
            filtering: matches!(self.refine, Some(Refine::Frozen(_))),
            options,
            shadow,
        };
        decorate_prompt(cx.editor(), self.buffer, &decor);
    }

    fn count_face_id(&self, ed: &Editor) -> Option<ned_base::FaceId> {
        ed.reg.faces.id(count_face(self.error().is_some(), self.slow))
    }

    /// Keep the running indicator through the next debounce.
    fn search_ended(&mut self) {
        if self.state != SearchState::Running {
            return;
        }
        if !self.debouncing {
            self.stop_slow();
        }
        let found = self.feed.as_ref().is_some_and(|f| f.shared().pushed.get() > 0);
        self.failed_before = None;
        self.state = if found {
            SearchState::Finished
        } else {
            SearchState::Empty
        };
    }

    fn reported(&mut self, cx: &mut Cx<'_>, token: &CancelToken, report: &SearchReport) {
        if let Some(feed) = self.ordered.as_ref().filter(|f| f.cancel().same(token)) {
            match report {
                SearchReport::Cut => feed.shared().cut.set(true),
                SearchReport::Failed(_) => self.ordered = None,
            }
            return;
        }
        if !self.feed.as_ref().is_some_and(|f| f.cancel().same(token)) {
            return;
        }
        if self.mode != Mode::Async
            && let SearchReport::Failed(why) = report
        {
            self.listing_failed = Some((token.clone(), Arc::from(why.as_str())));
            self.render(cx);
            return;
        }
        let SearchReport::Failed(why) = report else {
            if let Some(feed) = &self.feed {
                feed.shared().cut.set(true);
            }
            self.expand_paths(cx);
            self.render(cx);
            return;
        };
        if !self.debouncing {
            self.stop_slow();
        }
        self.failed_before = None;
        self.state = SearchState::Failed(Arc::from(why.as_str()));
        self.render(cx);
    }

    /// A filter can leave zero rows on a truncated page. Keep the marker until expansion finishes.
    fn count(&self) -> String {
        if self.reveal_waits || self.command_view.is_some() && self.shown.is_none() {
            return String::new();
        }
        let (rows, selected) = self.entries();
        let expanding = !self.shown_previous
            && self.run_all_paths
            && self
                .shown
                .as_deref()
                .is_some_and(|snapshot| !snapshot.is_complete());
        let complete = self.shown.as_deref().is_some_and(MatchSnapshot::is_complete);
        let incomplete = (rows > 0 || complete)
            && (expanding || self.shown_feed().is_some_and(|feed| feed.shared().cut.get()));
        // Keep a completed zero count through the next search. Before the first answer,
        // a walk or filter in progress has no total to show.
        if rows == 0
            && !complete
            && self.spec.source.name() == crate::pickers::fd::NAME
            && (self.feed.is_some() || self.spec.source.listing_files().is_some())
        {
            return String::new();
        }
        let accepts_input = self.input_ok() || self.initial_default().is_some();
        let count = render::count(selected, rows, accepts_input);
        if incomplete {
            format!("{:<6} ", format!("{}+", count.trim_end()))
        } else {
            count
        }
    }

    /// Exclude `… more` rows from the count. Selecting one gives the preceding entry's index.
    fn entries(&self) -> (usize, Option<usize>) {
        let rows = self.rows();
        let total = rows.len();
        if !self.spec.source.titles_sections() {
            return (total, self.selected);
        }
        let more: Vec<usize> = (0..total)
            .filter(|&k| rows.get(k).is_some_and(|c| self.spec.source.is_more(c)))
            .collect();
        let selected = self.selected.map(|k| {
            let before = more.partition_point(|&m| m <= k);
            (k + 1 - before).saturating_sub(1)
        });
        (total - more.len(), selected)
    }

    fn watch_slow(&mut self, cx: &mut Cx<'_>, wait: Duration) {
        if self.refreshing || self.slow || (self.mode != Mode::Async && self.spec.source.reading().is_none())
        {
            return;
        }
        if let Some(task) = self.slow_timer.take() {
            task.cancel();
        }
        let at = cx.services().clock.now() + wait;
        let id = self.id;
        self.slow_timer = Some(cx.spawn(TaskScope::Detached, "complete.slow", move |core| {
            Box::pin(async move {
                core.sleep_until(at).await;
                let _ = core.update(|cx| with_session(cx, id, |cx, s| s.slowed(cx)));
            })
        }));
    }

    fn slowed(&mut self, cx: &mut Cx<'_>) {
        self.slow_timer = None;
        if self.searching() && self.suspended.is_none() {
            self.slow = true;
            self.render(cx);
        }
    }

    fn stop_slow(&mut self) {
        if let Some(task) = self.slow_timer.take() {
            task.cancel();
        }
        self.slow = false;
    }

    /// Keep completed results, the selection and scroll position while another prompt covers this one.
    pub(crate) fn suspend(&mut self, cx: &mut Cx<'_>) {
        if self.suspended.is_some() {
            return;
        }
        self.suspended = Some(self.layout());
        self.invalidate_input();
        self.cancel_restart();
        self.stop_slow();
        self.release_frame(cx);
        self.preview.clear(cx, self.id, self.active_preview());
        if let Some(presenter) = self.presenter.take() {
            presenter.close(cx);
        }
        if self.mode == Mode::Async
            && let Some(feed) = self.feed.as_ref().filter(|feed| !feed.ended())
        {
            feed.cancel().cancel();
            self.run = None;
        }
    }

    pub(crate) fn resume(&mut self, cx: &mut Cx<'_>) {
        let Some(layout) = self.suspended.take() else {
            return;
        };
        let previews = self.previews(cx.editor());
        self.presenter = Some(Presenter::open(cx, layout, self.frame, self.view, previews));
        if self.mode == Mode::Async
            && let Some(key) = self
                .planned(cx.editor())
                .filter(|key| self.run.as_ref() != Some(key))
        {
            self.restore_first = Some(self.first);
            self.eager = true;
            self.start_run(cx, key);
            self.eager = false;
            self.send_query();
        }
        self.render(cx);
    }

    pub(crate) fn narrow(&self) -> Option<char> {
        self.narrow
    }

    fn narrowed_name(&self) -> Option<String> {
        let key = self.narrow?;
        let name = self
            .spec
            .source
            .narrowing()
            .into_iter()
            .find(|(k, _)| *k == key)
            .map_or_else(|| key.to_string(), |(_, name)| name.to_string());
        Some(sentence_case(&name))
    }

    fn preview_current(&mut self, cx: &mut Cx<'_>) {
        if self.spec.preview.as_ref().is_some_and(|p| p.in_place())
            && self.preview_toggled == Some(PreviewAt::Off)
        {
            return;
        }
        let pane = self
            .presenter
            .as_ref()
            .and_then(Presenter::preview_pane)
            .filter(|_| self.window_preview.is_none());
        let preview = self.active_preview();
        if pane.is_none() && !preview.as_ref().is_some_and(|p| p.in_place()) {
            return;
        }
        let mut state = std::mem::take(&mut self.preview);
        let mapped;
        let current = if self.spec.position.is_some() {
            mapped = self
                .current()
                .and_then(|c| self.resolved(cx.reader().editor(), c));
            mapped.as_ref()
        } else {
            self.current()
        };
        preview::schedule(
            cx,
            self.id,
            pane,
            self.window_preview.as_deref(),
            &mut state,
            preview,
            current,
        );
        self.preview = state;
    }

    fn narrow_to(&mut self, cx: &mut Cx<'_>, key: Option<char>) -> Result<(), CmdError> {
        if let Some(key) = key
            && !self.spec.source.narrowing().iter().any(|(k, _)| *k == key)
        {
            return Err(CmdError::user(format!("No source to narrow to with {key}")));
        }
        if self.narrow == key {
            return Ok(());
        }
        self.narrow = key;
        self.refresh_source(cx);
        Ok(())
    }

    /// Selecting `… more` keeps the input and selects the first newly visible row.
    pub(crate) fn show_more(&mut self, cx: &mut Cx<'_>, candidate: &Candidate) -> bool {
        let Some(first) = self.spec.source.more(candidate) else {
            return false;
        };
        let row = self
            .selected
            .map_or(0, |k| self.order.map_or(k, |order| order.row(k)));
        self.lock = Some(Lock::Candidate {
            until_edit: false,
            text: first,
            buffer: None,
            item: None,
            row,
        });
        self.refresh_source(cx);
        true
    }

    fn narrowing_typed(&mut self, cx: &mut Cx<'_>, input: &str) -> bool {
        let previous = self.input.as_deref().unwrap_or("");
        // Typeahead can deliver the key and the space in one buffer change.
        let typed = input
            .strip_suffix(' ')
            .filter(|rest| previous.is_empty() || *rest == previous);
        let key = match typed {
            Some("") => ' ',
            Some(rest) => {
                let mut chars = rest.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => c,
                    _ => return false,
                }
            }
            None => return false,
        };
        let keys = self.spec.source.narrowing();
        if self.narrow.is_some() || !keys.iter().any(|(k, _)| *k == key) {
            return false;
        }
        self.input = Some(String::new());
        if let Err(err) = prompt::buffer::set_input(cx, self.prompt, "") {
            tracing::warn!(target: "ned_complete", "a session cannot clear its prompt: {err}");
        }
        if let Err(err) = self.narrow_to(cx, Some(key)) {
            cx.editor().report_error("completion", &err);
        }
        true
    }

    fn rebuild_context(&self, ed: &mut Editor, dir: &Path) -> PickerContext {
        let mut context = picker_context(ed, self.origin);
        context.dir = dir.to_path_buf();
        // A window preview can temporarily put another buffer in the originating view.
        if self.spec.empty_input != EmptyInput::Preselect && self.window_preview.is_some() {
            context.buffer = self.origin_buffer;
        }
        context
    }

    fn lock_buffer_for_refresh(&mut self, ed: &Editor) {
        // A Live tick can arrive while the previous query's rows are still on screen.
        // Preserve a default only for the same query. Explicit choices already have a lock.
        let live = self.picker.as_deref() == Some("live");
        if (!live || (self.refreshing && self.lock.is_none()))
            && let Some(k) = self.selected
            && self.current().and_then(target_buffer).is_some()
        {
            self.lock = self.lock_on(k, live);
        }
        if let Some(Lock::Candidate {
            buffer: Some(id),
            text,
            ..
        }) = &mut self.lock
            && let Some(live) = ned_core::session::restore::live(ed, *id)
            && let Some(b) = ed.buffers.get(live)
        {
            *id = live;
            *text = b.name().clone();
        }
    }

    pub(crate) fn refresh_rows(&mut self, cx: &mut Cx<'_>) -> Result<(), CmdError> {
        let spec = if let Some(build) = &self.spec.refresh {
            let ctx = self.rebuild_context(cx.editor(), &self.dir);
            build(cx, &ctx)?
        } else if let Some(picker) = &self.picker {
            let ctx = self.rebuild_context(cx.editor(), &self.dir);
            build_in(cx, picker, &ctx)?
        } else {
            let mut spec = self.spec.clone();
            spec.source = Rc::new(builtin::BufferSource::of(cx.editor(), self.origin));
            spec
        };
        self.spec.source = spec.source;
        self.spec.default = spec.default;
        self.spec.preview = spec.preview;
        self.spec.position = spec.position;
        for feed in [&mut self.feed, &mut self.previous].into_iter().flatten() {
            feed.refresh_names(cx.editor());
        }
        let refreshing = self.refreshing
            || (self.shown.is_some() && !self.shown_previous && !self.debouncing && self.settled());
        self.invalidate_input();
        self.refreshing = refreshing;
        self.lock_buffer_for_refresh(cx.editor());
        self.rerun_current_input(cx);
        Ok(())
    }

    pub(crate) fn rerun_in(&mut self, cx: &mut Cx<'_>, dir: PathBuf) -> Result<(), CmdError> {
        if let Some(picker) = &self.picker {
            let context = self.rebuild_context(cx.editor(), &dir);
            let spec = build_in(cx, picker, &context)?;
            if self.spec.empty_input != EmptyInput::Preselect {
                self.spec.empty_input = spec.empty_input;
            }
            self.spec.prompt = spec.prompt;
            self.spec.source = spec.source;
            self.spec.preview = spec.preview;
            self.spec.default = spec.default;
            self.spec.place = spec.place;
            self.relabel(cx);
        }
        self.dir = dir;
        self.refresh_source(cx);
        Ok(())
    }

    pub(crate) fn set_target_progress(&mut self, progress: Option<&str>) {
        self.progress_label = progress.map(|text| {
            let label = self.spec.prompt.trim_end_matches([':', ' ']);
            Arc::from(format!("{label} · {text}"))
        });
    }

    fn label(&self) -> &str {
        self.progress_label.as_deref().unwrap_or(&self.spec.prompt)
    }

    pub(crate) fn refresh_candidates(&mut self, cx: &mut Cx<'_>) {
        if self.lock.is_none()
            && self.can_act()
            && let Some(k) = self.selected
        {
            self.lock = self.lock_on(k, true);
        }
        // Resolving more command targets doesn't edit the query. Keep any Return
        // waiting for these rows, along with the highlight until the next edit.
        self.rerun_current_input(cx);
        self.hold_frame(cx);
    }

    fn refresh_source(&mut self, cx: &mut Cx<'_>) {
        self.invalidate_input();
        self.rerun_current_input(cx);
    }

    fn rerun_current_input(&mut self, cx: &mut Cx<'_>) {
        let input = self.input.clone().unwrap_or_default();
        let (run, query, _) = self.plan(cx.editor(), &input);
        self.query = query;
        match run {
            Some(run) => self.start_run(cx, run),
            None => self.stop_run(cx),
        }
        self.send_query();
        if !self.refreshing {
            self.render(cx);
        }
    }

    pub(crate) fn relabel(&mut self, cx: &mut Cx<'_>) {
        if self.buffer_label == self.spec.prompt {
            return;
        }
        match ned_core::prompt::buffer::set_label(cx, self.prompt, &self.spec.prompt) {
            Ok(()) => self.buffer_label = Arc::clone(&self.spec.prompt),
            Err(err) => tracing::debug!(target: "ned_complete", "a prompt keeps its label: {err}"),
        }
    }

    pub(crate) fn toggle_layout(&mut self, cx: &mut Cx<'_>) {
        let now = self
            .presenter
            .as_ref()
            .map_or(self.base_layout, Presenter::layout);
        let next = if now == Layout::List {
            if self.base_layout == Layout::List {
                Layout::Inline
            } else {
                self.base_layout
            }
        } else {
            Layout::List
        };
        self.open_presenter(cx, next);
        // Asking for another layout asks to see the candidates (`prompt.inline_reveal = typing`).
        self.reveal = Reveal::Active;
        // Changing layouts can add or remove inline search options.
        if self.mode == Mode::Async
            && let Some(key) = self
                .planned(cx.editor())
                .filter(|key| self.run.as_ref() != Some(key))
        {
            self.invalidate_input();
            self.eager = true;
            self.start_run(cx, key);
            self.eager = false;
            self.send_query();
        }
        self.render(cx);
    }

    pub(crate) fn reopen(&mut self, cx: &mut Cx<'_>) {
        self.open_presenter(cx, self.layout());
        self.render(cx);
    }

    fn open_presenter(&mut self, cx: &mut Cx<'_>, layout: Layout) {
        self.preview.clear(cx, self.id, self.active_preview());
        // The card has its own preview pane.
        if matches!(layout, Layout::Picker | Layout::Float) {
            self.window_preview = None;
        }
        if let Some(old) = self.presenter.take() {
            old.close(cx);
        }
        let previews = self.previews(cx.editor());
        self.presenter = Some(Presenter::open(cx, layout, self.frame, self.view, previews));
    }

    fn location_parts<'a>(&self, input: &'a str) -> (&'a str, &'a str) {
        if self.spec.file_locations {
            let unfinished = input.strip_suffix([':', '-']).unwrap_or(input);
            if let Some((base, _)) = ned_base::FileLocation::split(unfinished) {
                return input.split_at(base.len());
            }
            // The last line can still be smaller than the first while its digits are being typed.
            if let Some((start, end)) = input.rsplit_once('-')
                && end.bytes().all(|b| b.is_ascii_digit())
                && let Some((base, ned_base::FileLocation::Point { .. })) =
                    ned_base::FileLocation::split(start)
            {
                return input.split_at(base.len());
            }
            if unfinished != input
                && input.ends_with(':')
                && !unfinished.ends_with('/')
                && !unfinished.is_empty()
                && ned_platform::path::prompt_root_in(input, Style::HOST).is_none()
                && hosts::boundary(input, Style::HOST) != Some(input.len())
            {
                return input.split_at(unfinished.len());
            }
        }
        (input, "")
    }

    fn location_input(&self) -> Option<&str> {
        self.input
            .as_deref()
            .filter(|input| self.spec.file_locations && ned_base::FileLocation::split(input).is_some())
    }

    /// Only a manual selection can override an explicit target.
    pub(crate) fn submits_input(&self, ed: &Editor, candidate: Option<&Candidate>) -> bool {
        if matches!(
            self.lock,
            Some(Lock::Candidate {
                until_edit: false,
                ..
            })
        ) {
            return false;
        }
        // An automatic exact match on the last field must not split a typed comma-bearing name.
        if self.mode == Mode::Plain
            && matches!(self.answer, Answer::Files(_))
            && let (Some(input), Some(row)) = (self.input.as_deref(), candidate)
        {
            return input
                .strip_suffix(self.spec.source.completion(row))
                .is_some_and(|prefix| prefix.is_empty() || prefix.trim_end().ends_with(MANY_SEPARATOR));
        }
        if matches!(self.answer, Answer::Command) {
            return self
                .input
                .as_deref()
                .is_some_and(|name| ed.reg.commands.unavailable(name.trim()).is_some());
        }
        if let Some(prefer) = self.spec.prefer_input
            && self.input_ok()
            && let Some(input) = self.input.as_deref()
            && !input.is_empty()
            && prefer(self.field(input).1)
        {
            return true;
        }
        // A typed directory component has a meaning even when it also matches a row.
        matches!(self.mode, Mode::File { .. })
            && (matches!(self.query.as_str(), "." | "..") || self.location_input().is_some())
    }

    /// The complete location belonging to a selected file. A literal candidate wins.
    fn candidate_location(&self, candidate: &Candidate) -> (&str, Option<ned_base::FileLocation>) {
        let input = self.input.as_deref().unwrap_or_default();
        // A file buffer's display name can end in its parent directory.
        if !self.spec.file_locations
            || matches!(candidate.target, Some(Target::Dir(_)))
            || (candidate.text.ends_with('/') && !matches!(candidate.target, Some(Target::Buffer(_))))
        {
            return ("", None);
        }
        let Some((base, location)) = ned_base::FileLocation::split(input) else {
            return ("", None);
        };
        let bound = self.run.as_ref().and_then(|run| run.location_buffer);
        for (name, at) in ned_core::files::location::interpretations(Path::new(input)) {
            if bound.map_or_else(
                || names_file(candidate, name, &self.dir),
                |(_, len)| len == name.as_os_str().len(),
            ) {
                return (&input[name.as_os_str().len()..], at);
            }
        }
        (&input[base.len()..], Some(location))
    }

    fn candidate_path(&self, candidate: &Candidate) -> Option<PathBuf> {
        let mut path = target_path(candidate)?;
        path.as_mut_os_string().push(self.candidate_location(candidate).0);
        Some(path)
    }

    pub(crate) fn file_choice(&self, mut candidate: Candidate) -> Candidate {
        candidate.location = self.candidate_location(&candidate).1;
        candidate
    }

    /// Return both the answer and its displayed input. Use the native path for non-UTF-8 file names.
    pub(crate) fn answer_for(
        &self,
        ed: &Editor,
        candidate: Option<&Candidate>,
    ) -> Option<(ArgValue, String)> {
        let text = self.input_for(candidate);
        let value = match self.answer {
            Answer::Files(ref paths) => {
                if let Some(candidate) = candidate {
                    let before = self.path_split(self.input.as_deref().unwrap_or_default()).0;
                    paths.remember(before.len(), &text, candidate, self.mode);
                }
                ArgValue::Text(Arc::from(text.as_str()))
            }
            Answer::File => match candidate.and_then(|c| self.candidate_path(c)) {
                Some(path) => ArgValue::Path(path),
                None => ArgValue::Path(FileInput::parse(&text, Style::HOST).resolve(&self.dir)),
            },
            Answer::Buffer if candidate.is_some() => match candidate?.target {
                Some(Target::Buffer(id)) => ArgValue::Buffer(id),
                _ => ArgValue::Text(Arc::from(text.as_str())),
            },
            Answer::Buffer => match ed.buffers.by_name(&text) {
                Some(b) => ArgValue::Buffer(b),
                None => ArgValue::Text(Arc::from(text.as_str())),
            },
            Answer::Command => {
                ArgValue::Command(prompt::buffer::command_answer(ed, self.prompt, &text).ok()?)
            }
            Answer::Text => ArgValue::Text(Arc::from(text.as_str())),
        };
        Some((value, text))
    }

    pub(crate) fn input_for(&self, candidate: Option<&Candidate>) -> String {
        let input = self.input.as_deref().unwrap_or_default();
        let suffix = candidate.map_or("", |c| self.candidate_location(c).0);
        match (candidate.map(|c| self.spec.source.completion(c)), self.mode) {
            (Some(text), Mode::File { .. }) if self.partial.is_some() => {
                format!("{}{text}{suffix}", self.path_split(input).0)
            }
            (Some(text), Mode::File { .. }) => {
                let (before, path) = self.path_split(input);
                let file = FileInput::parse(path, Style::HOST);
                let prefix = &path[..path.len() - file.field.len()];
                let slash = if file.needs_separator { "/" } else { "" };
                format!("{before}{prefix}{slash}{text}{suffix}")
            }
            (Some(text), Mode::Plain) => {
                format!("{}{text}{suffix}", self.field(input).0)
            }
            (Some(text), _) => format!("{text}{suffix}"),
            (None, _) => input.to_owned(),
        }
    }

    /// Marks the session as answering: input changes from now on are its own.
    pub(crate) fn set_accepting(&mut self) {
        self.accepting = true;
    }

    pub(crate) fn pick_key(&self) -> Option<&Arc<str>> {
        self.key.as_ref()
    }

    pub(crate) fn own_history(&self) -> Option<&Arc<str>> {
        self.own_history.as_ref().filter(|_| self.spec.history_adds)
    }

    pub(crate) fn record_search(&self, cx: &mut Cx<'_>, input: &str) -> bool {
        let Some(name) = self.own_history.as_ref().filter(|_| self.mode == Mode::Async) else {
            return false;
        };
        if !self.spec.history_adds {
            return true;
        }
        if !input.trim().is_empty() {
            ned_core::prompt::history::add_once(cx, name, input);
        }
        true
    }

    fn dispose(mut self, cx: &mut Cx<'_>, typed: Option<&str>) {
        if !self.accepting {
            // An abort can precede the last buffer change event in the same batch.
            let input = self.whole_input(typed.or(self.input.as_deref()).unwrap_or_default());
            self.record_search(cx, &input);
        }
        let rows = self.held.max(self.run_rows());
        if let Some(task) = self.restart.take() {
            task.cancel();
        }
        self.stop_slow();
        self.release_frame(cx);
        self.preview.clear(cx, self.id, self.active_preview());
        if let Some(presenter) = self.presenter.take() {
            presenter.close(cx);
        }
        undecorate_prompt(cx.editor(), self.buffer);
        if let Some(sub) = self.subscription.take() {
            cx.editor().reg.subscriptions.remove(sub);
        }
        self.feed = None;
        self.ordered = None;
        self.previous = None;
        if let Some(shown) = self.shown.take() {
            ned_base::defer_drop(shown);
        }
        trim_freed(cx, rows);
    }
}

fn names_file(candidate: &Candidate, name: &Path, dir: &Path) -> bool {
    let text = Path::new(candidate.completion_text());
    if text.ends_with(name) || name.strip_prefix(dir).ok() == Some(text) {
        return true;
    }
    match &candidate.target {
        Some(Target::Location {
            file: FileRef::Path(path),
            ..
        }) => *path == ned_core::files::visit::resolve_path(dir, name),
        _ => false,
    }
}

/// Keep the trailing separator on directory answers.
fn target_path(candidate: &Candidate) -> Option<PathBuf> {
    match candidate.target.as_ref()? {
        Target::Dir(path) => Some(path.join("")),
        Target::Location {
            file: FileRef::Path(path),
            ..
        } => Some(path.clone()),
        _ => None,
    }
}

/// Keep whitespace after the separator with the earlier values.
fn values_split(input: &str, separator: Option<char>) -> (&str, &str) {
    match separator.and_then(|sep| input.rfind(sep).map(|at| at + sep.len_utf8())) {
        Some(end) => input.split_at(input.len() - input[end..].trim_start().len()),
        None => ("", input),
    }
}

/// Remote hops and the method before a host also count as directory boundaries.
pub(crate) fn file_split_in(input: &str, style: Style) -> (&str, &str) {
    let separator = |c: char| style.is_separator(c);
    match input
        .rfind(separator)
        .map(|at| at + 1)
        .max(hosts::boundary(input, style))
    {
        Some(at) => input.split_at(at),
        None => ("", input),
    }
}

/// The directory to list and the suffix a candidate replaces. At a bare drive these overlap:
/// the drive offers its own root, so completing `E:` replaces those two characters with `E:/`.
struct FileInput<'a> {
    directory: &'a str,
    field: &'a str,
    shadow: usize,
    needs_separator: bool,
}

impl<'a> FileInput<'a> {
    fn parse(input: &'a str, style: Style) -> Self {
        let (dir, field) = file_split_in(input, style);
        let typed = if matches!(
            ned_platform::path::prompt_root_in(field, style),
            Some(PromptRoot::Drive(_))
        ) {
            input
        } else {
            dir
        };
        let shadow = ned_platform::path::restart_in(typed, style);
        let active = &input[shadow..];
        let (directory, field, needs_separator) = match ned_platform::path::prompt_root_in(active, style) {
            Some(PromptRoot::Drive(drive)) => (active, drive, false),
            // A WSL server completes the distribution name until its trailing separator.
            Some(PromptRoot::Share) if !ned_platform::path::is_wsl_share_in(active) => (active, "", true),
            _ => (&dir[shadow..], field, false),
        };
        Self {
            directory,
            field,
            shadow,
            needs_separator,
        }
    }

    fn resolve(&self, base: &Path) -> PathBuf {
        let dir = file_of(self.directory, base);
        if matches!(
            ned_platform::path::prompt_root_in(self.directory, Style::HOST),
            Some(PromptRoot::Drive(_))
        ) {
            dir
        } else {
            dir.join(self.field)
        }
    }
}

fn tidied_in(input: &str, style: Style, locations: bool) -> Option<&str> {
    // A slash restarts on the drive. A digit puts the one-letter file in the existing directory.
    if locations
        && input.ends_with(':')
        && matches!(
            ned_platform::path::prompt_root_in(file_split_in(input, style).1, style),
            Some(PromptRoot::Drive(_))
        )
    {
        return None;
    }
    let shadowed = FileInput::parse(input, style).shadow;
    (shadowed > 0).then(|| &input[shadowed..])
}

/// Undo can restore `~/a/~/` after trimming to `~/`. Remember `untidied` to avoid trimming it again.
fn typed_tidy<'a>(
    old: Option<&str>,
    untidied: Option<&str>,
    input: &'a str,
    locations: bool,
) -> Option<&'a str> {
    let appended = old.is_some_and(|old| input.len() > old.len() && input.starts_with(old));
    if !appended || untidied == Some(input) {
        return None;
    }
    tidied_in(input, Style::HOST, locations)
}

/// Only flags that disable all ignore files in both tools. Partial overrides need the tool.
pub(crate) const IGNORE_OFF: [&str; 4] = ["-u", "-uu", "-uuu", "--no-ignore"];

/// Marks each word following a value-taking option so it cannot be read as a flag.
pub(crate) fn flag_words<'a>(
    options: &'a [Arc<str>],
    valued: &'a [(&str, &str)],
) -> impl Iterator<Item = (&'a str, bool)> {
    let mut value = false;
    options.iter().map(move |word| {
        let flag = !value;
        value = flag && valued.iter().any(|&(s, l)| &**word == s || &**word == l);
        (&**word, flag)
    })
}

pub(crate) fn ignore_mode(options: &[Arc<str>]) -> ned_search::walk::IgnoreMode {
    if options.iter().any(|o| IGNORE_OFF.contains(&o.as_ref())) {
        ned_search::walk::IgnoreMode::None
    } else {
        ned_search::walk::IgnoreMode::Standard
    }
}

/// A value-taking flag consumes the rest of a cluster (`-ig*.c` becomes `-i -g*.c`).
/// Keep unknown clusters intact for [`unmapped_flag`].
pub(crate) fn split_flags<'a>(
    options: &'a [Arc<str>],
    mapped: &[&str],
    valued: &[(&str, &str)],
) -> std::borrow::Cow<'a, [Arc<str>]> {
    let split = |word: &str| -> Option<Vec<Arc<str>>> {
        let letters = word
            .strip_prefix('-')
            .filter(|l| !l.starts_with('-') && l.chars().count() > 1)?;
        if mapped.contains(&word) || IGNORE_OFF.contains(&word) {
            return None;
        }
        let mut flags = Vec::new();
        for (at, letter) in letters.char_indices() {
            let flag = format!("-{letter}");
            if valued.iter().any(|(short, _)| *short == flag) {
                // `-trust` is `-t` with the value `rust`.
                if at == 0 {
                    return None;
                }
                flags.push(Arc::from(format!("{flag}{}", &letters[at + letter.len_utf8()..])));
                return Some(flags);
            }
            if !mapped.contains(&flag.as_str()) && !IGNORE_OFF.contains(&flag.as_str()) {
                return None;
            }
            flags.push(Arc::from(flag));
        }
        Some(flags)
    };
    let mut out = Vec::new();
    let mut value = false;
    for (index, option) in options.iter().enumerate() {
        if !value && let Some(flags) = split(option) {
            if out.is_empty() {
                out.extend_from_slice(&options[..index]);
            }
            out.extend(flags);
            value = out.last().is_some_and(|o| valued.iter().any(|&(s, _)| &**o == s));
        } else {
            value = !value && valued.iter().any(|&(s, l)| &**option == s || &**option == l);
            if !out.is_empty() {
                out.push(Arc::clone(option));
            }
        }
    }
    if out.is_empty() {
        return std::borrow::Cow::Borrowed(options);
    }
    std::borrow::Cow::Owned(out)
}

/// An unmapped flag requires the external tool so it isn't silently dropped.
pub(crate) fn unmapped_flag<'a>(
    options: &'a [Arc<str>],
    mapped: &[&str],
    valued: &[(&str, &str)],
) -> Option<&'a str> {
    let mut words = options.iter().map(|o| &**o);
    while let Some(word) = words.next() {
        if !word.starts_with('-')
            || word == "-"
            || word == "--"
            || mapped.contains(&word)
            || IGNORE_OFF.contains(&word)
        {
            if valued.iter().any(|(short, long)| word == *short || word == *long) {
                words.next();
            }
            continue;
        }
        let joined = valued.iter().any(|(short, long)| {
            word.strip_prefix(long).is_some_and(|v| v.starts_with('='))
                || (word.len() > short.len() && word.starts_with(short) && !word.starts_with("--"))
        });
        if !joined {
            return Some(word);
        }
    }
    None
}

const PROMPT_NAMESPACE: &str = "complete.prompt";

const STATUS_GAP: &str = "  ";

const STATUS_RESERVED: u16 = 1;

#[derive(Clone, Debug, Default)]
pub(crate) struct PromptDecor<'a> {
    pub(crate) count: Option<(&'a str, Option<ned_base::FaceId>)>,
    pub(crate) narrowed: Option<&'a str>,
    /// The buffer's original label followed by the replacement shown over it.
    pub(crate) relabel: Option<(&'a str, &'a str)>,
    pub(crate) fill: Option<ned_base::FaceId>,
    /// The frozen query or the filter kept while editing the query.
    pub(crate) chip: Option<&'a str>,
    pub(crate) filtering: bool,
    pub(crate) options: Option<std::ops::Range<usize>>,
    /// Bytes of the input superseded by a file name restart.
    pub(crate) shadow: Option<std::ops::Range<usize>>,
}

pub(crate) fn decorate_prompt(ed: &mut Editor, buffer: BufferId, decor: &PromptDecor<'_>) {
    let ns = ned_core::decor::namespace(ed, PROMPT_NAMESPACE);
    let dimmed = ed.reg.faces.id(style::PLACEHOLDER_FACE);
    let shadow_face = ed.reg.faces.id("shadow");
    let chip_face = ed.reg.faces.id(style::CHIP_FACE);
    let tag_face = ed.reg.faces.id(style::TAG_FACE).or(dimmed);
    let look = tag_face.map_or((None, 100), |face| ned_core::face::prose_look(ed, face));
    let shown = ed.prompts.iter().find(|(_, p)| p.buffer == buffer);
    let id = shown.map(|(id, _)| id);
    let label_end = shown.and_then(|(_, p)| prompt::buffer::input_start(ed, p.view));
    if let Some(id) = id {
        prompt::buffer::show_question(ed, id, decor.fill);
    }
    ed.flush(buffer);
    let label = id
        .and_then(|id| prompt::buffer::shown_label(ed, id))
        .map(|label| bare_label(&label, decor.relabel));
    let Some(b) = ed.buffers.get_mut(buffer) else {
        return;
    };
    let text = b.text();
    let mut decorations = Vec::new();
    if let Some(face) = decor.fill {
        let line = DecorKind::LineFace { face };
        decorations.push(Decoration {
            gravity: (Gravity::Left, Gravity::Right),
            ..prompt_decoration(0..text.len(), line)
        });
    }
    let empty = label_end == Some(text.len());
    // Replace the hidden label so the chip precedes the empty filter's placeholder.
    let chip = decor.chip.map(|chip| chip_text(chip, chip_face, decor.fill));
    match (label_end, chip) {
        (Some(end), replacement) if end > 0 => {
            decorations.push(prompt_decoration(0..end, DecorKind::Conceal { replacement }));
        }
        (Some(start), Some(chip)) => decorations.push(chip_decoration(start, chip)),
        _ => {}
    }
    for (range, face) in [(&decor.options, chip_face), (&decor.shadow, shadow_face)] {
        if let (Some(range), Some(start), Some(face)) = (range, label_end, face) {
            let range = start + range.start..(start + range.end).min(text.len());
            decorations.push(prompt_decoration(range, DecorKind::Highlight { face }));
        }
    }
    let placeholder = if decor.filtering {
        Some(FILTER_PLACEHOLDER)
    } else {
        label.as_deref()
    };
    if let Some(placeholder) = placeholder.filter(|label| empty && !label.is_empty()) {
        let narrowed = decor.narrowed.filter(|_| !decor.filtering);
        let ghost = filled(labelled(placeholder, narrowed, dimmed, " "), decor.fill);
        decorations.push(ghost_decoration(text.len(), ghost));
    }
    let last = text.line_range(text.line_of(text.len())).start;
    let count = decor
        .count
        .map(|(count, face)| StyledText::plain(count.trim(), face))
        .filter(|count| !count.text.is_empty());
    let count_cells = count
        .as_ref()
        .map_or(0, |count| cells(&count.text) + STATUS_GAP.len());
    let tag = label
        .as_deref()
        .filter(|label| (!empty || decor.filtering) && !label.is_empty())
        .map(|label| labelled(decor.narrowed.unwrap_or(label), None, tag_face, ""));
    let prose_tag = tag.is_some() && look.0.is_some();
    if let Some(tag) = tag {
        decorations.push(tag_decoration(last, tag, count_cells, look));
    }
    if let Some(count) = count {
        decorations.push(count_decoration(last, count));
    }
    b.derived().decor.replace(ns, None, decorations);
    if prose_tag {
        ned_core::view::frame::hold_for_prose(ed);
    }
}

pub(crate) fn undecorate_prompt(ed: &mut Editor, buffer: BufferId) {
    let ns = ned_core::decor::namespace(ed, PROMPT_NAMESPACE);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.derived().decor.replace(ns, None, Vec::new());
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Decorated {
    pub ghost: usize,
    /// Cells for the tag, count and padding, including the reserved edge.
    pub status: usize,
    /// Reserve the count and padding even when there isn't room for the whole tag.
    pub least: usize,
}

pub(crate) fn decorated_cells(
    ed: &Editor,
    buffer: BufferId,
    metrics: &ned_display::MetricsTable,
) -> Decorated {
    let (Some(ns), Some(b)) = (ed.reg.namespaces.id(PROMPT_NAMESPACE), ed.buffers.get(buffer)) else {
        return Decorated::default();
    };
    let filter = ned_text::DecorFilter {
        namespaces: Some(vec![ns]),
        ..ned_text::DecorFilter::default()
    };
    let mut decorated = Decorated::default();
    // The placeholder sits at the end of the empty input, which a query of the text alone leaves out.
    for (_, _, d) in b.decor().query(0..b.text().len() + 1, &filter) {
        match &d.kind {
            DecorKind::Inline { text, .. } => decorated.ghost += cells(&text.text),
            DecorKind::Eol { text, style } => {
                let (width, kept) = match style {
                    EolStyle::Tag { prose, pct, .. } => {
                        let prose = prose.zip(metrics.prose.as_deref()).map(|(s, m)| (m, s, *pct));
                        let tag = ned_layout::tag_width(&text.text, prose, metrics.grid());
                        (usize::try_from(tag.cells).unwrap_or(usize::MAX), false)
                    }
                    EolStyle::RightAligned { .. } | EolStyle::Trailing { .. } | EolStyle::Yielding { .. } => {
                        (cells(&text.text), true)
                    }
                };
                decorated.status += width + STATUS_GAP.len();
                if kept {
                    decorated.least += width + STATUS_GAP.len();
                }
            }
            _ => {}
        }
    }
    if decorated.status > 0 {
        decorated.status += usize::from(STATUS_RESERVED);
        decorated.least += usize::from(STATUS_RESERVED);
    }
    decorated
}

fn bare_label(label: &str, relabel: Option<(&str, &str)>) -> String {
    let label = match relabel {
        Some((held, shown)) if label.ends_with(held) => {
            format!("{}{shown}", &label[..label.len() - held.len()])
        }
        _ => label.to_owned(),
    };
    label.trim().trim_end_matches(':').trim_end().to_owned()
}

fn labelled(label: &str, narrowed: Option<&str>, dimmed: Option<FaceId>, after: &str) -> StyledText {
    let shown = narrowed.unwrap_or(label);
    let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let spans: Vec<_> = dimmed
        .map(|face| (at(0)..at(shown.len()), face))
        .into_iter()
        .collect();
    StyledText {
        text: Arc::from(format!("{shown}{after}")),
        faces: Arc::from(spans),
    }
}

fn sentence_case(name: &str) -> String {
    let mut words = name.split(' ');
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |out, word| out + " " + &word.to_lowercase())
}

/// The card's line face misses text drawn after the input.
fn filled(text: StyledText, fill: Option<FaceId>) -> StyledText {
    let Some(fill) = fill else {
        return text;
    };
    let end = u32::try_from(text.text.len()).unwrap_or(u32::MAX);
    // The last span lies under the others.
    let faces = text.faces.iter().cloned().chain([(0..end, fill)]).collect();
    StyledText { faces, ..text }
}

/// Use a lower priority so the placeholder precedes inline candidates at the same position.
fn ghost_decoration(end: usize, text: StyledText) -> Decoration {
    Decoration {
        priority: -1,
        gravity: (Gravity::Right, Gravity::Right),
        ..prompt_decoration(
            end..end,
            DecorKind::Inline {
                text,
                side: Side::After,
                cursor: CursorRel::BeforeText,
            },
        )
    }
}

const FILTER_PLACEHOLDER: &str = "Filter";

fn chip_text(chip: &str, face: Option<FaceId>, fill: Option<FaceId>) -> StyledText {
    let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let shown = format!(" {chip} ");
    let faces = face.map(|face| (0..at(shown.len()), face)).into_iter().collect();
    let text = StyledText {
        text: Arc::from(format!("{shown} ")),
        faces,
    };
    filled(text, fill)
}

fn chip_decoration(start: usize, text: StyledText) -> Decoration {
    prompt_decoration(
        start..start,
        DecorKind::Inline {
            text,
            side: Side::Before,
            cursor: CursorRel::AfterText,
        },
    )
}

fn tag_decoration(
    line: usize,
    text: StyledText,
    before: usize,
    look: (Option<ProseStyle>, u16),
) -> Decoration {
    let reserved = STATUS_RESERVED.saturating_add(u16::try_from(before).unwrap_or(u16::MAX));
    let (prose, pct) = look;
    let style = EolStyle::Tag {
        gap: u16::try_from(STATUS_GAP.len()).unwrap_or(u16::MAX),
        reserved,
        prose,
        pct,
    };
    prompt_decoration(line..line, DecorKind::Eol { text, style })
}

fn count_decoration(line: usize, text: StyledText) -> Decoration {
    let width = u16::try_from(cells(&text.text)).unwrap_or(u16::MAX);
    let style = EolStyle::RightAligned {
        reserved: STATUS_RESERVED,
        min_room: width,
    };
    Decoration {
        priority: 1,
        ..prompt_decoration(line..line, DecorKind::Eol { text, style })
    }
}

fn cells(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

#[derive(Clone, Copy, Debug)]
enum FileRows<'a> {
    Paths(PathForm),
    Relative(&'a Path),
    Names,
}

fn carried(
    input: &str,
    from: Option<(Mode, PathBuf)>,
    declared: Option<CarryMode>,
    child: (Mode, FileRows<'_>),
) -> String {
    let (mode, rows) = child;
    match (from, declared) {
        (_, Some(CarryMode::Verbatim)) | (None, _) => input.to_owned(),
        (Some((Mode::Async, _)), None | Some(CarryMode::AsyncTerms)) if mode == Mode::Async => {
            pivot::carry_refined(input)
        }
        (Some((Mode::Async, _)), mode) => pivot::carry(input, true, mode.unwrap_or(CarryMode::AsyncTerms)),
        (Some((Mode::File { .. }, parent_dir)), _) => carried_file(input, &parent_dir, rows),
        (Some((Mode::Plain, _)), _) => input.to_owned(),
    }
}

/// For relative rows, carry only the name if the file lies outside the child's directory.
fn carried_file(input: &str, dir: &Path, rows: FileRows<'_>) -> String {
    let file = FileInput::parse(input, Style::HOST);
    let field = file.field;
    let path = || file.resolve(dir);
    match rows {
        FileRows::Names => field.to_owned(),
        FileRows::Paths(PathForm::Abbreviated) => abbreviate(&path()),
        FileRows::Paths(PathForm::Absolute) => ned_platform::path::shown(&path()).into_owned(),
        FileRows::Relative(rows_dir) => match path().strip_prefix(rows_dir) {
            Ok(inside) if field.is_empty() && !inside.as_os_str().is_empty() => {
                format!("{}/", ned_platform::path::shown(inside))
            }
            Ok(inside) => ned_platform::path::shown(inside).into_owned(),
            Err(_) => field.to_owned(),
        },
    }
}

/// Keep decorations before text inserted after the label.
fn prompt_decoration(range: std::ops::Range<usize>, kind: DecorKind) -> Decoration {
    Decoration {
        range,
        kind,
        priority: 0,
        scope: DecorScope::Buffer,
        gravity: (Gravity::Left, Gravity::Left),
        evaporate: false,
        data: None,
    }
}

/// In the three name prompts the selected row completes the input. Elsewhere
/// the input is a filter, and inserting a candidate can even switch groups.
fn filtering(key: &ned_core::keymap::KeyCtx<'_>) -> bool {
    let ed = key.editor();
    key.view()
        .and_then(|view| prompt::buffer::of_view(ed, view))
        .and_then(|prompt| session_for_prompt(ed, prompt))
        .is_some_and(|s| {
            !matches!(
                s.question.as_ref().map(|q| q.command.as_ref()),
                Some("file.find" | "command.execute" | "buffer.switch")
            )
        })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    map::define_predicate(reg, "picker.filtering", Predicate::Key(filtering))?;
    reg.prompt_completer(Rc::new(CompletionSessions));
    ned_core::help::define_buffer_note(reg, |ed, buffer| {
        let id = *ed.ext.get::<Sessions>()?.by_buffer.get(&buffer)?;
        let sources = by_id(ed, id)?.spec.source.narrowing();
        if sources.is_empty() {
            return None;
        }
        let keys = ned_core::buffer::narrow::describe_keys(sources);
        Some(format!("Narrowing keys: {keys}"))
    });
    child_map(reg, SESSION_MAP, prompt::buffer::PROMPT_MAP);
    reg.command(CommandDef::anywhere(
        RESUME_COMMAND,
        "Run the command of the last picker or completing prompt again, with its input and its current \
         candidate first.",
        Handler::Async(resume),
    ))
    .map(drop)
}

/// Remove the parent when the unit unloads only if this call added it.
pub fn child_map(reg: &mut Registrar<'_>, name: &str, parent: &str) -> KeymapId {
    let (map, parent) = (reg.keymap(name), reg.keymap(parent));
    let unit = reg.unit();
    if let Some(km) = reg.editor().reg.keymaps.get_mut(map)
        && !km.parents.contains(&parent)
    {
        km.parents.push(parent);
        reg.editor().units.record(
            unit,
            Box::new(move |cx| {
                if let Some(km) = cx.editor().reg.keymaps.get_mut(map) {
                    km.parents.retain(|p| *p != parent);
                }
            }),
        );
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_visit_restarts_on_a_drive_after_its_separator() {
        for input in ["C:/src/x", "C:/src/x:", "C:/src/x:2", r"C:\src\x:2:3"] {
            assert_eq!(tidied_in(input, Style::Windows, true), None, "{input}");
        }
        assert_eq!(tidied_in("C:/src/x:/", Style::Windows, true), Some("x:/"));
        assert_eq!(tidied_in("C:/src/x:", Style::Windows, false), Some("x:"));
    }

    #[test]
    fn file_prompts_list_the_active_root_and_match_only_its_field() {
        for (input, directory, field) in [
            ("d:/home/e:", "e:/", "e:"),
            ("d:/home/e:/", "e:/", ""),
            (r"D:\home\E:\", "E:/", ""),
            (r"D:\home\E:\sr", "E:/", "sr"),
            ("d:/home/e:///server/share", "//server/share", ""),
            (r"D:\home\\\server\share\sr", "//server/share/", "sr"),
            (r"D:\home\\\?\E:", "E:/", "E:"),
            (r"D:\home\\\?\UNC\server\share\sr", "//server/share/", "sr"),
            (r"D:\home\~\sr", "~/", "sr"),
        ] {
            let file = FileInput::parse(input, Style::Windows);
            let listed = ned_platform::path::prompt_path_in(file.directory, Style::Windows);
            assert_eq!((listed.as_ref(), file.field), (directory, field), "{input}");
        }
        let unix = FileInput::parse("/home/C:/sr", Style::Unix);
        assert_eq!((unix.directory, unix.field, unix.shadow), ("/home/C:/", "sr", 0));
    }

    #[test]
    fn ignore_flags_are_tool_specific_and_clusters_split_into_their_flags() {
        use ned_search::walk::IgnoreMode;

        let typed = |words: &[&str]| words.iter().map(|w| Arc::from(*w)).collect::<Vec<Arc<str>>>();
        let mapped = ["-i", "-F", "-g", "--glob", "-t"];
        let valued = [("-g", "--glob"), ("-t", "--type")];
        let split = |words: &[&str]| {
            split_flags(&typed(words), &mapped, &valued)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            unmapped_flag(&typed(&["-u", "--no-ignore"]), &mapped, &valued),
            None
        );
        assert_eq!(
            unmapped_flag(&typed(&["-I", "--no-ignore"]), &mapped, &valued),
            Some("-I")
        );
        assert_eq!(split(&["-iF", "x"]), ["-i", "-F", "x"]);
        assert_eq!(
            split(&["-ig*.c"]),
            ["-i", "-g*.c"],
            "a valued flag takes the rest"
        );
        assert_eq!(split(&["-it", "rust"]), ["-i", "-t", "rust"], "or the next word");
        assert_eq!(split(&["-uF"]), ["-u", "-F"], "an ignore flag in a cluster");
        assert_eq!(
            split(&["-trust", "-uu"]),
            ["-trust", "-uu"],
            "joined values and whole flags stay"
        );
        assert_eq!(
            split(&["-iX"]),
            ["-iX"],
            "a cluster with an unmapped letter stays whole"
        );
        assert_eq!(
            unmapped_flag(&split_flags(&typed(&["-iX"]), &mapped, &valued), &mapped, &valued),
            Some("-iX")
        );
        for (flag, expected) in [
            ("-tlisp", IgnoreMode::Standard),
            ("-I", IgnoreMode::Standard),
            ("-u", IgnoreMode::None),
            ("-uF", IgnoreMode::None),
            ("--no-require-git", IgnoreMode::Standard),
        ] {
            let words = typed(&[flag]);
            let flags = split_flags(&words, &mapped, &valued);
            assert_eq!(ignore_mode(&flags), expected, "{flag}");
        }
    }

    #[test]
    fn a_file_prompt_carries_its_file_as_the_childs_rows_name_files() {
        let file = Mode::File {
            dir_only: false,
            seed_answers: false,
        };
        let home = ned_platform::path::shown(&ned_platform::dirs::home().unwrap_or_default()).into_owned();
        let from = || Some((file, PathBuf::from("/p")));
        let into = |input: &str, mode: Mode, rows: FileRows<'_>| carried(input, from(), None, (mode, rows));
        let (abbreviated, absolute) = (
            FileRows::Paths(PathForm::Abbreviated),
            FileRows::Paths(PathForm::Absolute),
        );
        assert_eq!(into("~/x/al", Mode::Plain, abbreviated), "~/x/al");
        assert_eq!(
            into(&format!("{home}/x/al"), Mode::Plain, abbreviated),
            "~/x/al",
            "the recent files' form whatever the input's"
        );
        assert_eq!(
            into("~/x//etc/al", Mode::Plain, abbreviated),
            "/etc/al",
            "a `//` restarts the path"
        );
        assert_eq!(
            into("~/x/", Mode::Plain, abbreviated),
            "~/x/",
            "a directory keeps its slash"
        );
        assert_eq!(into("~/x/al", Mode::Plain, absolute), format!("{home}/x/al"));
        assert_eq!(
            into("src/al", Mode::Plain, absolute),
            "/p/src/al",
            "relative to the prompt's directory"
        );
        for mode in [Mode::Plain, Mode::Async] {
            assert_eq!(
                into("~/x/al", mode, FileRows::Names),
                "al",
                "{mode:?}: the name typed"
            );
            assert_eq!(
                into("~/x/", mode, FileRows::Names),
                "",
                "{mode:?}: the directory carries nothing"
            );
        }
        assert_eq!(
            carried(
                "~/x/al",
                from(),
                Some(CarryMode::Verbatim),
                (Mode::Plain, FileRows::Names)
            ),
            "~/x/al",
            "a picker may take the input as it is"
        );
    }
}
