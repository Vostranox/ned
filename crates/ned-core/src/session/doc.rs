// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Session documents and snapshots share the same format. Layouts refer to buffers
//! by their recorded names, so restore must resolve buffers first.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use ned_store::StoreError;
use ned_store::document::DocSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use crate::buffer::{BufferProps, Role, Visibility};
use crate::view::WindowConfig;

pub const DOC: &str = "session/session";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BufferEntry {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub data: Json,
    /// A newly loaded file inherits these properties from the placeholder. A reused file keeps
    /// its live properties. Other recipes inherit explicit visibility and a set `keep` flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub props: Option<PropsRecord>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropsRecord {
    pub role: String,
    /// The kind from `BufferProps`, which can differ from the recipe's kind.
    pub kind: String,
    /// Original automatic name of a renamed buffer or numbered session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep: bool,
}

impl PropsRecord {
    pub fn of(props: &BufferProps) -> Self {
        Self {
            automatic: None,
            role: props.role.name().to_owned(),
            kind: props.kind.to_string(),
            visibility: props.visibility.map(|v| v.name().to_owned()),
            keep: props.keep,
        }
    }

    pub fn props(&self) -> BufferProps {
        BufferProps {
            visibility: self.visibility.as_deref().and_then(Visibility::named),
            keep: self.keep,
            ..BufferProps::new(Role::named(&self.role).unwrap_or(Role::Tool), &self.kind)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabRecord {
    /// The name `tab.rename` gave it; `None` follows its buffers.
    #[serde(default)]
    pub name: Option<String>,
    pub layout: WindowConfig,
    /// When saved, histories follow `record::windows_in_order`. Space layouts omit them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jumps: Vec<JumpRecord>,
}

/// The buffer name and byte offset, followed for lookups by the return window's index in the tab.
/// Two-field entries must still load as ordinary jumps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpPlace(
    pub String,
    pub usize,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub Option<usize>,
);

/// A window's jump history, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JumpRecord {
    #[serde(default)]
    pub back: Vec<JumpPlace>,
    #[serde(default)]
    pub forward: Vec<JumpPlace>,
}

/// Full restores use layout indices. Snapshots from the same run can still
/// refer to surviving windows by handle.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedHandle<I> {
    pub(crate) index: I,
    pub(crate) handle: u64,
}

