// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Live, read-only Markdown preview beside the source buffer.

pub mod delta;
pub mod inline;
pub mod link;
pub mod map;
pub mod preview;
pub mod render;
pub mod table;

use std::sync::Arc;

use ned_base::{BufferId, FaceId, KeymapId, LanguageId, ModeId, UnitId};
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::Cx;
use ned_core::editor::Editor;
use ned_core::face::spec::FOREGROUND;
use ned_core::face::{
    ColorRef, FaceSpec, Height, Slant, Underline, VARIABLE_PITCH_FACE, Weight, ensure_face, face_style,
    palette_face,
};
use ned_core::mode::named;
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::option::OptType;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::value::Value;
use ned_core::view::view::{LINE_NUMBERS, NO_NUMBERS, TRUNCATE_LINES, WORD_WRAP};
use ned_display::{StyleFlags, UnderlineKind};
use ned_text::ProseStyle;
use smallvec::SmallVec;

use self::render::Look;

pub const MODE: &str = "markdown-preview";

pub const KIND: &str = "markdown-preview";

pub const COMMAND: &str = "markdown.preview";

pub const LANGUAGE: &str = "markdown";

pub const HEADING_FACES: [&str; 6] = [
    "markdown-preview-heading-1",
    "markdown-preview-heading-2",
    "markdown-preview-heading-3",
    "markdown-preview-heading-4",
    "markdown-preview-heading-5",
    "markdown-preview-heading-6",
];

ned_core::declare_options! {
    /// Whether a Markdown preview (`markdown.preview`) follows its source: while the selected window
    /// shows the source, the preview shows the block at that window's top at its own top, its cursor at
    /// the block of the source's point, as the source scrolls, moves or changes. Off, the preview stays
    /// where it is scrolled to. It can be set for one buffer or the `markdown` mode too.
    pub FOLLOW: bool = "markdown.preview_follow", default true, scopes GLOBAL | MODE | BUFFER,
        flags PERSIST, example false;
    /// The widest a Markdown preview's text is, in characters, a readable measure: in prose, that many
    /// of the prose face's average characters (`font.prose_family`), else cells. Its lines wrap at this
    /// or at the window's width less the page's margins, whichever is narrower. Tables and code blocks
    /// may be wider, up to the window's width less the margins. It can be set for one buffer or the
    /// `markdown` mode too.
    pub WIDTH: u32 = "markdown.preview_width", default 100, scopes GLOBAL | MODE | BUFFER,
        flags PERSIST, type OptType::Int { min: 20, max: 1000 }, example 80;
}

pub const TEXT: &str = "markdown-preview-text";
const BOLD: &str = "markdown-preview-bold";
const ITALIC: &str = "markdown-preview-italic";
const STRIKE: &str = "markdown-preview-strike";
const CODE: &str = "markdown-preview-code";
const CODE_BLOCK: &str = "markdown-preview-code-block";
const LABEL: &str = "markdown-preview-label";
const COPY: &str = "markdown-preview-copy";
const LINK: &str = "markdown-preview-link";
const IMAGE: &str = "markdown-preview-image";
const QUOTE: &str = "markdown-preview-quote";
const QUOTE_BAR: &str = "markdown-preview-quote-bar";
const BULLET: &str = "markdown-preview-bullet";
const TASK: &str = "markdown-preview-task";
const TASK_DONE: &str = "markdown-preview-task-done";
const RULE: &str = "markdown-preview-rule";
const TABLE: &str = "markdown-preview-table";
const TABLE_HEADER: &str = "markdown-preview-table-header";
const HTML: &str = "markdown-preview-html";

