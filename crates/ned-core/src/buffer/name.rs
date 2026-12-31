// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Disambiguate file and directory titles as a group using the shortest distinguishing
//! parents. Restore plain names when clashes disappear. Explicit names take precedence.
//! Terminals and agents keep their launch numbers.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ned_base::BufferId;

use crate::AsyncCx;
use crate::command::def::{CmdError, CmdResult};
use crate::editor::{Buffers, Editor};
use crate::prompt::{self, Asker};
use crate::registry::{RegisterError, Registrar};

/// Session placeholders reserve the same naming information before loading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NameBase {
    pub(crate) title: Arc<str>,
    pub(crate) parent: PathBuf,
}

pub fn path_title(buffer: &crate::buffer::Buffer) -> Option<&str> {
    buffer.ext.get::<NameBase>().map(|name| name.title.as_ref())
}

/// Reclaim this title once it becomes free.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedName(pub Arc<str>);

/// The name to restore on empty input. Sessions keep their original number even after a rename.
#[derive(Clone, Debug)]
pub(crate) struct Automatic {
    pub name: Arc<str>,
    pub derived: bool,
    /// A listing rejoins the naming group of its visited path on reset.
    pub parent: Option<PathBuf>,
}

/// Preserve explicit renames while the launch project is still being discovered.
pub(crate) struct PendingName {
    pub explicit: bool,
}

/// A list's resolver for rows whose owner cannot be read directly from a buffer target.
pub struct RenameRow(pub fn(&Editor, ned_base::ViewId, BufferId) -> Result<BufferId, CmdError>);

/// A name that tracks another buffer, such as a review or a transcript.
pub struct Related {
    pub owner: BufferId,
    pub prefix: String,
    pub suffix: &'static str,
}

pub(crate) fn follow(ed: &mut Editor, owner: BufferId, name: &str) {
    let titles: Vec<_> = ed
        .buffers
        .iter()
        .filter_map(|(id, b)| {
            let title = b.ext.get::<Related>()?;
            (title.owner == owner).then(|| (id, format!("{}{name}{}", title.prefix, title.suffix)))
        })
        .collect();
    for (id, title) in titles {
        if let Some(auto) = ed.buffers.get_mut(id).and_then(|b| b.ext.get_mut::<Automatic>()) {
            auto.name = title.into();
        } else {
            ed.buffers.give_name(id, &title, true);
        }
    }
}

/// The visited path, also available before a restored file has been read.
pub fn file_path(buffer: &super::Buffer) -> Option<&Path> {
    buffer
        .file
        .as_ref()
        .map(|f| f.path.as_path())
        .or_else(|| crate::session::restore::placeholder_file(buffer))
}

fn check(ed: &Editor, id: BufferId, name: &str) -> CmdResult {
    let b = ed
        .buffers
        .get(id)
        .ok_or_else(|| CmdError::user("The buffer is gone"))?;
    let name = if name.is_empty() {
        let Some(auto) = b
            .ext
            .get::<Automatic>()
            .filter(|a| !a.derived && a.parent.is_none() && file_path(b).is_none())
        else {
            // File and listing names are computed as a group by uniquify and rename_derived.
            return Ok(());
        };
        &*auto.name
    } else {
        name
    };
    if ed.buffers.reserved(name) {
        return Err(CmdError::user(format!("‘{name}’ is taken by an external agent")));
    }
    if let Some(other) = ed
        .buffers
        .by_name(name)
        .filter(|&b| b != id)
        .and_then(|b| ed.buffers.get(b))
    {
        let owner = other
            .file
            .as_ref()
            .and_then(|f| f.path.file_name())
            .map(|n| n.to_string_lossy())
            .or_else(|| other.ext.get::<Automatic>().map(|a| (&*a.name).into()))
            .unwrap_or_else(|| (&*other.props.kind).into());
        return Err(CmdError::user(format!("‘{name}’ is taken by {owner}")));
    }
    Ok(())
}

