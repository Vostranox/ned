// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::ffi::{OsStr, OsString};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};

use ned_api_proto::client::{Client, WireEventKind};
use ned_api_proto::errors::exit;
use ned_api_proto::handoff::targets;
use ned_api_proto::methods::{
    BufferList, BufferListParams, BufferRead, BufferReadParams, DiagnosticsGet, DiagnosticsParams, Empty,
    FileOpen, LocationItem, LocationsParams, LocationsShow, LuaEval, LuaEvalParams, Method, NotifyParams,
    NotifyShow, Ping, SelectionGet, wire_path,
};
use ned_api_proto::{methods, schema, usage};
use ned_rpc::RawJson;
use serde::Serialize;

use crate::probe::{self, Failure, absolute};

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Parsed {
    pub(crate) positionals: Vec<String>,
    values: Vec<(String, String)>,
    switches: Vec<String>,
    /// What follows `--`, options or not.
    pub(crate) rest: Vec<String>,
}

impl Parsed {
    /// The last value of option `name`.
    pub(crate) fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn all(&self, name: &str) -> Vec<String> {
        self.values
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .collect()
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }
}

/// Lossy conversion could name another file.
fn unicode(arg: &OsStr) -> Result<&str, String> {
    arg.to_str()
        .ok_or_else(|| format!("{} is not valid Unicode", arg.display()))
}

/// Treat words after `--` as ordinary operands.
pub(crate) fn parse(args: &[OsString], valued: &[&str], switches: &[&str]) -> Result<Parsed, String> {
    let mut parsed = parse_with_rest(args, valued, switches)?;
    parsed.positionals.append(&mut parsed.rest);
    Ok(parsed)
}

pub(crate) fn parse_with_rest(
    args: &[OsString],
    valued: &[&str],
    switches: &[&str],
) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let words: Vec<&str> = args.iter().map(|arg| unicode(arg)).collect::<Result<_, _>>()?;
    let mut iter = words.into_iter().map(str::to_owned);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            parsed.rest.extend(iter.by_ref());
        } else if valued.contains(&arg.as_str()) {
            let value = iter.next().ok_or_else(|| format!("{arg} needs a value"))?;
            parsed.values.push((arg, value));
        } else if switches.contains(&arg.as_str()) {
            parsed.switches.push(arg);
        } else if arg.starts_with("--") {
            return Err(format!("unknown option {arg}"));
        } else {
            parsed.positionals.push(arg);
        }
    }
    Ok(parsed)
}

pub(crate) type Outcome = Result<i32, Failure>;

pub fn run(command: &str, args: &[OsString], socket: Option<PathBuf>) -> i32 {
    let Ok(rt) = probe::runtime() else {
        eprintln!("ned: cannot start its runtime");
        return exit::FAILED;
    };
    rt.block_on(async move {
        let socket = socket.as_deref();
        let outcome = match command {
            "call" => call(args, socket).await,
            "events" => events(args, socket).await,
            "read" => read(args, socket).await,
            "locations" => locations(args, socket).await,
            "notify" => notify(args, socket).await,
            "open" => open(args, socket).await,
            "eval" => eval(args, socket).await,
            _ => simple(command, args, socket).await,
        };
        outcome.unwrap_or_else(|failure| failure.report("ned"))
    })
}

pub(crate) fn misuse(message: &str) -> Outcome {
    Ok(crate::usage(message))
}

fn print_json(value: &impl Serialize) -> i32 {
    match serde_json::to_string(value) {
        Ok(text) => crate::report(format_args!("{text}\n")),
        Err(err) => {
            eprintln!("ned: {err}");
            exit::FAILED
        }
    }
}

async fn request<M: Method>(socket: Option<&Path>, params: &M::Params) -> Outcome {
    let client = probe::connect(socket).await?;
    let result = client.request::<M>(params).await?;
    Ok(print_json(&result))
}

