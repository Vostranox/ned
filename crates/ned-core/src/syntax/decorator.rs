// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Syntax highlighting can change without a text edit. A replacement language
//! state must never reuse an epoch cached by a view.

use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, FaceId, Pos, Version};
use ned_lang::{Face, HighlightSpan};

use super::paint::{Painter, nearby};
use super::semantic::Layer;
use super::state::SyntaxState;
use crate::decor::viewport::{HighlightSink, ViewCtx, ViewportDecorator};
use crate::editor::Editor;
use crate::ext::Extensions;
use crate::registry::{RegisterError, Registrar};

pub const NAMESPACE: &str = "syntax";

/// Keep syntax below search matches and matching parentheses.
pub const PRIORITY: i32 = 0;

#[derive(Clone, Debug, Default)]
pub struct FaceTable {
    registered: usize,
    changes: u64,
    faces: Arc<[Option<FaceId>]>,
}

impl FaceTable {
    pub fn get(&self, face: Face) -> Option<FaceId> {
        self.faces.get(face.index()).copied().flatten()
    }

    pub fn is_current(&self, ed: &Editor) -> bool {
        self.registered == ed.reg.faces.len() && self.changes == crate::face::changes(ed)
    }
}

/// A theme can change capture names without registering new faces.
/// Try the longest defined dotted prefix of the capture before falling back to the face name.
pub fn faces(ed: &mut Editor) -> FaceTable {
    let current = ed.ext.get::<FaceTable>().filter(|t| t.is_current(ed));
    if let Some(table) = current {
        return table.clone();
    }
    let faces: Arc<[Option<FaceId>]> = Face::all()
        .map(|face| {
            face.capture()
                .and_then(|capture| crate::face::resolve_dotted(ed, capture))
                .or_else(|| ed.reg.faces.id(face.name()))
        })
        .collect();
    let table = FaceTable {
        registered: ed.reg.faces.len(),
        changes: crate::face::changes(ed),
        faces,
    };
    ed.ext.insert(table.clone());
    table
}

pub fn highlights(ed: &Editor, b: BufferId, range: Range<Pos>) -> Vec<(Range<Pos>, &'static str)> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let text = buffer.text();
    // A script may name any byte: the painter's scans start and stop between characters.
    let range = text.floor_char_boundary(range.start)..text.floor_char_boundary(range.end);
    let (spans, faces) = painted(buffer, std::slice::from_ref(&range));
    spans
        .into_iter()
        .map(|span| (span.range, drawn_name(ed, &faces, span.face)))
        .collect()
}

fn drawn_name(ed: &Editor, faces: &FaceTable, face: Face) -> &'static str {
    let drawn = faces.get(face).and_then(|id| ed.reg.faces.name_of(id));
    face.capture()
        .zip(drawn)
        .and_then(|(capture, drawn)| {
            let prefix = capture.get(..drawn.len()).filter(|p| *p == &**drawn)?;
            matches!(capture.as_bytes().get(drawn.len()), None | Some(b'.')).then_some(prefix)
        })
        .unwrap_or_else(|| face.name())
}

/// Ranges must be sorted, disjoint and on character boundaries.
/// Returns no spans until at least one layer has caught up with the buffer version.
pub fn faces_over(ed: &Editor, b: BufferId, ranges: &[Range<Pos>]) -> Vec<(Range<Pos>, FaceId)> {
    let Some(buffer) = ed.buffers.get(b) else {
        return Vec::new();
    };
    let (spans, faces) = painted(buffer, ranges);
    spans
        .into_iter()
        .filter_map(|span| Some((span.range, faces.get(span.face)?)))
        .collect()
}

fn painted(buffer: &crate::buffer::Buffer, ranges: &[Range<Pos>]) -> (Vec<HighlightSpan>, FaceTable) {
    let Some(layers) = Layers::synced(&buffer.ext, buffer.version()) else {
        return Default::default();
    };
    (layers.painted_apart(buffer.text(), ranges), layers.faces.clone())
}

struct Layers<'a> {
    syntax: Option<&'a SyntaxState>,
    semantic: Option<&'a Layer>,
    faces: &'a FaceTable,
}

impl<'a> Layers<'a> {
    /// Paints sparse matches in separate runs to skip the hidden text between them.
    fn painted_apart(&self, text: &ned_text::Text, ranges: &[Range<Pos>]) -> Vec<HighlightSpan> {
        let mut painter = Painter::default();
        let (mut spans, mut painted) = (Vec::new(), Vec::new());
        for run in nearby(ranges) {
            self.paint(&mut painter, text, run, &mut spans);
            painted.append(&mut spans);
        }
        painted
    }

    fn synced(ext: &'a Extensions, version: Version) -> Option<Self> {
        let syntax = ext.get::<SyntaxState>().filter(|s| s.synced() == version);
        let semantic = ext.get::<Layer>().filter(|s| s.synced == version);
        let faces = syntax.map(|s| &s.faces).or_else(|| semantic.map(|s| &s.faces))?;
        Some(Self {
            syntax,
            semantic,
            faces,
        })
    }

