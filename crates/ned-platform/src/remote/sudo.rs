// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use `sudo -n` on the preceding hop because the remote command cannot prompt for a password.

use std::ffi::OsStr;

use crate::fs::ssh::{Hop, Method, Reach, login_line, register_method};
use crate::remote::inner_line;

pub const SUDO: &str = "sudo";

const SCRIPT: &str = "exec sudo -n -H -u \"$1\" -- /bin/sh -c \"$2\"";

pub fn register() {
    register_method(Method {
        name: SUDO,
        reach: Reach::Wrap(wrap),
        default_user: Some("root"),
    });
}

fn wrap(hop: &Hop, line: &str) -> String {
    let user = hop.effective_user().unwrap_or("root");
    login_line(SCRIPT, &[OsStr::new(user), OsStr::new(&inner_line(line))])
}
