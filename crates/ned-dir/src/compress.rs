// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The format tables are ported from GNU Emacs's lisp/dired-aux.el (Emacs 31.1, GPL-3.0-or-later;
//! docs/legal/THIRD_PARTY.d/editor-ports.md).
//!
//! Pass names as native arguments or file lists to keep them out of shell code.
//! Queue each `dir.compress` file separately so progress counts files and failures name the file.
//! `dir.compress_to` queues one archive and leaves overwrite confirmation to the queue.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::LocalBoxFuture;
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Invocation, StaticPlace};
use ned_core::prompt::{Asker, ask, ask_file_in};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};

use crate::archive::{self, Format, member::Directory};
use crate::attrs::Tools;
use crate::buffer::{self, expand};
use crate::listing::Entry;
use crate::marks;
use crate::ops::{self, Item, ItemResult, Kind, Op};
use ned_platform::fs::transfer::Destination;
use ned_platform::fs::{FileKind, Stat, ssh};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Directory,
    Gzip { keep: bool },
    Expand(&'static str),
    Unpack(Format),
}

impl Rule {
    fn compresses(self) -> bool {
        matches!(self, Self::Directory | Self::Gzip { .. })
    }
}

/// Suffix, replacement and operation. Compressed tar archives expand in the listing's
/// directory. Zip and 7z each get their own subdirectory.
const UNCOMPRESS: &[(&str, &str, Rule)] = &[
    (".tar.gz", "", Rule::Unpack(Format::TarGz)),
    (".tar.xz", "", Rule::Unpack(Format::Program)),
    (".tgz", "", Rule::Unpack(Format::TarGz)),
    (".gz", "", Rule::Expand("gzip -d")),
    (".lz", "", Rule::Expand("lzip -d")),
    (".Z", "", Rule::Expand("uncompress")),
    (".z", "", Rule::Expand("gzip -d")),
    (".dz", "", Rule::Expand("dictunzip")),
    (".tbz", ".tar", Rule::Expand("bunzip2")),
    (".bz2", "", Rule::Expand("bunzip2")),
    (".xz", "", Rule::Expand("unxz")),
    (".zip", "", Rule::Unpack(Format::Zip)),
    (".tar.zst", "", Rule::Unpack(Format::TarZst)),
    (".tzst", "", Rule::Unpack(Format::TarZst)),
    (".zst", "", Rule::Expand("unzstd --rm")),
    (".7z", "", Rule::Unpack(Format::Program)),
    (".tar", ".tgz", Rule::Gzip { keep: true }),
];

const ARCHIVES: &[(&str, &str)] = &[
    (".tar.gz", "tar -cf - %i | gzip -c9 > %o"),
    (".tar.bz2", "tar -cf - %i | bzip2 -c9 > %o"),
    (".tar.xz", "tar -cf - %i | xz -c9 > %o"),
    (".tar.zst", "tar -cf - %i | zstd -19 -o %o"),
    (".tar.lz", "tar -cf - %i | lzip -c9 > %o"),
    (".tar.lzo", "tar -cf - %i | lzop -c9 > %o"),
    (".zip", "zip %o -r --filesync %i"),
    (".pax", "pax -wf %o %i"),
];

/// Must match the first entry in [`ARCHIVES`].
const DIRECTORY_SUFFIX: &str = ".tar.gz";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    rule: Rule,
    pub result: PathBuf,
    pub compresses: bool,
}

/// Keep a leading dash out of the program's options.
fn argument(name: &OsStr) -> OsString {
    if name.as_encoded_bytes().starts_with(b"-") {
        let mut arg = OsString::from("./");
        arg.push(name);
        arg
    } else {
        name.into()
    }
}

