// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Send terminal keys directly to the PTY without overtaking input still in the core.
//! The core bumps the epoch before changing routes. An interrupt always belongs to the editor.
//! With `terminal.typing_bypass` off, the core publishes no route.
//! A release can bypass only if the press and all its repeats did.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ned_base::{InputSeq, ViewId};
use ned_display::route::HeldKeys;
use ned_display::{InputEvent, KeyOrText, RouteEpoch, Snapshot, TermHandle, TermRoute};

#[derive(Debug)]
pub struct Bypass {
    epoch: Option<RouteEpoch>,
    last_routed: InputSeq,
    fenced: Arc<AtomicBool>,
    pub(crate) held: HeldKeys,
}

impl Bypass {
    pub fn new(epoch: RouteEpoch) -> Bypass {
        Bypass {
            epoch: Some(epoch),
            ..Bypass::off()
        }
    }

    pub fn off() -> Bypass {
        Bypass {
            epoch: None,
            last_routed: InputSeq::ZERO,
            fenced: Arc::default(),
            held: HeldKeys::default(),
        }
    }

    /// Platform callbacks run on the UI thread too, outside the event handler.
    pub(crate) fn callback_sender(&self, sender: &ned_display::InputSender) -> CallbackSender {
        CallbackSender {
            sender: sender.clone(),
            fenced: self.fenced.clone(),
        }
    }

    pub fn is_on(&self) -> bool {
        self.epoch.is_some()
    }

