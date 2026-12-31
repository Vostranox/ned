// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Terminal redisplay. The UI extracts rows from [`TermHandle`]. Redisplay refreshes
//! the focused terminal's key route when the route epoch changes.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, InputSeq, Pos, ViewId};
use ned_display::{TermHandle, TermOverlay, TermRoute, TermState};
use ned_layout::RecenterAt;

use crate::buffer::Buffer;
use crate::command::def::{CmdError, CmdResult};
use crate::cx::{AsyncCx, Cx};
use crate::editor::Editor;
use crate::kill::KillEntry;
use crate::registry::{RegisterError, Registrar};

crate::declare_options! {
    /// Whether a terminal's window shows the title its program sets (OSC 0/2, such as `user@host:~/dir`)
    /// in a header line. Off by default: the mode line names the terminal.
    pub TITLE_HEADER: bool = "terminal.title_header", default false, scopes GLOBAL, example true;
}

/// Queued for the first grid and on size changes outside previews. Carries the view,
/// columns, rows and cell width and height in pixels.
/// Global subscribers must opt into `BufferKinds::TERMINAL` to receive this event.
pub const RESIZED: &str = "terminal.resized";

/// Terminal whose screen is mirrored in a picker pane. The pane owns no PTY geometry.
#[derive(Clone, Copy, Debug)]
pub struct ScreenPreview(pub BufferId);

impl ScreenPreview {
    pub fn target(ed: &Editor, view: ViewId) -> Option<BufferId> {
        Some(ed.buffers.get(ed.views.get(view)?.buffer)?.ext.get::<Self>()?.0)
    }
}

#[derive(Clone)]
pub struct TermViewSource {
    pub handle: TermHandle,
    pub state: TermState,
    pub overlay: Arc<TermOverlay>,
    /// OSC 0/2 title with the spinner glyph stripped.
    pub title: Option<Arc<str>>,
    /// Zero-based line from the oldest retained row and display column.
    /// Absent in copy state or after exit.
    pub cursor: Option<(u32, u32)>,
}

impl TermViewSource {
    pub(crate) fn identity(&self) -> (usize, TermState, usize, Option<Arc<str>>) {
        (
            Arc::as_ptr(&self.handle).cast::<()>() as usize,
            self.state,
            Arc::as_ptr(&self.overlay) as usize,
            self.title.clone(),
        )
    }
}

impl fmt::Debug for TermViewSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TermViewSource")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

pub(crate) fn cursor_of(buffer: &Buffer) -> Option<(u32, u32)> {
    buffer.ext.get::<TermViewSource>()?.cursor
}

/// Terminal text can still have the previous width or unread rows. While copying,
/// count rows on the grid that will display the result.
#[derive(Clone, Copy)]
pub enum CopyMotion {
    Page { rows: i64, counted: bool },
    Scroll(i64),
    Recenter(RecenterAt),
    HalfPage { down: bool },
    Vertical(i32),
    Boundary { end: bool },
}

/// Installed on the buffer for the duration of copy mode.
pub struct CopyView {
    pub motion: fn(&mut Editor, ViewId, CopyMotion) -> bool,
    pub attach: fn(&mut Editor, ViewId),
}

impl CopyMotion {
    /// `None` uses normal text motion. A short move reports the corresponding boundary.
    pub fn apply(self, ed: &mut Editor, view: ViewId) -> Option<bool> {
        let buffer = ed.buffers.get(ed.views.get(view)?.buffer)?;
        let motion = buffer.ext.get::<CopyView>()?.motion;
        Some(motion(ed, view, self))
    }
}

/// A shell can accept input or start a command without changing its buffer text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TermActivity {
    pub job: ned_base::JobId,
    pub command: u64,
    pub input: u64,
}

pub trait TermRouter {
    fn activity(&self, ed: &Editor, buffer: BufferId) -> Option<TermActivity>;

    /// `None` routes keys through the core.
    fn route(&self, ed: &Editor, epoch: u64) -> Option<Arc<TermRoute>>;

    /// Whether keys in this terminal go to a hidden line. Its program can change this
    /// between keys without changing the route epoch.
    fn hidden_input(&self, _ed: &Editor, _buffer: &Buffer) -> bool {
        false
    }

    /// Release the key sent by input `press` in the terminal that received it.
    fn key_released(&self, ed: &mut Editor, press: InputSeq);
}

pub struct PreparedTerminal {
    /// Killing this buffer cancels the reservation.
    pub buffer: BufferId,
    /// Wait for a working window so the PTY starts with its grid size.
    pub launch: Launch,
}

pub type Launch = Box<dyn FnOnce(&mut Cx<'_>) -> CmdResult>;

pub fn clean_terminal_name(input: &str) -> Result<&str, CmdError> {
    let name = crate::prompt::clean_name(input)?;
    if name.is_empty() {
        return Err(CmdError::user("A terminal name cannot be empty"));
    }
    Ok(name)
}

pub trait TermStarter {
    /// Show the terminal buffer in `view` before its window can take input.
    fn prepare(
        &self,
        cx: &mut Cx<'_>,
        argv: &[String],
        dir: &Path,
        view: ViewId,
        name: Option<&str>,
    ) -> PreparedTerminal;

    /// Show the buffer first so the program starts with the view's grid.
    fn start(
        &self,
        cx: &mut Cx<'_>,
        argv: &[String],
        dir: &Path,
        view: ViewId,
    ) -> Result<BufferId, CmdError> {
        let terminal = self.prepare(cx, argv, dir, view, None);
        (terminal.launch)(cx)?;
        Ok(terminal.buffer)
    }
}

pub struct CommandOutput {
    pub line: Arc<str>,
    pub dir: std::path::PathBuf,
    /// Plain text of the surviving output rows.
    pub output: String,
    pub exit: Option<i32>,
    pub elapsed: Option<std::time::Duration>,
    pub ended: std::time::SystemTime,
}

/// Installed by the compilation feature to import terminal output without launching a job.
#[derive(Clone, Copy)]
pub struct ImportCommandOutput(pub fn(&mut Cx<'_>, CommandOutput) -> Result<BufferId, CmdError>);

type CopySelection = for<'a> fn(
    &'a AsyncCx,
    BufferId,
    ViewId,
    &'a CancelToken,
) -> LocalBoxFuture<'a, Result<Option<KillEntry>, CmdError>>;

/// Terminal rows can be soft wraps. Only the terminal knows which breaks are real.
#[derive(Clone, Copy)]
pub struct TerminalText {
    pub copy: CopySelection,
    pub paste: fn(AsyncCx, crate::command::Invocation) -> LocalBoxFuture<'static, CmdResult>,
    pub region: fn(&Editor, BufferId, std::ops::Range<Pos>) -> Option<String>,
}

impl TerminalText {
    pub fn of(ed: &Editor, b: BufferId) -> Option<Self> {
        if matches!(ed.buffers.get(b)?.kind, crate::buffer::BufferKind::Terminal(_)) {
            ed.ext.get::<Self>().copied()
        } else {
            None
        }
    }
}

#[derive(Clone)]
pub struct TermWaker(pub Arc<dyn Fn(&TermHandle) + Send + Sync>);

impl TermWaker {
    pub fn inert() -> Self {
        Self(Arc::new(|_: &TermHandle| {}))
    }

    pub fn wake(&self, term: &TermHandle) {
        (self.0)(term);
    }
}

impl fmt::Debug for TermWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TermWaker").finish_non_exhaustive()
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
