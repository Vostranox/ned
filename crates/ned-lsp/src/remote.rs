// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Translate file URIs between ned's remote names and the server's paths at the transport boundary.
//! A Windows server can access a WSL workspace through its share.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{Stream, StreamExt as _};
use memchr::memmem;
use ned_base::CancelToken;
use ned_platform::file_uri;
use ned_platform::fs::ssh::RemoteName;
use ned_platform::remote::wsl::{self, Feature};
use ned_platform::remote::{connection_of, host};
use ned_rpc::{Frame, FrameError, FrameWrite, Offload};
use serde_json::Value;
use tokio_util::bytes::Bytes;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostUris {
    /// The remote names' prefix (`/ssh:h:`).
    names: String,
    /// The URI prefix of the remote names (`file:///ssh%3Ah%3A`), before the host's absolute path.
    client: String,
    /// `file://` on the host or `file://wsl.localhost/DISTRO` on Windows.
    server: String,
    share: Option<String>,
}

const SERVER: &str = "file://";

/// Marker for a file URI in a server message (its `/`s may be escaped).
const SERVER_MARK: &[u8] = b"file:";

/// Document text and edits must stay literal even when they look like file URIs.
/// Skip only string values. An inlay hint's `label` array can contain locations.
const TEXT_KEYS: &[&str] = &[
    "text",
    "newText",
    "insertText",
    "label",
    "filterText",
    "sortText",
    "value",
    "detail",
    "documentation",
    "message",
    "contents",
];

impl HostUris {
    pub fn of(root: &Path) -> Option<HostUris> {
        let name = RemoteName::parse(root)?;
        let names = name.prefix();
        // Use a sample path to get the client's exact URI escaping.
        let sample = file_uri::from_path(Path::new(&format!("{names}/x")))?;
        let client = sample.strip_suffix("/x")?.to_owned();
        let windows = !wsl::runs_inside(Feature::Lsp) && wsl::windows_dir(root).is_some();
        let (server, share) = match wsl::distro_of(root) {
            Some(distro) if windows => (
                format!("{SERVER}wsl.localhost/{distro}"),
                Some(format!(r"\\wsl.localhost\{distro}")),
            ),
            _ => (SERVER.to_owned(), None),
        };
        Some(HostUris {
            names,
            client,
            server,
            share,
        })
    }

    /// A remote server watching ned's PID could track an unrelated process or think ned exited.
    pub fn to_server(&self, message: &mut Value) {
        if message.get("method").and_then(Value::as_str) == Some("initialize")
            && let Some(params) = message.get_mut("params").and_then(Value::as_object_mut)
        {
            params.insert("processId".to_owned(), Value::Null);
        }
        rewrite(message, &|text| self.server_text(text));
    }

    pub fn to_client(&self, message: &mut Value) {
        rewrite(message, &|text| self.client_text(text));
    }

    /// Leave invalid JSON for the peer to report.
    pub fn client_frame(&self, frame: Bytes) -> Bytes {
        if !memchr::memchr2_iter(b'f', b'F', &frame).any(|i| {
            frame[i..]
                .get(..SERVER_MARK.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(SERVER_MARK))
        }) {
            return frame;
        }
        map_frame(frame, |message| self.to_client(message))
    }

    pub fn server_frame(&self, frame: Bytes) -> Bytes {
        let names = |mark: &str| memmem::find(&frame, mark.as_bytes()).is_some();
        if !(names(&self.names) || names(&self.client) || names("\"processId\"")) {
            return frame;
        }
        map_frame(frame, |message| self.to_server(message))
    }

    fn server_text(&self, text: &str) -> Option<String> {
        if let Some(path) = text.strip_prefix(&self.client)
            && path.starts_with('/')
        {
            return Some(format!("{}{path}", self.server));
        }
        let path = text.strip_prefix(&self.names)?;
        if !path.starts_with('/') {
            return None;
        }
        Some(match &self.share {
            Some(share) => format!("{share}{}", path.replace('/', "\\")),
            None => path.to_owned(),
        })
    }

    /// Map every accepted spelling of a host file URI or it could open a local file.
    fn client_text(&self, text: &str) -> Option<String> {
        let path = match self.share {
            Some(_) => strip_prefix_ignoring_case(text, &self.server)?,
            None => file_uri::path_part(text)?,
        };
        (path.starts_with('/') && !path.contains(char::is_whitespace))
            .then(|| format!("{}{path}", self.client))
    }