    pub fn route<'s>(
        &self,
        shown: Option<&'s Snapshot>,
        view: Option<ViewId>,
        chord: &KeyOrText,
    ) -> Option<&'s Arc<TermRoute>> {
        let epoch = self.epoch.as_ref()?.load();
        if self.fenced.load(Ordering::Acquire) {
            return None;
        }
        let shown = shown?;
        let route = shown.term_route.as_ref()?;
        let current = Some(route.view) == view
            && shown.routed_seq >= self.last_routed
            && route.may_bypass(epoch, chord.key().as_ref());
        current.then_some(route)
    }

    /// The caller must still send bypassed events to the core for input sequencing and echo clearing.
    pub fn dispatch(
        &mut self,
        event: &mut InputEvent,
        shown: Option<&Snapshot>,
        view: Option<ViewId>,
    ) -> Option<TermHandle> {
        if let InputEvent::Key {
            seq,
            key,
            chord,
            interrupt: None,
            bypassed,
            ..
        } = event
        {
            let term = self.route(shown, view, chord).map(|route| &route.term);
            *bypassed = self.held.dispatch(*seq, key, term);
            if *bypassed {
                return term.cloned();
            }
        }
        if let Some(seq) = event.seq() {
            self.routed(seq);
        }
        None
    }

    pub fn routed(&mut self, seq: InputSeq) {
        self.last_routed = self.last_routed.max(seq);
        self.fenced.store(false, Ordering::Release);
    }

    /// After an unnumbered routing change, send the next numbered input through the core
    /// so its acknowledgement also covers the change.
    pub fn fence(&mut self) {
        self.fenced.store(true, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct CallbackSender {
    sender: ned_display::InputSender,
    fenced: Arc<AtomicBool>,
}

impl CallbackSender {
    pub(crate) fn send(&self, msg: ned_display::UiMsg) {
        self.fenced.store(true, Ordering::Release);
        self.sender.send(msg);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ned_display::{
        ChordSet, InputOrigin, Key, KeyCode, KeyInput, Mods, RouteMode, TermRows, TermSource, chord_of,
    };

    use super::*;

    #[derive(Default)]
    struct Pty {
        keys: Mutex<Vec<String>>,
    }

    impl TermSource for Pty {
        fn extract(&self, _out: &mut TermRows, _full: bool) -> ned_display::Extracted {
            ned_display::Extracted::Same
        }

        fn send_key(&self, k: &KeyInput) -> bool {
            self.keys.lock().unwrap().push(k.code.to_string());
            true
        }

        fn release_key(&self, press: InputSeq) -> bool {
            self.keys.lock().unwrap().push(format!("-{}", press.0));
            true
        }

        fn send_text(&self, _s: &str) {}
    }

    fn view(n: u32) -> ViewId {
        use ned_base::WireId;
        ViewId::from_wire((1 << 32) | u64::from(n)).unwrap()
    }

    fn route(epoch: u64, pty: &Arc<Pty>) -> Arc<TermRoute> {
        Arc::new(TermRoute {
            epoch,
            view: view(7),
            term: Arc::clone(pty) as TermHandle,
            mode: RouteMode::Char,
            reserved: Arc::new(ChordSet::new([Key::new(KeyCode::Char('s'), Mods::CTRL)])),
            prefix_pending: false,
            recording_macro: false,
            replay_pending: false,
        })
    }

    fn snapshot(route: Option<Arc<TermRoute>>, routed: u64) -> Snapshot {
        Snapshot {
            routed_seq: InputSeq(routed),
            term_route: route,
            ..Snapshot::default()
        }
    }

    fn key(spec: &str, seq: u64, interrupt: Option<u64>) -> InputEvent {
        let key = KeyInput::spec(spec).remove(0);
        let chord = chord_of(&key, &Default::default()).unwrap();
        InputEvent::Key {
            seq: InputSeq(seq),
            key,
            chord,
            interrupt,
            bypassed: false,
            origin: InputOrigin::Interactive,
        }
    }

    fn bypassed(event: &InputEvent) -> bool {
        matches!(event, InputEvent::Key { bypassed: true, .. })
    }

    #[test]
    fn a_queued_quick_terminal_toggle_precedes_typing_even_when_the_core_is_busy() {
        let pty = Arc::new(Pty::default());
        let epoch = RouteEpoch::new();
        let shown = snapshot(Some(route(epoch.load(), &pty)), 0);
        let mut bypass = Bypass::new(epoch);
        let (sender, mut lane) = ned_display::input_lane();
        bypass
            .callback_sender(&sender)
            .send(ned_display::UiMsg::Lifecycle(
                ned_display::LifecycleEvent::QuickTerminalKey,
            ));
        for seq in [1, 2] {
            let mut event = key("a", seq, None);
            assert!(bypass.dispatch(&mut event, Some(&shown), Some(view(7))).is_none());
            sender.send(ned_display::UiMsg::Input(event));
        }
        assert!(pty.keys.lock().unwrap().is_empty());
        assert!(matches!(
            lane.try_recv(),
            Some(ned_display::UiMsg::Lifecycle(
                ned_display::LifecycleEvent::QuickTerminalKey
            ))
        ));
        assert!(matches!(
            lane.try_recv(),
            Some(ned_display::UiMsg::Input(InputEvent::Key { bypassed: false, .. }))
        ));
    }

    #[test]
    fn every_condition_of_the_fence_sends_keys_through_the_core() {
        let pty = Arc::new(Pty::default());
        let epoch = RouteEpoch::new();
        let mut bypass = Bypass::new(epoch.clone());
        let current = snapshot(Some(route(epoch.load(), &pty)), 0);
        let cases: [(&str, Option<&Snapshot>, Option<ViewId>, InputEvent); 4] = [
            ("no snapshot", None, Some(view(7)), key("a", 1, None)),
            ("another view", Some(&current), Some(view(8)), key("a", 2, None)),
            (
                "a reserved chord",
                Some(&current),
                Some(view(7)),
                key("C-s", 3, None),
            ),
            (
                "an interrupting C-g",
                Some(&current),
                Some(view(7)),
                key("C-g", 4, Some(1)),
            ),
        ];
        for (what, shown, view, mut event) in cases {
            assert!(bypass.dispatch(&mut event, shown, view).is_none(), "{what}");
            assert!(!bypassed(&event), "{what}");
        }
        assert!(pty.keys.lock().unwrap().is_empty());
        let mut event = key("a", 5, None);
        assert!(
            bypass
                .dispatch(&mut event, Some(&current), Some(view(7)))
                .is_none(),
            "the core has not routed the keys sent through it"
        );
        let caught_up = snapshot(Some(route(epoch.load(), &pty)), 5);
        epoch.bump();
        let mut event = key("a", 6, None);
        assert!(
            bypass
                .dispatch(&mut event, Some(&caught_up), Some(view(7)))
                .is_none(),
            "the routing changed after the snapshot"
        );
        let fresh = snapshot(Some(route(epoch.load(), &pty)), 6);
        let mut event = key("a", 7, None);
        assert!(bypass.dispatch(&mut event, Some(&fresh), Some(view(7))).is_some());
        assert!(bypassed(&event));
        assert_eq!(pty.keys().len(), 1);
    }

    impl Pty {
        fn keys(&self) -> Vec<String> {
            self.keys.lock().unwrap().clone()
        }
    }

    #[test]
    fn a_release_goes_to_the_terminal_that_got_the_press_after_another_window_is_chosen() {
        let (first, second) = (Arc::new(Pty::default()), Arc::new(Pty::default()));
        let epoch = RouteEpoch::new();
        let mut bypass = Bypass::new(epoch.clone());
        let shown = snapshot(Some(route(epoch.load(), &first)), 0);
        assert!(
            bypass
                .dispatch(&mut key("a", 1, None), Some(&shown), Some(view(7)))
                .is_some()
        );
        epoch.bump();
        let shown = snapshot(Some(route(epoch.load(), &second)), 0);
        assert!(
            bypass
                .dispatch(&mut key("b", 2, None), Some(&shown), Some(view(7)))
                .is_some()
        );
        assert_eq!(bypass.held.key_up("KeyA"), None);
        assert_eq!(first.keys(), ["KeyA", "-1"]);
        assert_eq!(
            second.keys(),
            ["KeyB"],
            "the terminal shown now hears nothing of it"
        );
        assert_eq!(bypass.held.key_up("KeyA"), None);
        assert_eq!(first.keys().len(), 2, "one release for one press");
    }

    #[test]
    fn losing_the_focus_releases_every_key_held_down_once() {
        let pty = Arc::new(Pty::default());
        let epoch = RouteEpoch::new();
        let mut bypass = Bypass::new(epoch.clone());
        let shown = snapshot(Some(route(epoch.load(), &pty)), 0);
        for (spec, seq) in [("a", 1), ("b", 2), ("C-s", 3)] {
            bypass.dispatch(&mut key(spec, seq, None), Some(&shown), Some(view(7)));
        }
        let caught_up = snapshot(Some(route(epoch.load(), &pty)), 4);
        for (seq, snapshot, direct) in [(4, &shown, false), (5, &caught_up, true)] {
            let mut repeat = key("b", seq, None);
            if let InputEvent::Key { key, .. } = &mut repeat {
                key.repeat = true;
            }
            assert_eq!(
                bypass
                    .dispatch(&mut repeat, Some(snapshot), Some(view(7)))
                    .is_some(),
                direct
            );
        }
        assert_eq!(
            bypass.held.all_keys_up(),
            [
                InputEvent::KeyUp { press: InputSeq(2) },
                InputEvent::KeyUp { press: InputSeq(3) }
            ]
        );
        let mut keys = pty.keys();
        keys.sort();
        assert_eq!(keys, ["-1", "KeyA", "KeyB", "KeyB"]);
        assert_eq!(
            bypass.held.key_up("KeyA"),
            None,
            "the late release is not sent again"
        );
        assert_eq!(pty.keys().len(), 4);
        assert!(bypass.held.all_keys_up().is_empty());
    }
}
