// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! One FIFO per connection. Once the RPC peer accepts a request's frame, the writer can send the
//! next message. The caller waits for the answer independently.

use std::borrow::Cow;
use std::collections::VecDeque;

use ned_base::CancelToken;
use ned_rpc::{Limits, PeerError, RawJson, peer::Pending};
use ned_text::Text;
use parking_lot::Mutex;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::Instant;

use crate::PositionEncoding;
use crate::sync::{DidChange, SyncBatch, SyncKind, WholeText};
use crate::uri::Uri;

pub(crate) type Encode = Box<dyn FnOnce() -> Result<RawJson, PeerError> + Send>;

pub(crate) struct Outbound {
    pub(crate) generation: u64,
    pub(crate) method: Cow<'static, str>,
    pub(crate) message: Message,
}

pub(crate) enum Message {
    Request {
        params: Option<RawJson>,
        cancel: CancelToken,
        queued: oneshot::Sender<Result<(Instant, Pending), PeerError>>,
    },
    Params(Write),
    Save {
        uri: Uri,
        text: Option<Text>,
        queue_bytes: usize,
    },
    Changes {
        uri: Uri,
        version: i32,
        /// The previous version supplies the end position for a whole-document
        /// replacement, even when the encoding was unknown at enqueue time.
        before: Text,
        batch: SyncBatch,
        queue_bytes: usize,
    },
}

pub(crate) struct Write {
    pub(crate) bytes: usize,
    /// Use a summary to keep document text out of the log.
    pub(crate) summary: Option<String>,
    pub(crate) encode: Encode,
}

impl Write {
    fn save(uri: Uri, text: Option<Text>) -> Self {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct DidSave<'a> {
            text_document: Document<'a>,
            #[serde(skip_serializing_if = "Option::is_none")]
            text: Option<WholeText<'a>>,
        }
        #[derive(serde::Serialize)]
        struct Document<'a> {
            uri: &'a Uri,
        }
        Self {
            bytes: text.as_ref().map_or(0, Text::len),
            summary: text.as_ref().map(|text| format!("{uri}, {} bytes", text.len())),
            encode: Box::new(move || {
                RawJson::encode(&DidSave {
                    text_document: Document { uri: &uri },
                    text: text.as_ref().map(WholeText),
                })
            }),
        }
    }
}

impl Message {
    /// Keep a startup snapshot for negotiation, but only charge text the server has requested.
    pub(super) fn save(uri: Uri, text: Option<Text>, wants_text: Option<bool>) -> Self {
        let (text, queue_bytes) = match wants_text {
            None => (text, 0),
            Some(false) => (None, 0),
            Some(true) => {
                let bytes = text.as_ref().map_or(0, Text::len);
                (text, bytes)
            }
        };
        Self::Save {
            uri,
            text,
            queue_bytes,
        }
    }

    /// Return any displaced ranges for disposal outside the server lock.
    pub(super) fn changes(
        uri: Uri,
        version: i32,
        before: Text,
        batch: SyncBatch,
        sync: Option<SyncKind>,
    ) -> (Self, Option<SyncBatch>) {
        // Startup ranges may use the wrong encoding. Keep a shared snapshot for the writer to
        // re-range against `before`, but charge only the edits until the server requests full sync.
        let (batch, ranges) = match sync {
            None | Some(SyncKind::Full) if !batch.is_full() => {
                (SyncBatch::Full(batch.text().clone()), Some(batch))
            }
            _ => (batch, None),
        };
        let estimate = match (sync, &ranges) {
            (None, Some(edits)) => edits,
            _ => &batch,
        };
        let message = Self::Changes {
            uri,
            version,
            before,
            queue_bytes: estimate.message_bytes(),
            batch,
        };
        (message, ranges)
    }

    pub(crate) fn params(bytes: usize, summary: Option<String>, encode: Encode) -> Message {
        Message::Params(Write {
            bytes,
            summary,
            encode,
        })
    }

    /// Notifications of unknown size count toward the queue's message limit only.
    fn bytes(&self) -> usize {
        let size = match self {
            Message::Request { params, .. } => params.as_ref().map_or(0, |p| p.as_bytes().len()),
            Message::Params(write) if write.bytes == super::UNKNOWN_SIZE => 0,
            Message::Params(write) => write.bytes,
            Message::Save { queue_bytes, .. } | Message::Changes { queue_bytes, .. } => *queue_bytes,
        };
        size.min(Limits::LSP.max_message)
    }