    /// Relative paths and Windows files outside the WSL share have no remote name.
    pub fn client_path(&self, path: &str) -> Option<String> {
        let path = match &self.share {
            Some(share) => strip_prefix_ignoring_case(path, share)?.replace('\\', "/"),
            None => path.to_owned(),
        };
        path.starts_with('/').then(|| format!("{}{path}", self.names))
    }
}

fn strip_prefix_ignoring_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

fn map_frame(frame: Bytes, map: impl FnOnce(&mut Value)) -> Bytes {
    let Ok(mut message) = serde_json::from_slice::<Value>(&frame) else {
        return frame;
    };
    map(&mut message);
    serde_json::to_vec(&message).map_or(frame, Bytes::from)
}

async fn mapped(
    host: &Arc<HostUris>,
    offload: &Offload,
    frame: Bytes,
    map: fn(&HostUris, Bytes) -> Bytes,
) -> Bytes {
    if !offload.offloads(frame.len()) {
        return map(host, frame);
    }
    let (host, kept) = (Arc::clone(host), frame.clone());
    offload
        .run(frame.len(), &CancelToken::detached(), move || map(&host, frame))
        .await
        .unwrap_or(kept)
}

pub fn from_server<R>(
    frames: R,
    root: &Path,
    offload: Offload,
) -> impl Stream<Item = Result<Bytes, FrameError>> + Send + 'static
where
    R: Stream<Item = Result<Bytes, FrameError>> + Send + 'static,
{
    let Some(host) = HostUris::of(root).map(Arc::new) else {
        return frames.right_stream();
    };
    frames
        .then(move |frame| {
            let (host, offload) = (Arc::clone(&host), offload.clone());
            async move {
                match frame {
                    Ok(bytes) => Ok(mapped(&host, &offload, bytes, HostUris::client_frame).await),
                    Err(err) => Err(err),
                }
            }
        })
        .left_stream()
}

pub struct ToServer<W> {
    inner: W,
    host: Option<Arc<HostUris>>,
    offload: Offload,
}

pub fn to_server<W: FrameWrite>(writer: W, root: &Path, offload: Offload) -> ToServer<W> {
    ToServer {
        inner: writer,
        host: HostUris::of(root).map(Arc::new),
        offload,
    }
}

impl<W: FrameWrite> FrameWrite for ToServer<W> {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), FrameError> {
        let Some(host) = &self.host else {
            return self.inner.write_frame(frame).await;
        };
        let message = mapped(host, &self.offload, frame.to_bytes(), HostUris::server_frame).await;
        self.inner.write_frame(&Frame::new(message)).await
    }

    async fn flush(&mut self) -> Result<(), FrameError> {
        self.inner.flush().await
    }

    async fn shutdown(&mut self) -> Result<(), FrameError> {
        self.inner.shutdown().await
    }
}

/// Check the host's login `PATH` off the core. Connections cache hits but retry misses.
/// A local `dir` is an error.
pub async fn installed_on_host(dir: &Path, program: &OsStr) -> io::Result<Option<PathBuf>> {
    let (conn, _) =
        connection_of(dir).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a remote name"))?;
    let info = host::info(&conn).await?;
    info.find(&conn, &program.to_string_lossy()).await
}