async fn simple(command: &str, args: &[OsString], socket: Option<&Path>) -> Outcome {
    let options = match command {
        "diagnostics" => parse(args, &["--path", "--severity"], &[]),
        "buffers" => parse(args, &[], &["--modified"]),
        _ => parse(args, &[], &[]),
    };
    let parsed = match options {
        Ok(parsed) if parsed.positionals.is_empty() => parsed,
        Ok(_) => return misuse(&format!("{command} takes no file")),
        Err(err) => return misuse(&err),
    };
    match command {
        "buffers" => {
            let params = BufferListParams {
                modified: parsed.has("--modified"),
            };
            request::<BufferList>(socket, &params).await
        }
        "selection" => request::<SelectionGet>(socket, &Empty {}).await,
        "diagnostics" => {
            let params = DiagnosticsParams {
                path: parsed
                    .value("--path")
                    .map(|p| wire_path(&absolute(Path::new(p))))
                    .transpose()?,
                severity: parsed.value("--severity").map(str::to_owned),
            };
            request::<DiagnosticsGet>(socket, &params).await
        }
        _ => request::<Ping>(socket, &Empty {}).await,
    }
}

/// Use the same catalogue as `ned api schema`, even without a running editor.
fn call_help() -> String {
    use std::fmt::Write as _;

    struct Methods(Vec<(&'static str, &'static str)>);
    impl methods::Visit for Methods {
        fn method<M: Method>(&mut self) {
            self.0.push((M::NAME, M::DOC));
        }
    }
    let mut methods = Methods(Vec::new());
    methods::catalogue(&mut methods);
    methods.0.sort_unstable();
    let width = methods.0.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    let indent = " ".repeat(width + 4);
    let mut help = String::from(
        "Usage: ned [--socket PATH] call METHOD [JSON|-]\n\n\
         Pass parameters as JSON or use - to read them from standard input.\n\
         Run ned api schema for parameter and result types.\n\nMethods:",
    );
    for (name, doc) in methods.0 {
        let _ = write!(help, "\n  {name:width$}  ");
        let mut column = indent.len();
        for word in doc.split_whitespace() {
            let len = word.chars().count();
            if column > indent.len() && column + 1 + len > usage::WIDTH {
                help.push('\n');
                help.push_str(&indent);
                column = indent.len();
            } else if column > indent.len() {
                help.push(' ');
                column += 1;
            }
            help.push_str(word);
            column += len;
        }
    }
    help
}

async fn call(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let words: Result<Vec<&str>, String> = args.iter().map(|arg| unicode(arg)).collect();
    let words = match words {
        Ok(words) => words,
        Err(err) => return misuse(&err),
    };
    let (method, params) = match words[..] {
        ["-h" | "--help"] => return Ok(crate::report(format_args!("{}\n", call_help()))),
        [method] => (method, None),
        [method, params] => (method, Some(params.to_owned())),
        _ => return misuse("call takes a method and its parameters"),
    };
    let params = match params {
        Some(arg) if arg == "-" => {
            ned_platform::dirs::release_working_directory().map_err(Failure::WorkingDirectory)?;
            match std::io::read_to_string(std::io::stdin()) {
                Ok(text) => Some(text),
                Err(err) => {
                    eprintln!("ned: standard input: {err}");
                    return Ok(exit::FAILED);
                }
            }
        }
        other => other,
    };
    let params = match params
        .map(|text| serde_json::from_str::<serde_json::Value>(&text))
        .transpose()
    {
        Ok(json) => json.map(|json| RawJson::encode(&json)).transpose(),
        Err(err) => return misuse(&format!("the parameters are not JSON: {err}")),
    };
    let Ok(params) = params else {
        return misuse("the parameters cannot be sent");
    };
    let client = probe::connect(socket).await?;
    let result = client.call(method, params).await?;
    Ok(crate::report(format_args!("{result}\n")))
}

async fn eval(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let [code] = args else {
        return misuse("--eval takes one chunk of Lua");
    };
    let params = match unicode(code) {
        Ok(code) => LuaEvalParams {
            code: code.to_owned(),
        },
        Err(err) => return misuse(&err),
    };
    let client = probe::connect(socket).await?;
    let result = client.request::<LuaEval>(&params).await?;
    Ok(print_json(&result.value))
}

