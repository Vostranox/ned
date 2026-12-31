// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Restoring a queued prompt must never send it.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use ned_base::{BufferId, InvocationId};
use ned_core::buffer::Buffer;
use ned_core::edit::commit::BufferChange;
use ned_core::edit::open_tx::{self, Origin};
use ned_core::event::bus::BufferKinds;
use ned_core::event::kinds::EventKind;
use ned_core::registry::Registrar;
use ned_core::session::record;
use ned_core::{CmdError, CmdResult, Cx, Editor, Handle, Value};
use ned_platform::fs::rescue_format::{path_field, unfield_path};
use ned_text::{NodeIx, UndoTree};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::buffer;
use super::images::Attachment;
use crate::context::{self, Context};
use crate::{composer, hub};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Draft {
    #[serde(default, rename = "draft")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached: Vec<Attachment>,
}

impl Draft {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attached.is_empty()
    }
}

/// Keep context with the undo node so undoing a history replacement or switching branches
/// also restores the right attachments.
#[derive(Default)]
pub(crate) struct Prompt {
    pub walk: Option<composer::Walk>,
    pub attached: Vec<Attachment>,
    pub returned: Option<Returned>,
}

#[derive(Clone, Copy)]
pub(crate) struct Returned {
    when: Instant,
    node: NodeIx,
    next: InvocationId,
}

/// A repeated key still belongs to the prompt or question that was on screen.
pub(crate) fn mark_returned(cx: &mut Cx<'_>, b: BufferId) {
    ned_complete::inbuffer::popup::dismiss(cx, b);
    let when = cx.services().clock.now();
    let ed = cx.editor();
    let next = ed.cmdloop.next_invocation;
    if let Some(buf) = ed.buffers.get_mut(b) {
        let node = buf.history().current();
        prompt_mut(buf).returned = Some(Returned { when, node, next });
    }
}

pub(super) fn returned(ed: &Editor, b: BufferId) -> Option<Returned> {
    let buf = ed.buffers.get(b)?;
    let stamp = prompt(buf)?.returned?;
    (buf.history().current() == stamp.node && !open_tx::has_text_edits(ed, b)).then_some(stamp)
}

/// The first command that can have started after the return, while the guard is active.
pub(crate) fn just_returned(cx: &mut Cx<'_>, b: BufferId) -> Option<InvocationId> {
    let stamp = returned(cx.editor(), b)?;
    (cx.services().clock.now() - stamp.when < ned_core::prompt::choice::REST).then_some(stamp.next)
}

#[derive(Default)]
struct Prompts {
    owners: FxHashMap<NodeIx, NodeIx>,
    prompts: FxHashMap<NodeIx, Prompt>,
}

impl Prompts {
    fn owner(&self, history: &UndoTree) -> NodeIx {
        let mut node = history.region_restored().unwrap_or_else(|| history.current());
        loop {
            if let Some(&owner) = self.owners.get(&node) {
                return owner;
            }
            let Some(parent) = history.parent(node) else {
                return NodeIx(0);
            };
            node = parent;
        }
    }
}

pub(crate) fn prompt(buf: &Buffer) -> Option<&Prompt> {
    let states = buf.ext.get::<Prompts>()?;
    states.prompts.get(&states.owner(buf.history()))
}

pub(crate) fn owner(buf: &Buffer) -> NodeIx {
    buf.ext
        .get::<Prompts>()
        .map_or(NodeIx(0), |s| s.owner(buf.history()))
}

pub(crate) fn attachments(buf: &Buffer, owner: NodeIx) -> &[Attachment] {
    buf.ext
        .get::<Prompts>()
        .and_then(|s| s.prompts.get(&owner))
        .map_or(&[], |p| p.attached.as_slice())
}

pub(super) fn attach_to(buf: &mut Buffer, owner: NodeIx, attachment: Attachment) {
    let states = buf.ext.get_or_default::<Prompts>();
    states.prompts.entry(owner).or_default().attached.push(attachment);
}