/// A server restart can reuse the same PID with different handles.
pub(crate) fn recording_run() -> SystemTime {
    static START: std::sync::OnceLock<SystemTime> = std::sync::OnceLock::new();
    *START.get_or_init(SystemTime::now)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedOrigin {
    pub(crate) run: SystemTime,
    pub(crate) origin:
        crate::view::pop::PopOrigin<RecordedHandle<Option<usize>>, RecordedHandle<(usize, usize)>, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pop_origin: Option<RecordedOrigin>,
    #[serde(default)]
    pub selected_tab: usize,
    pub tabs: Vec<TabRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SpaceRecord {
    pub name: String,
    /// The buffers it holds, by name, in buffer-list order.
    #[serde(default)]
    pub buffers: Vec<String>,
    #[serde(default)]
    pub selected_tab: usize,
    /// The tabs of a frame showing the space, preferring the focused frame. If none shows it,
    /// these are the tabs of the last frame to leave it, or none for a space never shown.
    #[serde(default)]
    pub tabs: Vec<TabRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionDoc {
    /// When it was recorded, in seconds since the Unix epoch.
    #[serde(default)]
    pub saved_at: u64,
    #[serde(default)]
    pub ned: String,
    #[serde(default)]
    pub clean: bool,
    /// This exit only marks a cached recording clean. It has no new workspace to save.
    #[serde(skip)]
    pub clean_only: bool,
    /// Only the owner's explicit save can go ahead if the previous session's snapshot fails.
    #[serde(skip)]
    pub manual: bool,
    /// The unchanged session for which this owner already chose a fixed snapshot at startup.
    #[serde(skip)]
    pub startup: Option<(Arc<Self>, u64)>,
    /// Zero means unknown. A live writer can leave an unclean session without crashing.
    #[serde(default)]
    pub pid: u32,
    /// The frames, the focused one first.
    #[serde(default)]
    pub frames: Vec<FrameRecord>,
    /// The buffers the recipes saved, in buffer-list order.
    #[serde(default)]
    pub buffers: Vec<BufferEntry>,
    /// The spaces in the order they were made.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spaces: Vec<SpaceRecord>,
}

impl SessionDoc {
    /// Run cleanup under the session writer's lock, only with a readable session on disk.
    /// This blocks on file I/O and must run off the core.
    pub fn with_saved<R>(state: &Path, f: impl FnOnce(&Self) -> R) -> Option<R> {
        ned_store::Document::<Self>::with_saved(&state.join(DOC).with_extension("json"), f)
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
            || self.buffers.iter().all(|b| {
                b.kind == super::recipe::SCRATCH
                    && super::recipe::text_field(&b.data, "text").is_none_or(str::is_empty)
            })
    }

    /// Restart keeps the windows even when it skips writing the session.
    pub fn frames_only(&self) -> SessionDoc {
        let frames = self
            .frames
            .iter()
            .map(|frame| FrameRecord {
                pop_origin: frame.pop_origin.as_ref().map(|o| RecordedOrigin {
                    run: o.run,
                    origin: o.origin.remap(o.origin.frame, |_| None, |_| None),
                }),
                options: frame.options.clone(),
                parked: frame.parked,
                ..FrameRecord::default()
            })
            .collect();
        SessionDoc {
            frames,
            ..SessionDoc::default()
        }
    }

    pub fn entry(&self, name: &str) -> Option<&BufferEntry> {
        self.buffers.iter().find(|b| b.name == name)
    }

    /// Ignore cursor and scroll changes so they don't trigger snapshots.
    /// Compare fingerprints only within one run. The hash is never stored.
    pub fn fingerprint(&self) -> u64 {
        let mut h = DefaultHasher::new();
        let tabs = |tabs: &[TabRecord], h: &mut DefaultHasher| {
            for tab in tabs {
                tab.name.hash(h);
                shape(&tab.layout.root).to_string().hash(h);
                for side in &tab.layout.sides {
                    side.window.buffer.hash(h);
                    serde_json::to_string(&side.place).ok().hash(h);
                }
                for slot in [&tab.layout.side, &tab.layout.top] {
                    slot.as_ref().map(|s| (&s.window.buffer, s.rows)).hash(h);
                }
            }
        };
        for frame in &self.frames {
            frame.space.hash(&mut h);
            if let Some(record) = &frame.pop_origin {
                serde_json::to_string(&record.origin).ok().hash(&mut h);
            }
            tabs(&frame.tabs, &mut h);
        }
        for b in &self.buffers {
            (&b.kind, &b.name).hash(&mut h);
            if b.kind == crate::buffer::kind::AGENT && b.data.get("acp").is_some() {
                b.data.hash(&mut h);
            }
        }
        for space in &self.spaces {
            (&space.name, &space.buffers, &space.worktree).hash(&mut h);
            tabs(&space.tabs, &mut h);
        }
        h.finish()
    }

    pub fn tab_count(&self) -> usize {
        self.frames.iter().map(|f| f.tabs.len()).sum()
    }

    pub fn summary(&self) -> String {
        let mut shown = self.buffers.iter().filter(|b| b.kind != super::recipe::SCRATCH);
        let names: Vec<&str> = shown.by_ref().take(4).map(|b| b.name.as_str()).collect();
        let more = if shown.next().is_some() { ", …" } else { "" };
        format!(
            "{} tab{}, {} buffer{}: {}{more}",
            self.tab_count(),
            plural(self.tab_count()),
            self.buffers.len(),
            plural(self.buffers.len()),
            names.join(", ")
        )
    }
}

pub(crate) fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn shape(node: &crate::view::config::LayoutRecord) -> Json {
    use crate::view::config::LayoutRecord;
    match node {
        LayoutRecord::Leaf(w) => Json::String(w.buffer.clone()),
        LayoutRecord::Split { horizontal, children } => Json::Array(
            std::iter::once(Json::Bool(*horizontal))
                .chain(children.iter().map(|(c, _)| shape(c)))
                .collect(),
        ),
    }
}

impl DocSchema for SessionDoc {
    const FORMAT: &'static str = "ned.session";
    const VERSION: u32 = 1;
    /// The recorder debounces itself (2 s after the last change), so the store writes at once.
    const SAVE_DELAY: Duration = Duration::ZERO;

    #[expect(
        clippy::disallowed_methods,
        reason = "the store holds the writer's lock on an I/O worker"
    )]
    fn before_replace(&self, path: &Path, saved: &Self) -> Result<(), StoreError> {
        if self.clean_only || self.pid == saved.pid || saved.is_empty() {
            return Ok(());
        }
        let dir = path.with_file_name("snapshots");
        // A new PID alone does not turn the owner's scheduled snapshot into a second backup.
        if let Some((previous, at)) = &self.startup
            && previous.as_ref() == saved
            && dir.join(format!("{at}.json")).is_file()
        {
            return Ok(());
        }
        if let Err(err) = super::record::preserve_snapshot(&dir, saved) {
            tracing::warn!(target: "ned_core", "the session snapshot was not written: {err}");
            if !self.manual {
                return Err(err);
            }
        }
        Ok(())
    }

    /// A changed revision tells us another write happened, even if the clock went back.
    /// Only a fresh capture can replace another process's recording.
    fn merge(mine: Self, theirs: Self) -> Self {
        if mine.clean_only && mine.pid != theirs.pid {
            theirs
        } else {
            mine
        }
    }

    fn migrate(v: Json, from: u32) -> Result<Self, StoreError> {
        serde_json::from_value(v)
            .map_err(|err| StoreError::corrupt(std::path::Path::new(DOC), format!("version {from}: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::config::{LayoutRecord, WindowRecord};

    #[test]
    fn jump_places_without_a_return_window_are_ordinary_jumps() {
        let saved = serde_json::json!({
            "back": [["a", 2], ["b", 3, 0]],
            "forward": [["c", 4, 1]]
        });
        let record: JumpRecord = serde_json::from_value(saved.clone()).expect("jump history");
        assert_eq!(record.back[0].2, None);
        assert_eq!(record.back[1].2, Some(0));
        assert_eq!(record.forward[0].2, Some(1));
        assert_eq!(serde_json::to_value(record).expect("saved places"), saved);
    }

    fn window(buffer: &str, top: u32) -> LayoutRecord {
        LayoutRecord::Leaf(WindowRecord {
            buffer: buffer.to_owned(),
            file: None,
            inherited_dir: None,
            top_line: top,
            selections: vec![(0, None)],
            at: None,
            view: None,
            restored: None,
            region: ned_text::RegionState::Inactive,
            rectangle: false,
            following: None,
            output_start: None,
        })
    }

    fn doc(top: u32) -> SessionDoc {
        let layout = WindowConfig {
            root: LayoutRecord::Split {
                horizontal: true,
                children: vec![(window("a.rs", top), 0.5), (window("scratch", 0), 0.5)],
            },
            selected: 0,
            side: None,
            top: None,
            sides: Vec::new(),
            side_preferences: Default::default(),
        };
        SessionDoc {
            frames: vec![FrameRecord {
                pop_origin: None,
                selected_tab: 0,
                tabs: vec![TabRecord {
                    name: None,
                    jumps: Vec::new(),
                    layout: layout.clone(),
                }],
                options: BTreeMap::new(),
                space: Some("main".to_owned()),
                parked: false,
            }],
            buffers: vec![
                BufferEntry {
                    name: "a.rs".to_owned(),
                    kind: "file".to_owned(),
                    data: serde_json::json!({ "path": "/p/a.rs" }),
                    props: None,
                },
                BufferEntry {
                    name: "scratch".to_owned(),
                    kind: "scratch".to_owned(),
                    data: Json::Null,
                    props: None,
                },
            ],
            spaces: vec![
                SpaceRecord {
                    name: "main".to_owned(),
                    buffers: vec!["a.rs".to_owned(), "scratch".to_owned()],
                    selected_tab: 0,
                    tabs: Vec::new(),
                    worktree: None,
                },
                SpaceRecord {
                    name: "work".to_owned(),
                    buffers: vec!["scratch".to_owned()],
                    selected_tab: 0,
                    tabs: vec![TabRecord {
                        name: None,
                        layout,
                        jumps: Vec::new(),
                    }],
                    worktree: Some(std::path::PathBuf::from("/w/demo_feat-x")),
                },
            ],
            ..SessionDoc::default()
        }
    }

    #[test]
    fn an_empty_exit_yields_to_another_recording_even_when_the_clock_goes_back() {
        let capture = SessionDoc {
            pid: 1,
            saved_at: 10,
            clean: true,
            ..doc(0)
        };
        let exit = SessionDoc {
            clean_only: true,
            ..capture.clone()
        };
        let json = |doc: &SessionDoc| serde_json::to_value(doc).expect("serializes");
        assert_eq!(json(&exit), json(&capture), "same session on disk");

        for saved_at in [9, 10, 11] {
            let other = SessionDoc {
                pid: 2,
                saved_at,
                ..doc(40)
            };
            assert_eq!(SessionDoc::merge(exit.clone(), other.clone()), other);
            assert_eq!(SessionDoc::merge(capture.clone(), other), capture);
        }
        let same_process = SessionDoc {
            saved_at: 11,
            clean: false,
            ..capture
        };
        assert_eq!(SessionDoc::merge(exit.clone(), same_process), exit);
    }

    #[test]
    fn the_fingerprint_ignores_scrolling_but_not_the_layout() {
        assert_eq!(doc(0).fingerprint(), doc(40).fingerprint());
        let mut other = doc(0);
        other.buffers.pop();
        assert_ne!(other.fingerprint(), doc(0).fingerprint());
        let mut renamed = doc(0);
        renamed.spaces[1].name = "play".to_owned();
        assert_ne!(
            renamed.fingerprint(),
            doc(0).fingerprint(),
            "a space's name tells them apart"
        );
        let leaf = |top| match window("scratch", top) {
            LayoutRecord::Leaf(w) => w,
            LayoutRecord::Split { .. } => unreachable!("a leaf"),
        };
        let with_panel = |top| {
            let mut d = doc(0);
            d.frames[0].tabs[0].layout.side = Some(crate::view::config::SideRecord {
                window: leaf(top),
                rows: 8,
                no_other_window: false,
            });
            d
        };
        assert_ne!(
            with_panel(0).fingerprint(),
            doc(0).fingerprint(),
            "a panel opened"
        );
        assert_eq!(
            with_panel(0).fingerprint(),
            with_panel(30).fingerprint(),
            "not its scroll"
        );
        let mut taller = with_panel(0);
        if let Some(side) = &mut taller.frames[0].tabs[0].layout.side {
            side.rows = 12;
        }
        assert_ne!(taller.fingerprint(), with_panel(0).fingerprint(), "its placement");
        let mut forgot = doc(0);
        forgot.spaces[1].worktree = None;
        assert_ne!(
            forgot.fingerprint(),
            doc(0).fingerprint(),
            "so does the worktree a space was made for"
        );
        assert_eq!(doc(0).summary(), "1 tab, 2 buffers: a.rs");
        let mut many = doc(0);
        for name in ["b.rs", "c.rs", "d.rs", "e.rs"] {
            many.buffers.push(BufferEntry {
                name: name.to_owned(),
                kind: "file".to_owned(),
                data: Json::Null,
                props: None,
            });
        }
        assert_eq!(
            many.summary(),
            "1 tab, 6 buffers: a.rs, b.rs, c.rs, d.rs, …",
            "five files: four named, then the ellipsis"
        );
        many.buffers.pop();
        assert_eq!(many.summary(), "1 tab, 5 buffers: a.rs, b.rs, c.rs, d.rs");
        assert!(!doc(0).is_empty());
        let mut scratch_only = doc(0);
        scratch_only.buffers.remove(0);
        assert!(scratch_only.is_empty());
        scratch_only.buffers[0].data = serde_json::json!({"text": "notes"});
        assert!(!scratch_only.is_empty());
    }
}
