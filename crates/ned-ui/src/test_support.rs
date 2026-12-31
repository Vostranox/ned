// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_display::StyleId;
use std::sync::Arc;

use ned_base::{BufferId, FrameId, Version, ViewId, WireId};
use ned_display::{EchoSnap, FrameSnap, ImeRequest, RectPx, Rgba, TextView, ViewContent, ViewGeom, ViewSnap};

/// Match the core's slot encoding.
fn wire(n: u32) -> u64 {
    (1 << 32) | u64::from(n)
}

pub(crate) fn frame_id(n: u32) -> FrameId {
    FrameId::from_wire(wire(n)).unwrap()
}

pub(crate) fn view_id(n: u32) -> ViewId {
    ViewId::from_wire(wire(n)).unwrap()
}

pub(crate) fn view(n: u32) -> ViewSnap {
    ViewSnap {
        id: view_id(n),
        geom: ViewGeom {
            rect: RectPx {
                x: 0,
                y: 0,
                w: 640,
                h: 460,
            },
            cell_w: 8,
            advance: None,
            cell_h: 20,
            ..ViewGeom::default()
        },
        selected: true,
        content: ViewContent::Text(TextView {
            buffer: BufferId::from_wire(wire(1)).unwrap(),
            version: Version(1),
            rows: Vec::new(),
            top_px: 0,
            cursors: Default::default(),
            images: Vec::new(),
        }),
        header: None,
        mode_line: None,
    }
}

pub(crate) fn frame(id: FrameId, views: Vec<Arc<ViewSnap>>) -> FrameSnap {
    FrameSnap {
        id,
        size_px: (640, 480),
        clear: Rgba::rgb(0x18, 0x18, 0x18),
        title: Arc::from(""),
        views,
        dividers: Default::default(),
        echo: Arc::new(EchoSnap::default()),
        floats: Vec::new(),
        ime: ImeRequest::default(),
        divider: StyleId::DEFAULT,
        vc_bar_width: 2,
        minimize: 0,
        raise: 0,
        activation: None,
        window: ned_display::WindowSpec::default(),
        spinner: None,
        metrics_epoch: 0,
        mode_line: None,
    }
}
