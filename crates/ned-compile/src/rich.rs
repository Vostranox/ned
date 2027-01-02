// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Track terminal styles and links in output offsets so redraws replace them with the text.
//! Split runs at newlines to bound the viewport decorator's search.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use std::ffi::OsString;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ColumnUnit, FaceId};
use ned_core::command::StaticPlace;
use ned_core::command::args::Args;
use ned_core::command::invocation::Invocation;
use ned_core::face::check::ANSI_ROLES;
use ned_core::face::spec::FOREGROUND;
use ned_core::face::{self, ColorRef, FaceSpec, Slant, Underline, Weight};
use ned_core::files::visit::{resolve_path, shown};
use ned_core::link::{self, Destination, Writer};
use ned_core::list::target::{Flash, visit_resolved};
use ned_core::list::{FileRef, LocPos, Target, Visit};
use ned_core::option::store;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Editor, Handler};
use ned_display::UnderlineKind;
use ned_platform::proc::share_drive;
use ned_proc::output::batch::{Mark, Progress};
use ned_proc::output::sgr::{Color, Style};
use ned_text::Rgba;

use crate::buffer;

ned_core::declare_options! {
    /// Whether compilations run on a colour terminal (`TERM=xterm-256color`) whose colours, hyperlinks
    /// and progress their output keeps, as a terminal shows them (the rich profile); off, tools see a
    /// dumb terminal, the output is plain and ned colours its messages. Grep
    /// buffers are plain. On Windows compilations run on pipes (the pseudoconsole would wrap and redraw
    /// their output), so a tool colours only when told to (`compile.environment`, such as
    /// `CARGO_TERM_COLOR=always`), and those colours show as a terminal shows them. There a program may
    /// print its output in bursts rather than a line at a time (Python is told not to), and one that
    /// reads a password from the console rather than its input (Python's `getpass`, `psql`) cannot be
    /// answered: `\<compile-output>\[compile.kill]` ends it.
    pub RICH: bool = "compile.rich", default true, scopes GLOBAL | MODE | PROJECT, example false;
}

/// Further styles render as plain text.
const MAX_FACES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Paint {
    Styled(Range<u64>, Style),
    Match(Range<u64>),
    Link(Range<u64>, Arc<str>),
}

impl Paint {
    pub(crate) fn range(&self) -> &Range<u64> {
        match self {
            Self::Styled(range, _) | Self::Match(range) | Self::Link(range, _) => range,
        }
    }

    /// Keep the intersection with an untouched part of a redrawn line.
    fn retained(&self, part: Range<u64>, dest: u64) -> Option<Self> {
        let from = self.range().start.max(part.start);
        let to = self.range().end.min(part.end);
        if from >= to {
            return None;
        }
        let range = dest + (from - part.start)..dest + (to - part.start);
        Some(match self {
            Self::Styled(_, style) => Self::Styled(range, *style),
            Self::Match(_) => Self::Match(range),
            Self::Link(_, uri) => Self::Link(range, Arc::clone(uri)),
        })
    }