    fn paint(
        &self,
        painter: &mut Painter,
        text: &ned_text::Text,
        ranges: &[Range<Pos>],
        out: &mut Vec<HighlightSpan>,
    ) {
        out.clear();
        if let Some(state) = self.syntax {
            painter.paint(state, text, ranges, out);
        }
        if let Some(layer) = self.semantic {
            layer.refine(ranges, out);
        }
    }
}

struct SyntaxDecorator {
    painter: Painter,
    spans: Vec<HighlightSpan>,
}

impl SyntaxDecorator {
    /// Keep the painter across frames so it can replay each tree's captures.
    fn new() -> Self {
        Self {
            painter: Painter::recording(),
            spans: Vec::new(),
        }
    }
}

impl ViewportDecorator for SyntaxDecorator {
    fn decorate(&mut self, v: &ViewCtx<'_>, _r: Range<Pos>, out: &mut HighlightSink) {
        let Some(layers) = Layers::synced(v.buffer_ext, v.version) else {
            return;
        };
        // The bytes on screen only: the hidden middle of a truncated minified line is never painted.
        layers.paint(&mut self.painter, v.text, v.shown, &mut self.spans);
        for span in &self.spans {
            if let Some(face) = layers.faces.get(span.face) {
                out.push(span.range.clone(), face, PRIORITY);
            }
        }
    }

    fn epoch(&self, v: &ViewCtx<'_>) -> u64 {
        v.buffer_ext.get::<SyntaxState>().map_or_else(
            || v.buffer_ext.get::<Layer>().map_or(0, |layer| layer.epoch),
            SyntaxState::epoch,
        )
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.decorator(NAMESPACE, Box::new(SyntaxDecorator::new()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_base::{BufferId, Version, ViewId};
    use ned_text::{ChangeLog, ChangeSet, SelectionSet, Text};

    use super::*;
    use crate::ext::Extensions;
    use crate::syntax::state::fixtures::{injected_state, parsed_state};

    fn decorate(text: &Text, version: Version, ext: &Extensions) -> Vec<(Range<Pos>, FaceId)> {
        let sels = SelectionSet::new(0);
        let all = 0..text.len();
        let ctx = ViewCtx {
            view: ViewId::default(),
            buffer: BufferId::default(),
            text,
            version,
            sels: &sels,
            selected: true,
            buffer_ext: ext,
            shown: std::slice::from_ref(&all),
        };
        let mut decorator = SyntaxDecorator::new();
        let mut sink = HighlightSink::default();
        decorator.decorate(&ctx, 0..text.len(), &mut sink);
        sink.highlights()
            .iter()
            .map(|h| (h.range.clone(), h.face))
            .collect()
    }

    #[test]
    fn the_tree_s_captures_are_painted_through_the_edits_since_its_parse() {
        let source = "fn a() {}\n";
        let mut state = parsed_state("rust", source);
        let faces: Arc<[Option<FaceId>]> = Face::all()
            .map(|face| u32::try_from(face.index()).ok().map(FaceId))
            .collect();
        state.faces = FaceTable {
            registered: 1,
            changes: 0,
            faces,
        };
        let mut text = Text::from(source);
        let mut ext = Extensions::default();
        ext.insert(state);
        let before = decorate(&text, Version(1), &ext);
        let keyword = before
            .iter()
            .find(|(range, _)| *range == (0..2))
            .expect("`fn` is painted")
            .1;

        let mut b = ChangeSet::builder(text.len());
        b.insert(0, "// x\n");
        let changes = b.build();
        changes.apply(&mut text);
        let mut log = ChangeLog::new();
        log.record(Version(2), Arc::new(changes));
        let state = ext.get_mut::<SyntaxState>().expect("the state");
        state.sync(&text, Version(2), log.since(Version(1)));
        let after = decorate(&text, Version(2), &ext);
        assert!(
            after.contains(&(5..7, keyword)),
            "`fn` keeps its face where the edit moved it: {after:?}"
        );
        assert!(
            decorate(&text, Version(3), &ext).is_empty(),
            "a text the maps do not reach yet is left for the next frame"
        );
    }

    /// An edited buffer whose parse still describes the original text.
    struct Pending {
        state: SyntaxState,
        text: Text,
        log: ChangeLog,
        version: u64,
    }

    impl Pending {
        fn new(language: &str, source: &str) -> Self {
            Self::of(parsed_state(language, source), source)
        }

        fn injected(language: &str, source: &str, injected: &[&str]) -> Self {
            Self::of(injected_state(language, source, injected), source)
        }

        fn of(state: SyntaxState, source: &str) -> Self {
            Self {
                state,
                text: Text::from(source),
                log: ChangeLog::new(),
                version: 1,
            }
        }

        fn edit(&mut self, at: usize, remove: usize, insert: &str) {
            let mut b = ChangeSet::builder(self.text.len());
            b.replace(at..at + remove, insert);
            let changes = b.build();
            changes.apply(&mut self.text);
            let before = Version(self.version);
            self.version += 1;
            self.log.record(Version(self.version), Arc::new(changes));
            self.state
                .sync(&self.text, Version(self.version), self.log.since(before));
        }

        fn type_after(&mut self, anchor: &str, insert: &str) {
            let at = self.find(anchor) + anchor.len();
            self.edit(at, 0, insert);
        }

        fn find(&self, needle: &str) -> usize {
            self.source()
                .find(needle)
                .unwrap_or_else(|| panic!("{needle:?} in the text"))
        }

        fn source(&self) -> String {
            self.text.rope().to_string()
        }

        fn faces(&self) -> Vec<Option<&'static str>> {
            let mut spans = Vec::new();
            let all = 0..self.text.len();
            Painter::default().paint(&self.state, &self.text, std::slice::from_ref(&all), &mut spans);
            let mut faces = vec![None; self.text.len()];
            for span in spans {
                faces[span.range].fill(Some(span.face.name()));
            }
            faces
        }

        fn faces_in(&self, part: Range<usize>) -> Vec<Option<&'static str>> {
            let mut spans = Vec::new();
            Painter::default().paint(&self.state, &self.text, std::slice::from_ref(&part), &mut spans);
            let mut faces = vec![None; part.len()];
            for span in spans {
                let inner = span.range.start.max(part.start)..span.range.end.min(part.end);
                if !inner.is_empty() {
                    faces[inner.start - part.start..inner.end - part.start].fill(Some(span.face.name()));
                }
            }
            faces
        }

        fn faces_of(&self, needle: &str) -> Vec<Option<&'static str>> {
            let at = self.find(needle);
            self.faces()[at..at + needle.len()].to_vec()
        }
    }