fn rewrite(value: &mut Value, map: &dyn Fn(&str) -> Option<String>) {
    match value {
        Value::String(text) => {
            if let Some(mapped) = map(text) {
                *text = mapped;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| rewrite(item, map)),
        Value::Object(fields) => {
            // A workspace edit's `changes` is keyed by URI: its keys are rewritten too. Two spellings
            // of one URI (`file://WSL.localhost`, `file://wsl.localhost`) become one key; the one that
            // sorts last wins, whatever order the server wrote them in.
            let mut renamed: Vec<(String, String)> = fields
                .keys()
                .filter_map(|key| map(key).map(|mapped| (key.clone(), mapped)))
                .collect();
            renamed.sort_unstable();
            for (key, mapped) in renamed {
                if let Some(item) = fields.remove(&key) {
                    fields.insert(mapped, item);
                }
            }
            for (key, item) in fields.iter_mut() {
                if !(item.is_string() && TEXT_KEYS.contains(&key.as_str())) {
                    rewrite(item, map);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn two_spellings_of_one_uri_resolve_the_same_whatever_their_order() {
        let host = HostUris {
            names: "/wsl:Debian:".to_owned(),
            client: "file:///wsl%3ADebian%3A".to_owned(),
            server: "file://wsl.localhost/Debian".to_owned(),
            share: Some(r"\\wsl.localhost\Debian".to_owned()),
        };
        let lower = (
            "file://wsl.localhost/Debian/p/x.rs",
            json!([{"newText": "lower"}]),
        );
        let upper = (
            "file://WSL.localhost/Debian/p/x.rs",
            json!([{"newText": "upper"}]),
        );
        for spellings in [[lower.clone(), upper.clone()], [upper, lower]] {
            let changes: serde_json::Map<String, Value> = spellings
                .into_iter()
                .map(|(uri, edits)| (uri.to_owned(), edits))
                .collect();
            let mut answer = json!({ "result": { "changes": changes } });
            host.to_client(&mut answer);
            assert_eq!(
                answer["result"]["changes"],
                json!({ "file:///wsl%3ADebian%3A/p/x.rs": [{"newText": "lower"}] })
            );
        }
    }

    #[test]
    fn a_windows_server_of_a_wsl_folder_names_it_by_the_share() {
        let host = HostUris {
            names: "/wsl:Debian:".to_owned(),
            client: "file:///wsl%3ADebian%3A".to_owned(),
            server: "file://wsl.localhost/Debian".to_owned(),
            share: Some(r"\\wsl.localhost\Debian".to_owned()),
        };
        let mut request = json!({
            "rootUri": "file:///wsl%3ADebian%3A/home/me/p",
            "rootPath": "/wsl:Debian:/home/me/p",
        });
        host.to_server(&mut request);
        assert_eq!(request["rootUri"], "file://wsl.localhost/Debian/home/me/p");
        assert_eq!(request["rootPath"], r"\\wsl.localhost\Debian\home\me\p");
        assert_eq!(
            host.client_path(r"\\WSL.localhost\Debian\home\me\p").as_deref(),
            Some("/wsl:Debian:/home/me/p")
        );
        assert_eq!(host.client_path(r"C:\Users\me"), None, "Windows' own");
        let mut answer = json!({
            "uri": "file://WSL.localhost/Debian/home/me/p/x.rs",
            "other": "file:///c%3A/Users/me/lib.rs",
        });
        host.to_client(&mut answer);
        assert_eq!(answer["uri"], "file:///wsl%3ADebian%3A/home/me/p/x.rs");
        assert_eq!(
            answer["other"], "file:///c%3A/Users/me/lib.rs",
            "Windows' own files stay"
        );
    }

    #[test]
    fn uris_and_paths_map_both_ways() {
        let host = HostUris::of(Path::new("/ssh:u@h:/home/u/p")).expect("a remote root");
        let client = format!("{}/home/u/p/x.rs", host.client);
        assert!(client.starts_with("file:///ssh"), "{client}");
        let mut request = json!({
            "rootUri": format!("{}/home/u/p", host.client),
            "rootPath": "/ssh:u@h:/home/u/p",
            "textDocument": { "uri": client, "text": "fn main() {}" },
        });
        host.to_server(&mut request);
        assert_eq!(request["rootUri"], "file:///home/u/p");
        assert_eq!(request["rootPath"], "/home/u/p");
        assert_eq!(request["textDocument"]["uri"], "file:///home/u/p/x.rs");
        assert_eq!(request["textDocument"]["text"], "fn main() {}", "text is no name");
        let mut change = json!({ "text": "file:///home/u/p/z.rs", "newText": "/ssh:u@h:/home/u/p" });
        host.to_server(&mut change);
        host.to_client(&mut change);
        assert_eq!(
            change["text"], "file:///home/u/p/z.rs",
            "a document's text is kept"
        );
        assert_eq!(change["newText"], "/ssh:u@h:/home/u/p");

        let mut answer = json!({
            "uri": "file:///home/u/p/x.rs",
            "range": { "start": { "line": 1, "character": 2 } },
            "changes": { "file:///home/u/p/y.rs": [ { "newText": "z" } ] },
        });
        host.to_client(&mut answer);
        assert_eq!(answer["uri"], client.as_str());
        let changes = answer["changes"].as_object().expect("changes");
        assert!(
            changes.contains_key(&format!("{}/home/u/p/y.rs", host.client)),
            "{changes:?}"
        );
        assert_eq!(answer["range"]["start"]["line"], 1);
        assert!(
            HostUris::of(Path::new("/home/u/p")).is_none(),
            "a local root has no map"
        );

        let mut initialize = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "processId": 4242, "rootUri": format!("{}/home/u/p", host.client) },
        });
        host.to_server(&mut initialize);
        assert_eq!(
            initialize["params"]["processId"],
            Value::Null,
            "ned's pid names no process there"
        );
        assert_eq!(initialize["params"]["rootUri"], "file:///home/u/p");

        let mut completion = json!({
            "items": [ { "label": "file:///home/u/p/a.rs", "insertText": "file:///home/u/p/a.rs",
                         "documentation": { "kind": "markdown", "value": "file:///home/u/p/a.rs" } } ],
            "hint": { "label": [ { "value": "x", "location": { "uri": "file:///home/u/p/x.rs" } } ] },
            "note": "file:///home/u/p is the root",
        });
        host.to_client(&mut completion);
        let item = &completion["items"][0];
        assert_eq!(
            item["label"], "file:///home/u/p/a.rs",
            "a completion's text is kept"
        );
        assert_eq!(item["insertText"], "file:///home/u/p/a.rs");
        assert_eq!(item["documentation"]["value"], "file:///home/u/p/a.rs");
        assert_eq!(
            completion["hint"]["label"][0]["location"]["uri"],
            client.as_str(),
            "a label's location"
        );
        assert_eq!(
            completion["note"], "file:///home/u/p is the root",
            "a URI holds no blank"
        );
    }

    #[test]
    fn every_spelling_of_a_host_s_file_becomes_its_remote_name() {
        let host = HostUris::of(Path::new("/ssh:h:/home/me/p")).expect("a remote root");
        let ours = format!("{}/home/me/p/x.rs", host.client);
        for uri in [
            "file:///home/me/p/x.rs",
            "file:/home/me/p/x.rs",
            "FILE:/home/me/p/x.rs",
            "file://localhost/home/me/p/x.rs",
            "File://LocalHost/home/me/p/x.rs",
        ] {
            assert!(file_uri::to_path(uri).is_some(), "{uri}");
            let edit = format!(r#"{{"changes":{{"{uri}":[]}},"uri":"{uri}"}}"#);
            let mapped: Value = serde_json::from_slice(&host.client_frame(Bytes::from(edit))).expect("JSON");
            assert_eq!(mapped["uri"], ours.as_str(), "{uri}");
            assert!(mapped["changes"].get(&ours).is_some(), "{uri}: {mapped}");
        }
        for other in ["file:relative", "file://other/home/me/p/x.rs", "file:"] {
            let mut answer = json!({ "uri": other });
            host.to_client(&mut answer);
            assert_eq!(answer["uri"], other, "no file of the host's");
        }
    }

    #[test]
    fn frames_map_both_ways_and_other_bytes_pass() {
        let host = HostUris::of(Path::new("/ssh:h:/p")).expect("a remote root");
        let sent = br#"{"uri":"file:///p/x.rs"}"#;
        let ours = host.client_frame(Bytes::from_static(sent));
        for mixed in [br#"{"uri":"FILE:///p/x.rs"}"#, br#"{"uri":"fIlE:///p/x.rs"}"#] {
            assert_eq!(host.client_frame(Bytes::from_static(mixed)), ours);
        }
        assert_ne!(&ours[..], sent, "the server's URI becomes ned's");
        assert_eq!(&host.server_frame(ours)[..], sent);
        assert_eq!(
            &host.client_frame(Bytes::from_static(b"no json file:"))[..],
            b"no json file:"
        );
        let plain = Bytes::from_static(br#"{ "items": [ "kept as sent" ] }"#);
        assert_eq!(
            host.client_frame(plain.clone()),
            plain,
            "a frame that names no file is not parsed"
        );
        assert_eq!(host.server_frame(plain.clone()), plain);
    }
}
