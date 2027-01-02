// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PathShown {
    /// Outside a project, use the `~`-abbreviated directory.
    #[default]
    Project,
    Name,
    /// Its whole directory, `~`-abbreviated.
    Full,
}

impl PathShown {
    const ALL: [PathShown; 3] = [PathShown::Project, PathShown::Name, PathShown::Full];

    pub fn name(self) -> &'static str {
        match self {
            PathShown::Project => "project",
            PathShown::Name => "name",
            PathShown::Full => "full",
        }
    }
}

impl OptValue for PathShown {
    fn from_value(v: &Value) -> Option<Self> {
        let name = v.as_str()?;
        PathShown::ALL.into_iter().find(|form| form.name() == name)
    }

    fn to_value(&self) -> Value {
        Value::from(self.name())
    }

    fn opt_type() -> OptType {
        OptType::Enum(Arc::from(PathShown::ALL.map(|form| Arc::from(form.name()))))
    }
}

crate::option_enum! {
    /// A lone tab gets a dot only when explicitly named.
    pub enum TabsShown {
        Dots = "dots",
        Names = "names",
        Off = "none",
    }
}

crate::option_enum! {
    pub enum SpacesShown {
        Marks = "marks",
        /// A mark per space, with the current space's name after its mark unless the name is `main`.
        Names = "names",
        Off = "none",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EncodingShown {
    /// For buffers that visit a file or have the `File` or `Scratch` role.
    #[default]
    Always,
    /// As for `Always`, except for non-raw UTF-8 text with LF and no byte order mark.
    Unusual,
    Never,
}

impl EncodingShown {
    const ALL: [EncodingShown; 3] = [
        EncodingShown::Always,
        EncodingShown::Unusual,
        EncodingShown::Never,
    ];

    pub fn name(self) -> &'static str {
        match self {
            EncodingShown::Always => "always",
            EncodingShown::Unusual => "unusual",
            EncodingShown::Never => "never",
        }
    }
}

impl OptValue for EncodingShown {
    fn from_value(v: &Value) -> Option<Self> {
        let name = v.as_str()?;
        EncodingShown::ALL.into_iter().find(|form| form.name() == name)
    }

    fn to_value(&self) -> Value {
        Value::from(self.name())
    }

    fn opt_type() -> OptType {
        OptType::Enum(Arc::from(EncodingShown::ALL.map(|form| Arc::from(form.name()))))
    }
}

crate::option_enum! {
    pub enum StateVisibility {
        /// Show insert and special only when normal state is available or in use.
        Auto = "auto",
        Always = "always",
        /// Keep only the state's note.
        Never = "never",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum StateShown {
    #[default]
    Letter,
    Block,
    Pill,
    None,
}

impl StateShown {
    const ALL: [StateShown; 4] = [
        StateShown::Letter,
        StateShown::Block,
        StateShown::Pill,
        StateShown::None,
    ];

    pub fn name(self) -> &'static str {
        match self {
            StateShown::Letter => "letter",
            StateShown::Block => "block",
            StateShown::Pill => "pill",
            StateShown::None => "none",
        }
    }
}

impl OptValue for StateShown {
    fn from_value(v: &Value) -> Option<Self> {
        let name = v.as_str()?;
        StateShown::ALL.into_iter().find(|form| form.name() == name)
    }

    fn to_value(&self) -> Value {
        Value::from(self.name())
    }

    fn opt_type() -> OptType {
        OptType::Enum(Arc::from(StateShown::ALL.map(|form| Arc::from(form.name()))))
    }
}

crate::declare_options! {
    /// Whether the minor-mode segment lists the minor modes' lighters (`⋯ ws lsp`) instead of
    /// counting them (`⋯2`); `modeline.toggle_minor_modes` and a
    /// press on the count or the `⋯` toggle it for the buffer.
    pub MINOR_MODES_EXPANDED: bool = "modeline.minor_modes_expanded", default false,
        scopes GLOBAL | BUFFER;
    /// Whether a file buffer's unsaved changes show as a dot after its name in its colour, in the mode
    /// line, the tabs, the buffer switcher and the window title (`● main.rs`). An unmodified buffer shows
    /// none.
    pub MODIFIED_MARK: bool = "modeline.modified_mark", default true, scopes GLOBAL | BUFFER,
        flags PERSIST, example false;
    /// Whether a read-only file or scratch buffer shows a lock after its name in the mode line, the tabs
    /// and the switcher, whatever the reason (the pointer over it says why). Tool buffers show none.
    pub READ_ONLY_MARK: bool = "modeline.read_only_mark", default true, scopes GLOBAL | BUFFER,
        flags PERSIST, example false;
    /// Whether a buffer whose file changed on disk while it was modified shows a warning after its name,
    /// in the warning colour (a click compares it with the disk).
    pub CONFLICT_MARK: bool = "modeline.conflict_mark", default true, scopes GLOBAL | BUFFER,
        flags PERSIST, example false;
    /// Whether a file buffer whose file loads or saves shows a small spinner after its name.
    pub BUSY_MARK: bool = "modeline.busy_mark", default true, scopes GLOBAL | BUFFER, flags PERSIST,
        example false;
    /// Whether the right end of the mode line counts the file buffers with unsaved changes (`2 unsaved`)
    /// while one of them is not the selected window's own; a click offers each for saving (`\[file.save_some]`). Off
    /// by default: the buffers' own marks and quitting name them.
    pub UNSAVED_COUNT: bool = "modeline.unsaved_count", default false, scopes GLOBAL, flags PERSIST,
        example true;
    /// The room the mode line keeps above and below its text, in parts of a row's height
    /// (`0.1`, a tenth of a row each side: 2 pixels at 20-pixel rows), so that it reads as a strip of its
    /// own, apart from the text above it and the echo area below, which stays at the frame's bottom. Its
    /// pixels follow the font and the scale; the windows give up the frame's spare pixels for it first,
    /// and a text row only when those are too few, keeping what that row holds beyond it. Applies live.
    pub PADDING: f64 = "modeline.padding", default 0.1, scopes GLOBAL, flags PERSIST,
        type OptType::Number { min: 0.0, max: 1.0 }, example 0.4, apply bar_changed;
    /// The room between the windows' last text row (and its cursor) and the hairline along the top of the
    /// mode line, in parts of a row's height (`0.2`: 4 pixels at 20-pixel rows), the windows'
    /// background, in every window. Its pixels follow the font and the scale, and are found as the
    /// paddings' are: the frame's spare pixels first, then the row the paddings take, a text row only
    /// when those are too few. `0` puts the last row on the hairline. Applies live.
    pub GAP: f64 = "modeline.gap", default 0.2, scopes GLOBAL, flags PERSIST,
        type OptType::Number { min: 0.0, max: 1.0 }, example 0.4, apply bar_changed;
    /// The default `auto` hides `I` (insert) and `S` (special) unless normal state is available or in use,
    /// and keeps terminal letters. Choose `always` to show every state's letter or `never` to hide the
    /// letters and keep notes such as `✗ 1`.
    pub SHOW_STATE: StateVisibility = "modeline.show_state", default StateVisibility::Auto, scopes GLOBAL,
        flags PERSIST, example StateVisibility::Never;
    /// How the mode line shows the modal state: `letter`, its letter in the state's colour on the bar;
    /// `block`, the letter on a square mark; `pill`, the letter in a rounded pill short of the row, as
    /// git's chips (`ui.pill_gap`); `none`, nothing.
    /// `letter` by default: the bar draws no other shape, and the colour tells the states apart.
    pub STATE_STYLE: StateShown = "modeline.state_style", default StateShown::Letter, scopes GLOBAL,
        flags PERSIST, example StateShown::Pill;
    /// The size of the mode line's text, in percent of the editor's text,
    /// whatever the text scale (`\[ui.text_scale_adjust]`): its icons and marks follow it, and its row keeps the height of the
    /// editor's, the text centred in it. Applies live.
    pub TEXT_SIZE: i64 = "modeline.text_size", default 90, scopes GLOBAL, flags PERSIST,
        type OptType::Int { min: 50, max: 100 }, example 100, apply text_size_changed;
    /// What the mode line shows of a file's path before its name, dimmed: `project`, its
    /// directory from the project's, the project's name first (`sample-app/crates/ned-core/src/`;
    /// `~`-abbreviated outside a project), a click on the name opening the project's root; `name`, the
    /// name alone; `full`, the whole directory, `~`-abbreviated.
    pub PATH: PathShown = "modeline.path", default PathShown::Project, scopes GLOBAL, flags PERSIST,
        example PathShown::Name;
    /// Whether the mode line shows icons: the file's type before its path, the diagnostics'
    /// levels, the git branch, the language server's mark. Without, the diagnostics show `E` and `W`
    /// and the server's mark `lsp`.
    pub ICONS: bool = "modeline.icons", default true, scopes GLOBAL, flags PERSIST, example false;
    /// How the mode line shows the frame's tabs when it has two or more: `dots`, a dot each (`●` the current
    /// one, `○` the others), the pointer over one naming its tab and a click selecting it, a tab given a
    /// name (`tab.rename`) showing it after its dot (`● work`), a lone one too; `names`, each tab's name,
    /// the current one in the text's colour; `none`, nothing. The spaces' marks come before them, an
    /// agent's `•` after.
    pub TABS: TabsShown = "modeline.tabs", default TabsShown::Dots, scopes GLOBAL, flags PERSIST,
        example TabsShown::Names;
    /// How the mode line shows the spaces when there are two or more, before the tabs: `marks`, a mark
    /// each in the order they were made (`◆` the frame's, `◇` the others), the pointer over one naming
    /// its space and a click switching to it; `names`, the frame's space's name after its `◆` too (not
    /// `main`, the name ned gives); `none`, nothing.
    pub SPACES: SpacesShown = "modeline.spaces", default SpacesShown::Off, scopes GLOBAL, flags PERSIST,
        example SpacesShown::Names;
    /// Whether the mode line shows the head's position (`12:4`); in a terminal's `T` and `P` states, its
    /// program's cursor.
    pub POSITION: bool = "modeline.position", default true, scopes GLOBAL | BUFFER, flags PERSIST,
        example false;
    /// Whether the mode line shows the git branch of the buffer's repository, or the commit of
    /// a detached `HEAD`.
    pub GIT_BRANCH: bool = "modeline.git_branch", default true, scopes GLOBAL, flags PERSIST,
        example false;
    /// When the mode line shows the encoding and line endings of text that saves to a file (`UTF-8/LF`):
    /// `always`, `unusual` (unless they are UTF-8 and LF) or `never`. A click on the encoding opens its
    /// actions, one on the line endings changes them.
    pub ENCODING: EncodingShown = "modeline.encoding", default EncodingShown::Always,
        scopes GLOBAL | BUFFER, flags PERSIST, example EncodingShown::Unusual;
}

/// The face that sizes the mode line's text (`modeline.text_size`): the option owns its spec.
pub(super) const TEXT_SIZE_FACE: &str = "modeline-bar-size";

fn text_size_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    set_text_size(cx.editor());
    Ok(Value::Nil)
}

pub(super) fn set_text_size(ed: &mut Editor) {
    let pct = opt(ed, TEXT_SIZE, BufferId::default(), ViewId::default());
    let height = Some(Height::Relative(u16::try_from(pct.clamp(50, 100)).unwrap_or(100)));
    let id = face::ensure_face(ed, TEXT_SIZE_FACE);
    if let Some(spec) = ed.reg.faces.get_mut(id).filter(|spec| spec.height != height) {
        spec.height = height;
        face::invalidate(ed);
    }
}

fn bar_changed(cx: &mut Cx<'_>, _args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let (padding, gap) = (padding(ed), gap(ed));
    for (_, frame) in ed.frames.iter_mut() {
        frame.mode_line_padding = padding;
        frame.mode_line_gap = gap;
    }
    ed.dirty_mut().geometry = true;
    Ok(Value::Nil)
}

pub(crate) const HAIRLINE_FACE: &str = "modeline-hairline";

/// Parts without a parent face stay empty until styled so the underlying face shows through.
pub(super) const PART_FACES: [(&str, Option<&str>); 17] = [
    ("modeline-icon", Some("modeline-muted")),
    ("modeline-directory", Some("modeline-muted")),
    ("modeline-project", None),
    ("modeline-kind", Some("modeline-muted")),
    ("modeline-position", None),
    ("modeline-mode", None),
    ("modeline-minors", None),
    ("modeline-encoding", Some("modeline-muted")),
    ("modeline-branch", Some("modeline-muted")),
    ("modeline-diagnostics", Some("modeline-muted")),
    ("modeline-lsp", Some("modeline-muted")),
    ("modeline-activity", None),
    ("modeline-unsaved", None),
    ("modeline-tab-current", Some("modeline-text")),
    ("modeline-tab", Some("modeline-muted")),
    ("modeline-space", Some("modeline-muted")),
    (HAIRLINE_FACE, Some(crate::redisplay::DIVIDER_FACE)),
];

pub(super) fn role_faces() -> [(&'static str, FaceSpec); 11] {
    let fg = |key: &str| FaceSpec {
        fg: parse_color(key),
        ..FaceSpec::default()
    };
    let bg = |key: &str| FaceSpec {
        bg: parse_color(key),
        ..FaceSpec::default()
    };
    [
        ("modeline-text", fg("fg")),
        ("modeline-muted", fg("fg-dim")),
        ("modeline-accent", fg("accent")),
        ("modeline-warn", fg("yellow")),
        ("modeline-inactive-lsp", fg("modeline_inactive_lsp")),
        // A prompt dims the warning but keeps it distinct from the rest of the muted text.
        ("modeline-warn-dimmed", fg("modeline_warn_dimmed")),
        // Inherit the editor background unless the theme sets one for the bar.
        ("modeline-bar", FaceSpec::default()),
        ("modeline-state", bg("bg-alt")),
        (
            "modeline-state-pill",
            FaceSpec {
                pill: Some(true),
                ..bg("bg-alt")
            },
        ),
        (
            "modeline-name",
            FaceSpec {
                fg: parse_color("fg"),
                weight: Some(Weight(500)),
                ..FaceSpec::default()
            },
        ),
        // Override the state's bold weight for its mode line letter.
        (
            "modeline-regular",
            FaceSpec {
                weight: Some(Weight(400)),
                ..FaceSpec::default()
            },
        ),
    ]
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Roles {
    pub(super) text: FaceId,
    pub(super) muted: FaceId,
    pub(super) accent: FaceId,
    pub(super) warn: FaceId,
    pub(super) warn_dimmed: FaceId,
    pub(super) bar: FaceId,
    pub(super) bar_size: FaceId,
    pub(super) state: FaceId,
    pub(super) state_pill: FaceId,
    pub(super) name: FaceId,
    pub(super) regular: FaceId,
    pub(super) icon: FaceId,
    pub(super) directory: FaceId,
    pub(super) project: FaceId,
    pub(super) kind: FaceId,
    pub(super) position: FaceId,
    pub(super) mode: FaceId,
    pub(super) minors: FaceId,
    pub(super) encoding: FaceId,
    pub(super) activity: FaceId,
    pub(super) unsaved: FaceId,
    pub(super) tab_current: FaceId,
    pub(super) tab: FaceId,
    pub(super) space: FaceId,
}

impl Roles {
    pub(super) fn of(ed: &Editor) -> Option<Roles> {
        let id = |name: &str| ed.reg.faces.id(name);
        Some(Roles {
            text: id("modeline-text")?,
            muted: id("modeline-muted")?,
            accent: id("modeline-accent")?,
            warn: id("modeline-warn")?,
            warn_dimmed: id("modeline-warn-dimmed")?,
            bar: id("modeline-bar")?,
            bar_size: id(TEXT_SIZE_FACE)?,
            state: id("modeline-state")?,
            state_pill: id("modeline-state-pill")?,
            name: id("modeline-name")?,
            regular: id("modeline-regular")?,
            icon: id("modeline-icon")?,
            directory: id("modeline-directory")?,
            project: id("modeline-project")?,
            kind: id("modeline-kind")?,
            position: id("modeline-position")?,
            mode: id("modeline-mode")?,
            minors: id("modeline-minors")?,
            encoding: id("modeline-encoding")?,
            activity: id("modeline-activity")?,
            unsaved: id("modeline-unsaved")?,
            tab_current: id("modeline-tab-current")?,
            tab: id("modeline-tab")?,
            space: id("modeline-space")?,
        })
    }

    pub(super) fn dimmed(&self) -> FaceRemap {
        let mut remap = FaceRemap::default();
        let parts = [
            self.icon,
            self.directory,
            self.project,
            self.kind,
            self.position,
            self.mode,
            self.minors,
            self.encoding,
            self.activity,
            self.unsaved,
            self.tab_current,
            self.tab,
            self.space,
        ];
        for role in [self.accent, self.text, self.name].into_iter().chain(parts) {
            remap.set(role, self.muted);
        }
        remap.set(self.warn, self.warn_dimmed);
        // The modal state's mark goes: its letter stays, in the state's colour.
        remap.set(self.state, self.bar);
        remap.set(self.state_pill, self.bar);
        remap
    }
}
