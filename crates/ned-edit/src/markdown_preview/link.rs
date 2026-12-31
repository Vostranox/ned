// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `ned_core::link` asks before opening custom URL schemes or files on other hosts.
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::FileLocation;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial};
use ned_core::command::{CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::AsyncCx;
use ned_core::files::location::VisitPosition;
use ned_core::files::visit;
use ned_core::link::{self, Destination, Writer};
use ned_core::value::Value;
use ned_core::view::{DisplayAction, DisplayParams, buffer_dir, display_buffer, ops};

use super::preview;

pub const COMMAND: &str = "markdown.open_link";

pub fn args(url: &str) -> Arc<str> {
    Arc::from(serde_json::json!([url]).to_string())
}

pub fn url(args: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(args).ok()?;
    value.get(0)?.as_str().map(str::to_owned)
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Anchor(String),
    Url(String),
    File(PathBuf),
}

fn target(url: &str, writer: &Writer) -> Target {
    if let Some(anchor) = url.strip_prefix('#') {
        return Target::Anchor(decoded(anchor));
    }
    let name = local(url);
    // A bare "main.rs:42" also looks like a custom URL scheme.
    let numbered = FileLocation::split(name)
        .is_some_and(|(base, _)| base.contains('.') && !base.contains(['/', '\\', ':']));
    let mut path = if numbered || link::scheme(url).is_none() {
        PathBuf::from(decoded(name))
    } else {
        match writer.destination(name) {
            Destination::File(path) => path,
            _ => return Target::Url(url.to_owned()),
        }
    };
    if let Some((_, fragment)) = url.split_once('#')
        && let Some(name) = path.to_str()
        && let Some(numbered) = numbered_path(name, fragment)
    {
        path = PathBuf::from(numbered);
    }
    Target::File(path)
}

fn numbered_path(name: &str, fragment: &str) -> Option<String> {
    let line = fragment.strip_prefix('L')?;
    let path = if let Some((start, end)) = line.split_once("-L") {
        format!("{name}:{start}-{end}")
    } else if let Some((line, column)) = line.split_once('C') {
        format!("{name}:{line}:{column}")
    } else {
        format!("{name}:{line}")
    };
    let (base, _) = FileLocation::split(&path)?;
    (base == name).then_some(path)
}

/// A scheme-relative URL like `//example.org/a.png` must also stay a link.
pub(super) fn picture(url: &str) -> Option<PathBuf> {
    let Target::File(path) = target(url, &Writer::default()) else {
        return None;
    };
    let name = path.as_os_str().as_encoded_bytes();
    (!name.is_empty() && !name.starts_with(b"//")).then_some(path)
}

fn local(path: &str) -> &str {
    let end = path.find(['#', '?']).unwrap_or(path.len());
    &path[..end]
}

fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

pub(super) fn command() -> CommandDef {
    CommandDef::anywhere(
        COMMAND,
        "Opens a Markdown link: a URL with the system's opener, a file \
         relative to the buffer's directory in another window (the window of the source, from a \
         preview), `#heading` at that heading of a Markdown preview. A link of a preview \
         (`markdown.preview`) runs it when clicked.",
        Handler::Async(open_link),
    )
    .with_args([ArgSpec::Text {
        prompt: Arc::from("Link: "),
        history: None,
        initial: Initial::default(),
    }])
}

fn open_link(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let url = match args.0.first() {
            Some(ArgValue::Text(url) | ArgValue::Value(Value::Str(url))) => url.to_string(),
            _ => return Err(CmdError::user("No link to open")),
        };
        open(&core, &inv, url.trim()).await
    })
}

async fn open(core: &AsyncCx, inv: &Invocation, url: &str) -> CmdResult {
    let dir = core.read(|r| buffer_dir(r.editor(), inv.view))?;
    let writer = Writer::learn(core, &dir).await;
    match target(url, &writer) {
        Target::Anchor(slug) => {
            core.update(|cx| preview::go_to_anchor(cx.editor(), inv.buffer, inv.view, &slug))?
        }
        Target::Url(url) => {
            let opener = ned_platform::url_opener();
            link::open_address(core, &writer, &[OsString::from(opener)], &url, dir, COMMAND).await?;
            core.update(|cx| cx.editor().message(format!("Opening {url} with {opener}")))?;
            Ok(())
        }
        Target::File(path) => visit_file(core, inv, &path).await,
    }
}

