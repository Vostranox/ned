// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Git and SSH askpass helper. SSH may retry with an empty password after cancellation.
//! `asker` lets ned suppress retries from the same process when it can't stop SSH itself.
//! The answer may be a password. Send it only to the caller on stdout.

use std::ffi::OsString;

use ned_api_proto::errors::exit;
use ned_api_proto::methods::{AskpassParams, AskpassRead};

use crate::probe::{self, Failure};

pub fn main(args: &[OsString]) -> i32 {
    if let Err(code) = probe::release_cwd("ned-askpass") {
        return code;
    }
    let prompt = args
        .iter()
        .map(|a| a.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let code = ask(prompt);
    if code != exit::OK {
        ned_platform::fs::ssh::end_asking_ssh();
    }
    code
}

fn ask(prompt: String) -> i32 {
    let Ok(rt) = probe::runtime() else {
        eprintln!("ned-askpass: cannot start its runtime");
        return exit::FAILED;
    };
    rt.block_on(async move {
        let client = match probe::connect(None).await {
            Ok(client) => client,
            Err(failure) => return failure.report("ned-askpass"),
        };
        let params = AskpassParams {
            prompt,
            kind: None,
            asker: ned_platform::fs::ssh::askpass_caller(),
        };
        match client.request::<AskpassRead>(&params).await {
            Ok(answer) => {
                println!("{}", answer.answer);
                exit::OK
            }
            Err(err) => Failure::Call(err).report("ned-askpass"),
        }
    })
}