async fn read(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let parsed = match parse(args, &["--lines"], &["--text"]) {
        Ok(parsed) if parsed.positionals.len() == 1 => parsed,
        Ok(_) => return misuse("read takes one file"),
        Err(err) => return misuse(&err),
    };
    let lines = match parsed.value("--lines").map(line_range).transpose() {
        Ok(lines) => lines,
        Err(err) => return misuse(&err),
    };
    let params = BufferReadParams {
        buffer: None,
        path: Some(wire_path(&absolute(Path::new(&parsed.positionals[0])))?),
        start_line: lines.and_then(|(a, _)| a),
        end_line: lines.and_then(|(_, b)| b),
    };
    let client = probe::connect(socket).await?;
    let result = client.request::<BufferRead>(&params).await?;
    if parsed.has("--text") {
        return Ok(write_text(&mut std::io::stdout().lock(), &result.text));
    }
    Ok(print_json(&result))
}

/// Flush while we can still report an error.
pub(crate) fn write_text(out: &mut impl std::io::Write, text: &str) -> i32 {
    if let Err(err) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        eprintln!("ned: standard output: {err}");
        return exit::FAILED;
    }
    exit::OK
}

/// `A:B`, `A:` or `:B`: 0-based lines, the end excluded.
fn line_range(spec: &str) -> Result<(Option<u32>, Option<u32>), String> {
    let (a, b) = spec
        .split_once(':')
        .ok_or_else(|| format!("--lines takes START:END, not {spec}"))?;
    let number = |s: &str| {
        (!s.is_empty())
            .then(|| s.parse::<u32>().map_err(|_| format!("{s} is not a line number")))
            .transpose()
    };
    Ok((number(a)?, number(b)?))
}

async fn locations(args: &[OsString], socket: Option<&Path>) -> Outcome {
    const LINES_PER_BATCH: usize = 128;

    let parsed = match parse(args, &["--title"], &[]) {
        Ok(parsed) if parsed.positionals.is_empty() => parsed,
        Ok(_) => return misuse("locations reads its locations from standard input"),
        Err(err) => return misuse(&err),
    };
    let title = parsed.value("--title").unwrap_or("Locations").to_owned();
    ned_platform::dirs::release_working_directory().map_err(Failure::WorkingDirectory)?;
    let mut client: Option<Client> = None;
    let mut skipped = 0;
    let (send, mut receive) = tokio::sync::mpsc::channel(LINES_PER_BATCH);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let failed = line.is_err();
            if send.blocking_send(line).is_err() || failed {
                break;
            }
        }
    });
    let mut buffer = None;
    let mut error = None;
    let mut lines = Vec::new();
    loop {
        let input = receive.recv_many(&mut lines, LINES_PER_BATCH);
        let count = match &client {
            None => input.await,
            Some(client) => tokio::select! {
                count = input => count,
                err = client.closed() => return Err(err.into()),
            },
        };
        let eof = count == 0;
        let mut items = Vec::new();
        for line in lines.drain(..) {
            match line {
                Ok(line) => match location(&line) {
                    Some(item) => items.push(item),
                    None => skipped += 1,
                },
                Err(err) => error = Some(format!("input failed: {err}")),
            }
        }
        if items.is_empty() && !eof {
            continue;
        }
        if eof {
            if buffer.is_none()
                && let Some(err) = &error
            {
                eprintln!("ned: {err}");
                return Ok(exit::FAILED);
            }
            if skipped > 0 {
                if buffer.is_none() {
                    return misuse(&format!("no valid locations in {skipped} input lines"));
                }
                eprintln!("ned: skipped {skipped} malformed location lines");
            }
        }
        let client = match &client {
            Some(client) => client,
            None => client.insert(probe::connect(socket).await?),
        };
        let params = LocationsParams {
            title: title.clone(),
            items,
            buffer,
            more: !eof,
            error: error.clone(),
        };
        let result = client.request::<LocationsShow>(&params).await?;
        buffer = Some(result.buffer);
        if eof {
            if let Some(err) = error {
                eprintln!("ned: {err}");
                return Ok(exit::FAILED);
            }
            return Ok(print_json(&result));
        }
    }
}

