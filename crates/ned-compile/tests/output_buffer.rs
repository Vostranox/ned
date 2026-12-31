// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use ned_app::headless::{Harness, HarnessOpts};
use ned_compile::grep::RESULTS_MODE;
use ned_core::buffer::{Visibility, kind};
use ned_core::session::doc::{BufferEntry, PropsRecord};
use ned_core::session::{record, restore};

/// Older sessions lack properties, so their placeholders use the recipe kind and start hidden.
#[test]
fn a_restored_grep_waiting_for_a_window_has_the_recorded_properties() {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let core = h.core().clone();
    let captured = core.read(|r| record::capture(r.editor())).expect("free");
    let mut doc = record::finish(&core, captured);
    let entry = |name: &str, props| BufferEntry {
        name: name.to_owned(),
        kind: ned_compile::session::KIND.to_owned(),
        data: serde_json::json!({ "cmd": "rg -n foo", "dir": "/src", "mode": RESULTS_MODE }),
        props,
    };
    let listed = PropsRecord {
        automatic: None,
        role: "tool".to_owned(),
        kind: "grep".to_owned(),
        visibility: Some("listed".to_owned()),
        keep: true,
    };
    doc.buffers.push(entry("grep results", Some(listed)));
    doc.buffers.push(entry("old grep", None));
    h.run("restore", move |core| async move {
        restore::restore(&core, &doc).await.expect("restored");
    })
    .expect("restored at once");
    h.update(|cx| {
        let ed = cx.editor();
        let b = ed.buffers.by_name("grep results").expect("the placeholder");
        assert!(
            restore::placeholder_entry(ed, b).is_some(),
            "it waits for a window"
        );
        let props = &ed.buffers.get(b).expect("alive").props;
        assert_eq!((&*props.kind, props.keep), ("grep", true));
        assert_eq!(kind::visibility(ed, b), Visibility::Listed, "its own visibility");
        let old = ed
            .buffers
            .by_name("old grep")
            .expect("the entry without properties");
        let props = &ed.buffers.get(old).expect("alive").props;
        assert_eq!(&*props.kind, ned_compile::session::KIND);
        assert_eq!(kind::visibility(ed, old), Visibility::Hidden, "a tool's");
    });
}
