// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The UI waits until it creates or skips the first window so the icon doesn't flash at startup.
//! The quick terminal has its own key and never hides the tray icon.

use ned_display::{LifecycleEvent, QuitSource, UiMsg};
use ned_platform::gui::menu::{MenuAction, MenuSpec};
use ned_platform::gui::tray as platform;

pub(crate) fn event_of(action: MenuAction) -> Option<LifecycleEvent> {
    match action {
        MenuAction::Quit => Some(LifecycleEvent::QuitRequested {
            source: QuitSource::Tray,
        }),
        MenuAction::Command(name) => Some(LifecycleEvent::Command(name)),
        MenuAction::Standard(_) => None,
    }
}

pub(crate) fn install(sender: &crate::bypass::CallbackSender) {
    if !platform::SUPPORTED {
        return;
    }
    let to_core = sender.clone();
    platform::install(
        &MenuSpec::tray(),
        Box::new(move |action| {
            if let Some(event) = event_of(action) {
                to_core.send(UiMsg::Lifecycle(event));
            }
        }),
    );
}

pub(crate) fn wanted(settled: bool, quick: impl IntoIterator<Item = bool>) -> bool {
    settled && quick.into_iter().all(|quick| quick)
}

#[derive(Debug, Default)]
pub(crate) struct Tray {
    wanted: bool,
}

impl Tray {
    pub(crate) fn follow(&mut self, wanted: bool) {
        if !platform::SUPPORTED || wanted == self.wanted {
            return;
        }
        self.wanted = wanted;
        let shown = platform::show(wanted);
        tracing::debug!(target: "ned_ui", wanted, shown, "the notification-area icon");
    }
}