pub fn step(path: &Path, is_dir: bool) -> Step {
    let name = path.file_name().unwrap_or_default();
    let mut result = name.to_owned();
    let rule = if is_dir {
        result.push(DIRECTORY_SUFFIX);
        Rule::Directory
    } else if let Some(&(suffix, replace, rule)) = UNCOMPRESS
        .iter()
        .find(|(suffix, _, _)| name.as_encoded_bytes().ends_with(suffix.as_bytes()))
    {
        // Strip complete extensions, including both parts of .tar.gz. A leading dot alone
        // isn't an extension to Path, but the compression rules also accept ".gz".
        for _ in suffix.matches('.') {
            let stem = Path::new(&result).file_stem().unwrap_or_default();
            result = if stem == result {
                OsString::new()
            } else {
                stem.to_owned()
            };
        }
        result.push(replace);
        rule
    } else {
        result.push(".gz");
        Rule::Gzip { keep: false }
    };
    Step {
        rule,
        result: path.with_file_name(result),
        compresses: rule.compresses(),
    }
}

fn archive_line(archive: &Path, file_list: bool) -> Option<String> {
    let name = archive.as_os_str().as_encoded_bytes();
    let (suffix, template) = ARCHIVES
        .iter()
        .find(|(suffix, _)| name.ends_with(suffix.as_bytes()))?;
    let inputs = match (*suffix, file_list) {
        (_, false) => r#""$@""#,
        (".zip", true) => "-@",
        (".pax", true) => "",
        (_, true) => "--null -T -",
    };
    let template = if *suffix == ".zip" && (!ned_platform::RUNNING_ON_WINDOWS || ssh::is_remote(archive)) {
        "zip %o -ry --filesync %i"
    } else {
        template
    };
    let command = template.replace("%i", inputs).replace("%o", r#""$out""#);
    // A POSIX pipeline only reports its last exit status. Check both programs before publication.
    let line = match command.split_once(" | ") {
        Some((tar, compressor)) => format!(r#"({tar} && : > "$ok") | {compressor} && test -f "$ok""#),
        None => command,
    };
    Some(format!("out=$1; ok=$2; shift 2; {line}"))
}

#[derive(Clone, Debug)]
pub struct FilePlan {
    source: Arc<Entry>,
    rule: Rule,
    destination: Option<Arc<Destination>>,
}

impl FilePlan {
    pub(crate) fn compresses(&self) -> bool {
        self.rule.compresses()
    }
}

/// Keep the compression direction confirmed by the user.
#[derive(Clone, Debug)]
pub enum Plan {
    Files(Vec<FilePlan>),
    Archive {
        sources: Vec<Arc<Entry>>,
        paths: Vec<PathBuf>,
        approved: Option<Arc<Destination>>,
    },
}

pub(crate) async fn apply(core: &AsyncCx, tools: &Tools, op: &Op, index: usize) -> io::Result<ItemResult> {
    let item = &op.items[index];
    match &op.compression {
        Some(Plan::Files(commands)) => {
            let plan = &commands[index];
            let rule = plan.rule;
            let to = item.to.as_deref().ok_or(io::ErrorKind::InvalidInput)?;
            let remove = matches!(rule, Rule::Gzip { keep: false });
            let dir = if remove {
                plan.destination
                    .as_deref()
                    .and_then(|dest| ssh::parent(dest.path()))
            } else {
                ssh::parent(&item.from)
            }
            .ok_or(io::ErrorKind::InvalidInput)?;
            let from = dir.join(item.from.file_name().ok_or(io::ErrorKind::InvalidInput)?);
            plan.source.check_at(&*tools.vfs, &from).await?;
            let lookup = if remove {
                tools.vfs.lstat(&from)
            } else {
                tools.vfs.stat(&from)
            };
            let stat = ned_core::command::cancellable(&tools.cancel, lookup)
                .await
                .map_err(|_| io::ErrorKind::Interrupted)??;
            if remove && (stat.is_link() || !stat.tells_apart()) {
                return Err(io::ErrorKind::Unsupported.into());
            }
            if stat.kind == FileKind::Dir && rule == Rule::Directory {
                return archive(
                    tools,
                    &dir,
                    to,
                    Pack::Archive(std::slice::from_ref(&item.from)),
                    plan.destination.as_deref(),
                )
                .await
                .map(|()| ItemResult::Done);
            }
            if stat.kind != FileKind::File {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            match rule {
                Rule::Directory => Err(io::ErrorKind::InvalidInput.into()),
                Rule::Unpack(format) => {
                    let into = if format == Format::Zip
                        || item.from.as_os_str().as_encoded_bytes().ends_with(b".7z")
                    {
                        Directory::Derived(to)
                    } else {
                        Directory::Chosen(&dir)
                    };
                    return archive::listing::unpack(core, &item.from, format, into, &tools.cancel)
                        .await
                        .map(|(written, kept)| {
                            if written == 0 && kept > 0 {
                                ItemResult::Skipped
                            } else {
                                ItemResult::Unpacked { kept }
                            }
                        })
                        .map_err(|err| match err {
                            CmdError::Cancelled | CmdError::Quit => {
                                tools.cancel.cancel();
                                io::ErrorKind::Interrupted.into()
                            }
                            err => io::Error::other(err.to_string()),
                        });
                }
                Rule::Expand(command) => {
                    let input = argument(item.from.file_name().ok_or(io::ErrorKind::InvalidInput)?);
                    let line = format!(r#"{command} "$1""#);
                    tools
                        .run("sh", vec!["-c".into(), line.into(), "sh".into(), input], &dir)
                        .await
                }
                Rule::Gzip { keep } => {
                    let dest = plan.destination.as_deref().ok_or(io::ErrorKind::InvalidInput)?;
                    archive(tools, &dir, dest.path(), Pack::Gzip(&from, &stat), Some(dest)).await?;
                    if !keep && !tools.cancel.is_cancelled() {
                        tools.vfs.remove_known(&from, &stat).await?;
                    }
                    Ok(())
                }
            }
        }
        Some(Plan::Archive {
            sources,
            paths,
            approved,
        }) => {
            Entry::check_all(&*tools.vfs, sources).await?;
            let to = item.to.as_deref().ok_or(io::ErrorKind::InvalidInput)?;
            archive(tools, &item.from, to, Pack::Archive(paths), approved.as_deref()).await
        }
        None => Err(io::ErrorKind::InvalidInput.into()),
    }
    .map(|()| ItemResult::Done)
}

/// An output inside a selected directory would include the partial archive itself.
async fn check_output(
    vfs: &dyn ned_platform::fs::Vfs,
    root: &Path,
    to: &Path,
    paths: &[PathBuf],
) -> io::Result<()> {
    if !crate::jobs::same_host(root, to) || paths.iter().any(|p| !crate::jobs::same_host(root, p)) {
        return Err(io::Error::other("Archive and input files are on different hosts"));
    }
    let conflict = |path: &Path| io::Error::other(format!("Cannot archive {} into itself", path.display()));
    if let Some(path) = paths.iter().find(|path| to.starts_with(path)) {
        return Err(conflict(path));
    }
    let dest = match vfs.stat(to).await {
        Ok(s) => s.id,
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let parent = ssh::parent(to).ok_or(io::ErrorKind::InvalidInput)?;
    let mut real_parent = None;
    let stats = vfs.stat_many_checked(paths.to_vec()).await?;
    for (path, stat) in paths.iter().zip(stats) {
        let stat = stat?;
        if stat.kind == FileKind::Dir {
            if real_parent.is_none() {
                real_parent = Some(vfs.canonicalize(&parent).await?);
            }
            let source = vfs.canonicalize(path).await?;
            if real_parent.as_ref().is_some_and(|p| p.starts_with(source)) {
                return Err(conflict(path));
            }
        }
        if let Some(dest) = dest {
            let id = match stat.id {
                Some(id) => Some(id),
                None => vfs.stat(path).await?.id,
            };
            if id == Some(dest) {
                return Err(conflict(path));
            }
        }
    }
    Ok(())
}

enum Pack<'a> {
    Archive(&'a [PathBuf]),
    Gzip(&'a PathBuf, &'a Stat),
}

/// Give the archiver a private empty directory on the destination volume.
/// Publish only a complete archive and check an unconfirmed name again at that point.
async fn archive(
    tools: &Tools,
    root: &Path,
    to: &Path,
    pack: Pack<'_>,
    approved: Option<&Destination>,
) -> io::Result<()> {
    let paths = match pack {
        Pack::Archive(paths) => paths,
        Pack::Gzip(path, _) => std::slice::from_ref(path),
    };
    let vfs = &*tools.vfs;
    ned_core::command::args::cancellable(&tools.cancel, check_output(vfs, root, to, paths))
        .await
        .map_err(|_| io::ErrorKind::Interrupted)??;
    let parent = ssh::parent(to).ok_or(io::ErrorKind::InvalidInput)?;
    let stage = create_stage(tools, &parent).await?;
    let result = pack_into(tools, root, to, pack, approved, &stage).await;
    let _ = vfs
        .remove(&stage, ned_platform::fs::RemoveOpts { recursive: true })
        .await;
    result
}

/// Both packing and extraction need a fresh directory that no other job can reuse.
pub(crate) async fn create_stage(tools: &Tools, parent: &Path) -> io::Result<PathBuf> {
    if !ssh::is_remote(parent) {
        let dir = parent.to_owned();
        return tools
            .cpu
            .run(ned_base::Prio::Io, ned_base::CancelToken::never(), move |_| {
                ned_platform::fs::ops::private_dir(&dir, "archive")
            })
            .await
            .map_err(|_| io::ErrorKind::Interrupted)?;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stage = parent.join(format!(
        ".#archive-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let home = crate::jobs::home(tools.hosts.as_deref(), parent);
    tools
        .run(
            "sh",
            vec![
                "-c".into(),
                r#"umask 077 && mkdir "$1""#.into(),
                "sh".into(),
                crate::jobs::operand(&stage, home.as_deref())?,
            ],
            parent,
        )
        .await?;
    Ok(stage)
}

async fn pack_into(
    tools: &Tools,
    root: &Path,
    to: &Path,
    pack: Pack<'_>,
    approved: Option<&Destination>,
    stage: &Path,
) -> io::Result<()> {
    let vfs = &*tools.vfs;
    let staged = stage.join(to.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let home = crate::jobs::home(tools.hosts.as_deref(), to);
    let operand = |p: &Path| crate::jobs::operand(p, home.as_deref());
    let (args, input) = match pack {
        Pack::Gzip(path, _) => {
            let input = argument(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
            let args = vec![
                "-c".into(),
                r#"gzip -9c "$1" > "$2""#.into(),
                "sh".into(),
                input,
                operand(&staged)?,
            ];
            (args, None)
        }
        Pack::Archive(paths) => {
            // zip and pax read lines. Preserve literal newlines with native arguments instead.
            let name = to.as_os_str().as_encoded_bytes();
            let lines = name.ends_with(b".zip") || name.ends_with(b".pax");
            let file_list = !lines
                || !paths.iter().any(|p| {
                    p.as_os_str()
                        .as_encoded_bytes()
                        .iter()
                        .any(|b| matches!(b, b'\n' | b'\r'))
                });
            let line = archive_line(to, file_list).ok_or(io::ErrorKind::InvalidInput)?;
            let mut args = vec![
                "-c".into(),
                line.into(),
                "sh".into(),
                operand(&staged)?,
                operand(&stage.join("tar-ok"))?,
            ];
            let mut names = Vec::new();
            for path in paths {
                let input = match path.strip_prefix(root) {
                    Ok(relative) => argument(relative.as_os_str()),
                    Err(_) => operand(path)?,
                };
                if file_list {
                    names.extend_from_slice(input.as_encoded_bytes());
                    names.push(if lines { b'\n' } else { 0 });
                } else {
                    args.push(input);
                }
            }
            (args, file_list.then(|| names.into()))
        }
    };
    tools.run_with_input("sh", args, root, input).await?;
    if let Pack::Gzip(path, stat) = pack {
        if !vfs.stat(path).await?.is_unchanged(stat) {
            return Err(io::Error::other(ned_platform::fs::REPLACED));
        }
        if let Some(time) = stat.mtime {
            tools.set_modified(&staged, time).await?;
        }
        vfs.set_permissions(&staged, stat.mode & 0o777).await?;
    }
    if tools.cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if let Some(dest) = approved {
        dest.move_from(vfs, &staged).await
    } else {
        vfs.move_new(&staged, to).await
    }
}

async fn confirmed(
    core: &AsyncCx,
    inv: &Invocation,
    steps: Vec<(Arc<Entry>, PathBuf, Step)>,
) -> Result<(Vec<Item>, Vec<FilePlan>), CmdError> {
    let vfs = &*core.services().vfs;
    let error = |err: io::Error| CmdError::user(err.to_string());
    let mut parents = rustc_hash::FxHashMap::default();
    let mut outputs = Vec::new();
    for (_, from, step) in &steps {
        if !step.compresses {
            continue;
        }
        // remove_known walks physical parents only. Bind both siblings to the
        // same directory before asking, even under an expanded directory link.
        let to = if matches!(step.rule, Rule::Gzip { keep: false }) {
            let parent = ssh::parent(from).ok_or_else(|| error(io::ErrorKind::InvalidInput.into()))?;
            if !parents.contains_key(&parent) {
                let real = ned_core::command::cancellable(&inv.cancel, vfs.canonicalize(&parent))
                    .await?
                    .map_err(error)?;
                parents.insert(parent.clone(), real);
            }
            parents[&parent].join(step.result.file_name().unwrap_or_default())
        } else {
            step.result.clone()
        };
        outputs.push(to);
    }
    let found = ned_core::command::cancellable(&inv.cancel, vfs.lstat_many_checked(outputs.clone()))
        .await?
        .map_err(error)?;
    let mut outputs = outputs.into_iter().zip(found);
    let mut items = Vec::with_capacity(steps.len());
    let mut commands = Vec::with_capacity(steps.len());
    for (source, from, step) in steps {
        let destination = if step.compresses {
            let (to, result) = outputs
                .next()
                .ok_or_else(|| CmdError::user("incomplete file metadata"))?;
            let entry = ned_platform::fs::if_present(result).map_err(error)?;
            let inspect = Destination::from_lookup(vfs, to, entry);
            Some(Arc::new(
                ned_core::command::cancellable(&inv.cancel, inspect)
                    .await?
                    .map_err(error)?,
            ))
        } else {
            None
        };
        if destination.as_ref().is_some_and(|dest| dest.kind().is_some()) {
            let spec = ArgSpec::YesNo {
                prompt: Arc::from(format!(
                    "File {} already exists.  Really compress? ",
                    ned_platform::path::shown(&step.result)
                )),
            };
            if !matches!(
                ask(core, Asker::of(inv), &spec, None).await?,
                ArgValue::Bool(true)
            ) {
                continue;
            }
        }
        commands.push(FilePlan {
            source,
            rule: step.rule,
            destination,
        });
        items.push(Item {
            from,
            to: Some(step.result),
        });
    }
    Ok((items, commands))
}

/// Resolve before taking a file name or replacing it with a sibling. In a name such as
/// /ssh:host:backup, the host prefix and file name share one path component.
fn input_path(ed: &ned_core::Editor, path: &Path) -> Result<PathBuf, CmdError> {
    if buffer::relative_on_host(path) {
        buffer::absolute_on_host(ed, path)
            .ok_or_else(|| CmdError::user(io::Error::from(io::ErrorKind::NotConnected).to_string()))
    } else {
        Ok(path.to_owned())
    }
}

fn compress(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files) = core.update(|cx| marks::chosen(cx, &inv))??;
        if files.len() > 1 {
            let spec = ArgSpec::YesNo {
                prompt: Arc::from(format!("Compress or uncompress {}? ", ops::describe(&files))),
            };
            if !matches!(
                ask(&core, Asker::of(&inv), &spec, None).await?,
                ArgValue::Bool(true)
            ) {
                return Ok(());
            }
        }
        let steps = core.read(|r| {
            files
                .iter()
                .map(|f| {
                    let path = input_path(r.editor(), &f.path)?;
                    let command = step(&path, f.is_dir);
                    Ok((f.clone(), path, command))
                })
                .collect::<Result<Vec<_>, CmdError>>()
        })??;
        let (items, commands) = confirmed(&core, &inv, steps).await?;
        if items.is_empty() {
            return Ok(());
        }
        let label = format!("Compress or uncompress {}", ops::describe(&files));
        let mut op = Op::new(Kind::Compress, items, Some(buf), label);
        op.compression = Some(Plan::Files(commands));
        core.update(|cx| ops::enqueue(cx, op))?;
        Ok(())
    })
}

fn compress_to(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files, root) = core.update(|cx| {
            let (buf, files) = marks::chosen(cx, &inv)?;
            let root = buffer::state(cx.editor(), buf)
                .map(|d| d.root.clone())
                .unwrap_or_default();
            Ok::<_, CmdError>((buf, files, root))
        })??;
        let spec = ArgSpec::File {
            prompt: Arc::from("Compress to: "),
            must_exist: false,
            dir_only: false,
        };
        let archive = match ask_file_in(&core, Asker::of(&inv), &spec, &root, ops::TARGET_HISTORY).await? {
            ArgValue::Path(p) if !p.as_os_str().is_empty() => p,
            ArgValue::Text(t) if !t.is_empty() => expand(&root, &t),
            _ => return Err(CmdError::user("No file name given")),
        };
        if archive_line(&archive, true).is_none() {
            return Err(CmdError::user(format!(
                "No compression rule found for {}",
                ned_platform::path::shown(&archive)
            )));
        }
        let (archive, paths) = core.read(|r| {
            let archive = input_path(r.editor(), &archive)?;
            let paths = files
                .iter()
                .map(|f| input_path(r.editor(), &f.path))
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, CmdError>((archive, paths))
        })??;
        ned_core::command::args::cancellable(
            &inv.cancel,
            check_output(&*core.services().vfs, &root, &archive, &paths),
        )
        .await?
        .map_err(|err| CmdError::user(err.to_string()))?;
        let label = format!(
            "Archive {} into {}",
            ops::describe(&files),
            ned_platform::path::shown(&archive)
        );
        let items = vec![Item {
            from: root,
            to: Some(archive),
        }];
        core.update(|cx| {
            ops::enqueue(
                cx,
                Op {
                    compression: Some(Plan::Archive {
                        sources: files,
                        paths,
                        approved: None,
                    }),
                    ..Op::new(Kind::Archive, items, Some(buf), label)
                },
            )
        })?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.compress",
                "In a directory listing (`dir.open`): compress or uncompress the marked files (or the file at point), by \
                 their suffixes.",
                compress,
            ),
            (
                "dir.compress_to",
                "In a directory listing (`dir.open`): pack the marked files (or the file at point) into one \
                 new archive, its format chosen by the extension of the name you give.\n\n`Compress to: ` \
                 reads the archive's name, starting in the listing's directory: type it with its extension, \
                 for example `backup.tar.gz` or `src.zip`, then `\\<prompt>\\[prompt.submit]`. The extensions are `.tar.gz`, \
                 `.tar.bz2`, `.tar.xz`, `.tar.zst`, `.tar.lz`, `.tar.lzo`, `.zip` and `.pax`; any other \
                 gives `No compression rule found`. The files keep their paths relative to the listing \
                 (`src/main.rs` stays `src/main.rs`), and a directory goes in with everything under \
                 it.\n\nIt runs in the background as one directory operation: the mode line counts it, \
                 `Directory operations` keeps its log and `\\[dir.ops_cancel]` stops it. To gzip each file \
                 on its own, or to unpack an archive, use `dir.compress` (`Z`).",
                compress_to,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_zip_stores_links_even_with_a_file_list() {
        for list in [true, false] {
            let line = archive_line(Path::new("/ssh:host:/out.zip"), list).expect("zip");
            assert!(line.contains(" -ry "), "{line}");
        }
    }

    #[test]
    fn compression_direction_is_fixed_by_the_input() {
        assert!(step(Path::new("/d/a.txt"), false).compresses);
        assert!(step(Path::new("/d/src"), true).compresses);
        assert!(step(Path::new("/d/all.tar"), false).compresses);
        assert!(!step(Path::new("/d/a.txt.gz"), false).compresses);
    }
}