pub(crate) fn prompt_mut(buf: &mut Buffer) -> &mut Prompt {
    let node = buf.history().current();
    let owner = owner(buf);
    let states = buf.ext.get_or_default::<Prompts>();
    states.owners.insert(node, owner);
    states.prompts.entry(owner).or_default()
}

pub(crate) fn begin(buf: &mut Buffer, prompt: Prompt) {
    let node = buf.history().current();
    let states = buf.ext.get_or_default::<Prompts>();
    states.owners.insert(node, node);
    states.prompts.insert(node, prompt);
}

// Cache the owner once per edit, so status updates never walk back through a long draft.
fn track(buf: &mut Buffer) {
    let Some(states) = buf.ext.get::<Prompts>() else {
        return;
    };
    let history = buf.history();
    let node = history.current();
    let owner = states.owner(history);
    if states.owners.len() > history.node_count()
        && let Some(mut states) = buf.ext.remove::<Prompts>()
    {
        let history = buf.history();
        states.owners.retain(|&node, _| history.contains(node));
        let mut live = FxHashSet::default();
        // A walk can outlive the undo node that first held its draft.
        for id in states.owners.values().copied().chain([owner]) {
            live.insert(id);
            if let Some(walk) = states.prompts.get(&id).and_then(|p| p.walk.as_ref()) {
                live.insert(walk.origin);
            }
        }
        states.prompts.retain(|id, _| live.contains(id));
        buf.ext.insert(states);
    }
    buf.ext.get_or_default::<Prompts>().owners.insert(node, owner);
}

/// Newest first, private to this buffer even when other threads share prompt history.
#[derive(Clone, Default)]
pub(crate) struct Recovered(pub Vec<Rc<Draft>>);

impl Recovered {
    pub(crate) fn keep(&mut self, draft: Rc<Draft>) {
        self.0.retain(|entry| *entry != draft);
        self.0.insert(0, draft);
    }
}

/// History temporarily replaces the draft. Only edits to a recalled entry need their own copy.
pub(crate) fn unsent(buf: &Buffer, mut current: Draft) -> (Draft, Recovered) {
    let mut local = buf.ext.get::<Recovered>().cloned().unwrap_or_default();
    if let Some(mut walk) = prompt(buf).and_then(|p| p.walk.clone()) {
        walk.leave(current, &mut local);
        current = walk.original(buf);
    }
    (current, local)
}

pub(super) fn recover(ed: &mut Editor, b: BufferId, text: String, attached: Vec<Attachment>) {
    if let Some(buf) = ed.buffers.get_mut(b) {
        buf.ext
            .get_or_default::<Recovered>()
            .keep(Rc::new(Draft { text, attached }));
    }
}

#[derive(Default, PartialEq, Serialize)]
pub(super) struct Unsent {
    #[serde(flatten)]
    current: Draft,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recovered: Vec<Draft>,
}

impl Unsent {
    pub(super) fn capture(ed: &Editor, b: BufferId) -> Option<Self> {
        let current = Draft {
            text: buffer::saved_prompt(ed, b)?,
            attached: context::attached(ed, b).to_vec(),
        };
        let buf = ed.buffers.get(b)?;
        let (current, local) = unsent(buf, current);
        let mut recovered: Vec<_> = local.0.into_iter().map(Rc::unwrap_or_clone).collect();
        if let Some(link) = hub::session_in(ed, b).and_then(|id| hub::acp_ref(ed, id)) {
            let pending = link.turn.as_ref().and_then(|turn| turn.undelivered.as_ref());
            for next in pending.into_iter().chain(&link.next).filter(|next| next.typed()) {
                recovered.insert(
                    0,
                    Draft {
                        text: next.text.to_string(),
                        attached: next.attached.clone(),
                    },
                );
            }
        }
        Some(Self { current, recovered }.normalized())
    }

    // Saving and restoring must agree on which prompt is visible.
    fn normalized(mut self) -> Self {
        if self.current.is_empty() && !self.recovered.is_empty() {
            self.current = self.recovered.remove(0);
        }
        self
    }

