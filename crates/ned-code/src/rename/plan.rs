// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! What a workspace edit will do, decided before it changes anything.
//! Operations must name disjoint paths. Apply text edits to existing files together before
//! running operations in server order. New files get their text only after creation.
//! File operations never overwrite an entry or follow a symlink. Deletion requires enough
//! metadata to distinguish the original file from a replacement.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_core::CmdError;
use ned_lsp::Uri;
use ned_lsp::lsp_types::{
    self, DocumentChangeOperation, DocumentChanges, OneOf, ResourceOp, TextEdit, WorkspaceEdit,
};
use ned_platform::fs::ssh::RemoteName;
use ned_platform::fs::{FileKind, Stat};
use rustc_hash::FxHashMap;

pub(super) type StepError = (usize, CmdError);

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Step {
    Edit {
        path: PathBuf,
        version: Option<i32>,
        edits: Arc<Vec<TextEdit>>,
    },
    Create {
        path: PathBuf,
        skip_if_taken: bool,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        skip_if_taken: bool,
    },
    Delete {
        path: PathBuf,
        skip_if_missing: bool,
    },
    /// LSP has no directory creation operation. A create/delete pair can stand for the parent
    /// without touching the placeholder file.
    Directory {
        placeholder: PathBuf,
    },
    /// The matching delete.
    Placeholder {
        placeholder: PathBuf,
    },
}

