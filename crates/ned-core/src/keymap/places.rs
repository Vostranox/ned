// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The places where keys work, and who holds a name. A mode, a modal state and a place never
//! share a name, because the map of a mode or state is called like it.
//! A colon in a name says that the keys of the place before it work here too.

use std::sync::{Arc, LazyLock};

use ned_base::{KeymapId, UnitId};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::map::{self, Keymap};
use crate::cx::Cx;
use crate::editor::Editor;
use crate::registry::{OwnerClass, RegisterError, Registrar};
use crate::syntax::languages::languages;

/// Every built-in place except those of languages, with where its keys work. Help and the key
/// reference show the description. Key hints show the map's `doc` instead, a short title.
pub const PLACES: &[(&str, &str)] = &[
    // Everywhere.
    ("global", "Everywhere, unless a nearer place has the key."),
    (
        "global-override",
        "Everywhere, before the keys of the page and of the typing state; not in prompts, and in a terminal you type in only after the leader (leader:terminal-input adds to it).",
    ),
    // How typing works right now.
    (
        "normal",
        "Normal state: letters are commands; normal:terminal-copy adds to it.",
    ),
    ("insert", "Insert state: letters are text."),
    (
        "special",
        "Special state is for buffers that show something to act on or read, such as Git status, folders, lists, agents and manual pages. Letters are commands, and these keys come before the buffer's own.",
    ),
    (
        "terminal-input",
        "A terminal while you type in it: a key with no row here goes to its program.",
    ),
    (
        "terminal-passthrough",
        "A terminal that gives its program every key except these.",
    ),
    (
        "terminal-copy",
        "A terminal while you read and copy its output; before normal's keys.",
    ),
    (
        "normal:terminal-copy",
        "Normal state in a terminal you read and copy; after terminal-copy.",
    ),
    // The spot the cursor is on.
    ("on-git-hunk", "On one change (a hunk) of a git page."),
    ("on-git-file", "On a file of a git page."),
    ("on-git-stash", "On a stash of a git page."),
    (
        "on-agent-transcript",
        "On what was already said in an agent conversation.",
    ),
    (
        "on-agent-tool-output",
        "On the output of a tool in an agent conversation; adds to foldable-sections.",
    ),
    (
        "on-agent-permission",
        "On an answer to an agent's permission question.",
    ),
    (
        "on-compare-old-line",
        "On an old line shown inside the new file, in every state.",
    ),
    // A file with something going on in it.
    (
        "merge-conflicts",
        "A file with git's conflict marks, in every state.",
    ),
    (
        "merge-conflicts-in-normal",
        "A file with Git conflict marks. These keys come before the state's keys in normal and special states only.",
    ),
    (
        "merge-view-in-normal",
        "The three windows of the merge view, only in normal and special states.",
    ),
    (
        "merge-view-versions-in-normal",
        "The two upper windows of the merge view, only in normal and special states.",
    ),
    (
        "comparison",
        "Both windows of a comparison, in every state: after the state's keys.",
    ),
    (
        "comparison-in-normal",
        "Both windows of a comparison. These keys come before the state's keys in normal and special states only.",
    ),
    (
        "changed-on-disk",
        "A file that changed on disk while you edited it.",
    ),
    (
        "opened-by-program",
        "A file another program opened in ned and waits for (git commit, ned --wait).",
    ),
    (
        "agent-composer",
        "Every place where you write to an agent: the message window of a terminal agent and the end of a conversation.",
    ),
    (
        "agent-conversation",
        "A conversation with an agent in ned; its keys come before agent-composer's.",
    ),
    (
        "file-in-git",
        "A file with the git gutter (option git.gutter): changed lines are marked beside the text.",
    ),
    ("git-blame", "A file that shows who wrote each line."),
    ("git-old-version", "An old version of a file, from git."),
    ("image-as-text", "A picture file shown as text."),
    ("auto-pairs", "Text in which typed brackets come in pairs."),
    (
        "snippet-trigger",
        "Everywhere, for the key that expands the snippet name before the cursor.",
    ),
    ("snippet-fields", "While you fill in the fields of a snippet."),
    ("multiple-cursors", "While there is more than one cursor."),
    // A page or a kind of file.
    (
        "page",
        "Every page you read rather than edit: lists, help, git pages, pictures, PDFs; they add to it. It adds to plain.",
    ),
    (
        "foldable-sections",
        "Every page with parts that fold: git pages, agent reviews and tool output add to it.",
    ),
    (
        "list",
        "Every page that is a list of rows; every list adds to it. It adds to page.",
    ),
    ("dir", "A directory listing; adds to list."),
    (
        "project-tree",
        "The project tree at the side: a directory listing with a few keys of its own, before dir's.",
    ),
    ("archive", "The files inside a zip or tar; adds to list."),
    ("buffer-list", "The list of open buffers; adds to list."),
    (
        "compile-output",
        "The output of a build; adds to list, and results adds to it.",
    ),
    (
        "results",
        "A list of places in files: matches, references, definitions; adds to compile-output.",
    ),
    (
        "live-panel",
        "The Live panel at the side: running agents and terminals; adds to list.",
    ),
    ("agent-list", "The table of agent sessions; adds to list."),
    (
        "agent-review",
        "The review of an agent's changes; adds to list and foldable-sections.",
    ),
    (
        "diagnostic-list",
        "The list of errors and warnings; adds to list.",
    ),
    (
        "language-server-list",
        "The list of language servers; adds to list.",
    ),
    ("help-page", "A help page; adds to page."),
    (
        "help-page-in-normal",
        "A help page. These keys come before the state's keys in normal and special states only.",
    ),
    ("manual-page", "A manual page; adds to page."),
    (
        "message-log-override",
        "The message log, in every state: before the state's keys and message-log's.",
    ),
    ("undo-tree", "The picture of the undo history; adds to page."),
    ("package-updates", "The review of package updates; adds to page."),
    (
        "project-trust",
        "The page that asks whether to trust a project's settings; adds to page.",
    ),
    (
        "shell-output",
        "The output of a shell command: a terminal you read, so terminal-copy works too; adds to terminal.",
    ),
    ("image", "A picture; adds to page."),
    ("pdf", "A PDF; adds to page."),
    (
        "hex",
        "A file shown as bytes; adds to no other place, not even plain.",
    ),
    ("diff", "A .diff or .patch file; adds to plain."),
    (
        "org",
        "An Org file; adds to text. Every language has its place like this: python, markdown.",
    ),
    // Git pages.
    (
        "git-page",
        "Every git page; each kind adds to it. It adds to page and foldable-sections.",
    ),
    (
        "git-status",
        "The git status page; git-staging adds to it. It adds to git-page.",
    ),
    (
        "git-diff",
        "A git diff; git-revision (one commit) adds to it. It adds to git-page.",
    ),
    (
        "git-log",
        "A list of commits; the log of one file and git-reflog add to it. It adds to git-page.",
    ),
    (
        "git-log-select",
        "A list of commits while ned waits for you to pick one; adds to git-log.",
    ),
    (
        "git-command-log",
        "The log of the git commands ned ran; adds to git-page.",
    ),
    (
        "git-side-by-side",
        "A git diff in two columns, before git-diff's keys.",
    ),
    (
        "git-rebase-plan",
        "The list of steps of a rebase; adds to page, not to git-page.",
    ),
    (
        "git-commit-message",
        "A commit message you write; adds to gitcommit, not to git-page.",
    ),
    // While text in a page changes.
    (
        "list-edit",
        "A list while you edit its rows, in place of the list's own keys; dir-edit and git-diff-edit add to it.",
    ),
    (
        "dir-edit",
        "A directory listing while you edit file names; adds to list-edit.",
    ),
    (
        "git-diff-edit",
        "A git diff while you edit it, in one column or two; adds to list-edit.",
    ),
    (
        "git-diff-edit-in-normal",
        "A Git diff while you edit it. These keys come before the state's keys in normal and special states only.",
    ),
    (
        "fixed-width-field",
        "A field of fixed width while you type in it, such as file permissions.",
    ),
    (
        "terminal-line-edit",
        "A terminal's command line while you edit it in ned, before prompt's keys.",
    ),
    // Prompts and pickers.
    (
        "prompt",
        "Whenever ned asks for text; every prompt and picker adds to it.",
    ),
    ("prompt:rename", "Asks for a new name."),
    (
        "prompt:shell-command",
        "Asks for a shell command; prompt:compile-command and prompt:background-command add to it.",
    ),
    (
        "prompt:compile-command",
        "Asks for a build command; adds to prompt:shell-command.",
    ),
    (
        "prompt:background-command",
        "Asks for a command to run in the background; adds to prompt:shell-command.",
    ),
    (
        "prompt:search-matches",
        "Asks what to search for in the text and lists the matches.",
    ),
    (
        "picker",
        "Whenever ned shows a list to choose from; every picker adds to it. It adds to picker-sources and prompt.",
    ),
    (
        "picker-sources",
        "Every picker, for the keys that choose where its rows come from; picker adds to it.",
    ),
    (
        "picker:commands",
        "The command picker; picker:commands-with-search adds to it.",
    ),
    (
        "picker:file-search",
        "The pickers that search files on disk: find a file, search in files, locate; picker:commands-with-search adds to it.",
    ),
    ("picker:help-search", "The help search."),
    ("picker:live", "The picker of running agents and terminals."),
    ("picker:pins", "The picker of pins."),
    ("picker:tasks", "The picker of project tasks."),
    (
        "picker:frequent-dirs",
        "The picker of directories you visit often.",
    ),
    (
        "picker:completions",
        "The completions inside a prompt, when they show as a list.",
    ),
    // Questions one key answers.
    (
        "question",
        "Every question that one key answers, except yes-or-no; the other questions add to it.",
    ),
    (
        "question:yes-no-all",
        "Yes, no, all or stop? question:replace, question:unsaved-changes and question:trust-project add to it.",
    ),
    (
        "question:replace",
        "Replace this match? Adds to question:yes-no-all.",
    ),
    (
        "question:unsaved-changes",
        "Close a buffer with unsaved changes? Adds to question:yes-no-all.",
    ),
    (
        "question:compile-running",
        "A build still runs: stop it or start another?",
    ),
    (
        "question:trust-project",
        "Trust this project? Adds to question:yes-no-all.",
    ),
    (
        "question:offer",
        "A question that opens on its own and leaves ordinary typing in the window.",
    ),
    ("question:pin-key", "Which key should this pin have?"),
    ("question:pin-action", "What to do with this pin?"),
    (
        "yes-or-no",
        "Yes or no? Asked in a prompt; adds neither to question nor to prompt.",
    ),
    // Open or going on for a moment.
    (
        "search",
        "While you search in the text; search:pending adds to it.",
    ),
    ("search:pending", "For a moment, while a slow search still runs."),
    ("pdf-search", "While you step through the hits in a PDF."),
    ("completion-popup", "While the completion popup is open."),
    (
        "completion-inline",
        "While a grey suggestion shows behind the cursor.",
    ),
    ("only-cursor-lines", "While only the lines with a cursor show."),
    (
        "git-hunk-preview",
        "While the preview of a change is open in a file.",
    ),
    (
        "indent-with-arrows",
        "While the arrow keys shift the selected lines.",
    ),
    ("command-count", "While you type a number for the next command."),
    (
        "macro-leftover-keys",
        "For a moment after a macro stops: drops the keys it had left.",
    ),
    ("menu", "While a menu is open; every menu adds to it."),
    ("menu-navigation", "In a menu, once you moved to an entry."),
    ("help-page-from-menu", "On the help page you opened from a menu."),
    ("menu:conflict", "The menu of a conflict."),
    ("menu:dir.yank", "The menu that puts the marked files here."),
    ("menu:lsp.menu", "The menu of the language server."),
    ("menu:git.commit", "Git's commit menu."),
    ("menu:git.diff", "Git's diff menu."),
    ("menu:git.diff_refresh", "The menu that changes an open diff."),
    ("menu:git.log_menu", "Git's log menu."),
    ("menu:git.file_dispatch", "The git menu of the current file."),
    ("menu:git.blame_menu", "The blame menu."),
    ("menu:git.shortlog", "The shortlog menu."),
    // After another key.
    (
        "leader",
        "After the leader key; leader:terminal-input adds to it.",
    ),
    (
        "leader:terminal-input",
        "After the leader key while you type in a terminal; adds to leader, then to global-override.",
    ),
    (
        "help-prefix",
        "After F1; in emacs also C-h, in ned-adv360 also C-c C-h.",
    ),
    ("git-hunk-prefix", "After C-x v in a file with the git gutter."),
    ("diagnostic-prefix", "After M-g d in ned-adv360."),
    (
        "surround-prefix",
        "After m in ned-adv360's normal state: brackets and quotes around the cursor.",
    ),
    ("picker-sources-prefix", "After C-, in a picker."),
    (
        "actions",
        "After C-. on anything: what to do with it; the places for one kind of thing add to it.",
    ),
    ("actions:file", "After C-. on a file; actions:dir adds to it."),
    ("actions:dir", "After C-. on a directory; adds to actions:file."),
    ("actions:buffer", "After C-. on a buffer."),
    ("actions:command", "After C-. on a command."),
    (
        "actions:location",
        "After C-. on a place in a file, such as a search match.",
    ),
    ("actions:url", "After C-. on a web address."),
    ("actions:symbol", "After C-. on a name in code."),
    ("leader.agents", "Agents: leader a in emacs, z in ned-adv360."),
    ("leader.buffers", "Buffers: leader b in emacs, a in ned-adv360."),
    ("leader.compile", "Builds: leader c in emacs, n in ned-adv360."),
    ("leader.cursors", "Several cursors: leader k in emacs."),
    ("leader.edit", "Lines and pairs: leader e in emacs."),
    (
        "leader.paths",
        "Copy paths, compare files: leader f in ned-adv360.",
    ),
    ("leader.files", "Find files: leader f in emacs, s in ned-adv360."),
    ("leader.dirs", "Directories: leader d in emacs."),
    ("leader.git", "Git: leader g in emacs, m in ned-adv360."),
    ("leader.live", "The Live panel: leader l in emacs."),
    ("leader.pins", "Pins: leader i in emacs and ned-adv360."),
    ("leader.project", "The project: leader p in emacs."),
    ("leader.replace", "Replace: leader r in emacs, t in ned-adv360."),
    (
        "leader.search",
        "Search in files: leader s in emacs, r in ned-adv360.",
    ),
    ("leader.tabs", "Tabs: leader e in ned-adv360."),
    (
        "leader.terminals",
        "Terminals: leader t in emacs; leader.terminals:terminal-input adds to it.",
    ),
    (
        "leader.terminals:terminal-input",
        "Terminals while you type in one: leader t in emacs; adds to leader.terminals.",
    ),
    ("leader.windows", "Windows: leader w in emacs, h in ned-adv360."),
    // Without a key in ned's schemes.
    (
        "modeless",
        "In a scheme without a normal state: letters are always text.",
    ),
    (
        "terminal-input-override",
        "Before terminal-input's keys: the leader, when terminal-input has its first key already.",
    ),
    (
        "terminal-copy-override",
        "Before terminal-copy's keys: the leader, when terminal-copy has its first key already.",
    ),
    (
        "plain",
        "Every page and file adds to it, except hex, terminals and shell output; in initial_states: a file without a language.",
    ),
    (
        "text",
        "Prose; org, markdown and gitcommit add to it. It adds to plain.",
    ),
    ("code", "Every programming language adds to it. It adds to plain."),
    (
        "message-log",
        "The message log, after the state's keys; adds to page.",
    ),
    (
        "terminal",
        "Every terminal, after the keys of its state; shell-output adds to it. It adds to no other place.",
    ),
    (
        "gitcommit",
        "The language of commit messages: git-commit-message adds to it. It adds to text.",
    ),
    (
        "markdown-preview",
        "The preview of a Markdown file; adds to page.",
    ),
    (
        "git-staging",
        "What is staged and what is not; adds to git-status.",
    ),
    ("git-revision", "One commit; adds to git-diff."),
    ("git-refs", "Branches and tags; adds to git-page."),
    ("git-stash", "One stash; adds to git-page."),
    ("git-stashes", "All stashes; adds to git-page."),
    ("git-modules", "Submodules; adds to git-page."),
    (
        "git-cherry",
        "Commits missing on another branch; adds to git-page.",
    ),
    ("git-reflog", "Where a branch pointed before; adds to git-log."),
    ("git-log-file", "The commits of one file; adds to git-log."),
    ("git-blame-line", "A file that shows who wrote the current line."),
    (
        "color-preview",
        "A file with colour samples beside colour values.",
    ),
    ("whitespace", "A file with visible blanks."),
    ("sudo-edit", "A file you edit as root."),
    (
        "picker:commands-with-search",
        "The command picker while it also searches; adds to picker:commands and picker:file-search.",
    ),
    ("repeat-keys", "After a command whose repeat keys are waiting."),
    (
        "repeat-command",
        "After command.repeat: its last key repeats it again.",
    ),
    ("repeat-macro", "After macro.call: its last key calls it again."),
    ("menu:dir.git", "The git menu of a directory listing."),
    (
        "terminal-input-unused",
        "Never runs: terminal-input takes every key first. A row here warns and names terminal-input.",
    ),
    (
        "terminal-passthrough-unused",
        "Never runs: terminal-passthrough takes every key first. A row here warns and names terminal-passthrough.",
    ),
];