    pub(crate) fn write_for(
        self,
        sync: SyncKind,
        encoding: PositionEncoding,
        save_text: bool,
    ) -> Option<Write> {
        let (uri, version, before, batch) = match self {
            Message::Params(write) => return Some(write),
            Message::Save { uri, text, .. } => return Some(Write::save(uri, text.filter(|_| save_text))),
            Message::Changes {
                uri,
                version,
                before,
                batch,
                ..
            } => (uri, version, before, batch),
            Message::Request { .. } => unreachable!("requests are already encoded"),
        };
        let batch = match (sync, batch) {
            (SyncKind::None, _) => return None,
            (SyncKind::Full, SyncBatch::Incremental { now, .. }) => SyncBatch::Full(now),
            (SyncKind::Incremental, SyncBatch::Full(now)) => SyncBatch::Incremental {
                ranges: vec![(encoding.range(&before, 0..before.len()), 0..now.len())],
                base: before,
                now,
            },
            (_, batch) => batch,
        };
        let summary = match &batch {
            SyncBatch::Incremental { ranges, .. } => {
                format!("{uri} version {version}, {} changes", ranges.len())
            }
            SyncBatch::Full(text) => format!("{uri} version {version}, whole text of {} bytes", text.len()),
        };
        Some(Write {
            bytes: batch.message_bytes(),
            summary: Some(summary),
            encode: Box::new(move || {
                RawJson::encode(&DidChange {
                    uri: &uri,
                    version,
                    batch: &batch,
                })
            }),
        })
    }
}

pub(crate) struct Outgoing {
    queue: Mutex<Queue>,
    wake: Notify,
    /// The supervisor must see overflow even while the drain waits for the peer.
    overflow: watch::Sender<bool>,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Outbound>,
    bytes: usize,
}

/// Dispose of the displaced payload outside both locks.
#[must_use]
pub(crate) struct Push {
    pub(crate) accepted: bool,
    retired: Option<Outbound>,
}

impl Push {
    pub(crate) fn retire(self) {
        if let Some(item) = self.retired {
            ned_base::defer_drop(item);
        }
    }

    pub(crate) fn rejected(item: Outbound) -> Self {
        Self {
            accepted: false,
            retired: Some(item),
        }
    }
}

impl Queue {
    /// A save can share the last queued change's rope. Charging twice could overflow the queue.
    fn share_saved_text(&self, item: &mut Outbound) {
        let generation = item.generation;
        let Message::Save {
            uri,
            text: Some(text),
            queue_bytes,
        } = &mut item.message
        else {
            return;
        };
        let last_change = self.items.iter().rev().find_map(|queued| match &queued.message {
            Message::Changes {
                uri: changed, batch, ..
            } if changed == uri && queued.generation == generation => Some(batch.text().stamp()),
            _ => None,
        });
        if last_change == Some(text.stamp()) {
            *queue_bytes = 0;
        }
    }

    /// Only adjacent whole snapshots can supersede one another. Requests,
    /// saves, range edits and changes to other files all break the run.
    fn coalesce(&mut self, item: &mut Outbound, bytes: usize) -> Option<Outbound> {
        let last = self.items.back_mut()?;
        let cost = last.message.bytes();
        let Message::Changes {
            uri,
            before,
            batch: SyncBatch::Full(_),
            ..
        } = &mut item.message
        else {
            return None;
        };
        let Message::Changes {
            uri: prior,
            before: base,
            batch: SyncBatch::Full(_),
            ..
        } = &mut last.message
        else {
            return None;
        };
        if last.generation != item.generation
            || prior != uri
            || self.bytes - cost + bytes > Limits::LSP.max_message
        {
            return None;
        }
        std::mem::swap(before, base);
        self.bytes -= cost;
        self.items.pop_back()
    }
}

impl Default for Outgoing {
    fn default() -> Self {
        Self {
            queue: Mutex::default(),
            wake: Notify::new(),
            overflow: watch::Sender::new(false),
        }
    }
}

impl Outgoing {
    pub(crate) fn push(&self, mut item: Outbound) -> Push {
        let mut queue = self.queue.lock();
        if *self.overflow.borrow() {
            return Push::rejected(item);
        }
        queue.share_saved_text(&mut item);
        let bytes = item.message.bytes();
        let retired = queue.coalesce(&mut item, bytes);
        if queue.items.len() >= Limits::LSP.queue_messages || queue.bytes + bytes > Limits::LSP.max_message {
            self.overflow.send_replace(true);
            return Push::rejected(item);
        }
        queue.bytes += bytes;
        queue.items.push_back(item);
        drop(queue);
        self.wake.notify_one();
        Push {
            accepted: true,
            retired,
        }
    }

    pub(crate) async fn overflowed(&self) {
        let mut overflow = self.overflow.subscribe();
        let _ = overflow.wait_for(|full| *full).await;
    }

    /// Discard older generations but leave the next connection's messages queued.
    pub(crate) async fn next(&self, generation: u64) -> Outbound {
        loop {
            // Register before checking the queue to avoid missing a concurrent push.
            let pushed = self.wake.notified();
            if let Some(item) = self.take(generation) {
                return item;
            }
            pushed.await;
        }
    }

    fn take(&self, generation: u64) -> Option<Outbound> {
        loop {
            let mut queue = self.queue.lock();
            if queue.items.front()?.generation > generation {
                return None;
            }
            let item = queue.items.pop_front()?;
            queue.bytes -= item.message.bytes();
            drop(queue);
            if item.generation == generation {
                return Some(item);
            }
        }
    }