impl Step {
    pub(super) fn path(&self) -> &Path {
        match self {
            Self::Directory { placeholder } => placeholder.parent().unwrap_or(placeholder),
            _ => self.names().0,
        }
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &Path> {
        let (path, to) = self.names();
        std::iter::once(path).chain(to)
    }

    fn names(&self) -> (&Path, Option<&Path>) {
        match self {
            Self::Edit { path, .. } | Self::Create { path, .. } | Self::Delete { path, .. } => (path, None),
            Self::Rename { from, to, .. } => (from, Some(to)),
            Self::Directory { placeholder } | Self::Placeholder { placeholder } => (placeholder, None),
        }
    }

    pub(super) fn is_operation(&self) -> bool {
        !matches!(self, Self::Edit { .. } | Self::Placeholder { .. })
    }

    pub(super) fn describe(&self) -> String {
        match self {
            Self::Rename { from, to, .. } => format!("{} → {}", from.display(), to.display()),
            _ => self.path().display().to_string(),
        }
    }
}

/// Preserve document change order and sort URI maps by path.
pub(super) fn steps(edit: WorkspaceEdit) -> Result<Vec<Step>, CmdError> {
    let mut steps = as_named(edit)?;
    find_placeholders(&mut steps);
    Ok(steps)
}

fn find_placeholders(steps: &mut [Step]) {
    if !steps.iter().any(|step| matches!(step, Step::Create { .. })) {
        return;
    }
    let mut named: FxHashMap<&Path, Vec<usize>> = FxHashMap::default();
    for (i, step) in steps.iter().enumerate() {
        for path in step.paths() {
            named.entry(path).or_default().push(i);
        }
    }
    let pairs = named.into_values().filter_map(|at| match at[..] {
        [i, j] if matches!((&steps[i], &steps[j]), (Step::Create { .. }, Step::Delete { .. })) => {
            Some((i, j))
        }
        _ => None,
    });
    for (i, j) in pairs.collect::<Vec<_>>() {
        let placeholder = steps[i].path().to_path_buf();
        steps[j] = Step::Placeholder {
            placeholder: placeholder.clone(),
        };
        steps[i] = Step::Directory { placeholder };
    }
}

fn as_named(edit: WorkspaceEdit) -> Result<Vec<Step>, CmdError> {
    let path = |uri: &lsp_types::Uri| {
        Uri::from(uri)
            .to_file_path()
            .ok_or_else(|| CmdError::user(format!("The server edits {}, which is no file", uri.as_str())))
    };
    let text_edits = |edits: Vec<OneOf<TextEdit, lsp_types::AnnotatedTextEdit>>| {
        edits
            .into_iter()
            .map(|e| match e {
                OneOf::Left(edit) => edit,
                OneOf::Right(annotated) => annotated.text_edit,
            })
            .collect::<Vec<_>>()
    };
    let document = |e: lsp_types::TextDocumentEdit| -> Result<Step, CmdError> {
        Ok(Step::Edit {
            path: path(&e.text_document.uri)?,
            version: e.text_document.version,
            edits: Arc::new(text_edits(e.edits)),
        })
    };
    // In the protocol `overwrite` wins over `ignoreIfExists`, and ned overwrites nothing for a server.
    let skips =
        |overwrite: Option<bool>, ignore: Option<bool>| ignore == Some(true) && overwrite != Some(true);
    let operation = |op: ResourceOp| -> Result<Step, CmdError> {
        Ok(match op {
            ResourceOp::Create(c) => Step::Create {
                path: path(&c.uri)?,
                skip_if_taken: c.options.is_some_and(|o| skips(o.overwrite, o.ignore_if_exists)),
            },
            ResourceOp::Rename(r) => Step::Rename {
                from: path(&r.old_uri)?,
                to: path(&r.new_uri)?,
                skip_if_taken: r.options.is_some_and(|o| skips(o.overwrite, o.ignore_if_exists)),
            },
            ResourceOp::Delete(d) => Step::Delete {
                path: path(&d.uri)?,
                skip_if_missing: d.options.and_then(|o| o.ignore_if_not_exists).unwrap_or(false),
            },
        })
    };
    match edit.document_changes {
        Some(DocumentChanges::Edits(edits)) => edits.into_iter().map(document).collect(),
        Some(DocumentChanges::Operations(ops)) => ops
            .into_iter()
            .map(|op| match op {
                DocumentChangeOperation::Edit(e) => document(e),
                DocumentChangeOperation::Op(op) => operation(op),
            })
            .collect(),
        None => {
            let mut by_path: Vec<(PathBuf, Vec<TextEdit>)> = edit
                .changes
                .unwrap_or_default()
                .into_iter()
                .map(|(uri, edits)| Ok((path(&uri)?, edits)))
                .collect::<Result<_, CmdError>>()?;
            by_path.sort_by(|a, b| a.0.cmp(&b.0));
            Ok(by_path
                .into_iter()
                .map(|(path, edits)| Step::Edit {
                    path,
                    version: None,
                    edits: Arc::new(edits),
                })
                .collect())
        }
    }
}

/// Snapshot of a path when the edit arrived.
#[derive(Clone, Debug)]
pub(super) struct Name {
    /// As the server spells it.
    pub(super) path: PathBuf,
    /// Path with directories resolved.
    pub(super) real: PathBuf,
    /// Resolved symlink target if available, otherwise `real`.
    pub(super) file: PathBuf,
    /// Metadata of the entry itself, even for a symlink.
    pub(super) stat: Option<Stat>,
    /// First symlink from the entry upwards.
    pub(super) link: Option<PathBuf>,
    /// Device of the nearest existing parent directory, if known.
    pub(super) device: Option<u64>,
}

pub(super) type Names = FxHashMap<PathBuf, Name>;

pub(super) struct Planned {
    pub(super) step: Step,
    pub(super) skipped: bool,
}

pub(super) struct Plan {
    /// Keep skipped steps in server order so reports use the original step numbers.
    pub(super) steps: Vec<Planned>,
    pub(super) files: Vec<EditedFile>,
    pub(super) operations: Vec<Operation>,
}

pub(super) struct EditedFile {
    /// Its name before the edit.
    pub(super) path: PathBuf,
    pub(super) edits: Vec<usize>,
}

pub(super) struct Operation {
    pub(super) step: usize,
    pub(super) kind: Kind,
}

pub(super) enum Kind {
    Create { path: PathBuf, edits: Vec<usize> },
    Directory { path: PathBuf },
    Rename { from: Name, to: Box<Name>, known: Stat },
    Delete { name: Name, known: Stat },
}

impl Kind {
    pub(super) fn takes_away(&self) -> Option<(&Name, &Stat)> {
        match self {
            Self::Rename { from, known, .. } => Some((from, known)),
            Self::Delete { name, known } => Some((name, known)),
            Self::Create { .. } | Self::Directory { .. } => None,
        }
    }
}

pub(super) fn another_version(path: &Path) -> CmdError {
    CmdError::user(format!(
        "The edits of {} are for another version of it",
        path.display()
    ))
}

/// Avoid a trailing separator when `rest` is empty.
pub(super) fn below(dir: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        dir.to_path_buf()
    } else {
        dir.join(rest)
    }
}

