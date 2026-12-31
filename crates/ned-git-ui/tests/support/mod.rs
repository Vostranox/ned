// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

pub(crate) mod repo;

use std::path::Path;

use ned_app::headless::Harness;
use ned_base::BufferId;
use ned_core::value::Value;

pub(crate) fn text(h: &Harness, b: BufferId) -> String {
    h.core()
        .read(|r| {
            let text = r.editor().buffers.get(b).expect("the buffer").text();
            text.slice(0..text.len()).to_string()
        })
        .expect("free")
}

pub(crate) fn git_in(h: &mut Harness, dir: &Path, args: &[&str]) -> String {
    let mut call = vec![Value::from(dir.to_string_lossy().as_ref())];
    call.extend(args.iter().map(|a| Value::from(*a)));
    let Value::Map(map) = repo::git(h, "git", call) else {
        panic!("a result table");
    };
    assert_eq!(map.get("code"), Some(&Value::Int(0)), "git {args:?}: {map:?}");
    map.get("stdout")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}
