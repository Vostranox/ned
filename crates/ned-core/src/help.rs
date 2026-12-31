// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Help and settings. Placeholders let key schemes bind commands before registration.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, CommandId, Prio, UnitId, ViewId};
use ned_platform::dirs::Dirs;
use ned_platform::fs::{Bytes, FileKind, SaveRequest, Vfs};
use ned_store::settings_toml::{self, Setting, SettingEdit, SettingsFile};
pub use ned_store::settings_toml::{Refused, SCHEMA_LINE, VERSION_KEY};
use serde_json::Value as Json;

use crate::command::args::{ArgValue, Args};
use crate::command::def::{CmdError, CmdFlags, CmdResult, CommandDef, Handler};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx, ReadCx};
use crate::editor::Editor;
use crate::files::save;
use crate::keymap::describe::KeyNames;
use crate::menu::MenuSpec;
use crate::option::store;
use crate::prompt::Asker;
use crate::registry::{RegisterError, Registrar};
use crate::session::recipe::value_from_json;
use crate::value::Value;

pub const SETTINGS_FILE: &str = "settings.toml";

/// Saved options to apply when Lua defines or redefines them.
#[derive(Default)]
pub struct DeferredSettings(pub Vec<Setting>);

/// The last file values, independent of the options applied to this session.
#[derive(Default)]
pub struct SettingsBaseline {
    pub entries: Vec<Setting>,
    pub rejected_tables: std::collections::HashSet<String>,
}

impl SettingsBaseline {
    pub fn get(&self, name: &str) -> Option<&Json> {
        self.entries.iter().rfind(|s| s.option == name).map(|s| &s.value)
    }

    /// A bare start skips the file. Read it once for comparison without applying it.
    pub async fn ensure(core: &AsyncCx) -> CmdResult {
        let path = core.read(|r| {
            let ext = &r.editor().ext;
            ext.get::<Dirs>()
                .filter(|_| ext.get::<Self>().is_none())
                .map(|d| d.config().join(SETTINGS_FILE))
        })?;
        let Some(path) = path else { return Ok(()) };
        let read = core.services().cpu.run(Prio::Io, CancelToken::never(), move |_| {
            let snapshot = ned_platform::fs::atomic::FileSnapshot::read(&path).ok()?;
            let file = SettingsFile::parse(std::str::from_utf8(snapshot.bytes()?).ok()?).ok()?;
            Some(file.into_settings().0)
        });
        let entries = read.await.map_err(|_| CmdError::Cancelled)?.unwrap_or_default();
        core.update(|cx| {
            let ext = &mut cx.editor().ext;
            if ext.get::<Self>().is_none() {
                ext.insert(Self {
                    entries,
                    ..Default::default()
                });
            }
        })?;
        Ok(())
    }
}