/// A space starts the message. In compact output, a line and column settle the
/// position unless another number follows, as in `part:12:3:4: hit`.
fn location_fields(line: &str) -> Option<(&str, u32, Option<u32>, &str)> {
    let number = |s: &str| s.trim().parse::<u32>().ok().map(|n| n.saturating_sub(1));
    let mut compact = None;
    for (at, _) in line.match_indices(':') {
        let suffix = &line[at + 1..];
        let (field, rest) = suffix.split_once(':').unwrap_or((suffix, ""));
        let Some(row) = number(field) else {
            continue;
        };
        let path = line[..at].trim();
        if rest.starts_with([' ', '\t']) {
            return Some((path, row, None, rest));
        }
        let (col, text) = rest
            .split_once(':')
            .and_then(|(col, text)| Some((Some(number(col)?), text)))
            .unwrap_or((None, rest));
        let fields = (path, row, col, text);
        if text.starts_with([' ', '\t']) || (text.is_empty() && suffix.ends_with(':')) {
            return Some(fields);
        }
        if col.is_some() && text.split_once(':').and_then(|(next, _)| number(next)).is_none() {
            return Some(fields);
        }
        compact.get_or_insert(fields);
    }
    compact
}

/// One `path:line[:col]: text` line (1-based) as the protocol's location (0-based).
fn location(line: &str) -> Option<LocationItem> {
    let (path, number, col, text) = location_fields(line)?;
    let text = text.trim().to_owned();
    if path.is_empty() {
        return None;
    }
    Some(LocationItem {
        path: if ned_platform::path::is_absolute_in(path, ned_platform::path::Style::Windows) {
            path.to_owned()
        } else {
            let file = absolute(Path::new(path));
            if ned_platform::path::is_drive_relative(&file) {
                return None;
            }
            wire_path(&file).ok()?
        },
        line: number,
        col,
        text: (!text.is_empty()).then_some(text),
    })
}

async fn notify(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let parsed = match parse(args, &["--body", "--level"], &[]) {
        Ok(parsed) if parsed.positionals.len() == 1 => parsed,
        Ok(_) => return misuse("notify takes a title"),
        Err(err) => return misuse(&err),
    };
    let params = NotifyParams {
        title: parsed.positionals[0].clone(),
        body: parsed.value("--body").map(str::to_owned),
        level: parsed.value("--level").map(str::to_owned),
    };
    request::<NotifyShow>(socket, &params).await
}

/// `ned open` always targets a running editor, even when `ned FILE` would start one.
async fn open(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let Some(targets) = targets(args) else {
        return misuse("open takes files");
    };
    let targets = targets
        .iter()
        .map(|target| target.open(None, false))
        .collect::<Result<Vec<_>, _>>()?;
    let client = probe::connect(socket).await?;
    let mut opened = Vec::with_capacity(targets.len());
    for target in targets {
        opened.push(client.request::<FileOpen>(&target).await?);
    }
    Ok(print_json(&opened))
}

/// `--since 0` requests the entire history, which may have fallen out of the ring.
async fn events(args: &[OsString], socket: Option<&Path>) -> Outcome {
    let parsed = match parse(args, &["--since", "--name"], &[]) {
        Ok(parsed) if parsed.positionals.is_empty() => parsed,
        Ok(_) => return misuse("events takes options only"),
        Err(err) => return misuse(&err),
    };
    let since = match parsed.value("--since").map(str::parse::<u64>).transpose() {
        Ok(since) => since,
        Err(_) => return misuse("--since takes a sequence number"),
    };
    let client: Client = probe::connect(socket).await?;
    let mut stream = client.subscribe(since, parsed.all("--name")).await?;
    let mut stdout = std::io::stdout().lock();
    while let Some(event) = stream.next().await {
        let line = format!(
            "{{\"kind\":\"{}\",\"seq\":{},\"name\":{},\"params\":{}}}",
            event.kind.name(),
            event.seq,
            serde_json::to_string(&event.name).unwrap_or_default(),
            event.params
        );
        if let Err(code) = write_event(&mut stdout, &line) {
            return Ok(code);
        }
        if event.kind == WireEventKind::Lost {
            return Ok(exit::FAILED);
        }
    }
    Ok(exit::OK)
}

