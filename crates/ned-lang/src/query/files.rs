// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Expand leading `; inherits: c,(cpp)` directives in place, tracking source lines
//! for diagnostics. Parentheses mark optional parents.

use std::borrow::Cow;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use super::QueryError;

/// Embedded queries as (path, source), sorted by path. Paths are relative to `runtime/queries/`
/// or, for built-in packs, `pack/<name>/<kind>.scm`.
static EMBEDDED: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/queries.rs"));

const MAX_DEPTH: usize = 8;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryFiles {
    dirs: Vec<PathBuf>,
}

impl QueryFiles {
    pub fn embedded() -> Self {
        Self::default()
    }

    pub fn with_dirs(dirs: Vec<PathBuf>) -> Self {
        Self { dirs }
    }

    pub fn embedded_paths() -> impl Iterator<Item = &'static str> {
        EMBEDDED.iter().map(|(path, _)| *path)
    }

    /// Search directories in order before embedded files. Absolute pack paths are
    /// checked only when a directory is configured. File reads block.
    pub fn read(&self, path: &str) -> Result<Cow<'static, str>, QueryError> {
        for dir in &self.dirs {
            let file = dir.join(path);
            if file.is_file() {
                return fs::read_to_string(&file)
                    .map(Cow::Owned)
                    .map_err(|source| QueryError::Io {
                        path: file.display().to_string().into(),
                        source,
                    });
            }
        }
        EMBEDDED
            .binary_search_by(|(p, _)| (*p).cmp(path))
            .map(|i| Cow::Borrowed(EMBEDDED[i].1))
            .map_err(|_| QueryError::NotFound(path.into()))
    }

    pub(crate) fn resolve(&self, path: &str) -> Result<Source, QueryError> {
        let mut source = Source::default();
        self.append(path, 0, &mut source)?;
        Ok(source)
    }

    fn append(&self, path: &str, depth: usize, out: &mut Source) -> Result<(), QueryError> {
        if depth > MAX_DEPTH {
            return Err(QueryError::Inherits {
                path: path.into(),
                message: "inherits too deep (a cycle?)".to_owned(),
            });
        }
        let text = self.read(path)?;
        let path: Arc<str> = path.into();
        out.start_segment(&path, 0);
        let mut in_header = true;
        for (row, line) in text.split_inclusive('\n').enumerate() {
            let trimmed = line.trim();
            in_header &= trimmed.is_empty() || trimmed.starts_with(';');
            let parents = in_header.then(|| inherited(trimmed)).flatten();
            match parents {
                Some(parents) => {
                    for (parent, optional) in parents {
                        let parent_path = sibling(&path, parent);
                        match self.append(&parent_path, depth + 1, out) {
                            Err(QueryError::NotFound(_)) if optional => {}
                            Err(QueryError::NotFound(missing)) => {
                                return Err(QueryError::Inherits {
                                    path,
                                    message: format!("inherits {missing}, which does not exist"),
                                });
                            }
                            other => other?,
                        }
                    }
                    // Leave an empty line for the directive to preserve subsequent line numbers.
                    out.start_segment(&path, row);
                    out.text.push('\n');
                }
                None => out.text.push_str(line),
            }
        }
        if !out.text.ends_with('\n') {
            out.text.push('\n');
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(crate) struct Source {
    pub(crate) text: String,
    /// `(byte offset in text, file, the file's 0-based row at that offset)`, in text order.
    segments: Vec<(usize, Arc<str>, usize)>,
}

impl Source {
    fn start_segment(&mut self, path: &Arc<str>, row: usize) {
        self.segments.push((self.text.len(), path.clone(), row));
    }

    /// The file and 1-based line of byte `offset` of the text.
    pub(crate) fn locate(&self, offset: usize) -> (Arc<str>, usize) {
        let i = self
            .segments
            .partition_point(|(start, _, _)| *start <= offset)
            .saturating_sub(1);
        match self.segments.get(i) {
            Some((start, path, row)) => {
                let lines = self.text[*start..offset.min(self.text.len())]
                    .matches('\n')
                    .count();
                (path.clone(), row + lines + 1)
            }
            None => ("<query>".into(), 1),
        }
    }

    /// The file of each stretch of the text, in order. A file appears again after each expanded
    /// `; inherits:` line.
    pub(crate) fn files(&self) -> impl Iterator<Item = &str> {
        self.segments.iter().map(|(_, path, _)| &**path)
    }
}

fn inherited(line: &str) -> Option<Vec<(&str, bool)>> {
    let rest = line.trim_start_matches(';').trim_start();
    let rest = rest.strip_prefix("inherits")?;
    if !rest.starts_with(':') && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
    let parents: Vec<(&str, bool)> = rest
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| match p.strip_prefix('(').and_then(|p| p.strip_suffix(')')) {
            Some(optional) => (optional.trim(), true),
            None => (p, false),
        })
        .collect();
    (!parents.is_empty()).then_some(parents)
}

fn sibling(path: &str, parent: &str) -> String {
    let mut parts: Vec<&str> = path.split(['/', '\\']).collect();
    let n = parts.len();
    if n >= 3 && parts[n - 2] == "queries" {
        parts[n - 3] = parent;
    } else if n >= 2 {
        parts[n - 2] = parent;
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_take_the_place_of_their_line_and_errors_find_their_file() {
        let source = QueryFiles::embedded()
            .resolve("ned/hlsl/highlights.scm")
            .expect("the embedded chain resolves");
        let files: Vec<&str> = source.files().collect();
        assert_eq!(
            files,
            [
                "ned/hlsl/highlights.scm",
                "ned/cpp/highlights.scm",
                "ned/c/highlights.scm",
                "ned/cpp/highlights.scm",
                "ned/hlsl/highlights.scm"
            ]
        );
        let c = QueryFiles::embedded()
            .read("ned/c/highlights.scm")
            .expect("embedded");
        let at = source.text.find(&*c).expect("the grandparent is inlined whole");
        assert_eq!(source.locate(at), ("ned/c/highlights.scm".into(), 1));
        let last = source.text.len() - 2;
        let (file, line) = source.locate(last);
        assert_eq!(&*file, "ned/hlsl/highlights.scm");
        let hlsl = QueryFiles::embedded()
            .read("ned/hlsl/highlights.scm")
            .expect("embedded");
        assert_eq!(line, hlsl.lines().count());
    }
}
