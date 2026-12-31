// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]
#![allow(
    clippy::disallowed_methods,
    reason = "the test makes its fixture on its own thread, not on the core"
)]

use std::fs;
use std::time::Duration;

use ned_app::headless::{Harness, HarnessOpts};
use ned_core::session::{record, restore};
use ned_core::view::side::{self, Side};
use ned_dir::buffer::TREE_KIND;

#[test]
fn saved_sections_reopen_with_their_folds_after_a_restart() {
    let mut h = Harness::new(HarnessOpts::default()).expect("a harness");
    let root = h.path("proj");
    fs::create_dir_all(root.join("src")).expect("a directory");
    fs::write(root.join("README.md"), "# proj\n").expect("a file");
    let (view, _) = h.update(|cx| ned_dir::side::show_tree(cx, root)).expect("a tree");
    h.settle();
    h.keys("M-x live.side RET");
    h.settle();
    let bytes = h.update(|cx| {
        let ed = cx.editor();
        let live = side::Section::Live.window(ed).expect("Live open");
        side::collapse(ed, view).expect("fold Files");
        assert_eq!(side::toggle(ed), Some(side::Toggled::Hidden(2)));
        assert!(!ed.views.contains_key(live));
        serde_json::to_vec(&record::capture(ed).doc).expect("serialized session")
    });
    let mut next = Harness::new(HarnessOpts::default()).expect("fresh editor");
    next.update(|cx| {
        let ed = cx.editor();
        let frame = ed.focused_frame().expect("frame");
        ed.frames[frame].size_px = (480, 260);
    });
    let doc = serde_json::from_slice(&bytes).expect("saved session");
    next.run(
        "restore",
        |core| async move { restore::restore(&core, &doc).await },
    )
    .expect("restore ran")
    .expect("session restored");
    next.update(|cx| {
        assert!(side::Section::Files.window(cx.editor()).is_none());
        assert_eq!(side::toggle(cx.editor()), Some(side::Toggled::Shown(2)));
    });
    next.wait_for(
        |h| {
            h.core()
                .read(|r| {
                    let ed = r.editor();
                    [side::Section::Files, side::Section::Live]
                        .into_iter()
                        .all(|kind| {
                            kind.window(ed)
                                .and_then(|v| ed.buffers.get(ed.views[v].buffer))
                                .and_then(|b| b.ext.get::<side::Section>())
                                == Some(&kind)
                        })
                })
                .unwrap_or(false)
        },
        Duration::from_secs(5),
    )
    .expect("Live recipe shows current entries");
    next.update(|cx| {
        let ed = cx.editor();
        let files = side::Section::Files.window(ed).expect("Files");
        let live = side::Section::Live.window(ed).expect("Live");
        assert_eq!(side::window_on(ed, Side::Left), Some(live));
        assert!(side::side_of(ed, files).expect("file section").collapsed());
        assert_eq!(
            ed.buffers
                .get(ed.views[files].buffer)
                .expect("tree")
                .props
                .kind
                .as_ref(),
            TREE_KIND
        );
        assert_eq!(
            ed.buffers
                .get(ed.views[live].buffer)
                .expect("panel")
                .ext
                .get::<side::Section>(),
            Some(&side::Section::Live)
        );
    });
}

mod discovery {
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures_util::future::BoxFuture;
    use ned_app::assemble::ServiceOverrides;
    use ned_core::project::root::{cached_root, find_root};
    use ned_platform::fs::{Bytes, DirEntry, SaveRequest, SavedFile, Stat, Vfs};
    use tokio::sync::Notify;

    use super::*;

    #[derive(Default)]
    struct Gate {
        entered: AtomicBool,
        release: Notify,
    }

    struct HeldStat {
        inner: Arc<dyn Vfs>,
        gate: Arc<Gate>,
    }

    impl Vfs for HeldStat {
        fn read(&self, path: &Path) -> BoxFuture<'_, io::Result<Bytes>> {
            self.inner.read(path)
        }

        fn stat(&self, path: &Path) -> BoxFuture<'_, io::Result<Stat>> {
            let stat = self.inner.stat(path);
            if !path.ends_with("repo/.project") || self.gate.entered.swap(true, Ordering::SeqCst) {
                return stat;
            }
            Box::pin(async move {
                self.gate.release.notified().await;
                stat.await
            })
        }

        fn canonicalize(&self, path: &Path) -> BoxFuture<'_, io::Result<std::path::PathBuf>> {
            self.inner.canonicalize(path)
        }

        fn list_dir(&self, path: &Path) -> BoxFuture<'_, io::Result<Vec<DirEntry>>> {
            self.inner.list_dir(path)
        }

        fn save(&self, p: &Path, data: Bytes, request: &SaveRequest) -> BoxFuture<'_, io::Result<SavedFile>> {
            self.inner.save(p, data, request)
        }
    }

    fn gated() -> (Harness, Arc<Gate>) {
        let gate = Arc::new(Gate::default());
        let held = gate.clone();
        let h = Harness::new(HarnessOpts {
            services: ServiceOverrides {
                vfs: Some(Arc::new(move |inner| {
                    Arc::new(HeldStat {
                        inner,
                        gate: held.clone(),
                    })
                })),
                ..Default::default()
            },
            ..Default::default()
        })
        .expect("harness");
        fs::create_dir_all(h.path("repo/sub")).expect("subdirectory");
        fs::write(h.path("repo/.project"), "").expect("outer project");
        (h, gate)
    }

    #[test]
    fn a_late_removal_cannot_overwrite_a_restored_marker() {
        let (mut h, gate) = gated();
        let sub = h.path("repo/sub");
        let marker = sub.join(".project");
        let lookup = |h: &mut Harness| {
            let dir = sub.clone();
            h.run("lookup", move |core| async move {
                find_root(&core, &dir).await.expect("lookup").map(|r| r.dir)
            })
        };
        fs::write(&marker, "").expect("nested project");
        assert_eq!(lookup(&mut h), Some(Some(sub.clone())));
        fs::remove_file(&marker).expect("remove marker");
        assert_eq!(lookup(&mut h), None, "waiting at the parent");
        assert!(gate.entered.load(Ordering::SeqCst));
        fs::write(&marker, "").expect("restore marker");
        assert_eq!(lookup(&mut h), Some(Some(sub.clone())));
        gate.release.notify_one();
        h.settle();
        let root = h.update(|cx| cached_root(cx.editor(), &sub).flatten());
        assert_eq!(root.map(|r| r.dir), Some(sub));
    }
}