/// A file under a moved directory can be named by its old or new path.
pub(super) fn names_before(steps: &[Step]) -> FxHashMap<PathBuf, usize> {
    let renamed: FxHashMap<&Path, &Path> = steps
        .iter()
        .filter_map(|step| match step {
            Step::Rename { from, to, .. } => Some((to.as_path(), from.as_path())),
            _ => None,
        })
        .collect();
    let mut names = FxHashMap::default();
    for (i, step) in steps.iter().enumerate() {
        let Step::Edit { path, .. } = step else { continue };
        let earlier = path
            .ancestors()
            .find_map(|dir| Some((renamed.get(dir)?, path.strip_prefix(dir).ok()?)));
        if let Some((from, rest)) = earlier {
            names.entry(below(from, rest)).or_insert(i);
        }
        names.entry(path.clone()).or_insert(i);
    }
    names
}

/// `names` must cover every path if the edit includes file operations.
pub(super) fn plan(steps: Vec<Step>, names: &Names) -> Result<Plan, StepError> {
    let places = Places::of(&steps, names)?;
    let mut operations = Vec::new();
    // Index into `operations` by step.
    let mut done = Vec::with_capacity(steps.len());
    for (i, step) in steps.iter().enumerate() {
        let kind = operation(step, names).map_err(|err| (i, err))?;
        done.push(kind.is_some().then_some(operations.len()));
        operations.extend(kind.map(|kind| Operation { step: i, kind }));
    }
    let mut files: Vec<EditedFile> = Vec::new();
    let mut at: FxHashMap<PathBuf, usize> = FxHashMap::default();
    for (i, step) in steps.iter().enumerate() {
        let Step::Edit { path, version, .. } = step else {
            continue;
        };
        let owner = match names.get(path) {
            Some(name) => places.owner(i, name, &steps, &done).map_err(|err| (i, err))?,
            None => Owner::Before(path.clone()),
        };
        match owner {
            Owner::Before(before) => {
                // Moving a directory can change the target of a relative link inside it.
                if &before != path {
                    direct(&names[&before]).map_err(|err| (i, err))?;
                }
                let file = *at.entry(before).or_insert_with_key(|path| {
                    files.push(EditedFile {
                        path: path.clone(),
                        edits: Vec::new(),
                    });
                    files.len() - 1
                });
                files[file].edits.push(i);
            }
            Owner::Made(place) => {
                if version.is_some_and(names_a_text) {
                    return Err((i, another_version(path)));
                }
                if let Kind::Create { edits, .. } = &mut operations[place].kind {
                    edits.push(i);
                }
            }
        }
    }
    let steps = steps
        .into_iter()
        .zip(done)
        .map(|(step, done)| Planned {
            skipped: done.is_none() && !matches!(step, Step::Edit { .. }),
            step,
        })
        .collect();
    Ok(Plan {
        steps,
        files,
        operations,
    })
}

/// gopls uses version 0 for files read from disk or created by the edit. ned starts at 1.
pub(super) fn names_a_text(version: i32) -> bool {
    version != 0
}

