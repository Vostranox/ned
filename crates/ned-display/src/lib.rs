// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI-core contract.
//! Snapshots are built on the core thread and read on the UI thread. Everything published is
//! `Send + Sync` and immutable.

pub mod backend;
pub mod chord;
pub mod clip;
pub mod float;
pub mod frame;
pub mod hit;
pub mod icon;
pub mod image;
pub mod index;
pub mod input;
pub mod keys;
pub mod metrics;
pub mod msg;
pub mod publish;
pub mod route;
pub mod row;
pub mod snapshot;
pub mod style;
pub mod term;
pub mod text;
pub mod view;
pub mod width;

pub use backend::RenderBackend;
pub use chord::{InterruptKeys, KeyboardOpts, chord_of};
pub use clip::{
    ClipError, ClipPersist, ClipReply, ClipRequest, ClipRequests, ClipSelection, ClipboardClient, WriteOpts,
    clipboard_channel,
};
pub use float::{FloatShadow, FloatSnap, PaneSide};
pub use frame::{
    Backdrop, BlurRadius, DEFAULT_BLUR, EchoSnap, FrameModeLine, FrameSnap, ImePurpose, ImeRequest,
    PointSize, QuickEdge, QuickSpec, WindowSpec,
};
pub use hit::{Hit, HitArea, HitTarget, HoverSpan, PointerShape, hit_test, pointer_shape};
pub use icon::{Icon, IconShape, IconSize};
pub use image::{Image, ImageBank, ImageFit, ImageId, Pixels, bank};
pub use index::{BufferIndex, BufferSnap};
pub use input::{
    InputClosed, InputEvent, InputLane, InputOrigin, InputSender, InputTap, KeyInput, KeyOrText, Location,
    Logical, Mods, MouseButton, NamedKey, PointerKind, TOUCHPAD_TRAVEL, TextSource, WeakInputSender,
    input_lane, touchpad_cells,
};
pub use keys::{FnKey, Key, KeyCode, KeyParseError, KeySeq, parse_keys};
pub use metrics::{
    Advance, MAX_SIZE_CLASSES, MetricsTable, SIZE_CLASS_RANGE, SizeClasses, SizeMetrics, scaled_class,
};
pub use msg::{DisplayEvent, LifecycleEvent, QuitSource, UiMsg};
pub use publish::{Publisher, Subscriber, TakeTap, publish_channel};
pub use route::{ChordSet, RouteEpoch, RouteMode, TermRoute};
pub use row::{
    DisplayRow, FringeBitmap, FringeMark, GraphCell, Gutter, MapStop, RowKind, RowMap, Run, RunFlags,
    VcsKind, small_radius,
};
pub use snapshot::{CorePhase, CoreStatus, Snapshot, Urgency};
pub use style::{
    GRAPH_DOWN, GRAPH_STEM, GRAPH_TURN, PILL_GAP, Rgba, Style, StyleFlags, StyleId, StyleTable, UnderlineKind,
};
pub use term::{
    CellFlags, CellRange, Extracted, TermCell, TermCursor, TermHandle, TermOverlay, TermRows, TermSource,
    TermState,
};
pub use text::{Antialiasing, SubpixelOrder, TextRendering};
pub use view::{CursorDraw, CursorShape, RectPx, TermView, TextView, ViewContent, ViewGeom, ViewSnap};
pub use width::cluster_cells;