/// Foreground and background palette keys, or `None` for a face supplied by `built_face`.
type FaceRow = (&'static str, Option<(Option<&'static str>, Option<&'static str>)>);

const FACES: [FaceRow; 19] = [
    (TEXT, None),
    (BOLD, None),
    (ITALIC, None),
    (STRIKE, None),
    (CODE, Some((Some("cyan"), Some("bg-alt")))),
    (CODE_BLOCK, None),
    (LABEL, Some((Some("fg-dim"), None))),
    (COPY, None),
    (LINK, None),
    (IMAGE, None),
    (QUOTE, Some((Some("cyan"), None))),
    (QUOTE_BAR, Some((Some("bg-accent-half"), None))),
    (BULLET, Some((Some("cyan"), None))),
    (TASK, Some((Some("accent"), None))),
    (TASK_DONE, Some((Some("green"), None))),
    (RULE, Some((Some("bg-strong"), None))),
    (TABLE, Some((Some("bg-strong"), None))),
    (TABLE_HEADER, None),
    (HTML, Some((Some("fg-dim"), None))),
];

/// Percent of text size, in steps of 10 percentage points.
const HEADING_HEIGHTS: [u16; 6] = [200, 150, 120, 100, 100, 100];

/// Measure headings at the size set by the theme. The window supplies prose metrics.
pub fn look(ed: &mut Editor) -> Look {
    let headings = HEADING_FACES.map(|name| ed.reg.faces.id(name));
    let heading_pct = headings.map(|face| {
        face.and_then(|face| face_style(ed, face))
            .map_or(100, |(style, _)| style.size_pct)
    });
    let text = ed.reg.faces.id(TEXT);
    let mut prose_of = |face: Option<FaceId>| {
        let (style, _) = face_style(ed, face?)?;
        let prose = style.flags.contains(StyleFlags::PROSE);
        prose.then(|| ProseStyle::of(style.weight, style.italic))
    };
    let heading_prose = headings.map(&mut prose_of);
    let text_prose = prose_of(text);
    let copy = ed.reg.faces.id(COPY).and_then(|face| {
        let (style, _) = face_style(ed, face)?;
        Some((face, style.size_pct))
    });
    let id = |name: &str| ed.reg.faces.id(name);
    Look {
        text,
        text_prose,
        heading_prose,
        prose: None,
        headings,
        heading_pct,
        heading_cells: [0; 6],
        tab_width: 0,
        bold: id(BOLD),
        italic: id(ITALIC),
        strike: id(STRIKE),
        code: id(CODE),
        block: id(CODE_BLOCK),
        label: id(LABEL),
        copy,
        link: id(LINK),
        image: id(IMAGE),
        quote: id(QUOTE),
        bar: id(QUOTE_BAR),
        bullet: id(BULLET),
        task: id(TASK),
        done: id(TASK_DONE),
        rule: id(RULE),
        table: id(TABLE),
        header: id(TABLE_HEADER),
        html: id(HTML),
    }
}

fn built_face(ed: &mut Editor, name: &str) -> FaceSpec {
    match name {
        BOLD | TABLE_HEADER => FaceSpec {
            weight: Some(Weight(700)),
            ..FaceSpec::default()
        },
        ITALIC => FaceSpec {
            slant: Some(Slant::Italic),
            ..FaceSpec::default()
        },
        STRIKE => FaceSpec {
            strike: Some(ColorRef::Palette(Arc::from(FOREGROUND))),
            ..palette_face(Some("cyan"), None)
        },
        CODE_BLOCK => FaceSpec {
            extend: Some(true),
            ..palette_face(None, Some("bg-subtle"))
        },
        COPY => FaceSpec {
            height: Some(Height::Relative(120)),
            ..palette_face(Some("accent"), None)
        },
        LINK => FaceSpec {
            inherit: smallvec::smallvec![ensure_face(ed, "link")],
            ..FaceSpec::default()
        },
        TEXT => FaceSpec {
            inherit: smallvec::smallvec![ensure_face(ed, VARIABLE_PITCH_FACE)],
            ..FaceSpec::default()
        },
        IMAGE => FaceSpec {
            slant: Some(Slant::Italic),
            underline: Some(Underline {
                kind: UnderlineKind::Line,
                color: None,
            }),
            ..palette_face(Some("magenta"), None)
        },
        _ => FaceSpec::default(),
    }
}

fn install_faces(reg: &mut Registrar<'_>) {
    for ((level, name), pct) in HEADING_FACES.iter().enumerate().zip(HEADING_HEIGHTS) {
        let outline = ensure_face(reg.editor(), &format!("outline-{}", level + 1));
        let variable = ensure_face(reg.editor(), VARIABLE_PITCH_FACE);
        let spec = FaceSpec {
            weight: Some(Weight(700)),
            height: (pct != 100).then_some(Height::Relative(pct)),
            inherit: smallvec::smallvec![outline, variable],
            ..FaceSpec::default()
        };
        reg.face(name, spec);
    }
    for (name, colours) in FACES {
        let spec = match colours {
            Some((fg, bg)) => palette_face(fg, bg),
            None => built_face(reg.editor(), name),
        };
        reg.face(name, spec);
    }
}

fn mode(reg: &mut Registrar<'_>) -> ModeDef {
    let values = [
        (LINE_NUMBERS.name, Value::Str(Arc::from(NO_NUMBERS))),
        (WORD_WRAP.name, Value::Bool(true)),
        (TRUNCATE_LINES.name, Value::Bool(false)),
    ];
    let options = &reg.editor().reg.options;
    let options = values
        .into_iter()
        .filter_map(|(name, value)| Some((options.id(name)?, value)))
        .collect();
    ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent: named(reg.editor(), "page"),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Preview")),
        keymap: KeymapId(0),
        options,
        detect: Detect::default(),
        language: None::<LanguageId>,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "A Markdown buffer rendered, read-only, beside it (`markdown.preview`): re-rendered as the source \
             changes, following its window (`markdown.preview_follow`). A click on a link opens it; `q` \
             closes the preview.",
        ),
    }
}

fn is_markdown(ed: &Editor, b: BufferId) -> bool {
    language_def(ed, b).is_some_and(|def| &*def.name == LANGUAGE)
}

fn preview_command(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    if preview::source_of(ed, inv.buffer).is_some() {
        preview::close(cx, inv.buffer);
        return Ok(());
    }
    if !is_markdown(ed, inv.buffer) {
        return Err(CmdError::user("Not a Markdown buffer"));
    }
    match preview::preview_of(ed, inv.buffer) {
        Some(existing) if preview::shown(ed, existing) => preview::close(cx, existing),
        Some(existing) => preview::show(cx, existing),
        None => {
            let made = preview::create(cx, inv.buffer)?;
            preview::show(cx, made);
        }
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_faces(reg);
    install_options(reg)?;
    let mode = mode(reg);
    reg.mode(mode)?;
    reg.command(CommandDef::at(
        ned_core::command::StaticPlace::Modes(&["markdown", MODE]),
        COMMAND,
        "In a Markdown buffer or its preview (`\\[markdown.preview]`): toggle the read-only preview. Prose uses `font.prose_family` from \
         the first frame. Headings are sized, markup hidden, code highlighted and tables aligned. Click a \
         link to open it. The preview updates as you edit and follows the source window when \
         `markdown.preview_follow` is on. Run again in either window to close the preview.",
        Handler::Sync(preview_command),
    ))?;
    reg.command(link::command())?;
    reg.extension(ned_core::decor::Markdown {
        page: preview::fragment_page,
        render: preview::fragment,
    });
    reg.background("markdown.preview", preview::step);
    Ok(())
}
