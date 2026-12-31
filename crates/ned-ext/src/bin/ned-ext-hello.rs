// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A complete example of an out-of-process Rust extension. The `init.lua` entry is
//! `ned.extension.add("hello", { program = "/path/to/ned-ext-hello" })`.
//! It registers three commands.
//!
//! - `hello.greet` (`C-S-r`): answers with the option `hello.greeting` and the extension's name;
//! - `hello.lines`: reads the buffer it was called in through ned-api and says how many lines it has;
//! - `hello.crash`: ends the process at once, so the crash report and the restart can be seen.

use std::sync::{Arc, Mutex, PoisonError};

use ned_api_proto::methods::{BufferRead, BufferReadParams};
use ned_ext::{Call, Extension};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(err) = serve().await {
        eprintln!("ned-ext-hello: {err}");
        std::process::exit(1);
    }
}

async fn serve() -> Result<(), ned_ext::Error> {
    let mut ext = Extension::connect().await?;
    let name = ext.name().to_owned();
    let greeting = Arc::new(Mutex::new(String::new()));
    let watched = Arc::clone(&greeting);
    let initial_value = ext
        .option(
            "hello.greeting",
            "What `hello.greet` says before the extension's name.",
            "Hello".into(),
            move |value| set(&watched, value),
        )
        .await?;
    set(&greeting, &initial_value);
    ext.command(
        "hello.greet",
        "Greets you from the example extension.",
        move |_call| {
            let text = greeting.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let name = name.clone();
            async move { Ok(Some(format!("{text} from the {name} extension"))) }
        },
    )
    .await?;
    ext.command(
        "hello.lines",
        "Says how many lines the buffer has, read through ned-api.",
        lines,
    )
    .await?;
    ext.command(
        "hello.crash",
        "Ends the example extension's process at once, as a crash.",
        |_call| async {
            eprintln!("hello: crashing on purpose");
            std::process::exit(101)
        },
    )
    .await?;
    ext.bind("C-S-r", "hello.greet").await?;
    ext.run().await
}

/// Keeps the option's new value, when it is a string.
fn set(greeting: &Mutex<String>, value: &serde_json::Value) {
    if let Some(text) = value.as_str() {
        *greeting.lock().unwrap_or_else(PoisonError::into_inner) = text.to_owned();
    }
}

async fn lines(call: Call) -> ned_ext::Reply {
    let params = BufferReadParams {
        buffer: call.buffer,
        end_line: Some(0),
        ..BufferReadParams::default()
    };
    let read = call
        .request::<BufferRead>(&params)
        .await
        .map_err(|err| err.to_string())?;
    Ok(Some(format!("The buffer has {} lines", read.line_count)))
}
