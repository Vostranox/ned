// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

mod common;

use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TestCore;
use futures_util::future::{BoxFuture, join};
use ned_base::{BufferId, CallerId, CancelToken, ModeId, Version};
use ned_core::AsyncCx;
use ned_core::buffer::BufferFlags;
use ned_core::buffer::lifecycle::PLAIN;
use ned_core::cx::Cx;
use ned_core::edit::EditError;
use ned_core::edit::open_tx::{Caps, Origin};
use ned_core::edit_session::{self, EditEnd, Placement};
use ned_core::files::save::{save_as, write_path};
use ned_core::files::sync;
use ned_core::files::visit::{self, FIRST_PART, PART};
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::option::{OptScope, SetRequest, Source, store};
use ned_core::prompt::Asker;
use ned_core::registry::{OwnerClass, Registrar};
use ned_core::value::{Callback, Value};
use ned_layout::cache::{LONG_LINE, LineCache};
use ned_layout::params::LayoutParams;
use ned_layout::view::Doc;
use ned_platform::fs::{Bytes, DirEntry, FileId, FileKind, How, SaveRequest, SavedFile, Stat, Vfs};
use ned_text::Text;
use tokio::sync::Semaphore;
use xxhash_rust::xxh3::xxh3_128;

/// A file system of one file whose parts after the first are read one per permit of `gate`.
struct Parts {
    path: PathBuf,
    /// File bytes and inode. The inode also determines the mock SSH target.
    file: Mutex<(Bytes, u64)>,
    gate: Arc<Semaphore>,
    saved: Arc<Mutex<Vec<usize>>>,
    whole_reads: AtomicUsize,
}

impl Parts {
    fn found<T>(&self, p: &Path, found: impl FnOnce(&Bytes, u64) -> T) -> io::Result<T> {
        if p == self.path {
            let file = self.file.lock().expect("not poisoned");
            Ok(found(&file.0, file.1))
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }
}

impl Vfs for Parts {
    fn read(&self, p: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
        let read = self.found(p, |bytes, _| {
            self.whole_reads.fetch_add(1, Ordering::SeqCst);
            bytes.clone()
        });
        Box::pin(async move { read })
    }

    fn read_at(&self, p: &Path, offset: u64, len: u64) -> BoxFuture<'_, io::Result<Bytes>> {
        let path = p.to_path_buf();
        Box::pin(async move {
            if offset > 0 {
                self.gate.acquire().await.expect("never closed").forget();
            }
            self.found(&path, |bytes, _| {
                let start = usize::try_from(offset).expect("small").min(bytes.len());
                let end = start
                    .saturating_add(usize::try_from(len).expect("small"))
                    .min(bytes.len());
                bytes.slice(start..end)
            })
        })
    }

    fn stat(&self, p: &Path) -> BoxFuture<'_, io::Result<Stat>> {
        let stat = self.found(p, |bytes, ino| Stat {
            kind: FileKind::File,
            len: bytes.len() as u64,
            nlink: 1,
            id: Some(FileId { dev: 1, ino }),
            ..Stat::default()
        });
        Box::pin(async move { stat })
    }

    fn canonicalize(&self, p: &Path) -> BoxFuture<'_, io::Result<PathBuf>> {
        let real = self.found(p, |_, ino| {
            if ned_platform::fs::ssh::is_remote(p) {
                p.with_file_name(ino.to_string())
            } else {
                p.to_owned()
            }
        });
        Box::pin(async move { real })
    }

    fn list_dir(&self, _p: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn save(&self, _p: &Path, data: Bytes, _request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
        self.saved.lock().expect("not poisoned").push(data.len());
        let stat = Stat {
            kind: FileKind::File,
            len: data.len() as u64,
            ..Stat::default()
        };
        Box::pin(async move {
            Ok(SavedFile {
                stat,
                hash: 1,
                how: How::Replace,
                referent: None,
            })
        })
    }
}

