// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::CancelToken;
use ned_core::command::{ArgSpec, ArgValue, Args};
use ned_core::files::save;
use ned_core::prompt::{Asker, ask};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, CmdResult, Invocation};
use ned_git::RepoHandle;
use ned_git::parse::quoted_path::RepoPath;
use ned_git::repo::class::Classes;
use ned_platform::path::{Style, is_absolute_in};
use ned_proc::ChildContext;
use tokio_util::bytes::Bytes;

use crate::extras::child_var;
use crate::menus::{self, choose, repository, run_git};
use crate::sections;
use crate::suffixes::register;

fn patterns(paths: &[Vec<u8>]) -> Vec<String> {
    let mut sorted: Vec<_> = paths.iter().map(Vec::as_slice).collect();
    sorted.sort_unstable();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut offer = |pattern: Vec<u8>| {
        // An ignore file has one pattern per line, with no escape for a literal newline.
        if pattern.contains(&b'\n') {
            return;
        }
        let label = RepoPath::from_bytes(&pattern).label().into_owned();
        if seen.insert(label.clone()) {
            out.push(label);
        }
    };
    for path in sorted {
        offer([b"/".as_slice(), path].concat());
        let start = path.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        if let Some(ext) = extension(&path[start..]) {
            offer([b"/", &path[..start], b"*.", ext].concat());
            offer([b"*.".as_slice(), ext].concat());
        }
    }
    out
}

fn extension(name: &[u8]) -> Option<&[u8]> {
    let dot = name.iter().rposition(|&b| b == b'.')?;
    (dot > 0 && dot + 1 < name.len()).then(|| &name[dot + 1..])
}

fn default_pattern(file: &[u8]) -> Option<String> {
    if file.is_empty() || file.contains(&b'\n') {
        return None;
    }
    let anchored = RepoPath::from_bytes(&[b"/".as_slice(), file].concat())
        .label()
        .into_owned();
    Some(anchored)
}

async fn read_pattern(
    core: &AsyncCx,
    inv: &Invocation,
    repo: &RepoHandle,
    shared_dir: Option<&RepoPath>,
) -> Result<Vec<u8>, CmdError> {
    let root = RepoPath::from("");
    let dir = shared_dir.unwrap_or(&root);
    let list = async |directories| {
        let mut args: Vec<std::ffi::OsString> = ["ls-files", "-z", "--others", "--exclude-standard"]
            .map(Into::into)
            .into();
        if directories {
            args.extend(["--directory".into(), "--no-empty-directory".into()]);
        }
        if !dir.as_bytes().is_empty() {
            args.extend(["--".into(), dir.to_os_string()]);
        }
        menus::read_git_bytes(repo, &args).await
    };
    let (files, dirs) = (list(false).await?, list(true).await?);
    let strip = |p: &[u8]| {
        let name = if dir.as_bytes().is_empty() {
            p
        } else {
            p.strip_prefix(dir.as_bytes())?.strip_prefix(b"/")?
        };
        (shared_dir.is_none() || name != b".gitignore").then(|| name.to_vec())
    };
    let paths: Vec<_> = files
        .split(|&b| b == 0)
        .chain(dirs.split(|&b| b == 0).filter(|p| p.ends_with(b"/")))
        .filter_map(strip)
        .filter(|p| !p.is_empty())
        .collect();
    let offered = patterns(&paths);
    let point = crate::point::AtPoint::read(core, inv)?;
    let top = &repo.paths().worktree;
    let default = point
        .relative_file(top)
        .or_else(|| {
            let directory = crate::point::relative_path(point.directory.as_ref()?, top)?;
            Some(RepoPath::from_bytes(&[directory.as_bytes(), b"/"].concat()))
        })
        .and_then(|f| strip(f.as_bytes()))
        .and_then(|f| default_pattern(&f));
    let chosen = choose(
        core,
        inv,
        "File or pattern to ignore",
        &offered,
        default.as_deref(),
        false,
    )
    .await?;
    let at_point = default.as_ref() == Some(&chosen);
    if !at_point && !offered.contains(&chosen) {
        return Ok(chosen.into_bytes());
    }
    let rule = ned_git::parse::quoted_path::decode(chosen.as_bytes());
    let exact = rule
        .strip_prefix(b"/")
        .is_some_and(|name| paths.iter().any(|p| p.as_slice() == name));
    Ok(escape_suggestion(&rule, at_point || exact))
}