    /// The caller drops the detached generation after releasing the state lock.
    pub(crate) fn clear(&self) -> VecDeque<Outbound> {
        let mut queue = self.queue.lock();
        queue.bytes = 0;
        self.overflow.send_replace(false);
        std::mem::take(&mut queue.items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(generation: u64, method: &'static str) -> Outbound {
        Outbound {
            generation,
            method: method.into(),
            message: Message::params(0, None, Box::new(|| Ok(RawJson::null()))),
        }
    }

    #[test]
    fn an_incremental_save_charges_the_change_and_still_counts_empty_messages() {
        let outgoing = Outgoing::default();
        let mut text = ned_text::Text::from("x".repeat(33 << 20).as_str());
        let before = text.clone();
        let mut edit = ned_text::ChangeSet::builder(text.len());
        edit.insert(0, "ü");
        let edit = edit.build();
        let mut sync = crate::DocSync::new(SyncKind::Incremental);
        sync.record(&text, &edit, crate::PositionEncoding::Utf16);
        edit.apply(&mut text);
        let batch = sync.take(&text).unwrap();
        let cost = batch.message_bytes();
        let uri = Uri::parse("file:///large.rs").unwrap();
        let (early, _) = Message::changes(uri.clone(), 2, before.clone(), batch.clone(), None);
        assert_eq!(early.bytes(), cost);
        let write = early
            .write_for(SyncKind::Incremental, PositionEncoding::Utf16, false)
            .unwrap();
        assert!(write.bytes >= text.len());
        let (full, _) = Message::changes(
            uri.clone(),
            2,
            before.clone(),
            batch.clone(),
            Some(SyncKind::Full),
        );
        assert_eq!(full.bytes(), SyncBatch::Full(text.clone()).message_bytes());
        assert_eq!(Message::save(uri.clone(), Some(text.clone()), None).bytes(), 0);
        assert_eq!(
            Message::save(uri.clone(), Some(text.clone()), Some(true)).bytes(),
            text.len()
        );

        let (message, _) = Message::changes(uri.clone(), 2, before, batch, Some(SyncKind::Incremental));
        let change = Outbound {
            message,
            ..item(1, "textDocument/didChange")
        };
        assert!(outgoing.push(change).accepted);
        let save = Outbound {
            message: Message::save(uri, Some(text), Some(false)),
            ..item(1, "textDocument/didSave")
        };
        assert!(outgoing.push(save).accepted);
        assert_eq!(outgoing.queue.lock().bytes, cost);
        for _ in 2..Limits::LSP.queue_messages {
            assert!(outgoing.push(item(1, "textDocument/didSave")).accepted);
        }
        assert!(!outgoing.push(item(1, "textDocument/didSave")).accepted);
        outgoing.take(1);
        assert_eq!(outgoing.queue.lock().bytes, 0);
    }

    #[test]
    fn whole_snapshots_keep_the_oldest_base_and_stop_at_saves() {
        let outgoing = Outgoing::default();
        let change = |version: i32| {
            let before = Text::from("x".repeat((version - 1) as usize).as_str());
            let batch = SyncBatch::Full(Text::from("x".repeat(version as usize).as_str()));
            let uri = Uri::parse("file:///a.rs").unwrap();
            let (message, _) = Message::changes(uri, version, before, batch, Some(SyncKind::Full));
            Outbound {
                message,
                ..item(1, "textDocument/didChange")
            }
        };
        assert!(outgoing.push(change(2)).accepted);
        assert!(outgoing.push(change(3)).accepted);
        assert!(outgoing.push(item(1, "textDocument/didSave")).accepted);
        assert!(outgoing.push(change(4)).accepted);
        assert_eq!(outgoing.queue.lock().items.len(), 3);
        let first = outgoing.take(1).unwrap();
        let write = first
            .message
            .write_for(SyncKind::Incremental, PositionEncoding::Utf16, false)
            .unwrap();
        let params: lsp_types::DidChangeTextDocumentParams = (write.encode)().unwrap().decode().unwrap();
        assert_eq!(params.text_document.version, 3);
        assert_eq!(params.content_changes[0].range.unwrap().end.character, 1);
        assert_eq!(params.content_changes[0].text, "xxx");
        assert_eq!(outgoing.take(1).unwrap().method, "textDocument/didSave");
        assert!(outgoing.take(1).is_some());
        assert_eq!(outgoing.queue.lock().bytes, 0);
    }

    #[tokio::test]
    async fn an_overflow_rejects_the_generation_until_retired() {
        let outgoing = Outgoing::default();
        let big = || Outbound {
            message: Message::params(Limits::LSP.max_message, None, Box::new(|| Ok(RawJson::null()))),
            ..item(1, "textDocument/didOpen")
        };
        assert!(outgoing.push(big()).accepted);
        assert!(!outgoing.push(big()).accepted);
        outgoing.overflowed().await;
        assert!(!outgoing.push(item(1, "later")).accepted);
        let retired = outgoing.clear();
        assert_eq!(retired.len(), 1);
        assert!(outgoing.push(item(2, "fresh")).accepted);
        assert_eq!(outgoing.next(2).await.method, "fresh");
    }
}