fn operation(step: &Step, names: &Names) -> Result<Option<Kind>, CmdError> {
    let would = |what: String| CmdError::user(format!("The server would {what}"));
    let refused = |what: String| Err(would(what));
    let kind = match step {
        Step::Edit { .. } | Step::Placeholder { .. } => return Ok(None),
        Step::Directory { .. } => Kind::Directory {
            path: step.path().to_path_buf(),
        },
        Step::Create { path, skip_if_taken } => match &names[path].stat {
            Some(_) if *skip_if_taken => return Ok(None),
            Some(_) => return refused(format!("create {}, which exists", path.display())),
            None => Kind::Create {
                path: path.clone(),
                edits: Vec::new(),
            },
        },
        Step::Rename {
            from,
            to,
            skip_if_taken,
        } => {
            let onto = |why| format!("rename {} to {}, which {why}", from.display(), to.display());
            let (from, to) = (&names[from], &names[to]);
            let host = |path: &Path| RemoteName::parse(path).map(|name| name.key());
            match (&from.stat, &to.stat) {
                (_, Some(_)) if *skip_if_taken => return Ok(None),
                (_, Some(_)) => return refused(onto("exists")),
                (None, None) => {
                    return refused(format!("rename {}, which is not there", from.path.display()));
                }
                (Some(_), None) if host(&from.path) != host(&to.path) => {
                    return refused(onto("is on another host"));
                }
                (Some(_), None) if from.device.zip(to.device).is_some_and(|(a, b)| a != b) => {
                    return refused(onto("is on another file system"));
                }
                (Some(known), None) if known.kind == FileKind::Other => {
                    return refused(format!(
                        "rename {}, which is no file or directory",
                        from.path.display()
                    ));
                }
                (Some(known), None) => Kind::Rename {
                    from: from.clone(),
                    to: Box::new(to.clone()),
                    known: known.clone(),
                },
            }
        }
        Step::Delete {
            path,
            skip_if_missing,
        } => {
            let delete = |why| format!("delete {}, which {why}", path.display());
            match &names[path].stat {
                None if *skip_if_missing => return Ok(None),
                None => return refused(delete("is not there")),
                Some(stat) if stat.kind != FileKind::File => {
                    return refused(delete("is no regular file"));
                }
                Some(stat) if !stat.tells_apart() => {
                    return refused(delete("its host cannot tell from another file"));
                }
                Some(stat) => Kind::Delete {
                    name: names[path].clone(),
                    known: stat.clone(),
                },
            }
        }
    };
    for path in step.paths() {
        direct(&names[path])?;
    }
    Ok(Some(kind))
}

fn direct(name: &Name) -> Result<(), CmdError> {
    let Some(link) = &name.link else { return Ok(()) };
    let path = name.path.display();
    let why = if link == &name.path {
        format!("change {path}, which is a symbolic link")
    } else {
        format!("change {path}, but {} is a symbolic link", link.display())
    };
    Err(CmdError::user(format!("The server would {why}")))
}

/// Treat case variants as one path even when neither name exists yet.
pub(super) fn folded(path: impl AsRef<Path>) -> PathBuf {
    path.as_ref().to_string_lossy().to_lowercase().into()
}

enum Owner {
    Before(PathBuf),
    Made(usize),
}

struct Place<'a> {
    step: usize,
    path: &'a Path,
}

/// Both names of a case-only rename can share one key.
struct Places<'a>(FxHashMap<PathBuf, Vec<Place<'a>>>);

impl<'a> Places<'a> {
    fn of(steps: &'a [Step], names: &Names) -> Result<Self, StepError> {
        let mut places = Self(FxHashMap::default());
        let operations = steps.iter().enumerate().filter(|(_, step)| step.is_operation());
        let named = operations.flat_map(|(i, step)| step.paths().map(move |path| (i, path)));
        let named: Vec<(usize, &Path)> = named.collect();
        for &(i, path) in &named {
            let there = places.0.entry(folded(&names[path].real)).or_default();
            if there.iter().any(|place| place.step != i) {
                let twice = format!("The server names {} in two file operations", path.display());
                return Err((i, CmdError::user(twice)));
            }
            there.push(Place { step: i, path });
        }
        for (i, path) in named {
            let real = folded(&names[path].real);
            let around = real
                .ancestors()
                .skip(1)
                .find_map(|dir| places.0.get(dir)?.first());
            if let Some(around) = around {
                let nested = format!(
                    "The server names {} in a file operation, and {} inside it",
                    around.path.display(),
                    path.display()
                );
                return Err((i.max(around.step), CmdError::user(nested)));
            }
        }
        Ok(places)
    }

