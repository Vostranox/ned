// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "this thread waits for real programs and reads the files they write, never on the core"
)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_app::headless::{Harness, ext};
use ned_base::{BufferId, InputSeq};
use ned_core::value::Value;
use ned_display::route::HeldKeys;
use ned_display::{InputEvent, InputOrigin, KeyInput, TermHandle, TermState, UiMsg, chord_of};
use ned_term::manager::{self, Placement, TermKind, TermSpec};

use common::harness;

const LIMIT: Duration = Duration::from_secs(10);

/// Exclude reserved chords because the terminal keymap can intercept them on both paths.
const ALPHABET: &[&str] = &[
    "a",
    "z",
    "A",
    "Q",
    "0",
    "9",
    "SPC",
    "!",
    "@",
    "#",
    "~",
    "[",
    "]",
    "\\",
    "/",
    ";",
    "'",
    ",",
    ".",
    "-",
    "=",
    "`",
    "C-b",
    "C-c",
    "C-f",
    "C-g",
    "C-h",
    "C-k",
    "C-l",
    "C-n",
    "C-o",
    "C-p",
    "C-r",
    "C-t",
    "C-w",
    "C-x",
    "C-y",
    "C-z",
    "C-_",
    "C-@",
    "M-b",
    "M-f",
    "M-c",
    "M-l",
    "M-u",
    "M-.",
    "M-RET",
    "RET",
    "TAB",
    "DEL",
    "ESC",
    "<up>",
    "<down>",
    "<left>",
    "<right>",
    "<home>",
    "<end>",
    "<prior>",
    "<next>",
    "<delete>",
    "<insert>",
    "<f1>",
    "<f5>",
    "<f11>",
    "C-<up>",
    "S-<right>",
    "M-<left>",
    "C-RET",
    "S-RET",
    "<backtab>",
    "C-M-x",
    "C-S-a",
    "S-SPC",
    "<kp-1>",
    "<kp-9>",
    "C-<kp-1>",
    "<kp-enter>",
];

/// The modes the recorder asks for before it records: none (legacy), DECCKM, kitty's disambiguate,
/// kitty's every flag, modifyOtherKeys 2.
const MODES: &[&str] = &["", "\\033[?1h", "\\033[>1u", "\\033[>31u", "\\033[>4;2m"];

struct Lcg(u64);

impl Lcg {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).expect("a 31-bit value") % below
    }
}

fn recorder(h: &mut Harness, name: &str, file: &Path, modes: &str) -> BufferId {
    let script = format!("stty raw -echo && printf '{modes}' && printf ready && exec cat > \"$1\"");
    let mut argv = ned_platform::test_tools::posix_argv(&["/bin/sh", "-c", &script, "recorder"]);
    argv.push(file.as_os_str().to_owned());
    let spec = TermSpec {
        name: Arc::from(name),
        kind: TermKind::Command,
        argv,
        cwd: h.fixture().dir().to_path_buf(),
        env: common::posix_env(),
        placement: Placement::Window,
        state: TermState::Char,
        follow: false,
    };
    let b = h.update(|cx| manager::spawn(cx, spec)).expect("a recorder");
    let label = h.update(|cx| cx.editor().buffers.get(b).expect("the buffer").name().to_string());
    let args = vec![
        Value::Str(Arc::from(label)),
        Value::Str(Arc::from("ready")),
        Value::Int(i64::try_from(LIMIT.as_millis()).expect("ms")),
    ];
    assert_eq!(
        ext::term::call(h, "wait_screen", args).expect("a wait"),
        Value::Bool(true)
    );
    b
}