/// Only the leading star in a generated extension glob is an operator.
fn escape_suggestion(rule: &[u8], exact: bool) -> Vec<u8> {
    let basename = rule.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
    let mut line = Vec::with_capacity(rule.len());
    for (i, &byte) in rule.iter().enumerate() {
        if matches!(byte, b'\\' | b'[' | b'?')
            || byte == b' ' && i + 1 == rule.len()
            || byte == b'*' && (exact || i != basename)
        {
            line.push(b'\\');
        }
        line.push(byte);
    }
    line
}

async fn append_rule(core: &AsyncCx, file: save::FileEdit<'_>, rule: &[u8]) -> CmdResult {
    file.apply(core, |bytes| {
        let mut text = bytes.to_vec();
        if text.last().is_some_and(|b| *b != b'\n') {
            text.push(b'\n');
        }
        text.extend_from_slice(rule);
        text.push(b'\n');
        Ok((Some(Bytes::from(text)), ()))
    })
    .await
}

async fn add_rule(core: &AsyncCx, repo: &RepoHandle, file: &Path, rule: &[u8], stage: bool) -> CmdResult {
    let staged = stage
        .then(|| crate::suffixes::git_path(&repo.paths().worktree, file))
        .transpose()?;
    append_rule(core, save::FileEdit::read(core, file).await?, rule).await?;
    if let Some(path) = staged {
        run_git(
            core,
            repo,
            Classes::INDEX,
            &["add".into(), "--force".into(), "--".into(), path],
        )
        .await?;
    }
    core.update(|_| sections::rescan(repo, ned_git::Scopes::STATUS_BUFFER))?;
    Ok(())
}

async fn in_topdir(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let rule = read_pattern(&core, &inv, &repo, Some(&RepoPath::from(""))).await?;
    let file = repo.paths().worktree.join(".gitignore");
    add_rule(&core, &repo, &file, &rule, true).await
}

async fn in_subdir(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let spec = ArgSpec::File {
        prompt: Arc::from("Limit rule to files in: "),
        must_exist: true,
        dir_only: true,
    };
    let ArgValue::Path(dir) = ask(&core, Asker::of(&inv), &spec, None).await? else {
        return Err(CmdError::user("No directory given"));
    };
    let top = repo.paths().worktree.clone();
    let rel = crate::point::relative_path(&dir, &top)
        .ok_or_else(|| CmdError::user(format!("{} isn't inside the repository", dir.display())))?;
    let rule = read_pattern(&core, &inv, &repo, Some(&rel)).await?;
    add_rule(&core, &repo, &dir.join(".gitignore"), &rule, true).await
}

/// All worktrees share `info/exclude`.
async fn in_gitdir(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let rule = read_pattern(&core, &inv, &repo, None).await?;
    let file = repo.paths().common_dir.join("info").join("exclude");
    add_rule(&core, &repo, &file, &rule, false).await
}

/// A host expands its own `~`.
fn excludes_file(top: &Path, path: &str, home: impl FnOnce() -> Option<PathBuf>) -> PathBuf {
    if let Some(host) = ned_platform::fs::ssh::RemoteName::parse(top) {
        let path = ned_platform::remote::names::host_path_of_bytes(path.as_bytes());
        return host.with_path(&path).to_path();
    }
    ned_platform::path::expand_tilde_in(path.as_ref(), home().as_deref(), ned_platform::path::Style::HOST)
        .into_owned()
}