/// Rename a buffer, or return it to automatic naming on empty input.
pub fn rename(ed: &mut Editor, id: BufferId, input: &str) -> Result<Arc<str>, CmdError> {
    let name = prompt::clean_name(input)?;
    check(ed, id, name)?;
    let gone = || CmdError::user("The buffer is gone");
    let b = ed.buffers.get_mut(id).ok_or_else(gone)?;
    let old = b.name().clone();
    if let Some(pending) = b.ext.get_mut::<PendingName>() {
        pending.explicit = !name.is_empty();
    }
    if name.is_empty() {
        if let Some(path) = file_path(b).map(Path::to_owned) {
            ed.buffers.name_from_path(id, &file_name(&path), &path);
        } else if let Some(auto) = b.ext.get::<Automatic>().cloned() {
            if let Some(parent) = auto.parent {
                ed.buffers.name_from_parent(id, &auto.name, &parent);
            } else if auto.derived {
                b.ext.remove::<Automatic>();
                ed.buffers.rename_derived(id, &auto.name);
            } else {
                if b.ext.get::<Related>().is_some() {
                    b.ext.remove::<Automatic>();
                }
                ed.buffers.give_name(id, &auto.name, true);
            }
        }
    } else if *old != *name {
        if b.ext.get::<Automatic>().is_none() {
            let derived = b.ext.get::<DerivedName>();
            let base = b.ext.get::<NameBase>();
            b.ext.insert(Automatic {
                name: base
                    .map(|base| base.title.clone())
                    .or_else(|| derived.map(|d| d.0.clone()))
                    .unwrap_or_else(|| old.clone()),
                derived: derived.is_some(),
                parent: base.map(|base| base.parent.clone()),
            });
        }
        ed.buffers.rename(id, name);
    }
    Ok(ed.buffers.get(id).ok_or_else(gone)?.name().clone())
}

pub async fn ask_rename(core: &AsyncCx, asker: Asker, id: BufferId) -> CmdResult {
    let old = core
        .read(|r| r.editor().buffers.get(id).map(|b| b.name().clone()))?
        .ok_or_else(|| CmdError::user("The buffer is gone"))?;
    let answer =
        prompt::ask_name_for(core, asker, &old, Some(id), move |ed, name| check(ed, id, name)).await?;
    core.update(|cx| rename(cx.editor(), id, &answer).map(drop))?
}

pub fn file_name(path: &Path) -> Cow<'_, str> {
    path.file_name()
        .map_or_else(|| ned_platform::path::shown(path), |name| name.to_string_lossy())
}

const CONTEXT: &str = " — ";

pub fn without_suffix(name: &str) -> &str {
    split_counter(name)
        .map(|(base, _)| base)
        .or_else(|| split_context(name).map(|(base, _)| base))
        .unwrap_or(name)
}

pub fn split_context(name: &str) -> Option<(&str, &str)> {
    let (base, dirs) = name.rsplit_once(CONTEXT)?;
    (!base.is_empty() && dirs.ends_with('/')).then_some((base, dirs))
}

/// Unnumbered names count as 1.
pub fn counter(name: &str) -> u64 {
    split_counter(name).map_or(1, |(_, n)| n)
}

fn split_counter(name: &str) -> Option<(&str, u64)> {
    let (base, n) = name.strip_suffix('>')?.rsplit_once('<')?;
    let n = n.parse::<u64>().ok().filter(|n| *n >= 2)?;
    (!base.is_empty()).then_some((base, n))
}

pub fn unique_name(base: &str, taken: impl Fn(&str) -> bool) -> Arc<str> {
    if !taken(base) {
        return Arc::from(base);
    }
    numbered(base, taken)
}

fn numbered(base: &str, taken: impl Fn(&str) -> bool) -> Arc<str> {
    (2_u64..)
        .map(|n| format!("{base}<{n}>"))
        .find(|candidate| !taken(candidate))
        .map_or_else(|| Arc::from(base), Arc::from)
}

/// Use the shortest unique directory suffix, then fall back to numbering.
pub fn unique_name_in(
    base: &str,
    dir: &Path,
    others: &[Vec<String>],
    taken: impl Fn(&str) -> bool,
) -> Arc<str> {
    if !taken(base) {
        return Arc::from(base);
    }
    let dir = components(dir);
    (1..=dir.len())
        .map(|depth| &dir[dir.len() - depth..])
        .find(|tail| others.iter().all(|other| !other.ends_with(tail)))
        .map(|tail| format!("{base}{CONTEXT}{}/", tail.join("/")))
        .filter(|name| !taken(name))
        .map_or_else(|| numbered(base, &taken), Arc::from)
}

pub fn uniquify(buffers: &mut Buffers, base: &str) {
    let mut group: Vec<(BufferId, Vec<String>)> = buffers
        .iter()
        .filter_map(|(id, b)| {
            let managed = b.ext.get::<NameBase>()?;
            (managed.title.as_ref() == base).then(|| (id, parent_parts(&managed.parent)))
        })
        .collect();
    if group.is_empty() {
        return;
    }
    strip_common_suffix(&mut group);
    let taken_by_others = |name: &str| {
        buffers.reserved(name)
            || buffers
                .by_name(name)
                .and_then(|id| buffers.get(id))
                .is_some_and(|buffer| path_title(buffer) != Some(base))
    };
    let mut names = Vec::with_capacity(group.len());
    rationalize(base, group, 0, &taken_by_others, &mut names);
    buffers.rename_all(&names);
}

