// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Install on a private copy so the listing stays usable throughout a refresh.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, KeymapId, Pos, Prio, defer_drop};
use ned_text::{DecorStore, PreparedChange, SpanTree, Text};
use smallvec::SmallVec;

use super::apply::{
    BeforeApply, RenderReport, SectionState, plan_selections, restore_selections, span_patch, write,
};
use super::installer::{Budget, Install, Marks};
use super::keyed::SectionPatch;
use super::stream::{self, CHUNK_RUNS};
use crate::buffer::{Buffer, BufferSpec};
use crate::command::def::CmdError;
use crate::cx::AsyncCx;
use crate::edit::commit;
use crate::list::index::ItemData;
use crate::list::{editable, provider};

/// Anchors and selections stay live until publication so movement during the build survives.
#[derive(Default)]
struct Listing {
    spans: Arc<SpanTree>,
    decor: Arc<DecorStore>,
    items: Arc<ItemData>,
    state: Option<SectionState>,
}

impl Listing {
    fn of(buffer: &Buffer) -> Self {
        Self {
            spans: Arc::clone(&buffer.spans),
            decor: Arc::clone(&buffer.decor),
            items: Arc::clone(&buffer.items.data),
            state: buffer.ext.get::<SectionState>().cloned(),
        }
    }

    fn swap(&mut self, buffer: &mut Buffer) {
        std::mem::swap(&mut self.spans, &mut buffer.spans);
        std::mem::swap(&mut self.decor, &mut buffer.decor);
        std::mem::swap(&mut self.items, &mut buffer.items.data);
        self.state = match self.state.take() {
            Some(state) => buffer.ext.insert(state),
            None => buffer.ext.remove(),
        };
    }

    fn prepare(
        mut self,
        buf: BufferId,
        marks: Marks,
        mut patch: SectionPatch,
        old: Text,
        token: &CancelToken,
    ) -> Option<Ready> {
        let mut report = RenderReport {
            inserted: patch.inserted_bytes(),
            kept: patch.kept_bytes(),
            items: patch.items.len(),
            ..RenderReport::default()
        };
        let kept = std::mem::take(&mut patch.kept);
        let (base, change, runs, doc) = patch.into_parts();
        let spec = BufferSpec::scratch("").with_text(old);
        let mut private = Buffer::new(buf, 0, Arc::clone(&spec.name), spec);
        self.swap(&mut private);
        let mut install = Install::new(buf, base, doc);
        install.marks = marks;
        while !install.cleared() {
            token.check().ok()?;
            install.step_buffer(&mut private, Budget::Step);
        }
        token.check().ok()?;
        private.swap_text(change.result.clone());
        private.map_derived(&change.changes);
        let mut maps = SmallVec::new();
        let spans = private.derived().spans;
        for (i, (range, props)) in runs.into_iter().enumerate() {
            if i % CHUNK_RUNS == 0 {
                token.check().ok()?;
            }
            spans.set(range, &span_patch(props, &mut maps));
        }
        report.version = if change.changes.is_empty() {
            base
        } else {
            base.next()
        };
        install.written(report.version);
        while !install.step_buffer(&mut private, Budget::Step) {
            token.check().ok()?;
        }
        self.swap(&mut private);
        Some(Ready {
            listing: self,
            change,
            maps,
            report,
            kept,
        })
    }
}

struct Ready {
    listing: Listing,
    change: PreparedChange,
    kept: Vec<(Range<Pos>, Range<Pos>)>,
    maps: SmallVec<[KeymapId; 4]>,
    report: RenderReport,
}