struct Big {
    t: TestCore,
    parts: Arc<Parts>,
    demo: ModeId,
}

impl Big {
    fn new(bytes: Vec<u8>) -> Big {
        Self::at("/project/big.demo", bytes)
    }

    fn at(name: &str, bytes: Vec<u8>) -> Big {
        let parts = Arc::new(Parts {
            path: PathBuf::from(name),
            file: Mutex::new((Bytes::from(bytes), 1)),
            gate: Arc::new(Semaphore::new(0)),
            saved: Arc::new(Mutex::new(Vec::new())),
            whole_reads: AtomicUsize::new(0),
        });
        let t = TestCore::with_vfs(|_| parts.clone());
        let demo = t
            .core
            .update(|cx| {
                let unit = cx.editor().units.open("test.lua");
                Registrar::new(cx.editor(), unit, OwnerClass::User)
                    .mode(demo_mode())
                    .expect("a mode")
            })
            .expect("the editor is free");
        Big { t, parts, demo }
    }

    fn run(self, f: impl AsyncFnOnce(&AsyncCx, Ctx)) {
        let Big { t, parts, demo } = self;
        let view = t.window();
        let ctx = Ctx {
            path: parts.path.clone(),
            gate: Arc::clone(&parts.gate),
            saved: Arc::clone(&parts.saved),
            demo,
            view,
        };
        common::with_loop(t, async |core| f(core, ctx).await);
    }
}

struct Ctx {
    path: PathBuf,
    gate: Arc<Semaphore>,
    saved: Arc<Mutex<Vec<usize>>>,
    demo: ModeId,
    view: ned_base::ViewId,
}

fn demo_mode() -> ModeDef {
    ModeDef {
        detect: Detect {
            files: vec![Arc::from("*.demo")],
            ..Detect::default()
        },
        setup: Some(Callback::Rust(Rc::new(|_: &mut Cx<'_>, _: &[Value]| {
            Ok(Value::Nil)
        }))),
        ..common::mode_def("demo", ModeKind::Major, Some(PLAIN))
    }
}

fn lines(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 32);
    let mut n = 0;
    while out.len() < len {
        out.extend_from_slice(format!("line {n}\n").as_bytes());
        n += 1;
    }
    out
}

fn shown(core: &AsyncCx, path: &Path) -> Option<(BufferId, usize, BufferFlags, ModeId, bool)> {
    core.read(|r| {
        let ed = r.editor();
        let b = ed.buffers.visiting(path)?;
        let buffer = ed.buffers.get(b)?;
        Some((
            b,
            buffer.text().len(),
            buffer.flags,
            buffer.major,
            buffer.modified(),
        ))
    })
    .expect("the editor is free")
}