async fn visit_file(core: &AsyncCx, inv: &Invocation, path: &Path) -> CmdResult {
    if path.as_os_str().is_empty() {
        return Err(CmdError::user("The link names no file"));
    }
    let (path, dir, window, agent) = core.read(|r| {
        let ed = r.editor();
        let dir = buffer_dir(ed, inv.view);
        let window = preview::source_of(ed, inv.buffer).and_then(|source| {
            ed.views
                .iter()
                .find(|(id, v)| v.buffer == source && ops::locate(ed, *id).is_some())
                .map(|(id, _)| id)
        });
        let agent = ed
            .buffers
            .get(inv.buffer)
            .is_some_and(|b| &*b.props.kind == ned_core::buffer::kind::AGENT);
        let path = if agent {
            visit::resolve_in_text(&dir, path)
        } else {
            visit::resolve_path(&dir, path)
        };
        (path, dir, window, agent)
    })?;
    if path.to_string_lossy().contains(char::is_control) {
        return Err(CmdError::user("Invalid file name in the link"));
    }
    link::check_host(core, &path, &[&dir]).await?;
    let cancel = &inv.cancel;
    let activity = ned_core::redisplay::modeline::RunningActivity::begin_for(
        core,
        "visit",
        format!("Opening {}", visit::abbreviate(&path)),
        Some(cancel),
    )?;
    let (path, position) = activity
        .wait(
            inv,
            VisitPosition::resolve(core, &path, None, None, Some(true), cancel),
        )
        .await??;
    let (buffer, view) = match window {
        Some(view) => {
            let (buffer, shown) = visit::find_shown(core, view, path, cancel).await?;
            core.update(|cx| ops::select(cx.editor(), shown).map_err(|e| CmdError::user(e.to_string())))??;
            (buffer, shown)
        }
        None if agent => {
            let buffer = activity
                .wait(inv, visit::find_existing(core, path, cancel))
                .await??;
            let view = core.update(|cx| ned_core::list::target::show_other(cx, inv, buffer))??;
            (buffer, view)
        }
        None => {
            let buffer = activity
                .wait(inv, visit::find_noselect(core, path, cancel))
                .await??;
            let view = core
                .update(|cx| {
                    let params = DisplayParams {
                        select: true,
                        ..DisplayParams::PLAIN
                    };
                    display_buffer(cx, buffer, DisplayAction::Other, params)
                })?
                .ok_or_else(|| CmdError::user("No window to show the file in"))?;
            (buffer, view)
        }
    };
    if let Some(position) = position {
        core.update(|cx| position.apply(cx.editor(), view, buffer))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_leads_to_an_anchor_a_url_or_a_file() {
        let target = |url: &str| target(url, &Writer::default());
        assert_eq!(target("#two-words"), Target::Anchor("two-words".to_owned()));
        for url in ["https://example.org/a?b", "mailto:a@b.org", "vscode://file/x"] {
            assert_eq!(target(url), Target::Url(url.to_owned()));
        }
        assert_eq!(
            target("docs/My%20Notes.md#intro"),
            Target::File(PathBuf::from("docs/My Notes.md"))
        );
        for url in ["file:///tmp/a.png", "FILE:///tmp/a.png", "file:/tmp/a.png"] {
            assert_eq!(target(url), Target::File(PathBuf::from("/tmp/a.png")), "{url}");
        }
        for (url, path) in [
            ("main.rs:42", "main.rs:42"),
            ("src/main.rs#L42", "src/main.rs:42"),
            ("a%20b.rs#L42-L46", "a b.rs:42-46"),
            ("file:///tmp/test#L42C3", "/tmp/test:42:3"),
        ] {
            assert_eq!(target(url), Target::File(PathBuf::from(path)));
        }
        assert_eq!(target("C:notes.md"), Target::File(PathBuf::from("C:notes.md")));
    }

    #[test]
    fn inline_files_follow_link_decoding() {
        assert_eq!(
            picture("My%20Logo.png?v=1#part"),
            Some(PathBuf::from("My Logo.png"))
        );
        assert!(picture("https://example.com/a.png").is_none());
        for host in [
            "//example.com/a.png",
            "%2F%2Fexample.com/a.png",
            "/%2fexample.com/a.png",
            "file:////example.com/a.png",
        ] {
            assert!(picture(host).is_none(), "{host}");
        }
        assert!(picture("data:image/png").is_none());
    }
}
