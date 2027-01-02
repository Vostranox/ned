// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Message and tool ids are local to a turn. Stable entry ids let the editor apply deltas
//! without copying the entire message or tool output on every update.

use agent_client_protocol_schema::IndexMap;
use agent_client_protocol_schema::v1::{
    ContentBlock, MessageId, PlanId, ToolCallContent, ToolCallId, ToolCallLocation, ToolCallStatus, ToolKind,
};
use rustc_hash::FxHashMap;
use serde_json::Value;

use crate::decode::{Chunk, Item, PlanBody, PlanPatch, Role, Stop, TerminalExit, ToolCallPatch, Update};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(pub u64);

#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    Message(Message),
    ToolCall(Box<ToolCall>),
    Plan(Plan),
    Notice(Notice),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub role: Role,
    pub id: Option<MessageId>,
    /// Adjacent text chunks share a block.
    pub blocks: Vec<Block>,
    /// Distinguishes ned's own prompt from a replayed user message.
    pub sent: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Text(String),
    Content(Box<ContentBlock>),
    Unsupported(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CallStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
    /// Its turn ended without a result for this call.
    Interrupted,
}

impl CallStatus {
    pub fn is_open(self) -> bool {
        matches!(self, CallStatus::Pending | CallStatus::InProgress)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub title: String,
    pub name: Option<String>,
    pub kind: ToolKind,
    pub status: CallStatus,
    pub content: Vec<Item<ToolCallContent>>,
    pub locations: Vec<ToolCallLocation>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    pub terminal_output: String,
    pub terminal_exit: Option<TerminalExit>,
}

impl ToolCall {
    fn new(id: ToolCallId) -> Self {
        Self {
            id,
            title: String::new(),
            name: None,
            kind: ToolKind::default(),
            status: CallStatus::default(),
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            terminal_output: String::new(),
            terminal_exit: None,
        }
    }

    /// A permission question and its tool should identify the same action, even without a title.
    pub fn summary(&self) -> &str {
        let command = self
            .raw_input
            .as_ref()
            .and_then(|input| input.get("command")?.as_str());
        [Some(self.title.as_str()), command, self.name.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|text| !text.is_empty())
            .unwrap_or("Tool call")
    }

    pub fn apply(&mut self, change: &CallChange) {
        if let Some(title) = &change.title {
            self.title.clone_from(title);
        }
        if let Some(name) = &change.name {
            self.name = Some(name.clone());
        }
        if let Some(kind) = change.kind {
            self.kind = kind;
        }
        if let Some(status) = change.status {
            self.status = status;
        }
        if let Some(content) = &change.content {
            self.content.clone_from(content);
        }
        if let Some(locations) = &change.locations {
            self.locations.clone_from(locations);
        }
        if change.raw_input.is_some() {
            self.raw_input.clone_from(&change.raw_input);
        }
        if change.raw_output.is_some() {
            self.raw_output.clone_from(&change.raw_output);
        }
        if let Some(output) = &change.terminal_output {
            self.terminal_output.push_str(output);
        }
        if change.terminal_exit.is_some() {
            self.terminal_exit.clone_from(&change.terminal_exit);
        }
    }
}

/// Append terminal output. Every other supplied field replaces the previous value.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallChange {
    pub title: Option<String>,
    pub name: Option<String>,
    pub kind: Option<ToolKind>,
    pub status: Option<CallStatus>,
    pub content: Option<Vec<Item<ToolCallContent>>>,
    pub locations: Option<Vec<ToolCallLocation>>,
    pub raw_input: Option<Value>,
    pub raw_output: Option<Value>,
    pub terminal_output: Option<String>,
    pub terminal_exit: Option<TerminalExit>,
}