pub(crate) fn components(dir: &Path) -> Vec<String> {
    dir.components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// Keep the root to distinguish identically nested files on different drives.
fn parent_parts(dir: &Path) -> Vec<String> {
    let root = match dir.components().next() {
        Some(Component::Prefix(prefix)) => {
            ned_platform::path::shown(Path::new(prefix.as_os_str())).into_owned()
        }
        _ => String::new(),
    };
    let mut parts = vec![root];
    parts.extend(components(dir));
    parts
}

fn strip_common_suffix(group: &mut [(BufferId, Vec<String>)]) {
    if group.len() < 2 {
        return;
    }
    while let Some(last) = group[0].1.last() {
        if !group.iter().all(|(_, dir)| dir.last() == Some(last)) {
            return;
        }
        for (_, dir) in group.iter_mut() {
            dir.pop();
        }
    }
}

/// Add parent directories only for names that still clash, including outside the group.
fn rationalize(
    base: &str,
    group: Vec<(BufferId, Vec<String>)>,
    depth: usize,
    taken_by_others: &impl Fn(&str) -> bool,
    names: &mut Vec<(BufferId, Arc<str>)>,
) {
    let mut proposals: Vec<(String, bool, (BufferId, Vec<String>))> = group
        .into_iter()
        .map(|member| {
            let (name, deeper) = proposed(base, &member.1, depth);
            (name, deeper, member)
        })
        .collect();
    proposals.sort_by(|a, b| a.0.cmp(&b.0));
    let mut rest = proposals.into_iter().peekable();
    while let Some((name, deeper, member)) = rest.next() {
        let mut same = vec![member];
        let mut resolvable = deeper;
        while let Some((_, also, next)) = rest.next_if(|(other, ..)| *other == name) {
            resolvable |= also;
            same.push(next);
        }
        // A placeholder and the visit replacing it can briefly share a path. Going deeper
        // cannot distinguish them, and the placeholder should keep its name while the visit loads.
        let distinct = same.windows(2).any(|pair| pair[0].1 != pair[1].1);
        if resolvable && (distinct || taken_by_others(&name)) {
            rationalize(base, same, depth + 1, taken_by_others, names);
        } else {
            names.extend(same.into_iter().map(|(id, _)| (id, Arc::from(name.as_str()))));
        }
    }
}

/// The bool indicates whether adding a parent could change the name.
fn proposed(base: &str, dir: &[String], depth: usize) -> (String, bool) {
    if depth == 0 {
        return (base.to_owned(), true);
    }
    let start = dir.len().saturating_sub(depth);
    // When the suffix reaches the outermost directory, show its root too (e.g. `/etc/`).
    let start = if start == 1 { 0 } else { start };
    (format!("{base}{CONTEXT}{}/", dir[start..].join("/")), start > 0)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names_of(base: &str, dirs: &[&str], taken: &[&str]) -> Vec<String> {
        let mut group: Vec<(BufferId, Vec<String>)> = dirs
            .iter()
            .enumerate()
            .map(|(i, dir)| {
                let id = BufferId::from(slotmap::KeyData::from_ffi(u64::try_from(i).expect("few") + 1));
                (id, parent_parts(Path::new(dir)))
            })
            .collect();
        let order: Vec<BufferId> = group.iter().map(|(id, _)| *id).collect();
        strip_common_suffix(&mut group);
        let mut names = Vec::new();
        rationalize(base, group, 0, &|name: &str| taken.contains(&name), &mut names);
        order
            .iter()
            .map(|id| {
                let (_, name) = names.iter().find(|(named, _)| named == id).expect("named");
                name.to_string()
            })
            .collect()
    }

    #[test]
    fn clashing_files_are_told_apart_by_their_directories() {
        assert_eq!(names_of("main.rs", &["/p/src"], &[]), ["main.rs"]);
        assert_eq!(
            names_of("main.rs", &["/p/src", "/p/tests"], &[]),
            ["main.rs — src/", "main.rs — tests/"]
        );
        assert_eq!(
            names_of("x", &["/p/a/src", "/p/b/src"], &[]),
            ["x — a/", "x — b/"],
            "a directory both end with is left out"
        );
        assert_eq!(
            names_of("mod.rs", &["/p/a/x/m", "/p/b/x/m", "/p/c/y/m"], &[]),
            ["mod.rs — a/x/", "mod.rs — b/x/", "mod.rs — y/"],
            "only the clashing ones go deeper"
        );
        assert_eq!(
            names_of("hosts", &["/etc", "/home/u/etc"], &[]),
            ["hosts — /", "hosts — u/"],
            "as Emacs: nothing is left of the root's directory once the common one is stripped"
        );
        assert_eq!(
            names_of("x", &["/a/b", "/c/a/b", "/d/b"], &[]),
            ["x — /a/", "x — a/", "x — /d/"],
            "the root shows as a leading /"
        );
        assert_eq!(
            names_of("main.rs", &["/p/src"], &["main.rs"]),
            ["main.rs — src/"],
            "a buffer of that name that visits no file"
        );
    }
}