async fn until(core: &AsyncCx, path: &Path, done: impl Fn(usize, BufferFlags) -> bool) {
    for _ in 0..20_000 {
        if shown(core, path).is_some_and(|(_, len, flags, ..)| done(len, flags)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the load never got there");
}

const FIRST: usize = FIRST_PART as usize;

#[test]
fn a_large_file_shows_its_first_part_in_its_mode_while_the_rest_streams_in() {
    let bytes = lines(FIRST + PART as usize + 1000);
    let whole = bytes.len();
    Big::new(bytes.clone()).run(async |core, c| {
        let cancel = CancelToken::detached();
        let watched = async {
            until(core, &c.path, |len, _| len > 0).await;
            first_part_checks(core, &c, &bytes);
            c.gate.add_permits(1);
            until(core, &c.path, |len, _| len == FIRST + PART as usize).await;
            let (.., flags, _, _) = shown(core, &c.path).expect("the buffer");
            assert!(flags.contains(BufferFlags::LOADING), "the last part not in yet");
            c.gate.add_permits(8);
        };
        let (loaded, ()) = join(visit::find(core, c.view, &c.path, &cancel), watched).await;
        let b = loaded.expect("the file loads");
        let (_, len, flags, major, modified) = shown(core, &c.path).expect("the buffer");
        assert_eq!(len, whole);
        assert!(!flags.contains(BufferFlags::LOADING) && !flags.contains(BufferFlags::READ_ONLY));
        assert_eq!(major, c.demo);
        assert!(!modified);
        assert_eq!(text_of(core, b).as_bytes(), &bytes[..], "every part in its place");
    });
}

fn first_part_checks(core: &AsyncCx, c: &Ctx, bytes: &[u8]) {
    let (b, len, flags, major, modified) = shown(core, &c.path).expect("the buffer");
    assert_eq!(len, FIRST, "the first part, before the rest is read");
    assert!(flags.contains(BufferFlags::LOADING));
    assert_eq!(major, c.demo, "its mode, chosen by its first part");
    assert!(!modified, "a part of the file is no edit");
    assert_eq!(text_of(core, b).as_bytes(), &bytes[..FIRST]);
    let refused = core
        .update(|cx| cx.edit(b).and_then(|mut tx| tx.insert(0, "x")))
        .expect("free");
    assert!(
        matches!(&refused, Err(EditError::ReadOnly(m)) if m.contains("is loading")),
        "{refused:?}"
    );
    // Even WRITABLE edits must be refused or the next part may find the wrong buffer length.
    let refused = core
        .update(|cx| {
            cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
                .and_then(|mut tx| tx.insert(0, "x"))
        })
        .expect("free");
    assert!(
        matches!(&refused, Err(EditError::ReadOnly(m)) if m.contains("is loading")),
        "{refused:?}"
    );
}

fn text_of(core: &AsyncCx, b: BufferId) -> String {
    core.read(|r| {
        r.editor().buffers.get(b).map(|b| {
            let t = b.text();
            t.slice(0..t.len()).to_string()
        })
    })
    .expect("free")
    .expect("the buffer")
}

#[test]
fn a_save_waits_until_the_last_part_is_in() {
    let bytes = lines(FIRST + 1000);
    let whole = bytes.len();
    Big::new(bytes).run(async |core, c| {
        let cancel = CancelToken::detached();
        let saving = async {
            until(core, &c.path, |len, _| len > 0).await;
            let (b, ..) = shown(core, &c.path).expect("the buffer");
            let released = async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
                assert!(
                    c.saved.lock().expect("not poisoned").is_empty(),
                    "no save before the load ends"
                );
                c.gate.add_permits(1);
            };
            let asker = Asker::for_task(core, cancel.clone())
                .expect("free")
                .expect("a window");
            let destination = write_path(core, b, asker, c.path.clone()).expect("destination");
            join(save_as(core, b, destination, &cancel), released).await.0
        };
        let (loaded, saved) = join(visit::find(core, c.view, &c.path, &cancel), saving).await;
        loaded.expect("the file loads");
        saved.expect("the save writes");
        assert_eq!(*c.saved.lock().expect("not poisoned"), [whole], "the whole file");
    });
}

/// Inspect the visit before a later check could repair it.
fn changed_while_it_streams(first: Vec<u8>, then: Vec<u8>, ino: u64, whole_reads: usize) {
    let big = Big::at("/ssh:host:/project/big.demo", first);
    let parts = Arc::clone(&big.parts);
    big.run(async |core, c| {
        core.update(|cx| {
            let option = cx.editor().reg.options.id("file.auto_revert").expect("option");
            store::set_now(
                cx,
                SetRequest {
                    option,
                    scope: OptScope::Global,
                    source: Source::Session,
                    value: Some(Value::Bool(false)),
                },
            )
            .expect("disable automatic reload");
        })
        .expect("free");
        let cancel = CancelToken::detached();
        let then = Bytes::from(then);
        let changing = async {
            until(core, &c.path, |len, _| len > 0).await;
            *parts.file.lock().expect("not poisoned") = (then.clone(), ino);
            c.gate.add_permits(8);
        };
        let (loaded, ()) = join(visit::find(core, c.view, &c.path, &cancel), changing).await;
        let b = loaded.expect("the file loads");
        assert!(text_of(core, b).as_bytes() == then.as_ref(), "one file's text");
        assert_eq!(parts.whole_reads.load(Ordering::SeqCst), whole_reads);
        let (_, _, flags, major, modified) = shown(core, &c.path).expect("the buffer");
        assert!(!flags.contains(BufferFlags::LOADING) && !modified);
        assert_eq!(major, c.demo);
        core.read(|r| {
            let ed = r.editor();
            let target = c.path.with_file_name(ino.to_string());
            assert_eq!(ed.buffers.visiting(&target), Some(b));
            if ino != 1 {
                assert_eq!(ed.buffers.visiting(&c.path.with_file_name("1")), None);
            }
            let sync = sync::state(ed, b).expect("loaded");
            assert!(sync.conflict().is_none());
            assert_eq!(sync.fingerprint(), Some(xxh3_128(&then)));
        })
        .expect("free");
    });
}

#[test]
fn only_an_append_with_an_unchanged_prefix_can_keep_the_stream() {
    let old = lines(FIRST + 1000);
    for len in [FIRST + 2000, 10] {
        changed_while_it_streams(old.clone(), b"other\n".repeat(len / 6), 2, 1);
    }
    for len in [2 * FIRST, 5 * FIRST] {
        changed_while_it_streams(lines(4 * FIRST), vec![b'x'; len], 1, 1);
    }
    let mut grown = old.clone();
    grown.extend_from_slice(b"appended\n");
    changed_while_it_streams(old, grown, 1, 0);
}

#[test]
fn dropping_an_incomplete_shown_visit_restores_only_its_own_window() {
    let bytes = lines(FIRST + 1000);
    let length = bytes.len();
    for switch in [false, true] {
        Big::new(bytes.clone()).run(async |core, c| {
            let cancel = CancelToken::detached();
            let previous = core.read(|r| r.editor().views[c.view].buffer).expect("free");
            let mut expected = previous;
            tokio::select! {
                result = visit::find(core, c.view, &c.path, &cancel) => panic!("read escaped the gate: {result:?}"),
                () = until(core, &c.path, |len, _| len > 0) => {
                    if switch {
                        expected = core.update(|cx| {
                            let ed = cx.editor();
                            let other = ed.create_buffer(ned_core::buffer::BufferSpec::scratch("other"));
                            ed.show_buffer(c.view, other);
                            other
                        }).expect("free");
                    }
                }
            }
            assert!(shown(core, &c.path).is_none(), "the partial file went away");
            assert_eq!(core.read(|r| r.editor().views[c.view].buffer).expect("free"), expected);
            c.gate.add_permits(1);
            let b = visit::find(core, c.view, &c.path, &cancel).await.expect("retry");
            assert_eq!(text_of(core, b).len(), length);
        });
    }
}

#[test]
fn killing_the_buffer_while_its_file_streams_in_cancels_the_edit_session() {
    Big::new(lines(FIRST + 1000)).run(async |core, c| {
        let previous = core
            .read(|r| r.editor().views.get(c.view).map(|v| v.buffer))
            .expect("free");
        let killing = async {
            until(core, &c.path, |len, _| len > 0).await;
            let (b, ..) = shown(core, &c.path).expect("the buffer");
            core.update(|cx| {
                cx.editor().kill_buffer(b);
            })
            .expect("free");
            c.gate.add_permits(8);
        };
        let never = CancelToken::never();
        let session = edit_session::wait_at(
            core,
            c.path.clone(),
            CallerId::default(),
            None,
            Placement::Selected,
            &never,
        );
        let (ended, ()) = join(session, killing).await;
        assert_eq!(ended.expect("a cancel, not a failure"), EditEnd::Cancelled);
        assert!(shown(core, &c.path).is_none(), "the buffer went");
        let now = core
            .read(|r| {
                let ed = r.editor();
                let view = ed.focused_frame().and_then(|f| ed.focused_view(f))?;
                ed.views.get(view).map(|v| v.buffer)
            })
            .expect("free");
        assert_eq!(now, previous, "the layout came back");
    });
}

#[test]
fn bytes_that_stop_decoding_after_the_first_part_show_raw() {
    let mut bytes = lines(FIRST + 100);
    bytes.extend_from_slice(b"bad \xff byte\n");
    Big::new(bytes).run(async |core, c| {
        let cancel = CancelToken::detached();
        c.gate.add_permits(4);
        let b = core.update(|cx| visit::visit(cx, &c.path).0).expect("free");
        let loaded = visit::load(core, b, &cancel).await.expect("the file loads");
        assert_eq!(loaded, visit::Loaded::Raw);
        let (b, _, flags, major, _) = shown(core, &c.path).expect("the buffer");
        assert!(flags.contains(BufferFlags::READ_ONLY) && !flags.contains(BufferFlags::LOADING));
        assert_eq!(major, PLAIN, "a raw view has no mode");
        let text = text_of(core, b);
        assert!(text.ends_with("bad \\377 byte\n"), "{}", &text[text.len() - 20..]);
    });
}

#[test]
fn a_file_of_whole_parts_ends_with_its_last() {
    let mut bytes = lines(FIRST + PART as usize);
    bytes.truncate(FIRST + PART as usize);
    Big::new(bytes.clone()).run(async |core, c| {
        let cancel = CancelToken::detached();
        c.gate.add_permits(4);
        let b = core.update(|cx| visit::visit(cx, &c.path).0).expect("free");
        let loaded = visit::load(core, b, &cancel).await.expect("the file loads");
        assert_eq!(loaded, visit::Loaded::File);
        let (_, len, flags, ..) = shown(core, &c.path).expect("the buffer");
        assert_eq!(len, bytes.len());
        assert!(!flags.contains(BufferFlags::LOADING));
    });
}

#[test]
fn a_long_line_streams_in_whole_with_the_characters_its_parts_cut() {
    // One line, with a three-byte character across the end of the first part and of the second.
    let mut bytes = vec![b'a'; FIRST + PART as usize + 4096];
    for at in [FIRST - 1, FIRST + PART as usize - 2] {
        bytes[at..at + 3].copy_from_slice("日".as_bytes());
    }
    *bytes.last_mut().expect("bytes") = b'\n';
    Big::new(bytes.clone()).run(async |core, c| {
        let cancel = CancelToken::detached();
        let watched = async {
            until(core, &c.path, |len, _| len > 0).await;
            let (b, len, ..) = shown(core, &c.path).expect("the buffer");
            assert_eq!(len, FIRST - 1, "the first part, up to the character it cuts");
            assert_eq!(text_of(core, b).as_bytes(), &bytes[..len]);
            c.gate.add_permits(8);
        };
        let (loaded, ()) = join(visit::find(core, c.view, &c.path, &cancel), watched).await;
        let b = loaded.expect("the file loads");
        assert_eq!(text_of(core, b).as_bytes(), &bytes[..], "every character whole");
        // Above LONG_LINE, layout uses checkpoints even when the text arrived in parts.
        let streamed = core
            .read(|r| r.editor().buffers.get(b).map(|b| b.text().clone()))
            .expect("free")
            .expect("the buffer");
        assert!(streamed.line_range(0).len() > LONG_LINE);
        let whole = Text::from(std::str::from_utf8(&bytes).expect("UTF-8"));
        let rows = |text: &Text| {
            let doc = Doc::new(b, text, Version(1));
            LineCache::default().rows(&doc, &LayoutParams::default(), 0)
        };
        assert_eq!(rows(&streamed), rows(&whole));
    });
}