    /// Record OSC 8 links without a face so the tool's colours show through.
    pub(crate) fn apply(self, ed: &mut Editor, b: BufferId) {
        let (range, face) = match self {
            Self::Match(range) => (range, ed.reg.faces.id(crate::grep::export::MATCH_FACE)),
            Self::Styled(range, style) => (range, face_of(ed, style)),
            Self::Link(range, uri) => {
                if let Some(out) = buffer::output_mut(ed, b) {
                    out.add_link(range, uri);
                }
                return;
            }
        };
        if let (Some(face), Some(out)) = (face, buffer::output_mut(ed, b)) {
            out.add_style(range, face);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Tracker {
    grep_matches: bool,
    style: Style,
    style_from: u64,
    link: Option<(u64, Arc<str>)>,
}

impl Tracker {
    pub(crate) fn new(grep_matches: bool) -> Self {
        Self {
            grep_matches,
            ..Self::default()
        }
    }

    /// End open runs at a newline or batch boundary. A redraw moves their starts back.
    pub(crate) fn split_at(&mut self, at: u64, paints: &mut VecDeque<Paint>) {
        self.style_run(at, paints);
        if let Some((from, uri)) = &mut self.link {
            if at > *from {
                paints.push_back(Paint::Link(*from..at, Arc::clone(uri)));
            }
            *from = at;
        }
    }

    /// The current style and hyperlink cover only the replacement, even when a
    /// shorter or multibyte replacement moves the old suffix to a new byte offset.
    pub(crate) fn redraw(
        &mut self,
        previous: &[Paint],
        replaced: Range<u64>,
        written: Range<u64>,
        suffix: u64,
        end: u64,
        paints: &mut VecDeque<Paint>,
    ) {
        paints.extend(previous.iter().filter_map(|p| p.retained(0..replaced.start, 0)));
        self.resume_at(written.start);
        self.split_at(written.end, paints);
        paints.extend(
            previous
                .iter()
                .filter_map(|p| p.retained(replaced.end..u64::MAX, suffix)),
        );
        self.resume_at(end);
    }

    fn resume_at(&mut self, at: u64) {
        self.style_from = at;
        if let Some((from, _)) = &mut self.link {
            *from = at;
        }
    }

    fn style_run(&mut self, to: u64, paints: &mut VecDeque<Paint>) {
        if to > self.style_from && self.style != Style::default() {
            let range = self.style_from..to;
            if !self.grep_matches {
                paints.push_back(Paint::Styled(range, self.style));
            } else if self.style.bold && self.style.fg == Color::Indexed(1) {
                // GNU grep and ripgrep mark matched text in bold red.
                paints.push_back(Paint::Match(range));
            }
        }
        self.style_from = to;
    }

    pub(crate) fn mark(&mut self, at: u64, mark: &Mark, delta: &mut crate::worker::CompileDelta) {
        match mark {
            Mark::Style(style) => {
                self.style_run(at, &mut delta.paints);
                self.style = *style;
            }
            Mark::Link(uri) if !self.grep_matches => {
                if let Some((from, uri)) = self.link.take()
                    && at > from
                {
                    delta.paints.push_back(Paint::Link(from..at, uri));
                }
                self.link = uri.as_ref().map(|uri| (at, Arc::clone(uri)));
            }
            Mark::Progress(progress) if !self.grep_matches => delta.progress = Some(*progress),
            _ => {}
        }
    }
}

#[derive(Default)]
struct StyleFaces(HashMap<Style, FaceId>);

fn face_of(ed: &mut Editor, style: Style) -> Option<FaceId> {
    if let Some(face) = ed.ext.get::<StyleFaces>().and_then(|f| f.0.get(&style)) {
        return Some(*face);
    }
    let known = ed.ext.get_or_default::<StyleFaces>().0.len();
    if known >= MAX_FACES {
        return None;
    }
    let id = face::ensure_face(ed, &format!("compilation-sgr-{known}"));
    if let Some(spec) = ed.reg.faces.get_mut(id) {
        *spec = spec_of(style);
    }
    face::invalidate(ed);
    ed.ext.get_or_default::<StyleFaces>().0.insert(style, id);
    Some(id)
}

pub(crate) fn spec_of(style: Style) -> FaceSpec {
    let (mut fg, mut bg) = (color_of(style.fg), color_of(style.bg));
    if style.inverse {
        let swapped_fg = bg.unwrap_or_else(|| ColorRef::Palette(Arc::from("bg-alt")));
        let swapped_bg = fg.unwrap_or_else(|| ColorRef::Palette(Arc::from(FOREGROUND)));
        (fg, bg) = (Some(swapped_fg), Some(swapped_bg));
    }
    let strike = style.strike.then(|| {
        fg.clone()
            .unwrap_or_else(|| ColorRef::Palette(Arc::from(FOREGROUND)))
    });
    FaceSpec {
        fg,
        bg,
        weight: style.bold.then_some(Weight(700)),
        slant: style.italic.then_some(Slant::Italic),
        underline: style.underline.then_some(Underline {
            kind: UnderlineKind::Line,
            color: None,
        }),
        strike,
        ..FaceSpec::default()
    }
}

fn color_of(color: Color) -> Option<ColorRef> {
    match color {
        Color::Default => None,
        Color::Indexed(i) => Some(palette(i)),
        Color::Rgb(r, g, b) => Some(ColorRef::Rgba(Rgba::rgb(r, g, b))),
    }
}

/// The theme supplies the first 16 colours, followed by xterm's 6×6×6 cube and 24 greys.
pub(crate) fn palette(i: u8) -> ColorRef {
    match i {
        0..16 => ColorRef::Palette(Arc::from(ANSI_ROLES[usize::from(i)])),
        16..232 => {
            let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
            let n = i - 16;
            ColorRef::Rgba(Rgba::rgb(level(n / 36), level(n / 6 % 6), level(n % 6)))
        }
        _ => {
            let grey = 8 + 10 * (i - 232);
            ColorRef::Rgba(Rgba::rgb(grey, grey, grey))
        }
    }
}

pub(crate) fn percent(progress: Progress) -> Option<u8> {
    match progress {
        Progress::Percent(p) | Progress::Error(Some(p)) | Progress::Paused(Some(p)) => Some(p.min(100)),
        Progress::Hidden | Progress::Error(None) | Progress::Paused(None) | Progress::Indeterminate => None,
    }
}

const URL_OPENER: &str = "terminal.url_opener";

fn url_opener(ed: &Editor, b: BufferId) -> Result<Vec<OsString>, CmdError> {
    let configured = ed
        .reg
        .options
        .id(URL_OPENER)
        .map(|id| store::value(ed, id, Some(b), None));
    opener_words(configured.as_ref().and_then(Value::as_str).unwrap_or_default())
}

/// The option is absent without terminal support.
fn opener_words(configured: &str) -> Result<Vec<OsString>, CmdError> {
    let words = ned_core::shell::words(URL_OPENER, configured)?;
    if words.is_empty() {
        Ok(vec![OsString::from(ned_platform::url_opener())])
    } else {
        Ok(words)
    }
}

/// Detach the URL opener so the browser can outlive the editor.
fn open_link(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let found = core.update(|cx| {
            let ed = cx.editor();
            if !buffer::sync(ed, inv.buffer, None) {
                return None;
            }
            let pos = ed.views.get(inv.view)?.sels.primary().head;
            let uri = buffer::link_at(ed, inv.buffer, pos)?;
            let dir = ed.buffers.get(inv.buffer)?.dir.clone();
            Some((uri, dir, url_opener(ed, inv.buffer)))
        })?;
        let (uri, dir, opener) = found.ok_or_else(|| CmdError::user("No link at point"))?;
        let writer = Writer::learn(&core, &dir).await;
        let Destination::File(path) = writer.destination(&uri) else {
            return link::open_address(&core, &writer, &opener?, &uri, dir, "compile").await;
        };
        let path = resolve_path(&dir, &path);
        link::check_host(&core, &path, &[&dir]).await?;
        // A drive letter ned mapped for the run is gone after it.
        let path = share_drive::link_path(&core.services().rt, &path)
            .await
            .unwrap_or(path);
        core.services().vfs.stat(&path).await.map_err(|err| {
            let why = match err.kind() {
                std::io::ErrorKind::NotFound => "not found".to_owned(),
                _ => err.to_string(),
            };
            CmdError::UserLiteral(format!("{}: {why}", shown(&path)).into())
        })?;
        let target = Target::Location {
            file: FileRef::Path(path),
            at: LocPos::LineCol {
                line: 1,
                col: 0,
                unit: ColumnUnit::Char,
            },
            end: None,
        };
        visit_resolved(&core, inv.buffer, target, Visit::Other, Flash::Never).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["compile-output"]),
        "compile.open_link",
        "In a compilation buffer (`compile.project`): open the hyperlink (OSC 8) at point of a rich \
         compilation's output.",
        Handler::Async(open_link),
    ))
    .map(|_| ())
}
