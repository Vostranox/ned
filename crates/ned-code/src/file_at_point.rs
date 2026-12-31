// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Find files and URLs at point. `symbol.definition` checks URLs before asking the language
//! server and tries files if the server has no answer.

use std::ffi::{OsStr, OsString};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, ErrorKind, Pos, ViewId};
use ned_core::command::args::{ArgSpec, ArgValue, Args};
use ned_core::files::location;
use ned_core::files::visit::{self, resolve_in_text, resolve_path};
use ned_core::link::{self, Destination, Writer};
use ned_core::option::{OptType, opt};
use ned_core::project::root::normalize;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::syntax::languages::language_def;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Editor, Handler, Invocation};
use ned_platform::fs::FileKind;
use ned_proc::spec::Capture;
use ned_proc::{ChildContext, JobError, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::Text;
use rustc_hash::FxHashMap;

use crate::util::run_at;

ned_core::declare_options! {
    /// Directories searched for an include name at point (`stdio.h`, `sys/types.h`) by `\[symbol.definition]` and
    /// `file.find_at_point`, before `/usr/include`, `/usr/local/include` and the C compiler's own. `~` is
    /// your home directory; a relative directory is under the project's root (the buffer's directory outside
    /// a project). A project's settings can set its own.
    pub INCLUDE_PATH: Vec<Arc<str>> = "file.include_path", default Vec::new(), scopes GLOBAL | PROJECT,
        type OptType::List(Box::new(OptType::Path)), example vec![Arc::from("~/src/engine/include")];
}

const SCHEMES: [&str; 5] = ["https://", "http://", "ftp://", "file://", "mailto:"];

const SYSTEM_INCLUDE: [&str; 2] = ["/usr/include", "/usr/local/include"];

const PROMPT: &str = "Find file: ";

/// Bound the scan in each direction even on a single long line of minified JSON.
pub(crate) const WINDOW: usize = 4 << 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AtPoint {
    Url(String),
    Include(PathBuf),
    /// Completion can return a shared prefix that isn't itself a file.
    File {
        path: PathBuf,
        /// An unqualified file name can also be a symbol in the project index.
        bare: bool,
    },
}

impl AtPoint {
    pub(crate) fn bare_name(&self) -> Option<&str> {
        match self {
            AtPoint::File { path, bare: true } => path.file_name()?.to_str(),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Name {
    text: String,
    /// For `#include` and `#import`, true means quoted and false means angled.
    include: Option<bool>,
    /// Only the name immediately after `#include` can inherit the source mode.
    header: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Around {
    pub(crate) text: String,
    /// Byte offset within this slice, which may start mid-line.
    pub(crate) col: usize,
    /// Only recognize directives if the window includes the start of the line.
    pub(crate) line_start: bool,
}

pub(crate) fn around(text: &Text, pos: Pos) -> Around {
    let pos = text.floor_char_boundary(pos.min(text.len()));
    let range = text.line_range(text.line_of(pos));
    let start = text.floor_char_boundary(pos.saturating_sub(WINDOW).max(range.start));
    let end = text.floor_char_boundary((pos + WINDOW).min(range.end));
    let shown = text.slice(start..end).to_cow();
    let shown = shown.trim_end_matches(['\n', '\r']);
    Around {
        text: shown.to_owned(),
        col: (pos - start).min(shown.len()),
        line_start: start == range.start,
    }
}

fn url_in(text: &Text, pos: Pos) -> Option<String> {
    let pos = pos.min(text.line_range(text.line_of(pos)).end);
    let range = link::url_run(text, pos, |c| !c.is_whitespace() && !"<>\"'`".contains(c))?;
    let run = text.slice(range.clone()).to_cow();
    let (at, scheme) = SCHEMES
        .iter()
        .filter_map(|scheme| run.find(scheme).map(|at| (at, scheme.len())))
        .min()?;
    let url = link::trim_url(&run[at..]);
    let from = range.start + at;
    (url.len() > scheme && (from..=from + url.len()).contains(&pos)).then(|| url.to_owned())
}

fn file_char(c: char) -> bool {
    c.is_alphanumeric() || r"_-./\~+@%:$={}".contains(c)
}

fn name_in(at: &Around) -> Option<Name> {
    let line = at.text.as_str();
    let col = at.col.min(line.len());
    let Range { start, end } = run_at(line, col, file_char);
    let text = line[start..end]
        .trim_end_matches(['.', ',', ':', ';'])
        .trim_start_matches(':');
    if text.is_empty() || !text.chars().any(char::is_alphanumeric) {
        return None;
    }
    let directive = at
        .line_start
        .then(|| line[..start].trim_start().strip_prefix('#').map(str::trim_start))
        .flatten();
    let include = directive
        .filter(|d| d.starts_with("include") || d.starts_with("import"))
        .and_then(|_| match line[..start].chars().next_back() {
            Some('"') => Some(true),
            Some('<') => Some(false),
            _ => None,
        });
    Some(Name {
        text: text.to_owned(),
        include,
        header: directive
            .and_then(|d| d.strip_suffix(['"', '<']))
            .is_some_and(|word| word.trim_end() == "include"),
    })
}

struct PointText {
    text: Text,
    pos: Pos,
    dir: PathBuf,
    root: Option<PathBuf>,
}

fn text_at_point(ed: &Editor, view: ViewId) -> Option<PointText> {
    let v = ed.views.get(view)?;
    let b = ed.buffers.get(v.buffer)?;
    let root = ned_core::project::root::cached_root(ed, v.directory(b))
        .flatten()
        .map(|r| r.dir);
    Some(PointText {
        text: b.text().clone(),
        pos: v.sels.primary().head,
        dir: v.directory(b).to_owned(),
        root,
    })
}

fn include_dirs(ed: &Editor, view: ViewId, dir: &Path, base: &Path, quoted: bool) -> Vec<PathBuf> {
    let buffer = ed.views.get(view).map(|v| v.buffer).unwrap_or_default();
    let configured = opt(ed, INCLUDE_PATH, buffer, view);
    let mut dirs = Vec::new();
    if quoted {
        dirs.push(dir.to_path_buf());
    }
    dirs.extend(
        configured
            .iter()
            .filter(|d| !d.trim().is_empty())
            .map(|d| resolve_in_text(base, Path::new(d.trim()))),
    );
    dirs.extend(SYSTEM_INCLUDE.iter().map(|d| resolve_in_text(dir, Path::new(d))));
    dirs
}

async fn is_file(core: &AsyncCx, path: &Path) -> bool {
    let vfs = Arc::clone(&core.services().vfs);
    vfs.stat(path).await.is_ok_and(|s| s.kind == FileKind::File)
}

/// A unique stem wins over other prefix matches. Otherwise extend to the common prefix.
async fn complete(core: &AsyncCx, path: &Path) -> Option<PathBuf> {
    let parent = ned_platform::fs::ssh::parent(path)?;
    let typed = path.file_name()?;
    let vfs = Arc::clone(&core.services().vfs);
    // Only the names that start with the input are converted: a directory may hold many.
    let mut names: Vec<String> = vfs
        .list_dir(&parent)
        .await
        .ok()?
        .into_iter()
        .filter(|entry| {
            entry
                .name
                .as_encoded_bytes()
                .starts_with(typed.as_encoded_bytes())
        })
        .map(|entry| entry.name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    let typed = typed.to_string_lossy();
    let stem = |name: &str| {
        Path::new(name)
            .file_stem()
            .is_some_and(|s| s.to_string_lossy() == typed)
    };
    let chosen = match names.as_slice() {
        [] => return None,
        [one] => one.as_str(),
        many if many.iter().filter(|n| stem(n)).count() == 1 => many.iter().find(|n| stem(n))?.as_str(),
        many => {
            let shared = many.iter().skip(1).fold(many[0].as_str(), |shared, name| {
                let len = shared
                    .char_indices()
                    .zip(name.chars())
                    .take_while(|((_, a), b)| a == b)
                    .last()
                    .map_or(0, |((i, a), _)| i + a.len_utf8());
                &shared[..len]
            });
            if shared.len() <= typed.len() {
                return None;
            }
            shared
        }
    };
    Some(parent.join(chosen))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Dialect {
    C,
    Cxx,
}

impl Dialect {
    fn of(ed: &Editor, buffer: BufferId) -> Option<Self> {
        Self::from_language(&language_def(ed, buffer)?.name)
    }

    fn from_language(language: &str) -> Option<Self> {
        match language {
            "c" => Some(Self::C),
            "cpp" => Some(Self::Cxx),
            _ => None,
        }
    }

    fn program(self) -> &'static str {
        match self {
            Dialect::C => "cc",
            Dialect::Cxx => "c++",
        }
    }

    /// `-E -v` makes the preprocessor print its include search path on stderr.
    fn probe_args(self) -> [&'static str; 4] {
        let language = match self {
            Dialect::C => "-xc",
            Dialect::Cxx => "-xc++",
        };
        ["-E", "-v", language, "-"]
    }
}

#[derive(Default)]
struct CompilerDirs(FxHashMap<(Dialect, Option<String>), ProbeResult>);

struct ProbeResult {
    program: OsString,
    environment: u64,
    dirs: Arc<[PathBuf]>,
}

fn environment_key(vars: &[(OsString, OsString)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = rustc_hash::FxHasher::default();
    vars.hash(&mut hash);
    hash.finish()
}

fn directory_part(file: &str, style: ned_platform::path::Style) -> bool {
    file.contains(|c| style.is_separator(c))
}

fn compiler_dirs_in(stderr: &str, host: Option<&str>) -> Vec<PathBuf> {
    stderr
        .lines()
        .skip_while(|line| !line.starts_with("#include <...>"))
        .skip(1)
        .take_while(|line| !line.starts_with("End of search list"))
        .map(|line| Path::new(line.trim()))
        .filter_map(|dir| match host {
            Some(prefix) if ned_platform::path::is_posix_absolute(dir) => {
                Some(ned_platform::remote::names::remote_name(prefix, dir))
            }
            None if dir.is_absolute() => Some(dir.to_owned()),
            _ => None,
        })
        .collect()
}

/// Cache only successful probes so a transient compiler failure can be retried.
async fn compiler_dirs(core: &AsyncCx, inv: &Invocation, dir: &Path) -> Result<Arc<[PathBuf]>, CmdError> {
    let jobs = core.services().jobs.clone();
    let environment = environment_key(&core.services().env.build(ChildContext::Job, &[]));
    let host = ned_platform::fs::ssh::RemoteName::parse(dir).map(|name| name.prefix());
    let (key, program, known) = core.read(|r| {
        let ed = r.editor();
        let dialect = Dialect::of(ed, inv.buffer).unwrap_or(Dialect::C);
        let key = (dialect, host);
        let program = jobs.program(OsStr::new(dialect.program()));
        let known = ed
            .ext
            .get::<CompilerDirs>()
            .and_then(|c| c.0.get(&key))
            .filter(|probe| probe.program == program && probe.environment == environment)
            .map(|probe| Arc::clone(&probe.dirs));
        (key, program, known)
    })?;
    if let Some(dirs) = known {
        return Ok(dirs);
    }
    let (dialect, host) = &key;
    let spec = JobSpec {
        program: program.clone(),
        args: dialect.probe_args().map(OsString::from).into(),
        cwd: if host.is_some() {
            dir.to_owned()
        } else {
            std::env::temp_dir()
        },
        context: ChildContext::Job,
        extra_env: Vec::new(),
        io: JobIo::Pipes {
            stdin: true,
            stdout: Capture::Discard,
            stderr: Capture::Collect { limit: 64 << 10 },
        },
        input: None,
        label: format!("{} include directories", program.to_string_lossy()),
        session: Session::Group,
        owner: Owner::Feature("ffap"),
        kill: KillPolicy::immediate(),
        cancel: inv.cancel.clone(),
        query_on_exit: false,
    };
    let dirs: Arc<[PathBuf]> = match jobs.run(spec).await {
        Ok(finished) if !finished.exit.success() || finished.truncated => return Ok(Arc::from([])),
        Ok(finished) => Arc::from(compiler_dirs_in(
            &String::from_utf8_lossy(&finished.stderr),
            host.as_deref(),
        )),
        Err(JobError::Cancelled) => return Err(CmdError::Cancelled),
        Err(JobError::Spawn {
            kind: ErrorKind::NotFound,
            ..
        }) => return Ok(Arc::from([])),
        Err(err) => {
            tracing::debug!(target: "ned_code", "the compiler's include directories: {err}");
            return Ok(Arc::from(Vec::new()));
        }
    };
    let kept = Arc::clone(&dirs);
    core.update(|cx| {
        cx.editor().ext.get_or_default::<CompilerDirs>().0.insert(
            key,
            ProbeResult {
                program,
                environment,
                dirs: kept,
            },
        );
    })?;
    Ok(dirs)
}

async fn resolve(
    core: &AsyncCx,
    inv: &Invocation,
    name: &Name,
    dir: &Path,
    root: Option<&Path>,
) -> Result<Option<PathBuf>, CmdError> {
    let location = ned_base::FileLocation::split(&name.text);
    let file = location.map_or(name.text.as_str(), |(base, _)| base);
    let written = Path::new(file);
    let in_dir = |dir: &Path| {
        let mut path = resolve_in_text(dir, written);
        path.as_mut_os_string().push(&name.text[file.len()..]);
        path
    };
    let base = root.unwrap_or(dir);
    let absolute = written.is_absolute() || ned_platform::path::is_posix_absolute(written);
    let local: Vec<PathBuf> = if absolute || file.starts_with('~') {
        vec![in_dir(dir)]
    } else {
        std::iter::once(dir).chain(root).map(in_dir).collect()
    };
    // An absolute name belongs to the buffer's host even when an include directory names another host.
    let include = name.include.filter(|_| !absolute && !written.starts_with("~"));
    // An angle include names a header of the include path: the buffer's own files come last.
    let angle = include == Some(false);
    let mut tried = if angle { Vec::new() } else { local.clone() };
    if let Some(quoted) = include {
        let dirs = core.read(|r| include_dirs(r.editor(), inv.view, dir, base, quoted))?;
        tried.extend(dirs.iter().map(|dir| in_dir(dir)));
    }
    let mut seen = std::collections::HashSet::new();
    tried.retain(|path| seen.insert(path.clone()));
    for path in &tried {
        if is_file(core, path).await {
            return Ok(Some(path.clone()));
        }
    }
    let mut later = Vec::new();
    if include.is_some() {
        later.extend(compiler_dirs(core, inv, dir).await?.iter().map(|d| in_dir(d)));
    }
    if angle {
        later.extend(local);
    }
    for path in later {
        if !seen.insert(path.clone()) {
            continue;
        }
        if is_file(core, &path).await {
            return Ok(Some(path));
        }
        tried.push(path);
    }
    if location.is_some() {
        for path in &tried {
            if location::existing(core, path, &inv.cancel).await?.is_some() {
                return Ok(Some(path.clone()));
            }
        }
    }
    if !directory_part(file, ned_platform::path::Style::HOST) {
        return Ok(None);
    }
    for path in &tried {
        if let Some(found) = complete(core, path).await {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn point_text(core: &AsyncCx, inv: &Invocation) -> Result<PointText, CmdError> {
    core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        text_at_point(ed, inv.view)
    })?
    .ok_or_else(|| CmdError::user("No window"))
}

pub(crate) fn url_at_point(core: &AsyncCx, inv: &Invocation) -> Result<Option<String>, CmdError> {
    let at = point_text(core, inv)?;
    Ok(url_in(&at.text, at.pos))
}

pub(crate) async fn at_point(core: &AsyncCx, inv: &Invocation) -> Result<Option<AtPoint>, CmdError> {
    let at = point_text(core, inv)?;
    if let Some(url) = url_in(&at.text, at.pos) {
        return Ok(Some(AtPoint::Url(url)));
    }
    let Some(name) = name_in(&around(&at.text, at.pos)) else {
        return Ok(None);
    };
    let found = resolve(core, inv, &name, &at.dir, at.root.as_deref()).await?;
    Ok(found.map(|path| {
        let path = normalize(&path);
        if name.header {
            AtPoint::Include(path)
        } else {
            AtPoint::File {
                bare: name.include.is_none()
                    && path.file_name().and_then(OsStr::to_str) == Some(name.text.as_str()),
                path,
            }
        }
    }))
}

async fn browse(core: &AsyncCx, writer: &Writer, url: &str, dir: PathBuf) -> CmdResult {
    let opener = ned_platform::url_opener();
    link::open_address(core, writer, &[OsString::from(opener)], url, dir, "ffap").await?;
    core.update(|cx| cx.editor().message(format!("Opening {url} with {opener}")))?;
    Ok(())
}

fn file_spec() -> ArgSpec {
    ArgSpec::VisitFile {
        prompt: Arc::from(PROMPT),
        must_exist: false,
    }
}

fn answered(dir: &Path, answer: ArgValue) -> Result<PathBuf, CmdError> {
    match answer {
        ArgValue::Path(path) if !path.as_os_str().is_empty() => Ok(resolve_path(dir, &path)),
        _ => Err(CmdError::Quit),
    }
}

pub(crate) fn header_mode(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<Option<visit::ExtensionlessMode>, CmdError> {
    Ok(core.read(|r| {
        let ed = r.editor();
        Dialect::of(ed, inv.buffer)?;
        Some(visit::ExtensionlessMode(ed.buffers.get(inv.buffer)?.major))
    })?)
}

/// Link the visited buffer so project searches can reach headers outside the root.
pub(crate) async fn visit_here(
    core: &AsyncCx,
    inv: &Invocation,
    path: &Path,
    hint: Option<visit::ExtensionlessMode>,
) -> CmdResult {
    let buffer = visit::find_named_with_mode(core, inv.view, path, hint, &inv.cancel).await?;
    core.update(|cx| ned_core::project::links::link(cx.editor(), buffer, inv.buffer))?;
    Ok(())
}

/// Only the offered header keeps the mode hint, even if the user adds a line or column.
pub(crate) async fn confirm(
    core: &AsyncCx,
    inv: &Invocation,
    found: AtPoint,
) -> Result<Option<(PathBuf, Option<visit::ExtensionlessMode>)>, CmdError> {
    let dir = core.read(|r| ned_core::view::buffer_dir(r.editor(), inv.view))?;
    let (path, hint) = match found {
        AtPoint::Url(url) => {
            let writer = Writer::learn(core, &dir).await;
            let Destination::File(path) = writer.destination(&url) else {
                browse(core, &writer, &url, dir).await?;
                return Ok(None);
            };
            link::check_host(core, &path, &[&dir]).await?;
            (path, None)
        }
        AtPoint::Include(path) => (path, header_mode(core, inv)?),
        AtPoint::File { path, .. } => (path, None),
    };
    let answer = prompt::ask_file_with_input(core, Asker::of(inv), &file_spec(), &path).await?;
    let selected = answered(&dir, answer)?;
    let hint = hint.filter(|_| location::interpretations(&selected).any(|(file, _)| file == path));
    Ok(Some((selected, hint)))
}

fn find_at_point(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let start = crate::definitions::origin(&core, &inv)?;
        let activity = core.update(|cx| {
            crate::attach::RequestActivity::begin(cx, "Looking for a file at point".to_owned())
        })?;
        let found = ned_core::command::args::cancellable(&inv.cancel, at_point(&core, &inv)).await??;
        drop(activity);
        crate::definitions::check_origin(&core, &inv, start)?;
        if let Some(found) = found {
            if let Some((path, hint)) = confirm(&core, &inv, found).await? {
                visit_here(&core, &inv, &path, hint).await?;
            }
            return Ok(());
        }
        let dir = core.read(|r| ned_core::view::buffer_dir(r.editor(), inv.view))?;
        let answer = prompt::ask(&core, Asker::of(&inv), &file_spec(), None).await?;
        let path = answered(&dir, answer)?;
        visit::find_named(&core, inv.view, &path, &inv.cancel).await?;
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    reg.command(CommandDef::anywhere(
        "file.find_at_point",
        "Visit the file or open the URL at point.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        Handler::Async(find_at_point),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_urls_require_a_delimiter_or_eof() {
        let url = format!("https://example.org/{}?signature=abc", "é".repeat(3000));
        let text = Text::from(format!("see <{url}>.").as_str());
        for pos in [5, 5 + url.len()] {
            assert_eq!(url_in(&text, pos).as_deref(), Some(url.as_str()));
        }
        let full = format!("{url}{}", "a".repeat((64 << 10) - url.len()));
        assert_eq!(
            url_in(&Text::from(full.as_str()), 0).as_deref(),
            Some(full.as_str())
        );
        let long = Text::from(format!("{full}x").as_str());
        assert_eq!(url_in(&long, 0), None);
        assert_eq!(url_in(&long, long.len()), None);
    }

    #[test]
    fn markdown_destinations_are_separate_even_in_a_linked_image() {
        let image = format!("https://img.example/{}", "a".repeat(5000));
        let site = "https://site.example/?next=https://docs.example/Rust_(language)";
        for line in [
            format!("[![badge]({image})]({site})"),
            format!("[one]({image})[two]({site})"),
        ] {
            let text = Text::from(line.as_str());
            for url in [image.as_str(), site] {
                let start = line.find(url).expect("destination");
                assert_eq!(url_in(&text, start).as_deref(), Some(url));
                assert_eq!(url_in(&text, start + url.len()).as_deref(), Some(url));
            }
        }
    }

    #[test]
    fn the_compiler_s_directories_are_read_from_its_verbose_output() {
        // MinGW prints a drive letter because `/usr/include` isn't absolute on Windows.
        let [first, second] = if ned_platform::RUNNING_ON_WINDOWS {
            [
                "C:/mingw64/lib/gcc/x86_64-w64-mingw32/14/include",
                "C:/mingw64/include",
            ]
        } else {
            ["/usr/lib/gcc/x86_64/14/include", "/usr/include"]
        };
        let stderr = format!(
            "ignored\n#include \"...\" search starts here:\n#include <...> search starts here:\n \
             {first}\n {second}\nEnd of search list.\n /later\n"
        );
        assert_eq!(
            compiler_dirs_in(&stderr, None),
            [PathBuf::from(first), PathBuf::from(second)]
        );
        let stderr = "#include <...> search starts here:\n /opt/sdk\n relative\nEnd of search list.\n";
        assert_eq!(
            compiler_dirs_in(stderr, Some("/ssh:h:")),
            [PathBuf::from("/ssh:h:/opt/sdk")]
        );
    }

    #[test]
    fn only_native_directory_separators_allow_prefix_completion() {
        use ned_platform::path::Style;
        assert!(directory_part(r"src\part", Style::Windows));
        assert!(!directory_part(r"src\part", Style::Unix));
        assert!(directory_part("src/part", Style::Unix));
    }
}