    const COMMENT: Option<&str> = Some("syntax-comment");
    #[test]
    fn text_typed_in_an_injected_comment_has_its_face() {
        for (lang, comment, code) in [
            ("glsl", "// a shader comment", "void main() {}"),
            // Rust uses the finer comment.line capture.
            ("rust", "// a rust comment", "fn main() {}"),
        ] {
            let source =
                format!("const char* s = R\"{lang}(\n    {comment}\n    {code}\n){lang}\";\nint b;\n");
            let mut buf = Pending::injected("cpp", &source, &[lang]);
            assert_eq!(buf.faces_of(comment), vec![COMMENT; comment.len()], "{lang}");
            buf.type_after(comment, " typed");
            let typed = format!("{comment} typed");
            assert_eq!(buf.faces_of(&typed), vec![COMMENT; typed.len()], "{lang}");
        }
    }

    #[test]
    fn a_paste_of_text_that_is_not_ascii_above_the_view_is_painted_between_characters() {
        let mut buf = Pending::new("cpp", &"int a;\n".repeat(10));
        buf.edit(7, 0, &"// 日本語のコメント メモ\n".repeat(300));
        let len = buf.text.len();
        for at in (4_000..len).step_by(1_001) {
            let part = buf.text.floor_char_boundary(at)..buf.text.floor_char_boundary(at + 400);
            let faces = buf.faces_in(part);
            assert!(faces.iter().all(|f| f.is_none() || *f == COMMENT), "{faces:?}");
        }
        assert_eq!(buf.faces_of("// 日本語"), vec![COMMENT; "// 日本語".len()]);
    }

    #[test]
    fn a_chunk_tree_wins_inside_its_trusted_range_only() {
        let source = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let mut buf = Pending::new("rust", source);
        // The stale tree gives neither insertion a face.
        let second = buf.find("fn b");
        buf.edit(second, 0, "pub ");
        let third = buf.find("fn c");
        buf.edit(third, 0, "pub ");
        let grammar = buf.state.prepared().expect("prepared").grammar.clone();
        let job = ned_lang::ParseJob::new(
            buf.state.language(),
            grammar,
            buf.text.clone(),
            Version(buf.version),
        );
        let parsed = ned_lang::run_parse(job, &ned_base::CancelToken::never())
            .expect("parsed")
            .parsed;
        let line = buf.find("pub fn b")..buf.find("pub fn c");
        buf.state.chunks.push(crate::syntax::chunks::ChunkTree {
            parsed,
            change: crate::syntax::composed::Composed::new(buf.text.clone(), Version(buf.version)),
            trusted: line.clone(),
            covered_from: line.start,
            kind: crate::syntax::chunks::ChunkKind::Viewport(ViewId::default()),
            overrides: Arc::new(ned_lang::syntax::Overrides::new()),
            painted: std::cell::Cell::new(0),
            pending: None,
            guessed: false,
        });
        let faces = buf.faces();
        assert_eq!(
            faces[line.start],
            Some("syntax-keyword"),
            "the chunk paints its `pub`"
        );
        assert_eq!(
            faces[buf.find("pub fn c")],
            None,
            "the stale tree paints outside the chunk"
        );
    }
}