async fn on_system(core: AsyncCx, inv: Invocation, _args: Args) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    // Both user config files and their includes count. Local overrides belong to this repository.
    let out = menus::read_git_bytes(&repo, &["config", "-z", "--show-scope", "--list"]).await?;
    let mut fields = out.split(|&b| b == 0);
    let mut global = None;
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        if scope == b"global"
            && let Some(path) = entry.strip_prefix(b"core.excludesfile\n")
        {
            global = std::str::from_utf8(path).ok();
        }
    }
    let top = &repo.paths().worktree;
    let remote = ned_git::remote::is_remote(top);
    let var = |key| child_var(&core, ChildContext::Git, key).map(PathBuf::from);
    let home = || var("HOME").or_else(ned_platform::dirs::home);
    // A relative path is specific to each worktree and has no shared destination.
    let style = if remote { Style::Unix } else { Style::HOST };
    let file = if let Some(path) = global.filter(|p| p.starts_with("~/") || is_absolute_in(p, style)) {
        excludes_file(top, path, home)
    } else if !remote && let Some(dir) = var("XDG_CONFIG_HOME").filter(|d| d.is_absolute()) {
        dir.join("git/ignore")
    } else {
        excludes_file(top, "~/.config/git/ignore", home)
    };
    let rule = read_pattern(&core, &inv, &repo, None).await?;
    add_rule(&core, &repo, &file, &rule, false).await
}

/// In `git ls-files -v`, `S` means skip-worktree and lowercase means assume-unchanged.
fn tagged_file(entry: &[u8], tags: fn(char) -> bool, without: bool) -> Option<RepoPath> {
    let [tag, b' ', path @ ..] = entry else {
        return None;
    };
    (tags(char::from(*tag)) != without).then(|| RepoPath::from_bytes(path))
}

/// The full index can exceed the capture limit even with no skipped files.
pub(crate) async fn skipped(repo: &RepoHandle, dir: Option<&OsStr>) -> Result<Vec<RepoPath>, CmdError> {
    let args = dir
        .into_iter()
        .flat_map(|path| [OsStr::new("-C"), path])
        .chain(["ls-files", "-v", "-z"].map(OsStr::new));
    let inv = ned_git::cli::Invocation::read(args);
    let mut listing = crate::listing::Listing::start(repo, inv, 0, CancelToken::detached());
    let mut paths = Vec::new();
    while let Some(records) = listing.next().await? {
        paths.extend(
            records
                .iter()
                .filter_map(|entry| tagged_file(entry, skipped_tag, false)),
        );
    }
    Ok(paths)
}

pub(crate) fn skipped_tag(tag: char) -> bool {
    skip_worktree_tag(tag) || assume_unchanged_tag(tag)
}

async fn update_index(
    core: AsyncCx,
    inv: Invocation,
    prompt: &str,
    flag: &str,
    tags: fn(char) -> bool,
    without: bool,
) -> CmdResult {
    let repo = repository(&core, &inv).await?;
    let out = menus::read_git_bytes(&repo, &["ls-files", "-v", "-z"]).await?;
    let candidates: Vec<_> = out
        .split(|&b| b == 0)
        .filter_map(|entry| tagged_file(entry, tags, without))
        .collect();
    if candidates.is_empty() {
        return Err(CmdError::user("No file to choose from"));
    }
    let point = crate::point::AtPoint::read(&core, &inv)?.relative_file(&repo.paths().worktree);
    let file = crate::pickers::choose_file(&core, &inv, prompt, candidates, point.as_ref()).await?;
    run_git(
        &core,
        &repo,
        Classes::INDEX,
        &[
            "update-index".into(),
            flag.into(),
            "--".into(),
            file.to_os_string(),
        ],
    )
    .await
    .map(drop)
}

fn skip_worktree_tag(tag: char) -> bool {
    matches!(tag, 'S' | 's')
}

