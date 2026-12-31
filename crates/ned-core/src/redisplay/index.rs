// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Changes to the buffer index and API view are published each batch, even when redisplay is skipped.
//! The rescue UI needs the index even when the core is stuck.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use ned_base::{BufferId, Version, ViewId};
use ned_display::{BufferIndex, BufferSnap};
use ned_text::SelSnapshot;
use rustc_hash::{FxHashMap, FxHasher};

use super::sig::selections_hash;
use crate::api_registry::{ApiView, SelectionSnapshot};
use crate::buffer::{Buffer, BufferFlags, BufferKind};
use crate::editor::Editor;
use crate::files::Quotes;
use crate::files::sync::FileSync;
use crate::registry::{RegisterError, Registrar};

#[derive(Debug, Default)]
pub(crate) struct IndexBuilder {
    version: u64,
    /// Keyed by buffer creation number.
    entries: BTreeMap<u64, Arc<BufferSnap>>,
    current: Arc<BufferIndex>,
    /// The first build must include even untouched buffers.
    primed: bool,
}

impl IndexBuilder {
    pub(crate) fn build(&mut self, ed: &mut Editor) -> Arc<BufferIndex> {
        let mut touched = ed.buffers.take_touched();
        if !std::mem::replace(&mut self.primed, true) {
            touched = crate::editor::Affected::All;
        }
        if touched.is_empty() {
            return Arc::clone(&self.current);
        }
        let ed = &*ed;
        let mut changed = false;
        if let crate::editor::Affected::Keys(ids) = touched {
            let mut gone = false;
            for id in ids {
                match ed.buffers.get(id) {
                    Some(buffer) => changed |= self.refresh(ed, id, buffer),
                    None => gone = true,
                }
            }
            if gone {
                changed |= self.prune(ed);
            }
        } else {
            changed = self.prune(ed);
            for (id, buffer) in ed.buffers.iter() {
                changed |= self.refresh(ed, id, buffer);
            }
        }
        if changed {
            self.version += 1;
            self.current = Arc::new(BufferIndex {
                version: self.version,
                entries: self.entries.values().cloned().collect(),
            });
        }
        Arc::clone(&self.current)
    }

    /// A buffer can survive with a different position in creation order.
    fn prune(&mut self, ed: &Editor) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|&created, e| ed.buffers.get(e.id).is_some_and(|b| b.created() == created));
        self.entries.len() != before
    }

    fn refresh(&mut self, ed: &Editor, id: BufferId, buffer: &Buffer) -> bool {
        let path = buffer.file.as_ref().map(|f| f.path.as_path());
        let canonical = buffer.file.as_ref().and_then(|f| f.canonical.as_deref());
        let former = buffer.file.as_ref().map_or(&[][..], |f| &f.former);
        let quotes = buffer.ext.get::<Quotes>().map_or(&[][..], |quotes| &quotes.0);
        let modified = offers_save(buffer);
        let draft = buffer.recovery_draft();
        let loading = buffer.flags.contains(BufferFlags::LOADING);
        let meta = buffer.form().recovery_meta();
        let file_meta = buffer.ext.get::<FileSync>().and_then(FileSync::file_meta);
        let mode = ed.reg.modes.get(buffer.major).map(|m| &m.name);
        let external = buffer
            .ext
            .get::<Arc<dyn crate::buffer::external::ExternalText>>()
            .is_some();
        let current = self.entries.get(&buffer.created());
        if current.is_some_and(|e| {
            e.id == id
                && same(e, buffer.version(), modified, buffer.name(), path)
                && e.draft == draft
                && e.canonical.as_deref() == canonical
                && e.former == former
                && e.quotes == quotes
                && e.mode.as_ref() == mode.map_or("plain", AsRef::as_ref)
                && e.external == external
                && e.loading == loading
                && e.meta == meta
                && e.file_meta == file_meta
        }) {
            return false;
        }
        let entry = Arc::new(BufferSnap {
            id,
            name: Arc::clone(buffer.name()),
            path: path.map(Arc::from),
            canonical: canonical.map(Arc::from),
            former: former.to_vec(),
            quotes: quotes.to_vec(),
            external,
            loading,
            text: buffer.text().clone(),
            draft,
            version: buffer.version(),
            modified,
            mode: mode.cloned().unwrap_or_else(|| Arc::from("plain")),
            meta,
            file_meta,
        });
        self.entries.insert(buffer.created(), entry);
        true
    }
}

/// Whether the buffer has text edits to keep. The rescue overlay also checks its file settings.
fn offers_save(buffer: &Buffer) -> bool {
    matches!(buffer.kind, BufferKind::File | BufferKind::Scratch) && buffer.modified()
}

fn same(entry: &BufferSnap, version: Version, modified: bool, name: &Arc<str>, path: Option<&Path>) -> bool {
    entry.version == version
        && entry.modified == modified
        && entry.name == *name
        && entry.path.as_deref() == path
}

/// Use selection stamps to keep the cost proportional to views regardless of cursor count.
pub(crate) fn selections_sig(ed: &Editor) -> u64 {
    let mut h = FxHasher::default();
    for (id, view) in ed.views.iter() {
        id.hash(&mut h);
        view.buffer.hash(&mut h);
        selections_hash(&view.sels).hash(&mut h);
    }
    ed.focused_frame().and_then(|f| ed.focused_view(f)).hash(&mut h);
    h.finish()
}

#[derive(Default)]
pub(crate) struct SelSnapshots(FxHashMap<ViewId, (u64, SelSnapshot)>);

pub(crate) fn api_view(
    ed: &Editor,
    buffers: Arc<BufferIndex>,
    version: u64,
    snapshots: &mut SelSnapshots,
) -> ApiView {
    let mut kept = FxHashMap::default();
    let views = ed
        .views
        .iter()
        .map(|(id, v)| {
            let stamp = selections_hash(&v.sels);
            let snapshot = match snapshots.0.remove(&id) {
                Some((was, snapshot)) if was == stamp => snapshot,
                _ => v.sels.snapshot(),
            };
            kept.insert(id, (stamp, snapshot.clone()));
            (id, v.buffer, snapshot)
        })
        .collect();
    snapshots.0 = kept;
    let focused = ed.focused_frame().and_then(|f| ed.focused_view(f));
    ApiView {
        version,
        buffers,
        diagnostics: ed.diagnostics.snapshot(),
        selections: Arc::new(SelectionSnapshot { views, focused }),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::BufferSpec;
    use crate::server::tests::TestCore;

    #[test]
    fn rescue_tracks_an_encoding_change_on_an_already_modified_buffer() {
        let t = TestCore::new();
        let mut builder = IndexBuilder::default();
        let id = t.update(|cx| {
            let id = cx.editor().create_buffer(BufferSpec::scratch("notes"));
            cx.edit(id).unwrap().insert(0, "notes").unwrap();
            cx.editor().flush(id);
            id
        });
        let before = t.update(|cx| builder.build(cx.editor()));
        assert!(before.get(id).unwrap().modified);
        let cancel = ned_base::CancelToken::detached();
        let change = crate::files::encoding::set_encoding(&t.core, id, "UTF-16 LE with BOM", &cancel);
        tokio::task::LocalSet::new().block_on(&t.rt, change).unwrap();
        let after = t.update(|cx| builder.build(cx.editor()));
        let entry = after.modified().find(|e| e.id == id).unwrap();
        assert_eq!(entry.version, before.get(id).unwrap().version);
        assert_eq!(entry.meta.encoding, encoding_rs::UTF_16LE);
        assert!(entry.meta.bom);
    }
}
