// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A server without a display can restart on the client's display.
pub const DISPLAY_VARIABLES: [&str; 4] = ["WAYLAND_DISPLAY", "DISPLAY", "XDG_RUNTIME_DIR", "XAUTHORITY"];

/// Take the first nonempty token, preferring Wayland over X11.
pub const ACTIVATION_VARIABLES: [&str; 2] = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"];

/// `frame.new`'s parameters: what a client's GUI request carries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FrameNewParams {
    /// The client's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The client's display variables (`WAYLAND_DISPLAY`, `DISPLAY`, `XDG_RUNTIME_DIR`, `XAUTHORITY`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub display: BTreeMap<String, String>,
    /// The client's activation token (`XDG_ACTIVATION_TOKEN`, X11's `DESKTOP_STARTUP_ID`), so the
    /// compositor raises the new window; without one the window asks for attention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_token: Option<String>,
    /// Only when no frame is open (`ned FILE`): an open frame is left as it is.
    // An unfocused frame can still request attention when reused.
    #[serde(default)]
    pub if_none: bool,
    /// When the server has no display: restart it onto the client's (`server.restart`), which the client
    /// asks the user first.
    #[serde(default)]
    pub restart: bool,
    /// The new frame's own option values, by name, as a command line types them (`ned -c --set
    /// NAME=VALUE`, `--class NAME` for `frame.class`): each is read as its option's type reads text and
    /// set for the frame before its first frame is drawn. A value that does not fit opens no frame.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
    /// A terminal the new frame opens on, in its window (`ned -c --terminal [-- CMD…]`): the program and
    /// its arguments, the user's shell when empty, started in `cwd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Vec<String>>,
    /// The new terminal's buffer name (`ned -c --name NAME`). Requires `terminal` and a nonempty name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `frame.new`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FrameNewResult {
    /// What happened: `opened` (a new frame), `restored` (the parked frame came back with its layout),
    /// `existing` (`if_none` and a frame is open), `no_display` (the server has no display: `reason` says
    /// why, and a request with `restart` moves the server to the client's) or `restarting` (the server
    /// has saved the recovery copies and is shutting down).
    pub status: String,
    /// The frame, when one shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<u64>,
    /// Why the server has no display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One frame of `frame.list`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FrameInfo {
    /// Its id.
    pub id: u64,
    /// The frontend showing the frame (`gui`).
    pub frontend: String,
    /// Whether it has the focus.
    pub focused: bool,
    /// Whether API callers act on it: the attached frame that had the focus last.
    pub current: bool,
    /// How many tabs it has.
    pub tabs: u32,
    /// The buffer its selected window shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<String>,
}

/// `frame.list`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FrameListResult {
    /// The attached frames.
    pub frames: Vec<FrameInfo>,
    /// The parked frame, whose layout the next GUI frame brings back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<u64>,
}

/// `server.info`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerInfoResult {
    /// The server's process id.
    pub pid: u32,
    /// Its version.
    pub version: String,
    /// Whether closing its windows keeps it running (`server.persistent`, or a daemon).
    pub persistent: bool,
    /// Whether it started as a daemon (`--daemon`, `--fg-daemon`).
    pub daemon: bool,
    /// How many frames a frontend shows.
    pub frames: u32,
    /// Whether a frame is parked.
    pub parked: bool,
    /// Why it has no display, when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_display: Option<String>,
}

/// `server.exit`'s result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ServerExitResult {
    /// `asking` means the exit questions run in an open frame. With no frame, the server returns
    /// `ending` once its unsaved documents, untitled drafts included, have recovery copies, and exits
    /// without asking. If one cannot be copied, the call fails and the server goes on. A server started
    /// with `-Q` keeps no copies, so there any unsaved document fails the call.
    pub status: String,
}
