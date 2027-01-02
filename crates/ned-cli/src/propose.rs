// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `ned propose` waits for review. Partial acceptance counts as success.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_api_proto::errors::exit;
use ned_api_proto::methods::{absolute_path, wire_path};
use serde_json::{Map, Value as Json, json};

use crate::client::{self, Parsed};
use crate::probe::{call, decoded, read_input};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Stdin,
    From(PathBuf),
    /// A unified diff, in a file or on standard input.
    Patch(Option<PathBuf>),
}

fn request(parsed: &Parsed, cwd: &Path) -> Result<(PathBuf, Source, Option<String>), String> {
    let [target] = parsed.positionals.as_slice() else {
        return Err("propose takes one file".into());
    };
    let given = [
        parsed.has("--stdin"),
        parsed.value("--from").is_some(),
        parsed.value("--patch").is_some(),
    ];
    if given.iter().filter(|g| **g).count() > 1 {
        return Err("propose takes one of --stdin, --from and --patch".into());
    }
    let source = match (parsed.value("--from"), parsed.value("--patch")) {
        (Some(file), None) => Source::From(absolute_path(Path::new(file), cwd)),
        (None, Some("-")) => Source::Patch(None),
        (None, Some(file)) => Source::Patch(Some(absolute_path(Path::new(file), cwd))),
        _ => Source::Stdin,
    };
    Ok((
        absolute_path(Path::new(target), cwd),
        source,
        parsed.value("--title").map(str::to_owned),
    ))
}

fn params(target: &Path, source: &Source, title: Option<&str>) -> Result<Json, String> {
    let mut params = Map::new();
    params.insert(
        "path".into(),
        json!(wire_path(target).map_err(|err| err.to_string())?),
    );
    match source {
        Source::Stdin => params.insert("text".into(), json!(read_input(None)?)),
        Source::From(file) => params.insert("text".into(), json!(read_input(Some(file))?)),
        Source::Patch(file) => params.insert("patch".into(), json!(read_input(file.as_deref())?)),
    };
    if let Some(title) = title {
        params.insert("title".into(), json!(title));
    }
    Ok(Json::Object(params))
}

pub fn main(args: &[OsString], socket: Option<PathBuf>) -> i32 {
    let parsed = match client::parse(args, &["--from", "--patch", "--title"], &["--stdin"]) {
        Ok(parsed) => parsed,
        Err(err) => return crate::usage(&err),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let (target, source, title) = match request(&parsed, &cwd) {
        Ok(request) => request,
        Err(err) => return crate::usage(&err),
    };
    let params = match params(&target, &source, title.as_deref()) {
        Ok(params) => params,
        Err(err) => {
            eprintln!("ned: {err}");
            return exit::FAILED;
        }
    };
    let result = match call("review.propose", &params, socket) {
        Ok(result) => result,
        Err(code) => return code,
    };
    let status = crate::report(format_args!("{result}\n"));
    match decoded(&result) {
        Ok(json) if json["outcome"] == json!("rejected") => exit::FAILED,
        Ok(_) => status,
        Err(code) => code,
    }
}
