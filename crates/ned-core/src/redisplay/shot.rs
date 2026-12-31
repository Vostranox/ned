// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use ned_display::{Snapshot, Urgency};

use super::Redisplay;
use crate::cx::Cx;
use crate::registry::{RegisterError, Registrar};
use crate::view::frame::FontChoice;

/// Use the scale and font that produced the metrics so glyphs fit their cells.
pub type Shoot = dyn Fn(Arc<Snapshot>, f32, FontChoice, PathBuf) -> BoxFuture<'static, io::Result<(u32, u32)>>
    + Send
    + Sync;

/// Renders a snapshot's first frame into a PNG file off the core; resolves to the image's size in pixels.
#[derive(Clone)]
pub struct Screenshots(pub Arc<Shoot>);

impl fmt::Debug for Screenshots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Screenshots").finish_non_exhaustive()
    }
}

/// An independent redisplay leaves the published snapshot untouched.
/// Returns `None` without an attached frame or while waiting for initial prose metrics.
pub fn snapshot_now(cx: &mut Cx<'_>) -> Option<Snapshot> {
    Redisplay::offscreen()
        .run(cx, Urgency::Background)
        .filter(|snapshot| !snapshot.frames.is_empty())
}

/// The screenshot service draws only the first frame, so use that frame's scale.
pub fn screenshot_frame(cx: &mut Cx<'_>) -> Option<(Snapshot, f32)> {
    let snapshot = snapshot_now(cx)?;
    let scale = crate::view::frame::metrics_of(cx, snapshot.frames.first()?.id).scale;
    Some((snapshot, scale))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
