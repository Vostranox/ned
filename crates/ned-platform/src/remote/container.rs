// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Container hops wrap a command on an earlier host, so they cannot be the first hop.

use std::ffi::OsStr;

use crate::fs::ssh::{Hop, Method, Reach, login_line, register_method};
use crate::remote::inner_line;

pub const DOCKER: &str = "docker";

pub const PODMAN: &str = "podman";

const SCRIPT: &str = concat!(
    "p=$1 c=$2 u=$3 l=$4; t=; [ -t 0 ] && t=-t; ",
    "if [ -n \"$u\" ]; then exec \"$p\" exec -i $t -u \"$u\" \"$c\" /bin/sh -c \"$l\"; ",
    "else exec \"$p\" exec -i $t \"$c\" /bin/sh -c \"$l\"; fi"
);

pub fn register() {
    for (name, wrap) in [(DOCKER, docker as fn(&Hop, &str) -> String), (PODMAN, podman)] {
        register_method(Method {
            name,
            reach: Reach::Wrap(wrap),
            default_user: None,
        });
    }
}

fn docker(hop: &Hop, line: &str) -> String {
    wrap(DOCKER, hop, line)
}

fn podman(hop: &Hop, line: &str) -> String {
    wrap(PODMAN, hop, line)
}

fn wrap(program: &str, hop: &Hop, line: &str) -> String {
    let user = hop.user().unwrap_or_default();
    let inner = inner_line(line);
    login_line(
        SCRIPT,
        &[program, hop.host(), user, inner.as_str()].map(OsStr::new),
    )
}