fn assume_unchanged_tag(tag: char) -> bool {
    tag.is_ascii_lowercase()
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    register(
        reg,
        &[
            (
                "git.gitignore",
                "Show the gitignore menu: ignore files in .gitignore, .git/info/exclude or globally.",
                |c, i, _| Box::pin(async move { menus::open(&c, &i, "git.gitignore").await }),
            ),
            (
                "git.gitignore_topdir",
                "Ignore a file or pattern in the top level's .gitignore, staging it. The ignore pattern defaults \
             to the file at point.",
                |c, i, a| Box::pin(in_topdir(c, i, a)),
            ),
            (
                "git.gitignore_subdir",
                "Ignore a file or pattern in a subdirectory's .gitignore, staging it. The ignore pattern defaults \
             to the file at point.",
                |c, i, a| Box::pin(in_subdir(c, i, a)),
            ),
            (
                "git.gitignore_gitdir",
                "Ignore a file or pattern privately, in .git/info/exclude. The ignore pattern defaults to the \
             file at point.",
                |c, i, a| Box::pin(in_gitdir(c, i, a)),
            ),
            (
                "git.gitignore_global",
                "Ignore a file or pattern in every repository, in core.excludesFile. The ignore pattern defaults \
             to the file at point.",
                |c, i, a| Box::pin(on_system(c, i, a)),
            ),
            (
                "git.skip_worktree",
                "Mark a tracked file to skip the work tree (git update-index --skip-worktree). The file defaults \
             to the file at point.",
                |c, i, _| {
                    Box::pin(update_index(
                        c,
                        i,
                        "Skip worktree for",
                        "--skip-worktree",
                        skip_worktree_tag,
                        true,
                    ))
                },
            ),
            (
                "git.no_skip_worktree",
                "Unmark a file that skips the work tree. The file defaults to the file at point.",
                |c, i, _| {
                    Box::pin(update_index(
                        c,
                        i,
                        "Do not skip worktree for",
                        "--no-skip-worktree",
                        skip_worktree_tag,
                        false,
                    ))
                },
            ),
            (
                "git.assume_unchanged",
                "Mark a tracked file to be assumed unchanged (git update-index --assume-unchanged). The file \
             defaults to the file at point.",
                |c, i, _| {
                    Box::pin(update_index(
                        c,
                        i,
                        "Assume file to be unchanged",
                        "--assume-unchanged",
                        assume_unchanged_tag,
                        true,
                    ))
                },
            ),
            (
                "git.no_assume_unchanged",
                "Unmark a file assumed unchanged. The file defaults to the file at point.",
                |c, i, _| {
                    Box::pin(update_index(
                        c,
                        i,
                        "Do not assume file to be unchanged",
                        "--no-assume-unchanged",
                        assume_unchanged_tag,
                        false,
                    ))
                },
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_assumed_unchanged_file_can_also_skip_the_worktree() {
        assert!(tagged_file(b"s base", skip_worktree_tag, false).is_some());
        assert!(tagged_file(b"s base", skip_worktree_tag, true).is_none());
        assert!(tagged_file(b"s base", assume_unchanged_tag, false).is_some());
    }

    #[test]
    fn exact_names_and_extension_globs_escape_only_the_literal_parts() {
        assert_eq!(escape_suggestion(b"/out[1].log", true), br"/out\[1].log");
        assert_eq!(escape_suggestion(b"/d?/*.t*", false), br"/d\?/*.t\*");
        assert_eq!(escape_suggestion(b"/*.t*", true), br"/\*.t\*");
    }

    #[test]
    fn a_rule_follows_the_latest_contents_of_the_ignore_file() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.fixture().write(".gitignore", "old\n").unwrap();
        let path = h.path(".gitignore");
        h.run("ignore", |core| async move {
            let file = save::FileEdit::read(&core, &path).await.unwrap();
            core.services()
                .vfs
                .save(
                    &path,
                    Bytes::from_static(b"new"),
                    &ned_platform::fs::SaveRequest::default(),
                )
                .await
                .unwrap();
            append_rule(&core, file, b"*.o").await.unwrap();
        })
        .expect("rule added");
        assert_eq!(h.fixture().read(".gitignore").as_deref(), Some("new\n*.o\n"));
    }

    #[test]
    fn the_global_ignore_file_belongs_to_the_repository_host() {
        let file = |top: &str, path| excludes_file(Path::new(top), path, || Some("/local".into()));
        assert_eq!(file("/repo", "~/x"), Path::new("/local/x"));
        assert_eq!(file("/repo", "/abs"), Path::new("/abs"));
        assert_eq!(file("/ssh:h:/repo", "~/x"), Path::new("/ssh:h:~/x"));
        assert_eq!(file("/ssh:h:/repo", "/abs"), Path::new("/ssh:h:/abs"));
    }
}
