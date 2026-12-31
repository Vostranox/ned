// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A numbered turn defaults to the caller's session. Without a turn number, diff, restore
//! and review use the newest checkpoint across sessions unless `--session` limits the search.
//! An empty path list restores every file in the checkpoint.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ned_api_proto::errors::exit;
use ned_api_proto::methods::{absolute_path, wire_path};
use serde_json::{Map, Value as Json, json};

use crate::client::{self, Parsed};
use crate::probe;

fn session(word: &str) -> Json {
    word.parse::<u64>().map_or_else(|_| json!(word), |n| json!(n))
}

fn at(parsed: &Parsed, verb: &str, params: &mut Map<String, Json>) -> Result<(), String> {
    if let Some(s) = parsed.value("--session") {
        params.insert("session".into(), session(s));
    }
    match parsed.positionals.as_slice() {
        [] => {}
        [n] => {
            let n: u32 = n
                .parse()
                .map_err(|_| format!("{verb} takes a checkpoint's number"))?;
            params.insert("n".into(), json!(n));
        }
        _ => return Err(format!("{verb} takes at most a checkpoint's number")),
    }
    Ok(())
}

fn wire(path: &Path) -> Result<String, String> {
    wire_path(path).map_err(|err| err.to_string())
}

fn checkpoint_args(verb: &str, args: &[OsString]) -> Result<Parsed, String> {
    match verb {
        "create" => client::parse(args, &["--label", "--session"], &[]),
        "diff" => client::parse(args, &["--session"], &["--patch"]),
        "restore" => client::parse_with_rest(args, &["--session"], &[]),
        _ => client::parse(args, &["--session"], &[]),
    }
}

fn checkpoint_request(verb: &str, parsed: &Parsed, cwd: &Path) -> Result<(&'static str, Json), String> {
    let mut params = Map::new();
    params.insert("path".into(), json!(wire(cwd)?));
    let method = match verb {
        "create" => {
            if !parsed.positionals.is_empty() {
                return Err("checkpoint create takes no operand".into());
            }
            if let Some(label) = parsed.value("--label") {
                params.insert("label".into(), json!(label));
            }
            if let Some(s) = parsed.value("--session") {
                params.insert("session".into(), session(s));
            }
            "checkpoint.create"
        }
        "list" => {
            if !parsed.positionals.is_empty() {
                return Err("checkpoint list takes no operand".into());
            }
            if let Some(s) = parsed.value("--session") {
                params.insert("session".into(), session(s));
            }
            "checkpoint.list"
        }
        "diff" => {
            at(parsed, "checkpoint diff", &mut params)?;
            if parsed.has("--patch") {
                params.insert("patch".into(), json!(true));
            }
            "checkpoint.diff"
        }
        "restore" => {
            at(parsed, "checkpoint restore", &mut params)?;
            let paths: Vec<String> = parsed
                .rest
                .iter()
                .map(|p| wire(&absolute_path(Path::new(p), cwd)))
                .collect::<Result<_, _>>()?;
            params.insert("paths".into(), json!(paths));
            "checkpoint.restore"
        }
        other => return Err(format!("no checkpoint command {other}")),
    };
    Ok((method, Json::Object(params)))
}

fn review_request(parsed: &Parsed, cwd: &Path) -> Result<Json, String> {
    let mut params = Map::new();
    params.insert("path".into(), json!(wire(cwd)?));
    at(parsed, "review", &mut params)?;
    params.insert("wait".into(), json!(parsed.has("--wait")));
    Ok(Json::Object(params))
}

pub fn checkpoint_main(args: &[OsString], socket: Option<PathBuf>) -> i32 {
    let (verb, rest) = match args.split_first() {
        Some((verb, rest)) if !verb.to_string_lossy().starts_with("--") => {
            (verb.to_string_lossy().into_owned(), rest)
        }
        _ => (String::from("create"), args),
    };
    let parsed = match checkpoint_args(&verb, rest) {
        Ok(parsed) => parsed,
        Err(err) => return crate::usage(&err),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let (method, params) = match checkpoint_request(&verb, &parsed, &cwd) {
        Ok(request) => request,
        Err(err) => return crate::usage(&err),
    };
    let result = match probe::call(method, &params, socket) {
        Ok(result) => result,
        Err(code) => return code,
    };
    if verb == "diff" && parsed.has("--patch") {
        return match probe::decoded(&result) {
            Ok(json) => {
                print!("{}", json["patch"].as_str().unwrap_or_default());
                exit::OK
            }
            Err(code) => code,
        };
    }
    println!("{result}");
    exit::OK
}

pub fn main(args: &[OsString], socket: Option<PathBuf>) -> i32 {
    let parsed = match client::parse(args, &["--session"], &["--wait"]) {
        Ok(parsed) => parsed,
        Err(err) => return crate::usage(&err),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let params = match review_request(&parsed, &cwd) {
        Ok(params) => params,
        Err(err) => return crate::usage(&err),
    };
    let result = match probe::call("review.open", &params, socket) {
        Ok(result) => result,
        Err(code) => return code,
    };
    println!("{result}");
    match probe::decoded(&result) {
        Ok(json) if parsed.has("--wait") && json["finished"] != json!(true) => exit::FAILED,
        Ok(_) => exit::OK,
        Err(code) => code,
    }
}