impl From<ToolCallPatch> for CallChange {
    fn from(mut patch: ToolCallPatch) -> Self {
        for item in patch.content.iter_mut().flatten() {
            if let Item::Known(ToolCallContent::Content(block)) = item {
                strip_image(&mut block.content);
            }
        }
        Self {
            title: patch.title,
            name: patch.name,
            kind: patch.kind,
            status: patch.status.and_then(|status| match status {
                ToolCallStatus::Pending => Some(CallStatus::Pending),
                ToolCallStatus::InProgress => Some(CallStatus::InProgress),
                ToolCallStatus::Completed => Some(CallStatus::Completed),
                ToolCallStatus::Failed => Some(CallStatus::Failed),
                _ => None,
            }),
            content: patch.content,
            locations: patch.locations,
            raw_input: patch.raw_input,
            raw_output: patch.raw_output,
            terminal_output: patch.terminal.output,
            terminal_exit: patch.terminal.exit,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// All `plan` updates share the unnamed slot.
    pub id: Option<PlanId>,
    pub body: PlanBody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Stopped(Stop),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Delta {
    Added(EntryId, Entry),
    Appended {
        id: EntryId,
        text: String,
    },
    Pushed {
        id: EntryId,
        block: Block,
    },
    CallChanged(EntryId, Box<CallChange>),
    /// A plan update replaces the whole entry.
    Replaced(EntryId, Entry),
    Removed(EntryId),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mirror {
    entries: IndexMap<EntryId, Entry>,
}

impl Mirror {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, delta: &Delta) {
        match delta {
            Delta::Added(id, entry) => {
                self.entries.insert(*id, entry.clone());
            }
            Delta::Appended { id, text } => {
                if let Some(Entry::Message(message)) = self.entries.get_mut(id)
                    && let Some(Block::Text(last)) = message.blocks.last_mut()
                {
                    last.push_str(text);
                }
            }
            Delta::Pushed { id, block } => {
                if let Some(Entry::Message(message)) = self.entries.get_mut(id) {
                    message.blocks.push(block.clone());
                }
            }
            Delta::CallChanged(id, change) => {
                if let Some(Entry::ToolCall(call)) = self.entries.get_mut(id) {
                    call.apply(change);
                }
            }
            Delta::Replaced(id, entry) => {
                if let Some(slot) = self.entries.get_mut(id) {
                    slot.clone_from(entry);
                }
            }
            Delta::Removed(id) => {
                self.entries.shift_remove(id);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> impl DoubleEndedIterator<Item = (EntryId, &Entry)> {
        self.entries.iter().map(|(id, entry)| (*id, entry))
    }

    pub fn entry(&self, id: EntryId) -> Option<&Entry> {
        self.entries.get(&id)
    }
}

#[derive(Debug, Default)]
struct Turn {
    /// A prompt sent by ned has an explicit end. In a replay the next user message ends the turn.
    live: bool,
    /// Ignore the agent's echo of the prompt until its first response. The prompt is already visible.
    echo: bool,
    messages: FxHashMap<(Role, MessageId), EntryId>,
    calls: FxHashMap<ToolCallId, EntryId>,
    /// Without an id, only consecutive chunks from the same role can share a message.
    run: Option<(Role, EntryId)>,
}

#[derive(Debug, Default)]
pub struct Thread {
    entries: IndexMap<EntryId, Entry>,
    /// An update can finish an interrupted call until a new declaration or permission reuses its id.
    retired: FxHashMap<ToolCallId, EntryId>,
    plans: FxHashMap<Option<PlanId>, EntryId>,
    next: u64,
    turn: Turn,
}

impl Thread {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> impl Iterator<Item = (EntryId, &Entry)> {
        self.entries.iter().map(|(id, entry)| (*id, entry))
    }

    pub fn entry(&self, id: EntryId) -> Option<&Entry> {
        self.entries.get(&id)
    }

    pub fn mirror(&self) -> Mirror {
        Mirror {
            entries: self.entries.clone(),
        }
    }

    pub fn call(&self, id: &ToolCallId) -> Option<(EntryId, &ToolCall)> {
        let entry = *self.turn.calls.get(id)?;
        match self.entries.get(&entry)? {
            Entry::ToolCall(call) => Some((entry, &**call)),
            _ => None,
        }
    }

    /// Codex already has the answer. Start a fresh set of messages and tool
    /// calls without appending an empty user message to the transcript.
    pub(crate) fn begin_continuation(&mut self) {
        self.turn = Turn {
            live: true,
            ..Turn::default()
        };
    }

    pub fn begin_turn(&mut self, prompt: impl IntoIterator<Item = ContentBlock>) -> Vec<Delta> {
        self.begin_continuation();
        self.turn.echo = true;
        let mut message = Message {
            role: Role::User,
            id: None,
            blocks: Vec::new(),
            sent: true,
        };
        for block in prompt {
            push_block(&mut message.blocks, Item::Known(block));
        }
        vec![self.add(Entry::Message(message))]
    }

    pub fn apply(&mut self, update: Update) -> Vec<Delta> {
        match update {
            Update::Chunk { role, chunk } => {
                if role == Role::User && self.turn.echo {
                    return Vec::new();
                }
                let mut deltas = Vec::new();
                if role == Role::User
                    && !self.turn.live
                    && !matches!(self.entries.last(), Some((_, Entry::Message(m)))
                        if m.role == Role::User && m.id == chunk.message_id)
                {
                    deltas = self.finish_calls(CallStatus::Interrupted);
                    self.turn = Turn::default();
                }
                self.turn.echo = false;
                deltas.extend(self.chunk(role, chunk));
                deltas
            }
            Update::ToolCall(patch) => vec![self.upsert_call(patch).1],
            Update::ToolCallUpdate(patch) => {
                if let Some(&entry) = self.retired.get(&patch.id) {
                    return vec![self.change_call(entry, patch)];
                }
                vec![self.upsert_call(patch).1]
            }
            Update::Plan(patch) => {
                self.turn.echo = false;
                self.turn.run = None;
                vec![self.plan(patch)]
            }
            Update::PlanRemoved(id) => {
                self.turn.run = None;
                self.remove_plan(Some(id)).into_iter().collect()
            }
            Update::Commands(_)
            | Update::Mode(_)
            | Update::ConfigOptions(_)
            | Update::Info(_)
            | Update::Usage(_)
            | Update::Unused(_) => Vec::new(),
        }
    }

    pub fn upsert_call(&mut self, patch: ToolCallPatch) -> (EntryId, Delta) {
        self.turn.echo = false;
        self.turn.run = None;
        let id = patch.id.clone();
        if let Some(&entry) = self.turn.calls.get(&id) {
            return (entry, self.change_call(entry, patch));
        }
        self.retired.remove(&id);
        let mut call = ToolCall::new(id.clone());
        call.apply(&CallChange::from(patch));
        let delta = self.add(Entry::ToolCall(Box::new(call)));
        let Delta::Added(entry, _) = &delta else {
            unreachable!("add adds")
        };
        let entry = *entry;
        self.turn.calls.insert(id, entry);
        (entry, delta)
    }

    fn change_call(&mut self, entry: EntryId, patch: ToolCallPatch) -> Delta {
        let Some(Entry::ToolCall(call)) = self.entries.get_mut(&entry) else {
            unreachable!("tool calls keep their entries")
        };
        let mut change = CallChange::from(patch);
        // Late output still belongs here, but progress cannot reopen a finished call.
        if !call.status.is_open()
            && (!self.turn.live || self.retired.contains_key(&call.id))
            && change.status.is_none_or(CallStatus::is_open)
        {
            change.status = Some(call.status);
        }
        call.apply(&change);
        Delta::CallChanged(entry, Box::new(change))
    }

    pub fn cancel(&mut self) -> Vec<Delta> {
        self.finish_calls(CallStatus::Cancelled)
    }

    fn finish_calls(&mut self, status: CallStatus) -> Vec<Delta> {
        self.turn.echo = false;
        self.turn.run = None;
        let mut deltas = Vec::new();
        for &id in self.turn.calls.values() {
            if let Some(Entry::ToolCall(call)) = self.entries.get_mut(&id)
                && call.status.is_open()
            {
                self.retired.insert(call.id.clone(), id);
                call.status = status;
                let change = CallChange {
                    status: Some(status),
                    ..CallChange::default()
                };
                deltas.push(Delta::CallChanged(id, Box::new(change)));
            }
        }
        deltas
    }

    pub fn end_turn(&mut self, stop: &Stop) -> Vec<Delta> {
        self.turn.live = false;
        let mut deltas = if *stop == Stop::Cancelled {
            self.cancel()
        } else {
            self.finish_calls(CallStatus::Interrupted)
        };
        if *stop != Stop::EndTurn {
            deltas.push(self.add(Entry::Notice(Notice::Stopped(stop.clone()))));
        }
        deltas
    }

    pub fn fail_turn(&mut self, error: &str) -> Vec<Delta> {
        self.turn.live = false;
        let mut deltas = self.finish_calls(CallStatus::Interrupted);
        deltas.push(self.add(Entry::Notice(Notice::Failed(error.to_owned()))));
        deltas
    }

    fn add(&mut self, entry: Entry) -> Delta {
        let id = EntryId(self.next);
        self.next += 1;
        self.entries.insert(id, entry.clone());
        Delta::Added(id, entry)
    }

    fn chunk(&mut self, role: Role, chunk: Chunk) -> Option<Delta> {
        let anonymous = chunk.message_id.is_none();
        let target = match &chunk.message_id {
            Some(message_id) => self.turn.messages.get(&(role, message_id.clone())).copied(),
            None => self
                .turn
                .run
                .and_then(|(run_role, entry)| (run_role == role).then_some(entry)),
        };
        let Some(id) = target else {
            let mut message = Message {
                role,
                id: chunk.message_id.clone(),
                blocks: Vec::new(),
                sent: false,
            };
            push_block(&mut message.blocks, chunk.content);
            let delta = self.add(Entry::Message(message));
            if let Delta::Added(entry, _) = &delta {
                self.turn.run = anonymous.then_some((role, *entry));
                if let Some(message_id) = chunk.message_id {
                    self.turn.messages.insert((role, message_id), *entry);
                }
            }
            return Some(delta);
        };
        self.turn.run = anonymous.then_some((role, id));
        let Some(Entry::Message(message)) = self.entries.get_mut(&id) else {
            return None;
        };
        match (message.blocks.last_mut(), chunk.content) {
            (Some(Block::Text(text)), Item::Known(ContentBlock::Text(more))) => {
                text.push_str(&more.text);
                Some(Delta::Appended { id, text: more.text })
            }
            (_, content) => {
                push_block(&mut message.blocks, content);
                let block = message.blocks.last()?.clone();
                Some(Delta::Pushed { id, block })
            }
        }
    }

    fn plan(&mut self, patch: PlanPatch) -> Delta {
        let plan = Plan {
            id: patch.id.clone(),
            body: patch.body,
        };
        if let Some(&id) = self.plans.get(&patch.id)
            && let Some(entry) = self.entries.get_mut(&id)
        {
            *entry = Entry::Plan(plan.clone());
            return Delta::Replaced(id, Entry::Plan(plan));
        }
        let delta = self.add(Entry::Plan(plan));
        if let Delta::Added(id, _) = &delta {
            self.plans.insert(patch.id, *id);
        }
        delta
    }

    fn remove_plan(&mut self, id: Option<PlanId>) -> Option<Delta> {
        let entry = self.plans.remove(&id)?;
        self.entries.shift_remove(&entry);
        Some(Delta::Removed(entry))
    }
}

/// Discard image data before it can be copied into deltas or history.
fn strip_image(block: &mut ContentBlock) {
    if let ContentBlock::Image(image) = block {
        image.data = String::new();
    }
}

fn push_block(blocks: &mut Vec<Block>, content: Item<ContentBlock>) {
    match (blocks.last_mut(), content) {
        (Some(Block::Text(text)), Item::Known(ContentBlock::Text(more))) => text.push_str(&more.text),
        (_, Item::Known(ContentBlock::Text(text))) => blocks.push(Block::Text(text.text)),
        (_, Item::Known(mut block)) => {
            strip_image(&mut block);
            blocks.push(Block::Content(Box::new(block)));
        }
        (_, Item::Unsupported(kind)) => blocks.push(Block::Unsupported(kind)),
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol_schema::v1::{Diff, ImageContent, TextContent};

    use super::*;
    use crate::decode::{PlanItem, TerminalMeta};

    fn text(text: &str) -> Item<ContentBlock> {
        Item::Known(ContentBlock::Text(TextContent::new(text)))
    }

    fn chunk(role: Role, id: Option<&str>, content: &str) -> Update {
        Update::Chunk {
            role,
            chunk: Chunk {
                message_id: id.map(MessageId::new),
                content: text(content),
            },
        }
    }

    fn patch(id: &str) -> ToolCallPatch {
        ToolCallPatch {
            id: ToolCallId::new(id),
            title: None,
            name: None,
            kind: None,
            status: None,
            content: None,
            locations: None,
            raw_input: None,
            raw_output: None,
            terminal: TerminalMeta::default(),
        }
    }

    fn messages(thread: &Thread) -> Vec<(Role, String)> {
        thread
            .entries()
            .filter_map(|(_, entry)| match entry {
                Entry::Message(message) => Some((
                    message.role,
                    message
                        .blocks
                        .iter()
                        .map(|block| match block {
                            Block::Text(text) => text.clone(),
                            Block::Content(_) => "[content]".into(),
                            Block::Unsupported(kind) => format!("[{kind}]"),
                        })
                        .collect(),
                )),
                _ => None,
            })
            .collect()
    }

    fn call<'a>(thread: &'a Thread, id: &str) -> &'a ToolCall {
        thread.call(&ToolCallId::new(id)).unwrap().1
    }

    #[test]
    fn chunks_merge_by_message_id_even_when_interleaved() {
        let mut thread = Thread::new();
        thread.apply(chunk(Role::Thought, Some("t"), "think"));
        thread.apply(chunk(Role::Agent, Some("m"), "Hel"));
        thread.apply(chunk(Role::Thought, Some("t"), "ing"));
        let deltas = thread.apply(chunk(Role::Agent, Some("m"), "lo"));
        assert_eq!(
            messages(&thread),
            [(Role::Thought, "thinking".into()), (Role::Agent, "Hello".into())]
        );
        assert!(
            matches!(&deltas[..], [Delta::Appended { text, .. }] if text == "lo"),
            "a text chunk is an append: {deltas:?}"
        );
    }

    #[test]
    fn chunks_without_ids_merge_by_contiguous_run() {
        let mut thread = Thread::new();
        thread.apply(chunk(Role::Agent, None, "one "));
        thread.apply(chunk(Role::Agent, None, "two"));
        thread.apply(chunk(Role::Thought, None, "hm"));
        thread.apply(chunk(Role::Agent, None, "three"));
        thread.apply(Update::ToolCall(patch("t1")));
        thread.apply(chunk(Role::Agent, None, "four"));
        assert_eq!(
            messages(&thread),
            [
                (Role::Agent, "one two".into()),
                (Role::Thought, "hm".into()),
                (Role::Agent, "three".into()),
                (Role::Agent, "four".into()),
            ],
            "a change of kind starts a new message"
        );
    }

    #[test]
    fn an_update_between_chunks_without_ids_ends_their_run() {
        let mut thread = Thread::new();
        thread.apply(Update::ToolCall(patch("t1")));
        thread.apply(chunk(Role::Agent, None, "before"));
        let mut status = patch("t1");
        status.status = Some(ToolCallStatus::InProgress);
        thread.apply(Update::ToolCallUpdate(status));
        thread.apply(chunk(Role::Agent, None, "after the call changed"));
        thread.apply(Update::Plan(PlanPatch {
            id: Some(PlanId::new("p")),
            body: items(&["x"]),
        }));
        thread.apply(Update::PlanRemoved(PlanId::new("p")));
        thread.apply(chunk(Role::Agent, None, "after the plan went"));
        assert_eq!(
            messages(&thread),
            [
                (Role::Agent, "before".into()),
                (Role::Agent, "after the call changed".into()),
                (Role::Agent, "after the plan went".into()),
            ],
            "a change in place or a removal in between also starts a new message"
        );
    }

    #[test]
    fn the_deltas_of_a_long_terminal_output_weigh_what_its_updates_weighed() {
        const UPDATES: usize = 256;
        let data = "o".repeat(1024);
        let mut thread = Thread::new();
        let mut delta_bytes = 0;
        for _ in 0..UPDATES {
            let mut update = patch("t1");
            update.terminal.output = Some(data.clone());
            for delta in thread.apply(Update::ToolCallUpdate(update)) {
                delta_bytes += format!("{delta:?}").len();
            }
        }
        let input = UPDATES * data.len();
        assert!(
            delta_bytes < 2 * input,
            "{delta_bytes} bytes of deltas for {input} bytes of output"
        );
        assert_eq!(call(&thread, "t1").terminal_output.len(), input);
    }

    #[test]
    fn a_mirror_builds_the_entries_back_from_the_deltas() {
        let mut thread = Thread::new();
        let mut mirror = Mirror::new();
        let mut apply = |deltas: Vec<Delta>| deltas.iter().for_each(|delta| mirror.apply(delta));
        apply(thread.begin_turn([ContentBlock::from("go")]));
        apply(thread.apply(chunk(Role::Agent, None, "one ")));
        apply(thread.apply(chunk(Role::Agent, None, "two")));
        apply(thread.apply(Update::Chunk {
            role: Role::Agent,
            chunk: Chunk {
                message_id: None,
                content: Item::Unsupported("video".into()),
            },
        }));
        let mut first = patch("t1");
        first.title = Some("Run".into());
        first.status = Some(ToolCallStatus::InProgress);
        apply(thread.apply(Update::ToolCall(first)));
        let mut output = patch("t1");
        output.terminal.output = Some("line\n".into());
        apply(thread.apply(Update::ToolCallUpdate(output)));
        apply(thread.apply(Update::Plan(PlanPatch {
            id: None,
            body: items(&["a"]),
        })));
        apply(thread.apply(Update::Plan(PlanPatch {
            id: None,
            body: items(&["a", "b"]),
        })));
        apply(thread.apply(Update::Plan(PlanPatch {
            id: Some(PlanId::new("p")),
            body: items(&["x"]),
        })));
        apply(thread.apply(Update::PlanRemoved(PlanId::new("p"))));
        apply(thread.cancel());
        apply(thread.end_turn(&Stop::Cancelled));
        let built: Vec<_> = mirror.entries().map(|(id, entry)| (id, entry.clone())).collect();
        let held: Vec<_> = thread.entries().map(|(id, entry)| (id, entry.clone())).collect();
        assert_eq!(built, held);
    }

    #[test]
    fn loaded_and_sent_pictures_keep_only_the_label_in_the_thread_and_mirror() {
        let mut thread = Thread::new();
        let replay = crate::decode::session_update(
            br#"{
            "sessionId":"saved", "update":{"sessionUpdate":"user_message_chunk",
            "content":{"type":"image","mimeType":"image/png","data":"aGk="}}
        }"#,
        )
        .unwrap();
        thread.apply(replay.update);
        let mut mirror = thread.mirror();
        let image = ContentBlock::Image(ImageContent::new("aGk=", "image/png"));
        for delta in thread.begin_turn([image]) {
            mirror.apply(&delta);
        }
        assert_eq!(mirror.entries().count(), 2);
        for (id, entry) in mirror.entries() {
            assert_eq!(thread.entry(id), Some(entry));
            let Entry::Message(message) = entry else {
                panic!("message")
            };
            let [Block::Content(block)] = &message.blocks[..] else {
                panic!("one block")
            };
            let ContentBlock::Image(image) = &**block else {
                panic!("image")
            };
            assert_eq!(image.mime_type, "image/png");
            assert_eq!(image.data.capacity(), 0);
        }
    }

    #[test]
    fn content_other_than_text_is_a_block_of_its_own_and_unknown_content_stays() {
        let mut thread = Thread::new();
        thread.apply(chunk(Role::Agent, Some("m"), "see "));
        let image = Update::Chunk {
            role: Role::Agent,
            chunk: Chunk {
                message_id: Some(MessageId::new("m")),
                content: Item::Known(ContentBlock::Image(ImageContent::new("aGk=", "image/png"))),
            },
        };
        let deltas = thread.apply(image);
        assert!(
            matches!(
                &deltas[..],
                [Delta::Pushed {
                    block: Block::Content(_),
                    ..
                }]
            ),
            "only the new block: {deltas:?}"
        );
        thread.apply(Update::Chunk {
            role: Role::Agent,
            chunk: Chunk {
                message_id: Some(MessageId::new("m")),
                content: Item::Unsupported("video".into()),
            },
        });
        thread.apply(chunk(Role::Agent, Some("m"), "after"));
        assert_eq!(
            messages(&thread),
            [(Role::Agent, "see [content][video]after".into())]
        );
    }

    #[test]
    fn tool_calls_are_upserted_by_id() {
        let mut thread = Thread::new();
        let mut first = patch("t1");
        first.title = Some("Edit a.rs".into());
        first.kind = Some(ToolKind::Edit);
        first.status = Some(ToolCallStatus::Pending);
        first.content = Some(vec![Item::Known(ToolCallContent::Diff(Diff::new(
            "/a.rs", "new",
        )))]);
        let added = thread.apply(Update::ToolCall(first));
        assert!(matches!(&added[..], [Delta::Added(..)]));
        let mut update = patch("t1");
        update.kind = None;
        update.status = None;
        update.content = Some(vec![Item::Unsupported("hologram".into())]);
        let changed = thread.apply(Update::ToolCallUpdate(update));
        assert!(
            matches!(&changed[..], [Delta::CallChanged(_, change)] if change.title.is_none() && change.content.is_some()),
            "only what the update changed: {changed:?}"
        );
        let edit = call(&thread, "t1");
        assert_eq!(edit.title, "Edit a.rs");
        assert_eq!(
            edit.kind,
            ToolKind::Edit,
            "an unknown kind keeps the previous one"
        );
        assert_eq!(
            edit.status,
            CallStatus::Pending,
            "an unknown status keeps the previous one"
        );
        assert_eq!(
            edit.content,
            [Item::Unsupported("hologram".into())],
            "new content replaces the old"
        );
        assert_eq!(thread.entries().count(), 1);
    }

    #[test]
    fn an_update_for_an_unknown_call_creates_it() {
        let mut thread = Thread::new();
        let mut update = patch("late");
        update.status = Some(ToolCallStatus::InProgress);
        let deltas = thread.apply(Update::ToolCallUpdate(update));
        assert!(matches!(&deltas[..], [Delta::Added(..)]));
        assert_eq!(call(&thread, "late").status, CallStatus::InProgress);
    }

    #[test]
    fn late_output_does_not_restart_a_call_or_follow_a_reused_id() {
        let mut thread = Thread::new();
        thread.begin_turn([]);
        let (old, _) = thread.upsert_call(patch("t"));
        thread.end_turn(&Stop::EndTurn);
        let mut late = patch("t");
        late.status = Some(ToolCallStatus::InProgress);
        late.terminal.output = Some("last line".into());
        thread.apply(Update::ToolCallUpdate(late));
        assert_eq!(call(&thread, "t").status, CallStatus::Interrupted);
        assert_eq!(call(&thread, "t").terminal_output, "last line");

        thread.begin_turn([]);
        thread.apply(Update::ToolCall(patch("t")));
        let mut result = patch("t");
        result.status = Some(ToolCallStatus::Failed);
        thread.apply(Update::ToolCallUpdate(result));
        assert_eq!(call(&thread, "t").status, CallStatus::Failed);
        assert!(call(&thread, "t").terminal_output.is_empty());
        assert!(matches!(thread.entry(old), Some(Entry::ToolCall(c)) if c.status == CallStatus::Interrupted));
    }

    #[test]
    fn terminal_output_is_appended_to_its_call() {
        let mut thread = Thread::new();
        for data in ["one\n", "two\n"] {
            let mut update = patch("t1");
            update.terminal.output = Some(data.into());
            thread.apply(Update::ToolCallUpdate(update));
        }
        let mut exit = patch("t1");
        exit.terminal.exit = Some(TerminalExit {
            code: Some(0),
            signal: None,
        });
        thread.apply(Update::ToolCallUpdate(exit));
        let shell = call(&thread, "t1");
        assert_eq!(shell.terminal_output, "one\ntwo\n");
        assert_eq!(shell.terminal_exit.as_ref().and_then(|exit| exit.code), Some(0));
    }

    fn items(names: &[&str]) -> PlanBody {
        PlanBody::Items(
            names
                .iter()
                .map(|name| PlanItem {
                    content: (*name).into(),
                    priority: None,
                    status: None,
                })
                .collect(),
        )
    }

    #[test]
    fn plans_are_replaced_whole_and_removed_by_id() {
        let mut thread = Thread::new();
        let legacy = |body| Update::Plan(PlanPatch { id: None, body });
        let by_id = |id: &str, body| {
            Update::Plan(PlanPatch {
                id: Some(PlanId::new(id)),
                body,
            })
        };
        thread.apply(legacy(items(&["a"])));
        let replaced = thread.apply(legacy(items(&["a", "b"])));
        assert!(matches!(&replaced[..], [Delta::Replaced(..)]), "{replaced:?}");
        thread.apply(by_id("p1", items(&["x"])));
        thread.apply(by_id("p1", items(&["y"])));
        assert_eq!(thread.entries().count(), 2, "one entry per plan");
        let removed = thread.apply(Update::PlanRemoved(PlanId::new("p1")));
        assert!(matches!(&removed[..], [Delta::Removed(_)]));
        assert!(thread.apply(Update::PlanRemoved(PlanId::new("p1"))).is_empty());
        let plans: Vec<_> = thread
            .entries()
            .filter_map(|(_, entry)| match entry {
                Entry::Plan(plan) => Some(plan.body.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(plans, [items(&["a", "b"])]);
    }

    #[test]
    fn the_echo_of_neds_prompt_is_dropped_by_position() {
        let mut thread = Thread::new();
        thread.begin_turn([ContentBlock::from("fix it")]);
        assert!(thread.apply(chunk(Role::User, None, "fix it")).is_empty());
        thread.apply(chunk(Role::Agent, None, "ok"));
        thread.apply(chunk(Role::User, None, "said by the user elsewhere"));
        assert_eq!(
            messages(&thread),
            [
                (Role::User, "fix it".into()),
                (Role::Agent, "ok".into()),
                (Role::User, "said by the user elsewhere".into()),
            ],
            "user chunks after the agent's first update are shown"
        );
    }

    #[test]
    fn user_chunks_outside_a_turn_of_neds_are_shown() {
        let mut thread = Thread::new();
        thread.apply(chunk(Role::User, Some("u1"), "replayed"));
        assert_eq!(messages(&thread), [(Role::User, "replayed".into())]);
    }

    #[test]
    fn cancelling_marks_the_open_calls_and_later_updates_still_apply() {
        let mut thread = Thread::new();
        thread.begin_turn([ContentBlock::from("go")]);
        let mut done = patch("done");
        done.status = Some(ToolCallStatus::Completed);
        thread.apply(Update::ToolCall(done));
        let mut running = patch("running");
        running.status = Some(ToolCallStatus::InProgress);
        thread.apply(Update::ToolCall(running));
        thread.apply(Update::ToolCall(patch("pending")));
        let deltas = thread.cancel();
        assert_eq!(deltas.len(), 2, "only the open calls change");
        assert_eq!(call(&thread, "done").status, CallStatus::Completed);
        assert_eq!(call(&thread, "running").status, CallStatus::Cancelled);
        assert_eq!(call(&thread, "pending").status, CallStatus::Cancelled);
        thread.apply(chunk(Role::Agent, None, "late words"));
        assert_eq!(
            messages(&thread).last().map(|(_, text)| text.as_str()),
            Some("late words")
        );
        let ended = thread.end_turn(&Stop::Cancelled);
        assert!(matches!(
            &ended[..],
            [Delta::Added(_, Entry::Notice(Notice::Stopped(Stop::Cancelled)))]
        ));
    }

    #[test]
    fn a_turn_that_simply_ends_adds_nothing_and_other_stops_say_why() {
        let mut thread = Thread::new();
        assert!(thread.end_turn(&Stop::EndTurn).is_empty());
        let refused = thread.end_turn(&Stop::Other("paused".into()));
        assert!(matches!(
            &refused[..],
            [Delta::Added(_, Entry::Notice(Notice::Stopped(Stop::Other(name))))] if name == "paused"
        ));
        let failed = thread.fail_turn("internal error");
        assert!(matches!(
            &failed[..],
            [Delta::Added(_, Entry::Notice(Notice::Failed(_)))]
        ));
    }

    #[test]
    fn state_updates_leave_the_thread_alone() {
        let mut thread = Thread::new();
        assert!(thread.apply(Update::Unused("notice".into())).is_empty());
        assert!(thread.apply(Update::Commands(Vec::new())).is_empty());
        assert_eq!(thread.entries().count(), 0);
    }

    #[test]
    fn entry_ids_stay_with_their_entries() {
        let mut thread = Thread::new();
        thread.apply(chunk(Role::Agent, Some("a"), "a"));
        thread.apply(Update::Plan(PlanPatch {
            id: Some(PlanId::new("p")),
            body: items(&["x"]),
        }));
        thread.apply(chunk(Role::Agent, Some("b"), "b"));
        thread.apply(Update::PlanRemoved(PlanId::new("p")));
        let deltas = thread.apply(chunk(Role::Agent, Some("b"), "!"));
        assert_eq!(
            deltas,
            [Delta::Appended {
                id: EntryId(2),
                text: "!".into()
            }]
        );
        assert!(thread.entry(EntryId(1)).is_none());
    }
}
