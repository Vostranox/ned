// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! DXGI presentation feedback. Only the frame matching `PresentCount` gets `SyncQPCTime`.
//! Overtaken and timed-out frames have no timestamp.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Dxgi::DXGI_FRAME_STATISTICS;
use windows_sys::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::gui::presentation::{HalSurface, Shown, given_up, instant_ago};

#[derive(Debug, Default)]
pub(crate) struct Stats {
    /// Present count, frame number and submission time.
    waiting: VecDeque<(u32, u64, Instant)>,
}

impl Stats {
    pub(crate) fn presented(&mut self, frame: u64, surface: Option<&HalSurface>) {
        let Some(swapchain) = surface.and_then(HalSurface::swap_chain) else {
            return;
        };
        // SAFETY: the window's live swapchain, on the thread that presents to it.
        let Ok(count) = (unsafe { swapchain.GetLastPresentCount() }) else {
            return;
        };
        self.waiting.push_back((count, frame, Instant::now()));
    }

    pub(crate) fn waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub(crate) fn take(&mut self, surface: Option<&HalSurface>) -> Vec<Shown> {
        let mut shown = Vec::new();
        if let Some(swapchain) = surface.and_then(HalSurface::swap_chain) {
            let mut stats = DXGI_FRAME_STATISTICS::default();
            // SAFETY: the window's live swapchain; `stats` is a valid structure to write. It fails
            // (DXGI_ERROR_FRAME_STATISTICS_DISJOINT) until the first frame was shown, and after a mode
            // change: the frames then wait for the next call.
            if unsafe { swapchain.GetFrameStatistics(&raw mut stats) }.is_ok() {
                let refresh = refresh_period();
                while let Some(&(count, frame, _)) = self.waiting.front() {
                    // Present counts wrap at 32 bits. A small difference means `count` was reached.
                    if stats.PresentCount.wrapping_sub(count) > u32::MAX / 2 {
                        break;
                    }
                    self.waiting.pop_front();
                    let at = (count == stats.PresentCount)
                        .then(|| qpc_instant(stats.SyncQPCTime))
                        .flatten();
                    shown.push(Shown {
                        frame,
                        at,
                        refresh,
                        direct: None,
                    });
                }
            }
        }
        let now = Instant::now();
        while let Some(&(_, frame, at)) = self.waiting.front() {
            if !given_up(at, now) {
                break;
            }
            self.waiting.pop_front();
            shown.push(Shown {
                frame,
                at: None,
                refresh: None,
                direct: None,
            });
        }
        shown
    }
}

fn qpc_frequency() -> Option<i64> {
    let mut frequency = 0i64;
    // SAFETY: `frequency` is a valid i64 to write.
    (unsafe { QueryPerformanceFrequency(&raw mut frequency) } != 0 && frequency > 0).then_some(frequency)
}

fn qpc_instant(qpc: i64) -> Option<Instant> {
    let frequency = qpc_frequency()?;
    let mut now = 0i64;
    // SAFETY: `now` is a valid i64 to write.
    if unsafe { QueryPerformanceCounter(&raw mut now) } == 0 {
        return None;
    }
    let ago = u64::try_from(now.checked_sub(qpc)?).ok()?;
    let frequency = u64::try_from(frequency).ok()?;
    instant_ago(Duration::from_nanos(
        u64::try_from(u128::from(ago) * 1_000_000_000 / u128::from(frequency)).ok()?,
    ))
}

pub(crate) fn refresh_period() -> Option<Duration> {
    vblank().map(|(_, period)| period)
}

/// DWM's last vblank and refresh period.
pub(crate) fn vblank() -> Option<(Instant, Duration)> {
    // SAFETY: an all-zero DWM_TIMING_INFO is valid (integers only).
    let mut info: DWM_TIMING_INFO = unsafe { std::mem::zeroed() };
    info.cbSize = u32::try_from(std::mem::size_of::<DWM_TIMING_INFO>()).ok()?;
    // SAFETY: `info` is a valid structure with its size set; a null window asks for the desktop's
    // composition (Windows 8.1 and later accept no other).
    if unsafe { DwmGetCompositionTimingInfo(std::ptr::null_mut(), &raw mut info) } != 0 {
        return None;
    }
    let frequency = u128::from(u64::try_from(qpc_frequency()?).ok()?);
    if info.qpcRefreshPeriod == 0 {
        return None;
    }
    let period = Duration::from_nanos(
        u64::try_from(u128::from(info.qpcRefreshPeriod) * 1_000_000_000 / frequency).ok()?,
    );
    let at = qpc_instant_either(i64::try_from(info.qpcVBlank).ok()?)?;
    Some((at, period))
}

/// Predicted vblanks can be in the future.
fn qpc_instant_either(qpc: i64) -> Option<Instant> {
    let frequency = u128::from(u64::try_from(qpc_frequency()?).ok()?);
    let mut now = 0i64;
    // SAFETY: `now` is a valid i64 to write.
    if unsafe { QueryPerformanceCounter(&raw mut now) } == 0 {
        return None;
    }
    let nanos = |counts: i64| -> Option<Duration> {
        let counts = u128::from(u64::try_from(counts).ok()?);
        Some(Duration::from_nanos(
            u64::try_from(counts * 1_000_000_000 / frequency).ok()?,
        ))
    };
    let at = Instant::now();
    if qpc <= now {
        at.checked_sub(nanos(now - qpc)?)
    } else {
        at.checked_add(nanos(qpc - now)?)
    }
}