/// Reapply unsaved settings once the package has finished defining its options.
pub struct PackageSettings(pub fn(&mut Cx<'_>, UnitId));

pub const DESCRIBE_MINOR_MODE: &str = "help.describe_minor_mode";

/// Keep sorted for binary search.
pub const CATALOGUE: &[&str] = &[
    "act.async_shell_command",
    "act.at_point",
    "act.copy",
    "act.copy_file",
    "act.copy_relative_path",
    "act.cycle",
    "act.delete_file",
    "act.dir_jump",
    "act.extract",
    "act.find_here",
    "act.help",
    "act.insert",
    "act.insert_relative_path",
    "act.jump",
    "act.kill_buffer",
    "act.next_symbol",
    "act.open_externally",
    "act.previous_symbol",
    "act.rename_file",
    "act.run",
    "act.search_here",
    "act.shell_command",
    "agents.ask",
    "agents.cancel",
    "agents.git_status",
    "agents.insert_reply",
    "agents.kill",
    "agents.list",
    "agents.new_here",
    "agents.new_project",
    "agents.new_worktree",
    "agents.next_attention",
    "agents.next_waiting",
    "agents.resume",
    "agents.review",
    "agents.select",
    "agents.send",
    "agents.send_diagnostics",
    "agents.send_target",
    "agents.switch",
    "agents.toggle_sharing",
    "archive.extract",
    "archive.mark",
    "archive.sort",
    "archive.unmark",
    "archive.unmark_all",
    "blame.copy_hash",
    "buffer.kill",
    "buffer.kill_current",
    "buffer.kill_matching",
    "buffer.kill_others",
    "buffer.list",
    "buffer.next",
    "buffer.previous",
    "buffer.rename",
    "buffer.revert",
    "buffer.scratch",
    "buffer.switch",
    "button.press",
    "case.camel_case",
    "case.capital_snake_case",
    "case.capitalize_dwim",
    "case.capitalize_word",
    "case.downcase_dwim",
    "case.inflection_all_cycle",
    "case.inflection_cycle",
    "case.kebab_case",
    "case.pascal_case",
    "case.snake_case",
    "case.upcase_dwim",
    "case.upper_snake_case",
    "checkpoint.create",
    "checkpoint.list",
    "clipboard.copy",
    "clipboard.paste",
    "color.preview_toggle",
    "command.execute",
    "command.history_pick",
    "command.repeat",
    "compare.buffers",
    "compare.copy_hunk",
    "compare.end",
    "compare.files",
    "compare.layout_toggle",
    "compare.next_hunk",
    "compare.previous_hunk",
    "compare.revert_hunk",
    "compare.with_head",
    "compare.with_index",
    "compare.with_revision",
    "compile.here",
    "compile.kill",
    "compile.next_message",
    "compile.open_link",
    "compile.previous_message",
    "compile.project",
    "compile.prompt_dir",
    "compile.prompt_root",
    "compile.recompile",
    "compile.send_input",
    "complete.at_point",
    "completion.accept",
    "completion.doc_toggle",
    "completion.first",
    "completion.group_next",
    "completion.group_previous",
    "completion.inline_accept",
    "completion.inline_next",
    "completion.inline_previous",
    "completion.insert_separator",
    "completion.last",
    "completion.list_choose",
    "completion.list_next",
    "completion.list_previous",
    "completion.list_search",
    "completion.next",
    "completion.previous",
    "conflict.keep_base",
    "conflict.keep_both",
    "conflict.keep_current",
    "conflict.keep_ours",
    "conflict.keep_theirs",
    "conflict.menu",
    "conflict.merge_next",
    "conflict.merge_previous",
    "conflict.merge_take",
    "conflict.merge_view",
    "conflict.next",
    "conflict.previous",
    "cursors.hide_unmatched_quit",
    "cursors.hide_unmatched_toggle",
    "cursors.increment",
    "cursors.insert_numbers",
    "cursors.line_starts",
    "cursors.mark_all_dwim",
    "cursors.mark_next",
    "cursors.mark_previous",
    "cursors.quit",
    "cursors.regexp_mark",
    "cursors.repeat_command",
    "cursors.skip_next",
    "cursors.skip_previous",
    "cursors.unmark_next",
    "cursors.unmark_previous",
    "diff.hunk_next",
    "diff.hunk_previous",
    "diff.refine_hunk",
    "dir.change_marks",
    "dir.chgrp",
    "dir.chmod",
    "dir.chown",
    "dir.compress",
    "dir.compress_to",
    "dir.copy_dir",
    "dir.copy_full",
    "dir.copy_name",
    "dir.create_file",
    "dir.details_toggle",
    "dir.duplicate",
    "dir.find_files",
    "dir.find_files_again",
    "dir.find_regexp",
    "dir.find_replace_regexp",
    "dir.git_menu",
    "dir.hardlink",
    "dir.hide_subdir",
    "dir.insert_subdir",
    "dir.jump_dwim",
    "dir.layout_toggle",
    "dir.mark_containing",
    "dir.narrow",
    "dir.omit_mode",
    "dir.or_file",
    "dir.relsymlink",
    "dir.rename_regexp",
    "dir.sort",
    "dir.subtree_close",
    "dir.subtree_toggle",
    "dir.symlink",
    "dir.touch",
    "dir.up",
    "dir.yank_menu",
    "dir.zoxide",
    "edit.align_regexp",
    "edit.comment_dwim",
    "edit.comment_line",
    "edit.copy_line",
    "edit.copy_region",
    "edit.cycle_spacing",
    "edit.decrement_number",
    "edit.delete_backward_char",
    "edit.delete_backward_dwim",
    "edit.delete_char",
    "edit.delete_forward_dwim",
    "edit.delete_horizontal_space",
    "edit.duplicate",
    "edit.electric_newline",
    "edit.fill_paragraph",
    "edit.increment_number",
    "edit.indent_for_tab",
    "edit.indent_region",
    "edit.indent_rigidly",
    "edit.indent_rigidly_left",
    "edit.indent_rigidly_left_to_tab_stop",
    "edit.indent_rigidly_right",
    "edit.indent_rigidly_right_to_tab_stop",
    "edit.join_next",
    "edit.join_previous",
    "edit.kill_expression",
    "edit.kill_line",
    "edit.kill_line_above",
    "edit.kill_region",
    "edit.kill_region_or_line",
    "edit.kill_visual_line",
    "edit.kill_whole_line",
    "edit.kill_word",
    "edit.kill_word_backward",
    "edit.move_lines_down",
    "edit.move_lines_up",
    "edit.newline",
    "edit.open_line_above",
    "edit.open_line_below",
    "edit.self_insert",
    "edit.sort_lines",
    "edit.sort_lines_unique",
    "edit.surround_add",
    "edit.surround_delete",
    "edit.surround_replace",
    "edit.tab_to_tab_stop",
    "edit.tabify",
    "edit.untabify",
    "edit.wrap_pair",
    "edit.yank",
    "edit.yank_pop",
    "edit.zap_to_char",
    "edit_session.cancel",
    "edit_session.finish",
    "extensions.list",
    "file.auto_revert_toggle",
    "file.encoding_actions",
    "file.find",
    "file.find_at_point",
    "file.find_here",
    "file.find_project",
    "file.find_root",
    "file.locate",
    "file.recent",
    "file.recover_session",
    "file.reopen_with_encoding",
    "file.save",
    "file.save_some",
    "file.set_encoding",
    "file.set_line_endings",
    "file.show_encoding",
    "file.sudo_edit",
    "file.write",
    "fold.close",
    "fold.close_all",
    "fold.open",
    "fold.open_all",
    "fold.toggle",
    "font.select",
    "format.buffer",
    "format.region",
    "frame.delete",
    "frame.new",
    "frame.other",
    "frame.suspend",
    "git.blame_copy_short_hash",
    "git.blame_next_chunk",
    "git.blame_previous_chunk",
    "git.blame_show_commit",
    "git.branches_pick",
    "git.commit_toggle_diff",
    "git.conflict_keep_all",
    "git.conflict_keep_base",
    "git.conflict_keep_both",
    "git.conflict_keep_current",
    "git.conflict_keep_lower",
    "git.conflict_keep_upper",
    "git.dispatch",
    "git.file_dispatch",
    "git.find_file",
    "git.hunk_compare",
    "git.hunk_next",
    "git.hunk_previous",
    "git.log",
    "git.log_file",
    "git.log_line",
    "git.preview",
    "git.rebase_move_down",
    "git.rebase_move_up",
    "git.section_level_1",
    "git.section_level_2",
    "git.section_level_3",
    "git.section_level_4",
    "git.section_next",
    "git.section_previous",
    "git.staging",
    "git.stash_pick",
    "git.status_dwim",
    "git.status_pick",
    "git.switch_repo",
    "git.visit_other",
    "goto.line",
    "grep.here",
    "grep.project",
    "help.about",
    "help.at_point",
    "help.back",
    "help.copy_example",
    "help.describe_bindings",
    "help.describe_command",
    "help.describe_encoding",
    "help.describe_event",
    "help.describe_face",
    "help.describe_function",
    "help.describe_key",
    "help.describe_key_briefly",
    "help.describe_keymap",
    "help.describe_minor_mode",
    "help.describe_mode",
    "help.describe_option",
    "help.describe_package",
    "help.describe_position",
    "help.describe_syntax",
    "help.forward",
    "help.help",
    "help.license",
    "help.lossage",
    "help.next_link",
    "help.packages",
    "help.previous_link",
    "help.quit",
    "help.search",
    "help.setup_lua_ls",
    "help.show",
    "help.version",
    "help.where_is",
    "hex.exit",
    "hex.find_file",
    "hex.goto_offset",
    "hex.mode",
    "hex.redo",
    "hex.save",
    "hex.self_insert",
    "hex.undo",
    "index.files",
    "index.forget",
    "index.git_files",
    "index.reload",
    "isearch.abort",
    "isearch.cursors_all",
    "isearch.expand",
    "isearch.export",
    "isearch.first",
    "isearch.history_next",
    "isearch.history_pick",
    "isearch.history_previous",
    "isearch.jump_label",
    "isearch.last",
    "isearch.query_replace",
    "isearch.yank",
    "jobs.list",
    "jump.back",
    "jump.char_timer",
    "jump.clear",
    "jump.forward",
    "jump.line",
    "keyboard.quit_dwim",
    "keys.export",
    "keys.key_hints_toggle",
    "keys.reference",
    "keys.unbound",
    "language.install",
    "language.new",
    "list.edit_abort",
    "list.edit_commit",
    "list.edit_toggle",
    "list.next",
    "list.preview",
    "list.previous",
    "list.visit",
    "list.visit_other",
    "live.actions",
    "live.back",
    "live.close_finished",
    "live.copy_output",
    "live.filter",
    "live.kill",
    "live.next_group",
    "live.previous_group",
    "live.select_index",
    "live.send_selection",
    "live.side",
    "live.side_focus",
    "live.switch",
    "live.toggle_follow",
    "locus.next_no_select",
    "locus.previous_no_select",
    "lookup.env",
    "lookup.executable",
    "lsp.call_hierarchy",
    "lsp.diagnostics_pick",
    "lsp.hover",
    "lsp.menu",
    "lsp.signature",
    "lsp.type_hierarchy",
    "lua.eval_buffer",
    "lua.eval_expression",
    "lua.eval_last",
    "lua.eval_region",
    "macro.bind",
    "macro.call",
    "macro.edit",
    "macro.end",
    "macro.end_or_call",
    "macro.name",
    "macro.ring_next",
    "macro.ring_previous",
    "macro.save",
    "macro.start",
    "mark.exchange",
    "mark.pick",
    "mark.pick_global",
    "mark.pop",
    "mark.set",
    "markdown.open_link",
    "markdown.preview",
    "menu.quit",
    "messages.show",
    "modal.append",
    "modal.insert",
    "modal.insert_replace",
    "modal.normal_once",
    "modal.normal_toggle",
    "mode.redetect",
    "mode.set_major",
    "move.big_word_next_end",
    "move.big_word_next_start",
    "move.big_word_previous_end",
    "move.big_word_previous_start",
    "move.buffer_end",
    "move.buffer_start",
    "move.definition_end",
    "move.definition_start",
    "move.down",
    "move.expression_backward",
    "move.expression_forward",
    "move.group_backward",
    "move.group_forward",
    "move.group_in",
    "move.group_out",
    "move.indentation",
    "move.left",
    "move.match_pair",
    "move.paragraph_backward",
    "move.paragraph_forward",
    "move.right",
    "move.symbol_backward",
    "move.symbol_forward",
    "move.up",
    "move.visual_line_end",
    "move.visual_line_start",
    "move.word_backward",
    "move.word_forward",
    "move.word_next_end",
    "move.word_next_start",
    "move.word_previous_end",
    "move.word_previous_start",
    "outline.pick",
    "pairs.delete_backward",
    "pairs.insert",
    "path.copy_dir",
    "path.copy_full",
    "path.copy_name",
    "picker.chip",
    "picker.chip_next",
    "picker.chip_previous",
    "picker.preview_toggle",
    "picker.resume",
    "pin.act",
    "pin.delete",
    "pin.jump",
    "pin.list",
    "pin.rename",
    "pin.set",
    "pin.store",
    "pkg.reload",
    "popup.select",
    "popup.toggle",
    "popup.toggle_type",
    "prefix.universal",
    "process.kill",
    "process.kill_hard",
    "project.find_file",
    "project.switch",
    "prompt.abort",
    "prompt.abort_all",
    "prompt.export",
    "prompt.history_next",
    "prompt.history_next_or_clear",
    "prompt.history_pick",
    "prompt.history_previous",
    "prompt.index_files",
    "prompt.input_start",
    "prompt.layout_toggle",
    "prompt.narrow_delete",
    "prompt.next_line_or_history",
    "prompt.pivot",
    "prompt.pivot_dirs",
    "prompt.pivot_root",
    "prompt.previous_line_or_history",
    "prompt.submit",
    "prompt.submit_input",
    "quick_terminal.toggle",
    "remote.cleanup",
    "replace.query",
    "replace.query_regexp",
    "replace.regexp",
    "search.backward",
    "search.forward",
    "search.in_region",
    "search.next_match",
    "search.previous_match",
    "select.buffer",
    "select.definition",
    "select.expression",
    "select.inside",
    "select.line",
    "select.match_around",
    "select.match_inside",
    "select.paragraph",
    "select.rectangle_toggle",
    "select.word",
    "server.exit",
    "server.restart",
    "settings.defaults",
    "settings.menu",
    "settings.open_file",
    "settings.open_init",
    "settings.restore_defaults",
    "settings.save",
    "shell.async_here",
    "shell.async_project",
    "shell.async_run",
    "shell.prompt_dir",
    "shell.prompt_root",
    "snippet.exit",
    "snippet.expand",
    "snippet.insert",
    "snippet.next_field",
    "snippet.previous_field",
    "snippet.self_insert",
    "space.add_buffer",
    "space.kill",
    "space.move_buffer",
    "space.new",
    "space.remove_buffer",
    "space.rename",
    "space.switch",
    "startup.report",
    "symbol.definition",
    "symbol.pick_project",
    "symbol.references",
    "tab.close",
    "tab.close_others",
    "tab.rename",
    "tab.switch",
    "terminal.cd",
    "terminal.copy_mode",
    "terminal.dir",
    "terminal.edit_input",
    "terminal.insert_history",
    "terminal.insert_screen",
    "terminal.line_to_shell",
    "terminal.new_here",
    "terminal.passthrough_toggle",
    "terminal.prompt_next",
    "terminal.prompt_previous",
    "terminal.run",
    "terminal.select_command",
    "terminal.select_output",
    "terminal.send_region",
    "terminal.send_target",
    "terminal.switch",
    "terminal.to_compile",
    "terminal.toggle",
    "terminal.zoom",
    "theme.check",
    "theme.preview",
    "theme.select",
    "ui.line_numbers_toggle",
    "ui.text_scale_adjust",
    "undo.redo",
    "undo.tree",
    "undo.undo",
    "undo_tree.backward",
    "undo_tree.compare",
    "undo_tree.confirm",
    "undo_tree.diff",
    "undo_tree.diff_mark",
    "undo_tree.diff_unmark",
    "undo_tree.forward",
    "undo_tree.goto_last_saved",
    "undo_tree.goto_next_saved",
    "undo_tree.next",
    "undo_tree.next_root",
    "undo_tree.previous",
    "undo_tree.quit",
    "undo_tree.save",
    "undo_tree.stem_end",
    "undo_tree.stem_root",
    "view.half_page_down",
    "view.half_page_up",
    "view.page_down",
    "view.page_up",
    "view.recenter_cycle",
    "view.scroll_left",
    "view.scroll_right",
    "view.toggle_truncate_lines",
    "view.toggle_word_wrap",
    "view.visual_line_mode",
    "whitespace.toggle",
    "window.balance",
    "window.delete",
    "window.delete_others",
    "window.kill_buffer_and_window",
    "window.other",
    "window.quit_and_kill",
    "window.rotate",
    "window.shrink",
    "window.side_collapse",
    "window.side_next",
    "window.side_toggle",
    "window.split_below",
    "window.split_right",
    "window.swap",
];

pub fn catalogued(name: &str) -> bool {
    CATALOGUE.binary_search(&name).is_ok()
}

pub const SET_MAJOR: &str = "mode.set_major";

/// Resolve notes when the page opens so they reflect the current menu switches.
/// The menus are those already listed for key bindings.
pub type CommandNote = fn(&ReadCx<'_>, &mut KeyNames<'_>, &str, &[Rc<MenuSpec>]) -> Option<String>;

#[derive(Default)]
struct CommandNotes(Vec<(UnitId, CommandNote)>);

pub fn define_command_note(reg: &mut Registrar<'_>, note: CommandNote) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<CommandNotes>()
        .0
        .push((unit, note));
    reg.record(move |cx| {
        if let Some(notes) = cx.editor().ext.get_mut::<CommandNotes>() {
            notes.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

pub fn command_notes(
    rcx: &ReadCx<'_>,
    keys: &mut KeyNames<'_>,
    name: &str,
    menus: &[Rc<MenuSpec>],
) -> Vec<String> {
    rcx.editor()
        .ext
        .get::<CommandNotes>()
        .map(|notes| {
            notes
                .0
                .iter()
                .filter_map(|(_, note)| note(rcx, keys, name, menus))
                .collect()
        })
        .unwrap_or_default()
}

pub type BufferNote = fn(&Editor, BufferId) -> Option<String>;

#[derive(Default)]
struct BufferNotes(Vec<(UnitId, BufferNote)>);

pub fn define_buffer_note(reg: &mut Registrar<'_>, note: BufferNote) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<BufferNotes>()
        .0
        .push((unit, note));
    reg.record(move |cx| {
        if let Some(notes) = cx.editor().ext.get_mut::<BufferNotes>() {
            notes.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

pub fn buffer_notes(ed: &Editor, b: BufferId) -> Vec<String> {
    ed.ext
        .get::<BufferNotes>()
        .map(|notes| notes.0.iter().filter_map(|(_, note)| note(ed, b)).collect())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HelpKind {
    Command,
    Option,
    Key,
    Face,
    Mode,
    /// Lua API documentation comes from the LuaLS stubs.
    Function,
    Guide,
    /// A snippet of a guide, named by its opening comment or first nonblank line.
    Example,
    Keymap,
    /// Also covers feature lighters.
    MinorMode,
    /// All registrations under a name.
    Symbol,
    Package,
}

/// The kinds the help search finds, in the order of its chips. `picker.chip` numbers them from one.
pub const SEARCH_KINDS: [HelpKind; 9] = [
    HelpKind::Command,
    HelpKind::Option,
    HelpKind::Key,
    HelpKind::Face,
    HelpKind::Mode,
    HelpKind::Function,
    HelpKind::Guide,
    HelpKind::Example,
    HelpKind::Keymap,
];

impl HelpKind {
    pub fn plural(self) -> &'static str {
        match self {
            HelpKind::Command => "Commands",
            HelpKind::Option => "Options",
            HelpKind::Key => "Keys",
            HelpKind::Face => "Faces",
            HelpKind::Mode => "Modes",
            HelpKind::Function => "Lua",
            HelpKind::Guide => "Guides",
            HelpKind::Example => "Examples",
            HelpKind::Keymap => "Keymaps",
            HelpKind::MinorMode => "Minor modes",
            HelpKind::Symbol => "Names",
            HelpKind::Package => "Packages",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            HelpKind::Command => "command",
            HelpKind::Option => "option",
            HelpKind::Key => "key",
            HelpKind::Face => "face",
            HelpKind::Mode => "mode",
            HelpKind::Function => "lua",
            HelpKind::Guide => "guide",
            HelpKind::Example => "example",
            HelpKind::Keymap => "keymap",
            HelpKind::MinorMode => "minor mode",
            HelpKind::Symbol => "name",
            HelpKind::Package => "package",
        }
    }

    pub fn of_plural(plural: &str) -> Option<HelpKind> {
        SEARCH_KINDS
            .into_iter()
            .find(|kind| kind.plural().eq_ignore_ascii_case(plural))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HelpTarget {
    pub kind: HelpKind,
    pub name: Arc<str>,
}

impl HelpTarget {
    pub fn new(kind: HelpKind, name: impl Into<Arc<str>>) -> HelpTarget {
        HelpTarget {
            kind,
            name: name.into(),
        }
    }
}

pub type HelpPages = fn(&AsyncCx, &HelpTarget, ViewId) -> Option<String>;

#[derive(Default)]
struct PageMakers(Vec<(UnitId, HelpPages)>);

/// The completer previews pages without linking `ned-edit`. Unit rollback restores the prior provider.
pub fn define_help_pages(reg: &mut Registrar<'_>, pages: HelpPages) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<PageMakers>()
        .0
        .push((unit, pages));
    reg.record(move |cx| {
        if let Some(makers) = cx.editor().ext.get_mut::<PageMakers>() {
            makers.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

/// Call outside an update. Keys and option values depend on `view`.
pub fn help_page(core: &AsyncCx, target: &HelpTarget, view: ViewId) -> Option<String> {
    let maker = core
        .read(|r| {
            r.editor()
                .ext
                .get::<PageMakers>()
                .and_then(|makers| makers.0.last().map(|(_, maker)| *maker))
        })
        .ok()
        .flatten()?;
    maker(core, target, view)
}

pub const SEARCH_PICKER: &str = "help";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchEntry {
    pub target: HelpTarget,
    pub key: Option<Arc<str>>,
    /// The command it runs, if it is a key.
    pub runs: Option<Arc<str>>,
    /// The first sentence of its documentation.
    pub doc: Arc<str>,
    /// Searchable text omitted from the row.
    pub body: Arc<str>,
    /// Group used when listing this kind without a query.
    pub section: Option<Arc<str>>,
}

impl SearchEntry {
    pub fn new(kind: HelpKind, name: impl Into<Arc<str>>, doc: impl Into<Arc<str>>) -> SearchEntry {
        SearchEntry {
            target: HelpTarget::new(kind, name),
            key: None,
            runs: None,
            doc: doc.into(),
            body: Arc::from(""),
            section: None,
        }
    }

    #[must_use]
    pub fn with_key(mut self, key: impl Into<Arc<str>>) -> SearchEntry {
        self.key = Some(key.into());
        self
    }

    #[must_use]
    pub fn with_runs(mut self, command: impl Into<Arc<str>>) -> SearchEntry {
        self.runs = Some(command.into());
        self
    }

    #[must_use]
    pub fn with_body(mut self, body: impl Into<Arc<str>>) -> SearchEntry {
        self.body = body.into();
        self
    }

    #[must_use]
    pub fn with_section(mut self, section: impl Into<Arc<str>>) -> SearchEntry {
        self.section = Some(section.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartSection {
    pub title: Arc<str>,
    pub entries: Vec<SearchEntry>,
    pub shown: usize,
}

#[derive(Clone, Debug, Default)]
pub struct SearchIndex {
    pub entries: Vec<SearchEntry>,
    pub start: Vec<StartSection>,
    /// The kind the search opens on; `None` opens on all.
    pub first: Option<HelpKind>,
}

#[derive(Default)]
struct OfferedSearch(Option<(SearchIndex, SearchBuilder, SearchLoader)>);

/// Re-reads a help index in its invoking view after a change to the active keys.
pub type SearchBuilder = std::rc::Rc<dyn Fn(&AsyncCx) -> Option<SearchIndex>>;

/// Reads the full help index when a category-only picker first switches categories.
pub type SearchLoader = fn(&mut crate::Cx<'_>, ViewId, Option<HelpKind>) -> SearchIndex;

/// Build the index before opening the picker so it sees the invoking window's keymaps.
pub fn offer_search(ed: &mut Editor, index: SearchIndex, refresh: SearchBuilder, loader: SearchLoader) {
    ed.ext.get_or_default::<OfferedSearch>().0 = Some((index, refresh, loader));
}

pub fn take_search(ed: &mut Editor) -> Option<(SearchIndex, SearchBuilder, SearchLoader)> {
    ed.ext
        .get_mut::<OfferedSearch>()
        .and_then(|offered| offered.0.take())
}

/// The kind disambiguates identical names. Input submitted without a row is a symbol.
pub type SearchChooser = fn(AsyncCx, Asker) -> LocalBoxFuture<'static, Result<HelpTarget, CmdError>>;

#[derive(Default)]
struct SearchChoosers(Vec<(UnitId, SearchChooser)>);

pub fn define_search_chooser(reg: &mut Registrar<'_>, chooser: SearchChooser) {
    let unit = reg.unit();
    reg.editor()
        .ext
        .get_or_default::<SearchChoosers>()
        .0
        .push((unit, chooser));
    reg.record(move |cx| {
        if let Some(choosers) = cx.editor().ext.get_mut::<SearchChoosers>() {
            choosers.0.retain(|(owner, _)| *owner != unit);
        }
    });
}

pub fn search_chooser(ed: &Editor) -> Option<SearchChooser> {
    ed.ext
        .get::<SearchChoosers>()
        .and_then(|choosers| choosers.0.last().map(|(_, chooser)| *chooser))
}

pub fn summary(doc: &str) -> String {
    let doc = doc.trim_start();
    let len: usize = doc
        .split_inclusive('\n')
        .take_while(|line| !line.trim().is_empty())
        .map(str::len)
        .sum();
    let paragraph = &doc[..len];
    // Find the sentence boundary in place so we copy the text only once.
    let mut end = 0;
    for word in paragraph.split_whitespace() {
        end = word.as_ptr() as usize - paragraph.as_ptr() as usize + word.len();
        if word.ends_with('.') && !matches!(word, "e.g." | "i.e.") {
            break;
        }
    }
    let sentence = &paragraph[..end];
    let mut blank = false;
    let joined = sentence.chars().all(|c| {
        let single = c == ' ' && !blank;
        let ok = !c.is_whitespace() || single;
        blank = c.is_whitespace();
        ok
    });
    if joined {
        return sentence.to_owned();
    }
    let mut out = String::with_capacity(sentence.len());
    for word in sentence.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub fn keyed_summary(keys: &mut KeyNames<'_>, doc: &str) -> String {
    let sentence = summary(doc);
    match keys.substitute(&sentence) {
        Cow::Borrowed(_) => sentence,
        Cow::Owned(named) => named,
    }
}

pub fn command_named(ed: &Editor, name: &str) -> Option<CommandId> {
    call_named(ed, name).map(|(command, _)| command)
}

/// An editing mode row such as `python-mode` falls back to `mode.set_major` with `python`.
pub fn call_named(ed: &Editor, name: &str) -> Option<(CommandId, Args)> {
    let commands = &ed.reg.commands;
    if let Some(command) = commands.id(name) {
        return Some((command, Args::default()));
    }
    let mode = name.strip_suffix("-mode").filter(|mode| {
        crate::mode::named(ed, mode).is_some_and(|id| crate::mode::is_editing_major(ed, id))
    })?;
    let args = Args(smallvec::smallvec![ArgValue::Text(Arc::from(mode))]);
    Some((commands.id(SET_MAJOR)?, args))
}

fn placeholder(name: &str) -> CommandDef {
    CommandDef::anywhere(name, "Not available yet.", Handler::Sync(not_available))
        .with_flags(CmdFlags::PLACEHOLDER | CmdFlags::NO_HISTORY)
}

fn not_available(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let name = cx
        .editor()
        .reg
        .commands
        .get(inv.command)
        .map_or_else(|| Arc::from("This command"), |def| Arc::clone(&def.name));
    Err(CmdError::user(format!("{name} is not available yet")))
}

/// Only placeholders owned by a unit count as registered.
fn registered(reg: &mut Registrar<'_>, name: &str) -> bool {
    let commands = &reg.editor().reg.commands;
    commands
        .id(name)
        .and_then(|id| commands.get(id))
        .is_some_and(|def| !def.flags.contains(CmdFlags::PLACEHOLDER) || def.owner != UnitId::default())
}

macro_rules! lua_stub {
    ($name:literal) => {
        ($name, include_str!(concat!("../../../runtime/lua/meta/", $name)))
    };
}

const LUA_STUBS: &[(&str, &str)] = &[
    lua_stub!("ned.lua"),
    lua_stub!("options.gen.lua"),
    lua_stub!("commands.gen.lua"),
    lua_stub!("events.gen.lua"),
    lua_stub!("cmd.gen.lua"),
];

/// LuaLS reads files on disk. Keep the bundled copy separate from the user's `--gen-meta` output.
pub async fn lua_libraries(vfs: &dyn Vfs, data: &Path) -> Result<Vec<PathBuf>, CmdError> {
    lua_libraries_in(vfs, data, ned_platform::path::checkout_root()).await
}

async fn lua_libraries_in(
    vfs: &dyn Vfs,
    data: &Path,
    checkout: Option<&Path>,
) -> Result<Vec<PathBuf>, CmdError> {
    let mut libraries = Vec::new();
    if let Some(root) = checkout
        && let Ok(tree) = vfs.canonicalize(&root.join("runtime/lua/meta")).await
    {
        libraries.push(tree);
    }
    let user = data.join("meta");
    if vfs
        .stat(&user.join("ned.lua"))
        .await
        .is_ok_and(|stat| stat.kind == FileKind::File)
    {
        libraries.push(user);
    }
    if libraries.is_empty() {
        let dir = data.join("runtime/lua/meta");
        let request = SaveRequest {
            create_parents: true,
            ..SaveRequest::default()
        };
        for &(name, text) in LUA_STUBS {
            let path = dir.join(name);
            let bytes = Bytes::from_static(text.as_bytes());
            if vfs.read(&path).await.is_ok_and(|old| old == bytes) {
                continue;
            }
            vfs.save(&path, bytes, &request)
                .await
                .map_err(|err| CmdError::user(format!("Cannot write {}: {err}", path.display())))?;
        }
        libraries.push(dir);
    }
    Ok(libraries)
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingChange {
    pub option: Arc<str>,
    /// For a table, its value before the menu edits.
    pub previous: Option<Value>,
    pub value: Value,
    pub reset: bool,
}

/// The writer rejects JSON null because TOML has no null.
fn json_of(value: &Value) -> Option<Json> {
    Some(match value {
        Value::Nil => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::from(*i),
        Value::Num(n) => serde_json::Number::from_f64(*n).map(Json::Number)?,
        Value::Str(s) => Json::String(s.to_string()),
        Value::List(items) => Json::Array(items.iter().map(json_of).collect::<Option<_>>()?),
        Value::Map(map) => Json::Object(
            map.iter()
                .map(|(k, v)| Some((k.to_string(), json_of(v)?)))
                .collect::<Option<_>>()?,
        ),
        Value::Handle(_) | Value::Script(_) => return None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSettings {
    pub path: PathBuf,
    /// An unparseable file is kept here and replaced with just the changes.
    pub kept_broken: Option<PathBuf>,
    /// The changes the file cannot hold. When these are all of them, nothing was written.
    pub refused: Vec<Refused>,
}

/// A table can acquire new fields between the prompt and the locked merge.
fn table_check(ed: &Editor, name: &str) -> Option<settings_toml::TableCheck> {
    let id = ed.reg.options.id(name)?;
    let validate = store::validator(ed, id)?;
    let ty = ed.reg.options.get(id)?.ty.clone();
    Some(Arc::new(move |json| {
        let value = ty.normalize(value_from_json(json));
        ty.check(&value)?;
        validate(&value).map_err(|err| err.to_string())
    }))
}

/// Re-read the file and patch only changed keys to preserve hand edits.
pub async fn save_settings(core: &AsyncCx, changes: &[SettingChange]) -> Result<SavedSettings, CmdError> {
    let (path, locks) = core
        .read(|r| {
            let ed = r.editor();
            // The runtime lock includes `-Q`, which writes no state. Normal editors can share
            // the same state directory even when their runtime directories differ.
            let bare = ed.bare();
            ed.ext.get::<Dirs>().map(|dirs| {
                let mut locks = vec![dirs.runtime().to_path_buf()];
                if !bare {
                    locks.insert(0, dirs.state().to_path_buf());
                }
                (dirs.config().join(SETTINGS_FILE), locks)
            })
        })?
        .ok_or_else(|| CmdError::user("No configuration directory to save settings in"))?;
    let mut refused = Vec::new();
    let mut edits = Vec::with_capacity(changes.len());
    for change in changes {
        let option = change.option.to_string();
        let value = if change.reset && change.previous.is_none() {
            Some(Json::Null)
        } else {
            json_of(&change.value)
        };
        match (change.previous.as_ref().map(json_of), value) {
            (Some(None), _) | (_, None) => refused.push(Refused {
                option,
                reason: "this value cannot be saved".to_owned(),
            }),
            (table, Some(value)) => edits.push(SettingEdit {
                option,
                table: table.flatten(),
                value,
                reset: change.reset,
                ..Default::default()
            }),
        }
    }
    if edits.is_empty() && !refused.is_empty() {
        return Ok(SavedSettings {
            path,
            kept_broken: None,
            refused,
        });
    }
    let target = path.clone();
    let copies = core.read(|r| {
        let ed = r.editor();
        if let Some(saved) = ed.ext.get::<SettingsBaseline>() {
            for edit in &mut edits {
                edit.previous = Some(saved.get(&edit.option).cloned().unwrap_or(Json::Null));
                if edit.table.is_some() {
                    edit.check = table_check(ed, &edit.option);
                }
            }
        }
        save::copies(ed)
    })?;
    let saving = core.services().cpu.run(Prio::Io, CancelToken::never(), move |_| {
        settings_toml::save(&target, &locks, copies, &edits)
    });
    let saved = save::uncut(core, saving)
        .await?
        .map_err(|_| CmdError::Cancelled)?;
    let report = saved.map_err(|err| CmdError::user(err.to_string()))?;
    refused.extend(report.refused);
    if !report.written.is_empty() {
        core.update(|cx| {
            if let Some(saved) = cx.editor().ext.get_mut::<SettingsBaseline>() {
                saved
                    .rejected_tables
                    .retain(|name| !report.written.contains_key(name));
                saved
                    .entries
                    .retain(|entry| !report.written.contains_key(&entry.option));
                saved.entries.extend(report.written.values().flatten().cloned());
            }
            let entries = &mut cx.editor().ext.get_or_default::<DeferredSettings>().0;
            entries.retain(|entry| !report.written.contains_key(&entry.option));
            entries.extend(report.written.into_values().flatten());
        })?;
    }
    Ok(SavedSettings {
        path,
        kept_broken: report.kept_broken,
        refused,
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for &name in CATALOGUE {
        if !registered(reg, name) {
            reg.command(placeholder(name))?;
        }
    }
    Ok(())
}

#[test]
fn lua_ls_can_read_all_stubs_without_a_checkout() {
    let t = crate::server::tests::TestCore::new();
    let data = ned_platform::test_tools::Scratch::new("lua-stubs").unwrap();
    let vfs = t.core.services().vfs.as_ref();
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let dirs = lua_libraries_in(vfs, &data, None).await.unwrap();
        assert_eq!(dirs, [data.join("runtime/lua/meta")]);
        for &(name, text) in LUA_STUBS {
            let bytes = vfs.read(&dirs[0].join(name)).await.unwrap();
            assert_eq!(bytes.as_ref(), text.as_bytes(), "{name}");
        }
    });
}
