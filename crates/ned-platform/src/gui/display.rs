// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Prefer the GPU driving the display to avoid a compositor copy between adapters.
//! On macOS the system moves Metal work between GPUs itself.

use raw_window_handle::HasWindowHandle;

/// PCI vendor and device IDs cannot distinguish two GPUs of the same model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AdapterId {
    pub vendor: u32,
    pub device: u32,
}

/// Primary display first, where known.
pub fn display_adapters() -> Vec<AdapterId> {
    #[cfg(windows)]
    let adapters = crate::gui::windows::dxgi::display_adapters();
    #[cfg(target_os = "linux")]
    let adapters = linux::single_card().into_iter().collect();
    #[cfg(not(any(windows, target_os = "linux")))]
    let adapters = Vec::new();
    adapters
}

pub fn window_adapter(window: &impl HasWindowHandle) -> Option<AdapterId> {
    #[cfg(windows)]
    let adapter = crate::gui::windows::dxgi::window_adapter(window);
    // One card drives every display, or none is named: the window's monitor does not matter.
    #[cfg(target_os = "linux")]
    let adapter = {
        let _ = window;
        linux::single_card()
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let adapter = {
        let _ = window;
        None
    };
    adapter
}

/// First matching ID in `wanted` order. A `true` flag breaks ties in favor of low power.
pub fn pick(adapters: &[(AdapterId, bool)], wanted: &[AdapterId]) -> Option<usize> {
    wanted.iter().find_map(|want| {
        let mut matching = adapters.iter().enumerate().filter(|(_, (id, _))| id == want);
        let first = matching.next()?;
        Some(
            std::iter::once(first)
                .chain(matching)
                .find(|(_, (_, low))| *low)
                .unwrap_or(first)
                .0,
        )
    })
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::path::Path;

    use super::AdapterId;

    /// If multiple GPUs drive displays, leave the choice to the low-power preference.
    pub(super) fn single_card() -> Option<AdapterId> {
        scan(Path::new("/sys/class/drm"))
    }

    pub(super) fn scan(root: &Path) -> Option<AdapterId> {
        let mut names = Vec::new();
        for entry in fs::read_dir(root).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let Some((card, _)) = name.split_once('-') else {
                continue;
            };
            if !card
                .strip_prefix("card")
                .is_some_and(|s| s.parse::<u32>().is_ok())
            {
                continue;
            }
            match fs::read_to_string(entry.path().join("status")).ok()?.trim() {
                "connected" => names.push(name),
                "disconnected" => {}
                _ => return None,
            }
        }
        let connected = names.iter();
        let card = super::one_card(connected.map(String::as_str))?;
        let read = |what: &str| -> Option<u32> {
            let text = fs::read_to_string(root.join(card).join("device").join(what)).ok()?;
            u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
        };
        Some(AdapterId {
            vendor: read("vendor")?,
            device: read("device")?,
        })
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "Linux's DRM connectors"))]
fn one_card<'a>(connected: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut card = None;
    for connector in connected {
        let this = connector.split_once('-')?.0;
        match card {
            None => card = Some(this),
            Some(seen) if seen == this => {}
            Some(_) => return None,
        }
    }
    card
}