    pub(super) fn is_empty(&self) -> bool {
        self.current.is_empty() && self.recovered.is_empty()
    }

    // A marked file can have a non-Unicode name. JSON's PathBuf encoding would reject the entire draft.
    fn paths(&mut self, map: impl Fn(&mut PathBuf)) {
        for draft in std::iter::once(&mut self.current).chain(&mut self.recovered) {
            for item in &mut draft.attached {
                match &mut item.ctx {
                    Context::Lines { path, .. }
                    | Context::Item { path, .. }
                    | Context::Unsaved { path: Some(path), .. } => map(path),
                    Context::Files(files) => files.iter_mut().for_each(|(path, _)| map(path)),
                    _ => {}
                }
            }
        }
    }

    pub(super) fn encode(mut self) -> Json {
        self.paths(|path| *path = PathBuf::from(path_field(path)));
        serde_json::json!(self)
    }

    pub(super) fn decode(data: &Json) -> Result<Self, CmdError> {
        // Let JSON decode numeric image keys directly. Serde's flattened map only sees strings.
        let invalid = |_| CmdError::user("Invalid saved ACP draft");
        let current = Draft::deserialize(data).map_err(invalid)?;
        let recovered = data
            .get("recovered")
            .map(Vec::<Draft>::deserialize)
            .transpose()
            .map_err(invalid)?
            .unwrap_or_default();
        let mut work = Self { current, recovered };
        work.paths(|path| *path = unfield_path(&path.to_string_lossy()));
        Ok(work.normalized())
    }

    pub(super) fn restore(self, cx: &mut Cx<'_>, b: BufferId) -> CmdResult {
        composer::restore_draft(cx, b, self.current)?;
        if let Some(buf) = cx.editor().buffers.get_mut(b) {
            buf.ext
                .insert(Recovered(self.recovered.into_iter().map(Rc::new).collect()));
        }
        Ok(())
    }
}

fn edited(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let Some(b) = args.first().and_then(Value::as_buffer) else {
        return Ok(Value::Nil);
    };
    let ed = cx.editor();
    let thread = buffer::thread(ed, b).is_some();
    if !thread
        && ed
            .buffers
            .get(b)
            .is_none_or(|buf| buf.ext.get::<Prompts>().is_none())
    {
        return Ok(Value::Nil);
    }
    let mut changes = args.iter().filter_map(|arg| match arg {
        Value::Handle(Handle::Payload(payload)) => payload.downcast_ref::<BufferChange>(),
        _ => None,
    });
    let navigated = changes.clone().any(|c| c.history_navigation);
    if navigated || changes.any(|c| c.origin != Origin::Provider && !c.changes.is_empty()) {
        super::auth::edited(cx, b);
        if let Some(buf) = cx.editor().buffers.get_mut(b) {
            track(buf);
        }
        if navigated && thread {
            super::status::refresh_thread(cx, b);
        }
        record::changed(cx);
    }
    Ok(Value::Nil)
}

pub(super) fn install(reg: &mut Registrar<'_>) {
    crate::subscribe_global(
        reg,
        EventKind::BufferChanged,
        BufferKinds::SPECIAL | BufferKinds::SCRATCH,
        edited,
    );
}

#[test]
fn saved_and_recovered_drafts_keep_their_image_snapshots() {
    use agent_client_protocol_schema::v1::ImageContent;

    let mut file = Attachment::from(Context::Files(vec![("a.gif".into(), "a.gif".into())]));
    file.images
        .insert(0, ImageContent::new("aGk=", "image/gif").into());
    let current = Draft {
        text: String::new(),
        attached: vec![file],
    };
    let recovered = Draft {
        text: "earlier".into(),
        ..current.clone()
    };
    let data = Unsent {
        current: current.clone(),
        recovered: vec![recovered.clone()],
    }
    .encode();
    let restored = Unsent::decode(&data).expect("saved draft");
    assert_eq!(restored.current, current);
    assert_eq!(restored.recovered, [recovered]);
}
