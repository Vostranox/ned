// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Remote files use TRAMP names like `/ssh:user@host#port:/path`.
//! The editor shares host connections with processes, terminals, git and LSP.

use std::sync::Arc;

use ned_base::{BufferId, ViewId};
use ned_platform::fs::ssh::{
    ConnectionEvent, ConnectionEventKind, EventSink, RemoteName, SSH, SshVfs, program_hosts,
};
use smallvec::SmallVec;

use super::privileged::Privileged;
use crate::editor::Editor;
use crate::face::{self, FaceSpec};
use crate::redisplay::modeline::{SegmentCx, Span, define_rust_segment};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::CoreSender;

pub const SEGMENT: &str = "remote";

pub const FACE: &str = "modeline-remote";

const ROOT_FACE: &str = "modeline-warn";

crate::declare_options! {
    /// WSL distributions (Windows) ned does not suggest: in `/wsl:` completion, under `//wsl.localhost/`
    /// and `\\wsl$\`, and in the distribution prompts. This only hides them from the suggestions: a name
    /// typed in full (`/wsl:NAME:/home`) still opens. Names match in any case, including in cached listings.
    pub HIDDEN_DISTROS: Vec<Arc<str>> = "wsl.hidden_distros", default Vec::new(), scopes GLOBAL,
        flags PERSIST, example vec![Arc::from("docker-desktop")];
}

#[derive(Debug)]
pub struct Distros {
    pub visible: Vec<String>,
    /// WSL listed distributions, but the option hides every one.
    pub all_hidden: bool,
}

/// Returns cached suggestions immediately and a future that refreshes them.
pub fn list_distros(
    ed: &mut Editor,
) -> (
    Vec<String>,
    impl Future<Output = std::io::Result<Distros>> + Send + 'static + use<>,
) {
    distro_inventory(ed, program_hosts("/wsl:"))
}

#[derive(Default)]
struct DistroListing {
    generation: u64,
    names: Vec<String>,
}

#[derive(Clone, Default)]
struct DistroCache(Arc<parking_lot::Mutex<DistroListing>>);

/// Only the latest request may update the cache. A failed refresh keeps the old names.
fn distro_inventory(
    ed: &mut Editor,
    list: Option<ned_platform::fs::ssh::HostListing>,
) -> (
    Vec<String>,
    impl Future<Output = std::io::Result<Distros>> + Send + 'static + use<>,
) {
    let include = suggested_distro(ed);
    let visible = move |raw: &[String]| {
        raw.iter()
            .filter(|name| include(name))
            .cloned()
            .collect::<Vec<_>>()
    };
    let cache = ed.ext.get_or_default::<DistroCache>().clone();
    let (generation, previous) = {
        let mut state = cache.0.lock();
        state.generation += 1;
        (state.generation, visible(&state.names))
    };
    (previous, async move {
        let raw = match list {
            Some(list) => list().await?,
            None => Vec::new(),
        };
        let visible = visible(&raw);
        let all_hidden = visible.is_empty() && !raw.is_empty();
        let mut state = cache.0.lock();
        if state.generation == generation {
            state.names = raw;
        }
        Ok(Distros { visible, all_hidden })
    })
}

pub fn suggested_distro(ed: &Editor) -> impl Fn(&str) -> bool + Send + 'static + use<> {
    let hidden = crate::option::opt(ed, HIDDEN_DISTROS, BufferId::default(), ViewId::default());
    move |name| !hidden.iter().any(|h| h.eq_ignore_ascii_case(name))
}

struct Hosts(Arc<SshVfs>);

pub fn provide(ed: &mut Editor, hosts: Arc<SshVfs>) {
    ed.ext.insert(Hosts(hosts));
}

pub fn hosts(ed: &Editor) -> Option<&Arc<SshVfs>> {
    ed.ext.get::<Hosts>().map(|hosts| &hosts.0)
}

/// The operation that failed reports its own error.
fn news(event: &ConnectionEvent) -> Option<String> {
    let host = &event.host;
    match event.kind {
        ConnectionEventKind::Opening => Some(format!("Connecting to {host}…")),
        ConnectionEventKind::Reopening => Some(format!("Lost the connection to {host}; connecting again…")),
        ConnectionEventKind::Opened => Some(format!("Connected to {host}")),
        ConnectionEventKind::Closed => Some(format!("Closed the connection to {host}")),
        ConnectionEventKind::Failed(_) => None,
    }
}

pub fn events(core: CoreSender) -> EventSink {
    Arc::new(move |event: ConnectionEvent| {
        if let Some(text) = news(&event) {
            core.apply("remote: a connection's news", move |cx| {
                // A connection may outlive the file prompt that started it.
                let ed = cx.editor();
                let text: Arc<str> = text.into();
                ed.messages.push(Arc::clone(&text));
                ed.echo_progress(text);
            });
        }
    })
}

/// The label and whether the user is root.
fn label(cx: &SegmentCx<'_>) -> Option<(String, bool)> {
    if let Some(privileged) = Privileged::of(cx.buffer) {
        return Some((format!("sudo:{}", privileged.host), true));
    }
    let name = RemoteName::parse(cx.view.directory(cx.buffer))?;
    let hop = name.last_hop();
    let text = if hop.method() == SSH {
        format!("@{}", hop.host())
    } else {
        format!("{}:{}", hop.method(), hop.host())
    };
    Some((text, hop.effective_user() == Some("root")))
}

fn segment(cx: &SegmentCx<'_>) -> Vec<Span> {
    let Some((text, root)) = label(cx) else {
        return Vec::new();
    };
    let face = if root { ROOT_FACE } else { FACE };
    let faces: SmallVec<[_; 1]> = cx.editor.reg.faces.id(face).into_iter().collect();
    vec![Span::new(text, &faces)]
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    if reg.editor().reg.faces.id(FACE).is_none() {
        let muted = face::ensure_face(reg.editor(), "modeline-muted");
        let spec = FaceSpec {
            inherit: std::iter::once(muted).collect(),
            ..FaceSpec::default()
        };
        reg.face(FACE, spec);
    }
    define_rust_segment(reg, SEGMENT, segment);
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    #[test]
    fn failed_inventory_refresh_keeps_the_last_successful_hosts() {
        let t = crate::server::tests::TestCore::new();
        let (empty, first) = t.update(|cx| {
            super::distro_inventory(cx.editor(), Some(|| async { Ok(vec!["Debian".into()]) }.boxed()))
        });
        assert!(empty.is_empty());
        let listed = first.now_or_never().unwrap().unwrap();
        assert_eq!(listed.visible, ["Debian"]);
        assert!(!listed.all_hidden);
        let (cached, failed) = t.update(|cx| {
            super::distro_inventory(
                cx.editor(),
                Some(|| async { Err(std::io::Error::other("WSL offline")) }.boxed()),
            )
        });
        assert_eq!(cached, ["Debian"]);
        assert!(failed.now_or_never().unwrap().is_err());
        let (cached, _) = t.update(|cx| super::distro_inventory(cx.editor(), None));
        assert_eq!(cached, ["Debian"]);
    }
}