fn write_event(out: &mut impl std::io::Write, line: &str) -> Result<(), i32> {
    crate::write_output(out, "ned", format_args!("{line}\n"))
}

pub fn api(args: &[OsString]) -> i32 {
    let parsed = match parse(args, &["--breaking"], &[]) {
        Ok(parsed) if parsed.positionals == ["schema"] => parsed,
        Ok(_) => return crate::usage("api takes `schema`"),
        Err(err) => return crate::usage(&err),
    };
    let Some(old) = parsed.value("--breaking") else {
        return crate::report(schema::text());
    };
    let old = match std::fs::read_to_string(old).map(|text| serde_json::from_str(&text)) {
        Ok(Ok(old)) => old,
        Ok(Err(err)) => {
            eprintln!("ned: {old} is not JSON: {err}");
            return exit::FAILED;
        }
        Err(err) => {
            eprintln!("ned: {old}: {err}");
            return exit::FAILED;
        }
    };
    let problems = schema::breaking_changes(&old, &schema::document());
    for problem in &problems {
        if crate::report(format_args!("{problem}\n")) != exit::OK {
            return exit::FAILED;
        }
    }
    if problems.is_empty() {
        exit::OK
    } else {
        exit::FAILED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_help_lists_every_method_in_the_protocol() {
        let help = call_help();
        let problems = usage::misalignments(&help);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        for name in methods::NAMES {
            let prefix = format!("  {name}  ");
            assert!(help.lines().any(|line| line.starts_with(&prefix)), "{name}");
        }
    }

    #[test]
    fn location_numbers_belong_next_to_the_message() {
        let name = "part:12:notes.txt";
        for (input, col, message) in [
            ("part:12:notes.txt:3:4: hit:5: more", Some(3), Some("hit:5: more")),
            ("part:12:notes.txt:3: hit:5: more", None, Some("hit:5: more")),
            ("part:12:notes.txt:3:4:", Some(3), None),
        ] {
            let item = location(input).unwrap();
            assert_eq!(item.path, wire_path(&absolute(Path::new(name))).unwrap());
            assert_eq!((item.line, item.col), (2, col));
            assert_eq!(item.text.as_deref(), message);
        }
        assert_eq!(location_fields("f:3:4:hit"), Some(("f", 2, Some(3), "hit")));
        assert_eq!(
            location_fields("a.rs:7:2:see b.rs:42: warning"),
            Some(("a.rs", 6, Some(1), "see b.rs:42: warning"))
        );
        assert_eq!(
            location_fields("part:12:3:4: hit"),
            Some(("part:12", 2, Some(3), " hit"))
        );
    }

    #[test]
    fn plain_text_checks_both_the_write_and_the_final_flush() {
        let mut output = Vec::new();
        assert_eq!(write_text(&mut output, "short"), exit::OK);
        assert_eq!(output, b"short");
        let mut full = &mut [][..];
        assert_eq!(write_text(&mut full, "short"), exit::FAILED);
        let mut buffered = std::io::BufWriter::new(full);
        assert_eq!(write_text(&mut buffered, "short"), exit::FAILED);
    }

    #[test]
    fn event_output_only_treats_a_closed_pipe_as_success() {
        struct FailsOnFlush(std::io::ErrorKind);
        impl std::io::Write for FailsOnFlush {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(self.0.into())
            }
        }
        let mut full = &mut [][..];
        assert_eq!(write_event(&mut full, "{}"), Err(exit::FAILED));
        assert_eq!(
            write_event(&mut FailsOnFlush(std::io::ErrorKind::StorageFull), "{}"),
            Err(exit::FAILED)
        );
        assert_eq!(
            write_event(&mut FailsOnFlush(std::io::ErrorKind::BrokenPipe), "{}"),
            Err(exit::OK)
        );
    }
}