/// The map of a state whose keys another place always takes first, and that place.
const NEVER_RUN: [(&str, &str); 2] = [
    ("terminal-input-unused", "terminal-input"),
    ("terminal-passthrough-unused", "terminal-passthrough"),
];

/// The places above that belong to a language.
const OF_LANGUAGES: [&str; 3] = ["diff", "gitcommit", "org"];

/// Every menu has a place called `menu:` and the menu's name.
pub const MENU_PREFIX: &str = "menu:";

static DESCRIPTIONS: LazyLock<FxHashMap<&str, &str>> = LazyLock::new(|| PLACES.iter().copied().collect());

pub fn description(name: &str) -> Option<&'static str> {
    DESCRIPTIONS.get(name).copied()
}

/// The place to use instead of one whose keys never run.
pub fn instead_of(name: &str) -> Option<&'static str> {
    NEVER_RUN
        .iter()
        .find(|(unused, _)| *unused == name)
        .map(|(_, used)| *used)
}

fn is_reserved(name: &str) -> bool {
    description(name).is_some() || name.starts_with(MENU_PREFIX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Mode,
    Minor,
    State,
    StateMap(ned_base::StateId),
    Place,
}

impl Holder {
    fn name(self) -> &'static str {
        match self {
            Holder::Mode | Holder::Minor => "mode",
            Holder::State | Holder::StateMap(_) => "modal state",
            Holder::Place => "place",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Claim {
    holder: Holder,
    unit: UnitId,
    class: OwnerClass,
}

#[derive(Default)]
struct Claims(FxHashMap<Arc<str>, SmallVec<[Claim; 1]>>);

impl Claims {
    fn first(ed: &Editor, name: &str) -> Option<Claim> {
        ed.ext.get::<Claims>()?.0.get(name)?.first().copied()
    }
}

impl Claim {
    fn owner(self, ed: &Editor) -> String {
        match ed.units.get(self.unit) {
            Some(unit) if self.class != OwnerClass::Base => {
                format!("a {} of {}", self.holder.name(), unit.name)
            }
            _ => format!("a {} of ned", self.holder.name()),
        }
    }
}

const OWN_PLACE: &str = "a place of ned";
const PREFIX_OWNER: &str = "ned's internal prefix maps";

pub fn check_name(name: &str, what: &'static str) -> Result<(), RegisterError> {
    if name.contains(char::is_whitespace) {
        return Err(RegisterError::Taken {
            what,
            name: Arc::from(name),
            owner: Arc::from(PREFIX_OWNER),
        });
    }
    Ok(())
}

fn condition(ed: &Editor, name: &str) -> bool {
    ed.ext.get::<Situations>().is_some_and(|s| s.0.contains(name)) || map::named_predicate(ed, name).is_some()
}

/// Who already holds a name that a language wants for its mode.
pub fn taken_for_language(ed: &Editor, name: &str) -> Option<String> {
    if check_name(name, "mode").is_err() {
        return Some(PREFIX_OWNER.to_owned());
    }
    let ours = (is_reserved(name) && !OF_LANGUAGES.contains(&name)) || condition(ed, name);
    Claims::first(ed, name)
        .map(|held| held.owner(ed))
        .or_else(|| ours.then(|| OWN_PLACE.to_owned()))
}

/// Takes a name until [`release`]. Definitions of one state stack, and a place can be described
/// again, though not by another package. ned's own names are taken from the start, whatever
/// loads first.
pub(crate) fn claim(reg: &mut Registrar<'_>, name: &str, holder: Holder) -> Result<(), RegisterError> {
    check_name(name, holder.name())?;
    let claim = Claim {
        holder,
        unit: reg.unit(),
        class: reg.class(),
    };
    let ed = reg.editor();
    let owner = match Claims::first(ed, name) {
        Some(held) if held.holder == holder && shares(held, claim) => None,
        Some(held) => Some(held.owner(ed)),
        None if claim.class != OwnerClass::Base && (is_reserved(name) || condition(ed, name)) => {
            Some(OWN_PLACE.to_owned())
        }
        None => None,
    };
    if let Some(owner) = owner {
        return Err(RegisterError::Taken {
            what: holder.name(),
            name: Arc::from(name),
            owner: Arc::from(owner),
        });
    }
    let held = ed
        .ext
        .get_or_default::<Claims>()
        .0
        .entry(Arc::from(name))
        .or_default();
    // A file can describe its place in several steps.
    if holder != Holder::Place || !held.contains(&claim) {
        held.push(claim);
    }
    reg.reclaim_keymap(name, holder);
    Ok(())
}

fn shares(held: Claim, new: Claim) -> bool {
    match new.holder {
        Holder::Mode | Holder::Minor => false,
        Holder::State | Holder::StateMap(_) => true,
        Holder::Place => {
            held.unit == new.unit || [held.class, new.class] != [OwnerClass::Package, OwnerClass::Package]
        }
    }
}

pub(crate) fn release(ed: &mut Editor, name: &str, holder: Holder, unit: UnitId) {
    let claims = ed.ext.get_or_default::<Claims>();
    let Some(held) = claims.0.get_mut(name) else {
        return;
    };
    if let Some(at) = held.iter().rposition(|c| c.holder == holder && c.unit == unit) {
        held.remove(at);
    }
    if held.is_empty() {
        claims.0.remove(name);
        if let Some(id) = ed.reg.keymaps.id(name)
            && let Some(map) = ed.reg.keymaps.get_mut(id)
        {
            map.retired = Some(holder);
            ed.bindings_changed();
        }
    }
}

/// A unit can name its own mode's map, or give one of ned's places a doc, without holding the name.
pub(super) fn declare(reg: &mut Registrar<'_>, name: &str) -> Result<(), RegisterError> {
    let unit = reg.unit();
    check_name(name, "place")?;
    let own = reg
        .editor()
        .ext
        .get::<Claims>()
        .and_then(|claims| claims.0.get(name))
        .is_some_and(|held| held.iter().any(|c| c.unit == unit));
    if own || is_reserved(name) {
        return Ok(());
    }
    claim(reg, name, Holder::Place)?;
    let name: Arc<str> = Arc::from(name);
    reg.record(move |cx| release(cx.editor(), &name, Holder::Place, unit));
    Ok(())
}

/// A scheme's places go when another scheme takes over, though its unit stays.
pub(crate) fn release_places(ed: &mut Editor, unit: UnitId) {
    let Some(claims) = ed.ext.get_mut::<Claims>() else {
        return;
    };
    for held in claims.0.values_mut() {
        held.retain(|c| c.holder != Holder::Place || c.unit != unit);
    }
    claims.0.retain(|_, held| !held.is_empty());
}

/// Only named, live maps belong in help, the key sheet and an exported scheme.
pub fn public(ed: &Editor) -> impl Iterator<Item = (KeymapId, &Keymap)> {
    ed.reg.keymaps.iter().filter(move |(id, map)| {
        !map.implicit_prefix
            && ed.reg.keymaps.name_of(*id).is_some()
            && instead_of(&map.name).is_none()
            && Wanted::Place.exists(ed, &map.name)
    })
}

/// Independent maps need a declaration in an exported scheme even without metadata or keys.
pub fn independent(ed: &Editor, name: &str) -> bool {
    Claims::first(ed, name).is_some_and(|claim| claim.holder == Holder::Place)
}

/// Whether ned or a loaded unit holds the name.
fn is_known(ed: &Editor, name: &str) -> bool {
    description(name).is_some()
        || name
            .strip_prefix(MENU_PREFIX)
            .is_some_and(|menu| Wanted::Menu.exists(ed, menu))
        || Claims::first(ed, name).is_some_and(|claim| {
            claim.holder != Holder::State
                || ed
                    .reg
                    .states
                    .id(name)
                    .and_then(|id| ed.reg.states.get(id))
                    .is_some_and(|s| &*s.place == name)
        })
}

/// Situations a command can name besides places, states and key predicates.
#[derive(Default)]
struct Situations(FxHashSet<&'static str>);

pub fn define_situation(reg: &mut Registrar<'_>, name: &'static str) {
    if reg.editor().ext.get_or_default::<Situations>().0.insert(name) {
        reg.record(move |cx| {
            cx.editor().ext.get_or_default::<Situations>().0.remove(name);
        });
    }
}

/// What a name written in a script or a setting stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Wanted {
    Mode,
    MajorMode,
    State,
    Language,
    Menu,
    ModeOrLanguage,
    Place,
    /// Where a command works: a place, a modal state, a key predicate or a situation.
    Situation,
}

impl Wanted {
    pub fn exists(self, ed: &Editor, name: &str) -> bool {
        let mode = || crate::mode::named(ed, name).is_some();
        let place = || {
            let map = ed.reg.keymaps.id(name).and_then(|id| ed.reg.keymaps.get(id));
            is_known(ed, name)
                || map.is_some_and(|map| {
                    map.retired.is_none()
                        && !map.implicit_prefix
                        && !map.declared_by.is_empty()
                        && (!map.is_empty() || !map.parents.is_empty())
                })
        };
        match self {
            Wanted::Mode => mode(),
            Wanted::MajorMode => crate::mode::named(ed, name)
                .and_then(|id| ed.reg.modes.get(id))
                .is_some_and(crate::mode::ModeDef::is_major),
            Wanted::State => crate::modal::state::named(ed, name).is_some(),
            Wanted::Language => languages(ed).by_name(name).is_some(),
            Wanted::Menu => {
                crate::menu::settings::owner(ed, name).is_some()
                    || crate::menu::engine::spec(ed, name).is_some()
                    || crate::menu::edit::has_template(ed, name)
            }
            Wanted::ModeOrLanguage => mode() || Wanted::Language.exists(ed, name),
            Wanted::Place => place(),
            Wanted::Situation => place() || Wanted::State.exists(ed, name) || condition(ed, name),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Wanted::Mode | Wanted::MajorMode | Wanted::ModeOrLanguage => "mode",
            Wanted::State => "state",
            Wanted::Language => "language",
            Wanted::Menu => "menu",
            Wanted::Place | Wanted::Situation => "place",
        }
    }
}

/// A name whose definition may still follow, with the file and line it stands in.
#[derive(Clone, Debug)]
struct Mention {
    wanted: Wanted,
    name: Arc<str>,
    at: Arc<str>,
    unit: UnitId,
}

#[derive(Default)]
struct Mentions(Vec<Mention>);

/// A written name that nothing defines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unknown {
    pub unit: UnitId,
    pub at: Arc<str>,
    pub message: String,
}

/// Has `name` looked up by [`unknown`], once everything that can define it is loaded.
pub fn mention(ed: &mut Editor, unit: UnitId, wanted: Wanted, name: &str, at: Arc<str>) {
    let mentions = ed.ext.get_or_default::<Mentions>();
    let first = !mentions.0.iter().any(|m| m.unit == unit);
    mentions.0.push(Mention {
        wanted,
        name: Arc::from(name),
        at,
        unit,
    });
    if first {
        let forget = move |cx: &mut Cx<'_>| {
            let mentions = cx.editor().ext.get_or_default::<Mentions>();
            mentions.0.retain(|m| m.unit != unit);
        };
        ed.units.record(unit, Box::new(forget));
    }
}

/// The places a doc names as `\<place>`, for the keys that follow.
pub fn in_doc(doc: &str) -> impl Iterator<Item = &str> {
    doc.match_indices("\\<")
        .filter_map(|(start, _)| doc[start + 2..].split_once('>').map(|(name, _)| name))
}

pub fn has_mentions(ed: &Editor, unit: UnitId) -> bool {
    ed.ext
        .get::<Mentions>()
        .is_some_and(|mentions| mentions.0.iter().any(|m| m.unit == unit))
}

/// The names nothing defines, of one unit or of all. Each is looked up once.
pub fn unknown(ed: &mut Editor, unit: Option<UnitId>) -> Vec<Unknown> {
    let Some(mentions) = ed.ext.get_mut::<Mentions>() else {
        return Vec::new();
    };
    let wanted = |m: &Mention| unit.is_none_or(|unit| m.unit == unit);
    let looked_up: Vec<Mention> = mentions.0.extract_if(.., |m| wanted(m)).collect();
    let mut found: Vec<Unknown> = looked_up
        .into_iter()
        .filter(|m| !m.wanted.exists(ed, &m.name))
        .map(|m| Unknown {
            unit: m.unit,
            message: format!("unknown {} {}", m.wanted.name(), m.name),
            at: m.at,
        })
        .collect();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::testing::Fixture;

    #[test]
    fn descriptions_name_the_wider_place_and_no_name_carries_an_engine_word() {
        let mut names = FxHashSet::default();
        for (name, doc) in PLACES {
            assert!(names.insert(*name), "{name} is there twice");
            assert!(doc.ends_with(['.', '?']), "{name}: {doc}");
            for word in ["mode:", "minor:", "state:", "section:", "prefix:", "act:"] {
                assert!(!name.starts_with(word), "{name}");
            }
            if let Some((wider, _)) = name.split_once(':') {
                assert!(
                    wider == "menu" || description(wider).is_some(),
                    "{name} has no {wider}"
                );
            }
        }
        for (_, used) in NEVER_RUN {
            assert!(description(used).is_some());
        }
    }

    #[test]
    fn a_taken_name_is_refused_with_its_owner_and_free_again_after_release() {
        let mut f = Fixture::new();
        let user = f.ed.units.open("init.lua");
        let package = f.ed.units.open("notes");
        let mut claimed = |unit, class, name: &str, holder| {
            claim(&mut Registrar::new(&mut f.ed, unit, class), name, holder).map_err(|err| err.to_string())
        };
        let (own, theirs) = (OwnerClass::User, OwnerClass::Package);
        assert_eq!(
            claimed(user, own, "search", Holder::Mode).unwrap_err(),
            "mode `search`: the name is taken by a place of ned"
        );
        assert!(claimed(user, own, "menu:git", Holder::Place).is_err());
        assert!(
            claimed(user, own, "normal", Holder::State).is_ok(),
            "states stack"
        );
        assert!(claimed(package, theirs, "notes", Holder::Mode).is_ok());
        assert_eq!(
            claimed(user, own, "notes", Holder::State).unwrap_err(),
            "modal state `notes`: the name is taken by a mode of notes"
        );
        assert_eq!(
            claimed(user, own, "notes", Holder::Mode).unwrap_err(),
            "mode `notes`: the name is taken by a mode of notes"
        );
        release(&mut f.ed, "notes", Holder::Mode, package);
        let mut reg = Registrar::new(&mut f.ed, user, own);
        assert!(claim(&mut reg, "notes", Holder::State).is_ok());
    }

    #[test]
    fn a_name_is_looked_up_once_after_everything_loaded() {
        let mut f = Fixture::new();
        let unit = f.ed.units.open("init.lua");
        let at = |line: u32| Arc::from(format!("init.lua:{line}"));
        mention(&mut f.ed, unit, Wanted::Mode, "prog", at(1));
        mention(&mut f.ed, unit, Wanted::Mode, "later", at(2));
        mention(&mut f.ed, unit, Wanted::Situation, "normal", at(3));
        for name in in_doc(r"Press `\<prompt:live>\[a.b]` or \<menu>\[c].") {
            mention(&mut f.ed, unit, Wanted::Place, name, at(4));
        }
        let later = crate::mode::builtin("later", ned_base::ModeId(0), "A mode.");
        let mut reg = Registrar::new(&mut f.ed, unit, OwnerClass::User);
        reg.mode(later).expect("a mode");
        reg.keymap("menu");
        let found: Vec<_> = unknown(&mut f.ed, Some(unit))
            .into_iter()
            .map(|u| format!("{}: {}", u.at, u.message))
            .collect();
        assert_eq!(
            found,
            [
                "init.lua:1: unknown mode prog",
                "init.lua:4: unknown place prompt:live"
            ]
        );
        assert!(unknown(&mut f.ed, None).is_empty());
    }
}