/// The section table and decorations can change without a text edit (notably when folding).
/// A changed input means the replacement must be prepared again.
pub(super) async fn apply(
    core: &AsyncCx,
    buf: BufferId,
    patch: SectionPatch,
    priority: Prio,
    cancel: CancelToken,
    before: Option<&BeforeApply>,
    current: &(dyn Fn() -> bool + Sync),
) -> Result<Option<RenderReport>, CmdError> {
    let generation = patch.generation;
    let Some((listing, marks, prev, epoch, text)) = core.read(|r| {
        let ed = r.editor();
        let buffer = ed.buffers.get(buf).filter(|b| b.version() == patch.base)?;
        Some((
            Listing::of(buffer),
            Marks::of(ed, buf),
            SectionState::last_table(buffer),
            epochs(buffer),
            buffer.text().clone(),
        ))
    })?
    else {
        return Ok(None);
    };
    let original = Arc::downgrade(&listing.items);
    let mut ready = core
        .services()
        .cpu
        .run(priority, cancel, move |token| {
            listing.prepare(buf, marks, patch, text, token)
        })
        .await
        .ok()
        .flatten()
        .ok_or(CmdError::Cancelled)?;
    if !current() {
        defer_drop((prev, ready));
        return Err(CmdError::Cancelled);
    }
    let kept = std::mem::take(&mut ready.kept);
    let result = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buf);
        if ed.buffers.get(buf).is_none_or(|buffer| {
            buffer.open_tx().is_some()
                || buffer.version() != ready.change.base
                || epochs(buffer) != epoch
                || !original.ptr_eq(&Arc::downgrade(&buffer.items.data))
        }) || generation.is_some_and(|g| !provider::is_current(ed, buf, g))
            || editable::is_editing(ed, buf)
        {
            defer_drop(ready.change);
            return None;
        }
        if let Some(before) = before {
            before(ed);
        }
        let mut plans = plan_selections(ed, buf, &prev, &kept);
        for plan in &mut plans {
            plan.map(ed, buf, &ready.change.changes);
        }
        write(cx, buf, ready.change, Vec::new()).ok()?;
        // The worker has already mapped the new listing. Swapping out the old one lets the commit
        // map the live anchors and selections without mapping the listing again.
        let mut old = Listing::default();
        old.swap(cx.editor().buffers.get_mut(buf)?);
        commit::commit_buffer(cx, buf);
        let ed = cx.editor();
        ready.listing.swap(ed.buffers.get_mut(buf)?);
        editable::clear_marks(ed, buf);
        crate::keymap::conflicts::note_span_maps(ed, buf, &ready.maps);
        let next = SectionState::last_table(ed.buffers.get(buf)?);
        restore_selections(ed, buf, plans, &prev, &next);
        stream::paint(cx, buf, stream::Paint::Installed);
        defer_drop(old);
        Some(ready.report)
    })?;
    defer_drop((prev, kept, ready.listing));
    Ok(result)
}

#[test]
fn a_visit_while_preparing_invalidates_the_private_listing() {
    use crate::list::index::{Item, ItemKind, Target};
    use crate::section::SectionDoc;
    let t = crate::server::tests::TestCore::new();
    let (buf, key, patch) = t.update(|cx| {
        let ed = cx.editor();
        let buf = ed.create_buffer(BufferSpec::scratch("listing"));
        let b = ed.buffers.get_mut(buf).expect("listing");
        let key = b.items.insert(0..0, Item::new(ItemKind::Entry));
        let doc = SectionDoc::build(|w| {
            w.line("new", None);
        });
        (
            buf,
            key,
            SectionDoc::diff(&SectionState::table_for(b), doc, b.text(), b.version()),
        )
    });
    tokio::task::LocalSet::new().block_on(&t.rt, async {
        let (release, wait) = std::sync::mpsc::channel();
        let busy = t
            .core
            .services()
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                #[expect(
                    clippy::disallowed_methods,
                    reason = "only the pool's I/O worker waits for the visit"
                )]
                let _ = wait.recv();
            });
        let mut busy = std::pin::pin!(busy);
        assert!(futures_util::poll!(&mut busy).is_pending());
        let mut publish = std::pin::pin!(apply(
            &t.core,
            buf,
            patch,
            Prio::Io,
            CancelToken::never(),
            None,
            &|| true
        ));
        assert!(futures_util::poll!(&mut publish).is_pending());
        t.update(|cx| {
            let b = cx.editor().buffers.get_mut(buf).expect("listing");
            b.items.get_mut(key).expect("row").target = Some(Target::Buffer(buf));
        });
        release.send(()).expect("worker");
        busy.await.expect("resumed");
        assert!(publish.await.expect("prepare").is_none());
        assert!(t.read(|ed| {
            ed.buffers
                .get(buf)
                .expect("listing")
                .items
                .get(key)
                .expect("row")
                .target
                .is_some()
        }));
    });
}

fn epochs(buffer: &Buffer) -> (u64, u64, u64, u64) {
    (
        buffer.items.generation(),
        buffer.decor().doc_epoch(),
        buffer.decor().paint_epoch(),
        SectionState::last_table(buffer).serial,
    )
}