    fn touching(&self, path: &Path) -> Option<&[Place<'a>]> {
        let path = folded(path);
        path.ancestors()
            .find_map(|dir| self.0.get(dir))
            .map(Vec::as_slice)
    }

    /// Both names identify one file. Each edit must use the name valid at its step.
    fn owner(
        &self,
        i: usize,
        name: &Name,
        steps: &[Step],
        done: &[Option<usize>],
    ) -> Result<Owner, CmdError> {
        let path = &name.path;
        let another_name = |other: &Path| {
            Err(CmdError::user(format!(
                "The server uses two names for one path: {} and {}",
                path.display(),
                other.display()
            )))
        };
        let touching = self.touching(&name.real).or_else(|| self.touching(&name.file));
        let Some(places) = touching else {
            return Ok(Owner::Before(path.clone()));
        };
        // A link or a change of case can make another spelling refer to a different file after the move.
        let spelled = places
            .iter()
            .find_map(|place| Some((place, path.strip_prefix(place.path).ok()?)));
        let Some((place, rest)) = spelled else {
            return another_name(places.first().map_or(path, |place| place.path));
        };
        let Some(operation) = done[place.step] else {
            return Ok(Owner::Before(path.clone()));
        };
        let after = i > place.step;
        match &steps[place.step] {
            Step::Create { .. } if after && rest.as_os_str().is_empty() => Ok(Owner::Made(operation)),
            Step::Rename { from, to, .. } if after && place.path == to => {
                Ok(Owner::Before(below(from, rest)))
            }
            Step::Rename { from, .. } if !after && place.path == from => Ok(Owner::Before(path.clone())),
            Step::Delete { .. } if !after => Ok(Owner::Before(path.clone())),
            _ => Err(CmdError::user(
                "The server edits a file that is not there at that point",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use ned_lsp::lsp_types::{Position, Range as LspRange};
    use ned_platform::fs::FileId;

    use super::*;

    /// A trailing slash marks a directory and `NAME -> FILE` a link. `/other` is another file system.
    /// `coarse.rs` lacks identifying metadata.
    fn planned(steps: Vec<Step>, disk: &[&str]) -> Result<Plan, StepError> {
        let entry = |path: &Path| {
            disk.iter().find_map(|entry| {
                let (name, target) = entry.split_once(" -> ").unwrap_or((entry, entry));
                let kind = match (target == name, name.ends_with('/')) {
                    (false, _) => FileKind::Symlink,
                    (true, true) => FileKind::Dir,
                    (true, false) => FileKind::File,
                };
                (path == Path::new(name)).then(|| (kind, PathBuf::from(target)))
            })
        };
        let before = names_before(&steps);
        let paths = steps
            .iter()
            .flat_map(Step::paths)
            .chain(before.keys().map(PathBuf::as_path));
        let names = paths.map(|path| {
            let real = match path.strip_prefix("/link") {
                Ok(rest) => below(Path::new("/w"), rest),
                Err(_) => path.to_path_buf(),
            };
            let there = entry(&real);
            let id = FileId { dev: 1, ino: 1 };
            let itself = matches!(there, Some((FileKind::Symlink, _)));
            let name = Name {
                path: path.to_path_buf(),
                file: there
                    .as_ref()
                    .map_or_else(|| real.clone(), |(_, file)| file.clone()),
                stat: there.map(|(kind, _)| Stat {
                    kind,
                    id: (!path.ends_with("coarse.rs")).then_some(id),
                    ..Stat::default()
                }),
                link: if itself {
                    Some(path.to_path_buf())
                } else {
                    path.starts_with("/link").then(|| "/link".into())
                },
                device: Some(if path.starts_with("/other") { 2 } else { 1 }),
                real,
            };
            (path.to_path_buf(), name)
        });
        let names = names.collect();
        plan(steps, &names)
    }

    fn edit(path: &str, version: impl Into<Option<i32>>) -> Step {
        Step::Edit {
            path: path.into(),
            version: version.into(),
            edits: Arc::new(vec![TextEdit {
                range: LspRange::new(Position::new(0, 0), Position::new(0, 0)),
                new_text: "x".into(),
            }]),
        }
    }

    fn create(path: &str) -> Step {
        Step::Create {
            path: path.into(),
            skip_if_taken: false,
        }
    }

    fn rename(from: &str, to: &str) -> Step {
        Step::Rename {
            from: from.into(),
            to: to.into(),
            skip_if_taken: false,
        }
    }

    fn delete(path: &str) -> Step {
        Step::Delete {
            path: path.into(),
            skip_if_missing: false,
        }
    }

    fn or_skip(mut step: Step) -> Step {
        match &mut step {
            Step::Create {
                skip_if_taken: skip, ..
            }
            | Step::Rename {
                skip_if_taken: skip, ..
            }
            | Step::Delete {
                skip_if_missing: skip,
                ..
            } => *skip = true,
            Step::Edit { .. } | Step::Directory { .. } | Step::Placeholder { .. } => {}
        }
        step
    }

    fn refused(steps: Vec<Step>, disk: &[&str], step: usize, why: &str) {
        let Err((at, err)) = planned(steps, disk).map(drop) else {
            panic!("planned, but the step {step} is {why}");
        };
        assert!(err.to_string().contains(why), "{err}, not {why}");
        assert_eq!(at, step, "{err}");
    }

    fn files(plan: &Plan) -> Vec<(&str, &[usize])> {
        plan.files
            .iter()
            .map(|file| (file.path.to_str().expect("a name"), file.edits.as_slice()))
            .collect()
    }

    #[test]
    fn a_text_edit_under_either_name_of_a_moved_file_is_an_edit_of_that_file() {
        let steps = vec![
            edit("/w/a.rs", 1),
            rename("/w/a.rs", "/w/b.rs"),
            edit("/w/b.rs", 1),
            edit("/w/old/sub/c.rs", None),
            rename("/w/old", "/w/new"),
            edit("/w/new/sub/c.rs", 7),
        ];
        let plan = planned(steps, &["/w/a.rs", "/w/old/"]).unwrap();
        let expected: [(&str, &[usize]); 2] = [("/w/a.rs", &[0, 2]), ("/w/old/sub/c.rs", &[3, 5])];
        assert_eq!(files(&plan), expected);
        assert_eq!(plan.operations.len(), 2);
        refused(
            vec![rename("/w/old", "/w/new"), edit("/w/new/link.rs", None)],
            &["/w/old/", "/w/old/link.rs -> /w/target.rs"],
            1,
            "is a symbolic link",
        );
        for (steps, at) in [
            (vec![rename("/w/a.rs", "/w/b.rs"), edit("/w/a.rs", None)], 1),
            (vec![edit("/w/b.rs", None), rename("/w/a.rs", "/w/b.rs")], 0),
            (vec![rename("/w/old", "/w/new"), edit("/w/old/c.rs", None)], 1),
            (vec![edit("/w/new/c.rs", None), rename("/w/old", "/w/new")], 0),
        ] {
            refused(steps, &["/w/a.rs", "/w/old/"], at, "not there");
        }
    }

    #[test]
    fn a_created_file_gets_its_text_after_it_is_made() {
        let steps = vec![
            edit("/w/a.rs", 1),
            create("/w/new.rs"),
            edit("/w/new.rs", 0),
            edit("/w/new.rs", None),
        ];
        let plan = planned(steps, &["/w/a.rs"]).unwrap();
        assert_eq!(files(&plan), [("/w/a.rs", [0].as_slice())]);
        assert!(matches!(&plan.operations[0].kind, Kind::Create { edits, .. } if *edits == [2, 3]));
        for version in [-1, 1] {
            refused(
                vec![create("/w/new.rs"), edit("/w/new.rs", version)],
                &[],
                1,
                "another version",
            );
        }
        refused(
            vec![edit("/w/new.rs", None), create("/w/new.rs")],
            &[],
            0,
            "not there",
        );
        refused(
            vec![create("/w/new.rs"), edit("/w/new.rs/x", None)],
            &[],
            1,
            "not there",
        );
    }

    #[test]
    fn nothing_that_exists_is_replaced_and_no_directory_deleted() {
        let disk = &["/w/a.rs", "/w/b.rs", "/w/dir/", "/w/link.rs -> /w/a.rs"];
        refused(vec![create("/w/a.rs")], disk, 0, "which exists");
        refused(vec![create("/w/dir")], disk, 0, "which exists");
        refused(vec![rename("/w/a.rs", "/w/b.rs")], disk, 0, "which exists");
        refused(vec![rename("/w/gone.rs", "/w/c.rs")], disk, 0, "not there");
        refused(vec![delete("/w/gone.rs")], disk, 0, "not there");
        refused(vec![or_skip(delete("/w/dir"))], disk, 0, "no regular file");
        refused(vec![delete("/w/link.rs")], disk, 0, "no regular file");
    }

    #[test]
    fn an_operation_is_refused_where_it_could_touch_something_else() {
        let disk = &["/w/a.rs", "/w/coarse.rs", "/w/link.rs -> /w/a.rs"];
        let link = "is a symbolic link";
        refused(vec![rename("/w/link.rs", "/w/n.rs")], disk, 0, link);
        refused(vec![rename("/link/a.rs", "/link/n.rs")], disk, 0, link);
        refused(vec![rename("/w/a.rs", "/link/n.rs")], disk, 0, link);
        refused(vec![create("/link/n.rs")], disk, 0, link);
        refused(vec![delete("/link/a.rs")], disk, 0, link);
        assert!(planned(vec![or_skip(create("/w/link.rs"))], disk).is_ok());
        assert!(planned(vec![or_skip(delete("/link/gone.rs"))], disk).is_ok());
        let elsewhere = "another file system";
        refused(vec![rename("/w/a.rs", "/other/a.rs")], disk, 0, elsewhere);
        refused(vec![delete("/w/coarse.rs")], disk, 0, "cannot tell from another");
        assert!(planned(vec![rename("/w/coarse.rs", "/w/n.rs")], disk).is_ok());
    }

    #[test]
    fn a_file_made_and_deleted_again_stands_for_its_directory() {
        let changes = serde_json::json!({"documentChanges": [
            {"kind": "create", "uri": "file:///C:/w/new/.temp", "options": {"ignoreIfExists": true}},
            {"kind": "create", "uri": "file:///C:/w/kept.rs"},
            {"kind": "delete", "uri": "file:///C:/w/new/.temp"},
        ]});
        let steps = steps(serde_json::from_value(changes).expect("a workspace edit")).expect("steps");
        let placeholder = match &steps[0] {
            Step::Directory { placeholder } => placeholder.clone(),
            step => panic!("{step:?}"),
        };
        assert!(placeholder.ends_with("new/.temp") && steps[0].path().ends_with("new"));
        assert!(matches!(steps[1], Step::Create { .. }) && !steps[2].is_operation());

        let folded = || {
            let mut steps = vec![
                rename("/w/old/a.java", "/w/new/a.java"),
                create("/w/new/.temp"),
                delete("/w/new/.temp"),
            ];
            find_placeholders(&mut steps);
            steps
        };
        for disk in [&["/w/old/a.java"][..], &["/w/old/a.java", "/w/new/.temp"]] {
            let plan = planned(folded(), disk).unwrap();
            assert_eq!(plan.operations.len(), 2);
            assert!(
                matches!(&plan.operations[1].kind, Kind::Directory { path } if path == Path::new("/w/new"))
            );
            assert!(plan.steps[2].skipped);
        }
        let around = [folded(), vec![rename("/w/dir", "/w/new")]].concat();
        refused(around, &["/w/old/a.java", "/w/dir/"], 3, "inside it");
        let mut filled = vec![create("/w/n.rs"), edit("/w/n.rs", None), delete("/w/n.rs")];
        find_placeholders(&mut filled);
        refused(filled, &[], 2, "in two file operations");
    }

    #[test]
    fn each_path_is_named_by_one_operation_and_none_inside_another() {
        let disk = &["/w/a.rs", "/w/b.rs", "/w/old/", "/w/Dir/"];
        let twice = "in two file operations";
        refused(
            vec![create("/w/n.rs"), rename("/w/n.rs", "/w/m.rs")],
            disk,
            1,
            twice,
        );
        refused(
            vec![delete("/w/a.rs"), rename("/w/b.rs", "/w/a.rs")],
            disk,
            1,
            twice,
        );
        refused(vec![delete("/w/a.rs"), create("/link/a.rs")], disk, 1, twice);
        refused(
            vec![or_skip(create("/w/a.rs")), delete("/w/a.rs")],
            disk,
            1,
            twice,
        );
        refused(vec![create("/w/N.rs"), create("/w/n.rs")], &[], 1, twice);
        let inside = "inside it";
        refused(
            vec![rename("/w/old", "/w/new"), create("/w/new/x.rs")],
            disk,
            1,
            inside,
        );
        refused(
            vec![rename("/w/old/a.rs", "/w/x.rs"), rename("/w/old", "/w/new")],
            disk,
            1,
            inside,
        );
        refused(vec![rename("/w/old", "/w/old/sub")], disk, 0, inside);
        refused(
            vec![rename("/w/Dir", "/w/new"), delete("/w/dir/a.rs")],
            disk,
            1,
            inside,
        );
        assert!(planned(vec![rename("/w/old", "/w/new"), create("/w/new.rs")], disk).is_ok());
    }

    #[test]
    fn a_name_that_only_changes_its_case_is_free_where_the_disk_says_so() {
        let steps = || {
            vec![
                edit("/w/Foo.rs", 1),
                rename("/w/Foo.rs", "/w/foo.rs"),
                edit("/w/foo.rs", 1),
            ]
        };
        let plan = planned(steps(), &["/w/Foo.rs"]).unwrap();
        assert_eq!(files(&plan), [("/w/Foo.rs", [0, 2].as_slice())]);
        // Both spellings resolve here.
        refused(steps(), &["/w/Foo.rs", "/w/foo.rs"], 1, "which exists");
    }

    #[test]
    fn a_text_edit_spells_the_path_of_an_operation_as_the_operation_does() {
        let disk = &["/w/a.rs", "/w/old/", "/w/link.rs -> /w/a.rs"];
        let renamed = || rename("/w/a.rs", "/w/b.rs");
        let other = "two names for one path";
        refused(vec![edit("/link/a.rs", None), renamed()], disk, 0, other);
        refused(vec![renamed(), edit("/link/b.rs", None)], disk, 1, other);
        refused(vec![edit("/w/A.rs", None), renamed()], disk, 0, other);
        refused(vec![edit("/w/link.rs", None), renamed()], disk, 0, other);
        refused(
            vec![edit("/w/OLD/a.rs", None), rename("/w/old", "/w/new")],
            disk,
            0,
            other,
        );
        assert!(planned(vec![edit("/w/link.rs", None), create("/w/n.rs")], disk).is_ok());
        assert!(planned(vec![edit("/link/c.rs", None), renamed()], disk).is_ok());
    }
}
