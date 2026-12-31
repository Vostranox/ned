// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

mod delegate;
mod front;
mod glass;
mod hotkey;
mod icon;
mod menu;
pub(crate) mod presentation;
mod quick;
mod titlebar;
mod zoom;

pub(super) use self::delegate::{configure, launch_files, produce, window_opened};
pub(super) use self::front::bring_to_front;
pub(super) use self::glass::{class as glass_class, of as glass_of, shown as glass_shown};
pub(super) use self::hotkey::{press_for_test, set as set_hotkey};
pub(super) use self::icon::set_dock_icon;
pub(super) use self::menu::install as install_menu;
pub(super) use self::quick::{
    adopt, cancel, crosses_screen, inspect, order_out, place, prepare, reduce_motion, screen, show,
};
#[cfg(feature = "test-hooks")]
pub(super) use self::titlebar::content_fits;
pub(super) use self::titlebar::{fit_content, title_bar};
pub(super) use self::zoom::zoom_now;
