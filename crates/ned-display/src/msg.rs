// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Messages from the UI to the core on the input lane.

use std::path::PathBuf;
use std::sync::Arc;

use ned_base::FrameId;

use crate::backend::RenderBackend;
use crate::clip::ClipboardClient;
use crate::input::InputEvent;
use crate::metrics::MetricsTable;

/// How long the system waits for recovery and shutdown at the end of a session.
pub const SESSION_END_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuitSource {
    /// Stop immediately. Exit questions have already been answered or skipped.
    Ended,
    Menu,
    Dock,
    Tray,
    /// A terminal interrupt may have nobody there to answer exit questions.
    Signal,
}

impl QuitSource {
    pub fn asks(self) -> bool {
        matches!(self, QuitSource::Menu | QuitSource::Dock | QuitSource::Tray)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LifecycleEvent {
    CloseRequested {
        frame: FrameId,
        attachment: u64,
    },
    /// The platform already destroyed the window, so it cannot host a close prompt.
    WindowLost {
        frame: FrameId,
        attachment: u64,
    },
    /// Try `server.exit` for platform UI requests. Quit without asking if it cannot run.
    QuitRequested {
        source: QuitSource,
    },
    /// Logout or shutdown leaves nobody to answer. Write recovery copies and quit.
    SessionEnding,
    /// A Dock drop can arrive with no open frame. Open one before visiting the files.
    OpenFiles(Vec<PathBuf>),
    /// A drop on a native window belongs to that window even if it lacks focus.
    DroppedFiles {
        frame: FrameId,
        attachment: u64,
        paths: Vec<PathBuf>,
    },
    /// A Dock click opens a frame only if none remain.
    Reopen,
    /// With no frame attached, try to open one and skip the command.
    Command(&'static str),
    /// The global key works even when another application has focus.
    QuickTerminalKey,
    /// The visible quick terminal lost focus to another window.
    QuickTerminalLeft {
        frame: FrameId,
    },
    /// A frame became hidden or visible; hidden frames are not redrawn.
    Occluded {
        frame: FrameId,
        occluded: bool,
    },
    Suspended,
    Resumed,
}

#[derive(Clone, Debug)]
pub enum UiMsg {
    Input(InputEvent),
    /// The UI presented this question or its choices, in order with the keys it sends.
    QuestionShown(ned_base::PromptId),
    Resize {
        frame: FrameId,
        /// Already in physical pixels.
        size_px: (u32, u32),
        scale: f32,
    },
    /// Only the latest table applies when several updates arrive together.
    Metrics(Arc<MetricsTable>),
    /// Reuse the shared epoch only at matching scale with no frame font size override.
    FrameMetrics {
        frame: FrameId,
        table: Arc<MetricsTable>,
    },
    Lifecycle(LifecycleEvent),
    /// A logout the editor can still cancel. A rendezvous after recovery commits the logout.
    Logout(std::sync::mpsc::SyncSender<()>),
    UiReady {
        frame: FrameId,
        attachment: u64,
    },
    FrameFailed {
        frame: FrameId,
        attachment: u64,
        reason: String,
    },
    Clipboard(ClipboardClient),
    /// Only a persistent server can continue serving terminal and API clients without a display.
    Display(DisplayEvent),
    /// A daemon has no usable font yet. Its next window will ask again.
    FontsUnavailable,
    /// The requested font failed to load. `family` is the one actually in use.
    FontKept {
        reason: Arc<str>,
        family: Arc<str>,
    },
    GpuChanged {
        /// The requested `render.backend`.
        backend: RenderBackend,
        adapter: Arc<str>,
        /// Why `backend` gave no device, when the windows draw on `auto`'s or keep the one they had.
        refused: Option<Arc<str>>,
    },
    /// A message from the UI for `Messages`.
    Note(Arc<str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayEvent {
    Missing {
        reason: Arc<str>,
    },
    /// The display went away while the UI ran (a compositor restart): every GUI frame is gone with it.
    Lost {
        reason: Arc<str>,
    },
}