/// The marker follows all queued keys, so a partial recording cannot pass as complete.
fn recorded(h: &mut Harness, b: BufferId, file: &Path) -> Vec<u8> {
    const END: &str = "\0end\0";
    let before = std::fs::metadata(file).map_or(0, |m| m.len());
    h.update(|cx| manager::send(cx, b, manager::TermInput::Text(END.into())))
        .expect("end marker");
    let deadline = Instant::now() + LIMIT;
    loop {
        h.settle();
        if let Ok(bytes) = std::fs::read(file)
            && bytes.len() as u64 > before
            && let Some(typed) = bytes.strip_suffix(END.as_bytes())
        {
            return typed.to_vec();
        }
        assert!(
            Instant::now() < deadline,
            "missing end marker in {}",
            file.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn type_and_release(h: &mut Harness, keys: &str) -> i64 {
    let opts = BTreeMap::from([(Arc::from("release"), Value::Bool(true))]);
    let typed =
        ext::term::call(h, "type", vec![Value::from(keys), Value::Map(Rc::new(opts))]).expect("typing");
    let Value::Map(counts) = typed else {
        panic!("counts")
    };
    counts.get("routed").and_then(Value::as_int).expect("a count")
}

#[derive(Default)]
struct Keyboard {
    held: HeldKeys,
    seq: InputSeq,
}

impl Keyboard {
    fn queue(&mut self, h: &mut Harness, spec: &str, repeat: bool, direct: Option<&TermHandle>) -> bool {
        let mut key = KeyInput::spec(spec).remove(0);
        key.repeat = repeat;
        self.seq = self.seq.next();
        let chord = chord_of(&key, &Default::default()).expect("chord");
        let bypassed = self.held.dispatch(self.seq, &mut key, direct);
        h.queue(UiMsg::Input(InputEvent::Key {
            seq: self.seq,
            key,
            chord,
            interrupt: None,
            bypassed,
            origin: InputOrigin::Interactive,
        }));
        bypassed
    }

    fn up(&mut self, h: &mut Harness, spec: &str) {
        if let Some(up) = self.held.key_up(&KeyInput::spec(spec)[0].code) {
            h.queue(UiMsg::Input(up));
        }
    }
}

/// Kitty encodes a release with event type `:3` just before the CSI final byte.
fn releases(bytes: &[u8]) -> usize {
    bytes
        .windows(3)
        .filter(|w| w.starts_with(b":3") && (w[2] == b'~' || w[2].is_ascii_alphabetic()))
        .count()
}

/// kitty's event flag, with the disambiguate flag it is used with.
const EVENTS: &str = "\\033[>3u";

#[test]
fn presses_and_repeats_keep_their_order_when_the_route_changes() {
    for modes in [EVENTS, ""] {
        let mut h = harness();
        if !common::engine(&mut h) {
            return;
        }
        let file = h.path("repeat");
        let b = recorder(&mut h, "repeat", &file, modes);
        let mut keys = Keyboard::default();
        let mut expected = Vec::new();
        for spec in ["a", "DEL"] {
            let bytes: &[u8] = match (spec, modes) {
                ("a", "") => b"aaa",
                ("a", _) => b"aaa\x1b[97;1:3u",
                // Backspace stays DEL unless the program also asks for every key as CSI.
                _ => b"\x7f\x7f\x7f",
            };
            for hold in [false, true] {
                let term = h.snapshot().term_route.as_ref().expect("route").term.clone();
                assert!(keys.queue(&mut h, spec, false, Some(&term)));
                h.settle();
                let writes = hold.then(|| {
                    h.update(|cx| manager::Writes::hold_typing(cx.editor(), b))
                        .expect("hold")
                });
                keys.queue(&mut h, spec, true, None);
                keys.queue(&mut h, spec, true, None);
                keys.up(&mut h, spec);
                h.settle();
                if let Some(writes) = writes {
                    h.update(|cx| writes.end(cx.editor()));
                    h.settle();
                }
                expected.extend_from_slice(bytes);
            }

            // The route comes back while a key sent through the core is down.
            keys.queue(&mut h, spec, false, None);
            h.settle();
            let term = h.snapshot().term_route.as_ref().expect("route").term.clone();
            assert!(keys.queue(&mut h, spec, true, Some(&term)));
            assert!(keys.queue(&mut h, spec, true, Some(&term)));
            keys.up(&mut h, spec);
            h.settle();
            expected.extend_from_slice(bytes);

            // After key-up a late repeat has no matching press.
            assert!(!keys.queue(&mut h, spec, true, Some(&term)));
            h.settle();
        }
        assert_eq!(recorded(&mut h, b, &file), expected);
    }
}

#[test]
fn interrupts_and_answers_come_up_before_an_older_queued_tap() {
    let mut h = harness();
    if !common::engine(&mut h) {
        return;
    }
    let file = h.path("interrupt");
    let b = recorder(&mut h, "interrupt", &file, EVENTS);
    let mut keys = Keyboard::default();
    let hold = h
        .update(|cx| manager::Writes::hold_typing(cx.editor(), b))
        .expect("hold");
    for spec in ["c", "C-c"] {
        keys.queue(&mut h, spec, false, None);
        keys.up(&mut h, spec);
    }
    keys.queue(&mut h, "d", false, None);
    h.settle();
    h.update(|cx| hold.answering(cx.editor(), true));
    // A repeat of the queued d belongs with that press, even while new keys answer the dialog.
    keys.queue(&mut h, "d", true, None);
    keys.up(&mut h, "d");
    keys.queue(&mut h, "c", false, None);
    keys.up(&mut h, "c");
    h.settle();
    assert_eq!(recorded(&mut h, b, &file), b"\x1b[99;5u\x1b[99;5:3uc\x1b[99;1:3u");
    h.update(|cx| hold.end(cx.editor()));
    assert_eq!(
        recorded(&mut h, b, &file),
        b"\x1b[99;5u\x1b[99;5:3uc\x1b[99;1:3u\0end\0c\x1b[99;1:3udd\x1b[100;1:3u"
    );
}

#[test]
fn a_failed_context_keeps_the_typed_text_without_submitting_it() {
    let mut h = harness();
    if !common::engine(&mut h) {
        return;
    }
    let file = h.path("draft");
    let b = recorder(&mut h, "draft", &file, "");
    let held = h
        .update(|cx| manager::Writes::hold_typing(cx.editor(), b))
        .expect("hold");
    h.run("type draft", |core| async move {
        let vm = ned_lua::Vm::of(&core).expect("a VM");
        vm.eval(
            &core,
            "t.lua",
            r#"ned.spawn(function() ned.command.run("terminal.send_typed", {"explain café\r\n"}) end)"#,
        )
    })
    .expect("the evaluation ends")
    .expect("the command starts");
    h.settle();
    h.keys("RET");
    h.update(|cx| {
        held.leave_draft(cx.editor());
        held.end(cx.editor());
    });
    assert_eq!(recorded(&mut h, b, &file), "explain café".as_bytes());
}

#[test]
fn random_streams_give_the_program_the_same_bytes_on_both_paths() {
    let mut h = harness();
    if !common::engine(&mut h) {
        return;
    }
    let mut keyboard = Keyboard::default();
    let mut lcg = Lcg(0x5eed_0fb7_9a55);
    for (round, modes) in MODES.iter().cycle().take(10).enumerate() {
        let keys: Vec<&str> = (0..48).map(|_| ALPHABET[lcg.next(ALPHABET.len())]).collect();
        let stream = keys.join(" ");
        let dir: PathBuf = h.fixture().dir().to_path_buf();
        let (straight, routed) = (
            dir.join(format!("bypass-{round}")),
            dir.join(format!("core-{round}")),
        );
        let bypass = recorder(&mut h, &format!("bypass-{round}"), &straight, modes);
        let through_core = type_and_release(&mut h, &stream);
        assert_eq!(
            through_core, 0,
            "round {round} ({modes}): {through_core} keys went through the core: {stream}"
        );
        let core = recorder(&mut h, &format!("core-{round}"), &routed, modes);
        for key in keys {
            keyboard.queue(&mut h, key, false, None);
            keyboard.up(&mut h, key);
        }
        h.settle();
        let (a, b) = (
            recorded(&mut h, bypass, &straight),
            recorded(&mut h, core, &routed),
        );
        assert!(!a.is_empty(), "round {round} ({modes}): the program got the keys");
        assert_eq!(a, b, "round {round} ({modes}): {stream}");
        assert_eq!(
            releases(&a),
            if modes.contains(">31u") { 48 } else { 0 },
            "round {round} ({modes}): {}",
            a.escape_ascii()
        );
        h.update(|cx| {
            cx.editor().kill_buffer(bypass);
            cx.editor().kill_buffer(core);
        });
    }
}
