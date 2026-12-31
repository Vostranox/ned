// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Major-mode detection reads only the head of the text and does no I/O.
//! Compile patterns at registration to avoid compiling the catalogue in one `update`.
//! Detection applies the newest remap once. Setting a mode directly skips remapping.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use globset::GlobMatcher;
use ned_base::{BufferId, ModeId};
use ned_lang::detect::{self as rules, Specificity};
use ned_lang::registry::SNIFF_BYTES;
use ned_platform::path::Style;
use ned_text::Text;
use regex::{Regex, RegexBuilder};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::def::{Detect, Sniff};
use crate::builtins::PLAIN_MODE;
use crate::editor::Editor;
use crate::option::store::{effective, held};
use crate::option::{OptScope, OptType};
use crate::registry::{RegisterError, Registrar};
use crate::syntax::languages::languages;
use crate::value::Value;

crate::declare_options! {
    /// Map filename globs (`*.h`, `Makefile*`) or path suffixes (`.config/git/config`) to major modes.
    /// The most specific glob wins. Case-sensitive matches take priority. Unknown modes fall through
    /// to automatic detection. A mode cookie in the file takes precedence over all globs.
    /// A project's `mode.files` in `.ned/project.toml` replaces the global mapping and takes precedence
    /// over the shebang interpreter. Global mappings apply after the interpreter.
    /// Changes affect future visits. Use `ned.mode.set("cpp")` to change the current buffer's mode.
    pub FILES: BTreeMap<Arc<str>, Arc<str>> = "mode.files", default BTreeMap::new(), scopes GLOBAL | PROJECT,
        type OptType::Map(Box::new(OptType::Mode)),
        example BTreeMap::from([(Arc::from("*.h"), Arc::from("cpp"))]);
}

const HEAD_BYTES: usize = 1024;

/// Long enough to pass the regex engine's minimum-length check and populate its search cache.
const WARM_UP: &str = "/home/user/projects/warm-up/the-search-cache.of-a-pattern.txt";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Matcher {
    /// A glob of the file name, or of the end of the path when it has a `/` (`*.glsl`, `.git/config`).
    Glob(Arc<str>),
    /// A pattern of the `#!` interpreter's name, anchored at both ends (`python[0-9.]*`).
    Interpreter(Arc<str>),
    /// A regex searched anywhere on the first line unless anchored.
    FirstLine(Arc<str>),
}

/// The named mode may be defined after the rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRule {
    pub matcher: Matcher,
    pub mode: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RuleId(u64);

#[derive(Clone, Debug)]
enum NameGlob {
    Suffix(Cased<Suffix>),
    Name(Cased<Arc<str>>),
    Prefix(Cased<Arc<str>>),
    PathEnd(Cased<Arc<str>>),
    Path(Cased<Arc<str>>),
    Other(Cased<Arc<GlobMatcher>>),
}

#[derive(Clone, Debug)]
struct Suffix {
    last: Arc<str>,
    whole: Arc<str>,
}

impl Suffix {
    fn of(whole: &str) -> Suffix {
        let last = whole.rsplit_once('.').map_or(whole, |(_, last)| last);
        Suffix {
            last: Arc::from(last),
            whole: Arc::from(whole),
        }
    }
}

#[derive(Clone, Debug)]
struct Cased<T> {
    exact: T,
    folded: T,
}

impl<T: Clone> Cased<T> {
    fn get(&self, fold: bool) -> T {
        if fold {
            self.folded.clone()
        } else {
            self.exact.clone()
        }
    }
}

impl Cased<Arc<str>> {
    fn of(s: &str) -> Self {
        Cased {
            exact: Arc::from(s),
            folded: Arc::from(s.to_lowercase()),
        }
    }
}

/// Cloning a regex would lose the search cache populated by [`warmed`].
#[derive(Clone, Debug, Default)]
pub(crate) struct Patterns {
    globs: Vec<(NameGlob, Specificity)>,
    interpreter_names: Vec<Arc<str>>,
    interpreters: Vec<Arc<Regex>>,
    first_line: Option<Arc<Regex>>,
    sniff: Option<Arc<Sniffer>>,
}

#[derive(Debug)]
struct Sniffer {
    names: Vec<GlobMatcher>,
    paths: Vec<GlobMatcher>,
    head: Regex,
}

impl Sniffer {
    fn names(&self, name: &str, full: &str) -> bool {
        self.names.iter().any(|glob| glob.is_match(name)) || self.paths.iter().any(|glob| glob.is_match(full))
    }
}

struct Rule {
    id: RuleId,
    mode: Arc<str>,
    patterns: Patterns,
}

struct Remap {
    id: RemapId,
    from: Arc<str>,
    to: Arc<str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RemapId(u64);

#[derive(Default)]
struct Detection {
    rules: Vec<Rule>,
    remaps: Vec<Remap>,
    modes: FxHashMap<ModeId, Patterns>,
    next_rule: u64,
    generation: u64,
    index: Option<Index>,
    files: Option<(Value, Index)>,
}

#[derive(Clone, Debug)]
enum Target {
    Mode(ModeId),
    Named(Arc<str>),
}

/// Target indices double as priorities. Lower wins.
struct Index {
    generation: u64,
    targets: Vec<Target>,
    interpreter_names: FxHashMap<Arc<str>, SmallVec<[u32; 1]>>,
    interpreters: Vec<(Arc<Regex>, u32)>,
    first_lines: Vec<(Arc<Regex>, u32)>,
    /// Try these after globs so an XML declaration doesn't override the `.svg` extension.
    fallback_lines: Vec<(Arc<Regex>, u32)>,
    sniffs: Vec<(Arc<Sniffer>, u32)>,
    exact: GlobTable,
    folded: GlobTable,
}

type Ranked = (Specificity, u32);

/// The `*.<suffix>` globs that share a last extension: each whole suffix with its rank.
type Suffixes = SmallVec<[(Arc<str>, Ranked); 1]>;

#[derive(Default)]
struct GlobTable {
    suffixes: FxHashMap<Arc<str>, Suffixes>,
    names: FxHashMap<Arc<str>, SmallVec<[Ranked; 1]>>,
    paths: FxHashMap<Arc<str>, SmallVec<[Ranked; 1]>>,
    prefixes: Vec<(Arc<str>, Ranked)>,
    path_ends: Vec<(Arc<str>, Ranked)>,
    others: Vec<(Arc<GlobMatcher>, Ranked)>,
}

pub fn add_rule(reg: &mut Registrar<'_>, rule: FileRule) -> Result<RuleId, RegisterError> {
    let patterns = compile_rule(&rule)?;
    let detection = reg.editor().ext.get_or_default::<Detection>();
    let id = RuleId(detection.next_rule);
    detection.next_rule += 1;
    detection.rules.push(Rule {
        id,
        mode: rule.mode,
        patterns,
    });
    changed(reg.editor());
    reg.record(move |cx| {
        remove_rule(cx.editor(), id);
    });
    Ok(id)
}

pub fn remove_rule(ed: &mut Editor, id: RuleId) -> bool {
    let Some(detection) = ed.ext.get_mut::<Detection>() else {
        return false;
    };
    let before = detection.rules.len();
    detection.rules.retain(|rule| rule.id != id);
    let removed = detection.rules.len() < before;
    if removed {
        changed(ed);
    }
    removed
}

pub fn add_remap(reg: &mut Registrar<'_>, from: &[Arc<str>], to: Arc<str>) -> Result<(), RegisterError> {
    if to.is_empty() || from.iter().any(|name| name.is_empty()) {
        return Err(invalid(String::from("a remap needs the names of modes")));
    }
    let detection = reg.editor().ext.get_or_default::<Detection>();
    let mut ids = Vec::with_capacity(from.len());
    for name in from {
        let id = RemapId(detection.next_rule);
        detection.next_rule += 1;
        detection.remaps.push(Remap {
            id,
            from: Arc::clone(name),
            to: Arc::clone(&to),
        });
        ids.push(id);
    }
    reg.record(move |cx| {
        if let Some(detection) = cx.editor().ext.get_mut::<Detection>() {
            detection.remaps.retain(|remap| !ids.contains(&remap.id));
        }
    });
    Ok(())
}

fn remapped(ed: &Editor, mode: ModeId) -> ModeId {
    let Some(detection) = ed.ext.get::<Detection>() else {
        return mode;
    };
    let Some(name) = ed.reg.modes.get(mode).map(|def| &def.name) else {
        return mode;
    };
    detection
        .remaps
        .iter()
        .rev()
        .filter(|remap| remap.from == *name)
        .filter_map(|remap| ed.reg.modes.id(&remap.to))
        .find(|&id| ed.reg.modes.get(id).is_some_and(|def| def.is_major()))
        .unwrap_or(mode)
}

pub(crate) fn add_mode(ed: &mut Editor, id: ModeId, patterns: Patterns) {
    ed.ext.get_or_default::<Detection>().modes.insert(id, patterns);
    changed(ed);
}

pub(crate) fn remove_mode(ed: &mut Editor, id: ModeId) {
    if let Some(detection) = ed.ext.get_mut::<Detection>()
        && detection.modes.remove(&id).is_some()
    {
        changed(ed);
    }
}

fn changed(ed: &mut Editor) {
    ed.ext.get_or_default::<Detection>().generation += 1;
}

pub fn detect(ed: &mut Editor, path: Option<&Path>, text: &Text) -> Option<ModeId> {
    let found = detect_unmapped(ed, path, text)?;
    Some(remapped(ed, found))
}

fn detect_unmapped(ed: &mut Editor, path: Option<&Path>, text: &Text) -> Option<ModeId> {
    let (first, second) = head(text);
    let configured = path.and_then(|path| configured(ed, path));
    let detection = ed.ext.get_or_default::<Detection>();
    if detection.index.as_ref().map(|i| i.generation) != Some(detection.generation) {
        let index = build(ed);
        ed.ext.get_or_default::<Detection>().index = Some(index);
    }
    let ed = &*ed;
    let index = ed.ext.get::<Detection>()?.index.as_ref()?;
    let major = |name: &str| {
        ed.reg
            .modes
            .id(name)
            .filter(|&id| ed.reg.modes.get(id).is_some_and(|d| d.is_major()))
    };
    let target = |priority: u32| match index.targets.get(priority as usize)? {
        Target::Mode(id) => Some(*id).filter(|&id| ed.reg.modes.get(id).is_some_and(|d| d.is_major())),
        Target::Named(name) => major(name),
    };
    if let Some(name) = cookie(&first, &second)
        && let Some(mode) = major(cookie_mode(&name)).or_else(|| index.mode_for_language(ed, &name))
    {
        return Some(mode);
    }
    if let Some(Configured::Project(mode)) = configured {
        return Some(mode);
    }
    if let Some(found) =
        rules::interpreter(&first).and_then(|name| index.interpreter(name).into_iter().find_map(target))
    {
        return Some(found);
    }
    if let Some(Configured::Global(mode)) = configured {
        return Some(mode);
    }
    let first_line = |lines: &[(Arc<Regex>, u32)]| {
        lines
            .iter()
            .filter(|(re, _)| re.is_match(&first))
            .find_map(|&(_, priority)| target(priority))
    };
    if let Some(found) = first_line(&index.first_lines) {
        return Some(found);
    }
    path.and_then(|path| {
        index
            .sniff(path, text)
            .find_map(target)
            .or_else(|| index.find_glob(path, target))
    })
    .or_else(|| first_line(&index.fallback_lines))
}

/// Project mappings precede the shebang interpreter. Global mappings follow it.
#[derive(Clone, Copy, Debug)]
enum Configured {
    Project(ModeId),
    Global(ModeId),
}

fn configured(ed: &mut Editor, path: &Path) -> Option<Configured> {
    let id = ed.reg.options.id(FILES.name)?;
    let project = path
        .parent()
        .and_then(|dir| crate::project::root::lookup(ed, dir))
        .and_then(|root| held(ed, id, &OptScope::Project(root.dir.clone())))
        .map(|(value, _)| value);
    let of_project = project.is_some();
    let value = project.unwrap_or_else(|| effective(ed, id, &OptScope::Global));
    let Value::Map(globs) = &value else {
        return None;
    };
    if globs.is_empty() {
        return None;
    }
    let detection = ed.ext.get_or_default::<Detection>();
    if detection
        .files
        .as_ref()
        .is_none_or(|(compiled, _)| *compiled != value)
    {
        let mut index = Index::new(0);
        for (glob, mode) in globs.iter() {
            let detect = Detect {
                files: vec![Arc::clone(glob)],
                ..Detect::default()
            };
            if let (Some(mode), Ok(patterns)) = (mode.as_str(), compile(&detect)) {
                index.add(Target::Named(Arc::from(mode)), &patterns);
            }
        }
        detection.files = Some((value, index));
    }
    let ed = &*ed;
    let (_, index) = ed.ext.get::<Detection>()?.files.as_ref()?;
    let mode = index.find_glob(path, |priority| match index.targets.get(priority as usize)? {
        Target::Named(name) => ed
            .reg
            .modes
            .id(name)
            .filter(|&id| ed.reg.modes.get(id).is_some_and(|d| d.is_major())),
        Target::Mode(id) => Some(*id),
    })?;
    Some(if of_project {
        Configured::Project(mode)
    } else {
        Configured::Global(mode)
    })
}

fn sniff_head(text: &Text) -> String {
    head_slice(text, 0, text.len().min(SNIFF_BYTES))
}

fn head_slice(text: &Text, start: usize, mut end: usize) -> String {
    loop {
        if let Some(slice) = text.get_slice(start..end) {
            return slice.to_string();
        }
        // A cut inside a character: step back to its start.
        end -= 1;
    }
}

fn head(text: &Text) -> (String, String) {
    let line = |n: u32| {
        let range = text.line_range(n);
        head_slice(text, range.start, range.end.min(range.start + HEAD_BYTES))
    };
    let first = if text.is_empty() { String::new() } else { line(0) };
    let second = if text.line_count() > 1 {
        line(1)
    } else {
        String::new()
    };
    (first, second)
}

fn cookie(first: &str, second: &str) -> Option<String> {
    let line = if first.starts_with("#!") { second } else { first };
    let (_, rest) = line.split_once("-*-")?;
    let (inner, _) = rest.split_once("-*-")?;
    let inner = inner.trim();
    let name = if inner.contains(':') {
        inner.split(';').find_map(|pair| {
            let (key, value) = pair.split_once(':')?;
            key.trim().eq_ignore_ascii_case("mode").then(|| value.trim())
        })?
    } else {
        inner
    };
    let name = name.strip_suffix("-mode").unwrap_or(name);
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

/// Files write `fundamental` for a mode without a language, whatever editor reads them.
fn cookie_mode(name: &str) -> &str {
    if name == "fundamental" { PLAIN_MODE } else { name }
}

/// Assembles the index from the compiled patterns: rules newest first, then modes newest first.
fn build(ed: &Editor) -> Index {
    let Some(detection) = ed.ext.get::<Detection>() else {
        return Index::new(0);
    };
    let mut index = Index::new(detection.generation);
    let globs = detection.rules.iter().map(|r| &r.patterns);
    let globs: usize = globs.chain(detection.modes.values()).map(|p| p.globs.len()).sum();
    index.exact.reserve(globs);
    index.folded.reserve(globs);
    for rule in detection.rules.iter().rev() {
        index.add(Target::Named(Arc::clone(&rule.mode)), &rule.patterns);
    }
    let live: Vec<ModeId> = ed
        .reg
        .modes
        .iter()
        .filter(|(id, d)| d.is_major() && ed.reg.modes.id(&d.name) == Some(*id))
        .map(|(id, _)| id)
        .collect();
    for id in live.into_iter().rev() {
        if let Some(patterns) = detection.modes.get(&id) {
            index.add(Target::Mode(id), patterns);
        }
    }
    index
}

impl Index {
    /// Cookies can name a language whose mode has a different name.
    fn mode_for_language(&self, ed: &Editor, name: &str) -> Option<ModeId> {
        let languages = languages(ed);
        self.targets.iter().find_map(|target| {
            let Target::Mode(id) = *target else {
                return None;
            };
            let language = ed.reg.modes.get(id)?.language?;
            languages.matches_name(language, name).then_some(id)
        })
    }

    fn new(generation: u64) -> Index {
        Index {
            generation,
            targets: Vec::new(),
            interpreter_names: FxHashMap::default(),
            interpreters: Vec::new(),
            first_lines: Vec::new(),
            fallback_lines: Vec::new(),
            sniffs: Vec::new(),
            exact: GlobTable::default(),
            folded: GlobTable::default(),
        }
    }

    fn add(&mut self, target: Target, patterns: &Patterns) {
        let Ok(priority) = u32::try_from(self.targets.len()) else {
            return;
        };
        self.targets.push(target);
        for (glob, specificity) in &patterns.globs {
            self.exact.add(glob, false, (*specificity, priority));
            self.folded.add(glob, true, (*specificity, priority));
        }
        for name in &patterns.interpreter_names {
            self.interpreter_names
                .entry(Arc::clone(name))
                .or_default()
                .push(priority);
        }
        self.interpreters
            .extend(patterns.interpreters.iter().map(|re| (Arc::clone(re), priority)));
        // User first-line rules precede filename matches. A mode's first-line pattern is a fallback.
        let lines = match self.targets.last() {
            Some(Target::Mode(_)) => &mut self.fallback_lines,
            _ => &mut self.first_lines,
        };
        lines.extend(patterns.first_line.iter().map(|re| (Arc::clone(re), priority)));
        self.sniffs
            .extend(patterns.sniff.iter().map(|sniff| (Arc::clone(sniff), priority)));
    }

    fn interpreter(&self, name: &str) -> SmallVec<[u32; 2]> {
        let mut found: SmallVec<[u32; 2]> = self
            .interpreter_names
            .get(name)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        found.extend(
            self.interpreters
                .iter()
                .filter(|(pattern, _)| pattern.is_match(name))
                .map(|&(_, priority)| priority),
        );
        found.sort_unstable();
        found
    }

    fn sniff<'a>(&'a self, path: &Path, text: &Text) -> impl Iterator<Item = u32> + 'a {
        let name = path
            .file_name()
            .map(|name| rules::sans_versions(&name.to_string_lossy()).to_owned())
            .unwrap_or_default();
        let full = ned_platform::path::shown(&path.with_file_name(&name)).into_owned();
        let named: SmallVec<[&(Arc<Sniffer>, u32); 2]> = self
            .sniffs
            .iter()
            .filter(|(sniff, _)| sniff.names(&name, &full))
            .collect();
        let head = if named.is_empty() {
            String::new()
        } else {
            sniff_head(text)
        };
        named
            .into_iter()
            .filter(move |(sniff, _)| sniff.head.is_match(&head))
            .map(|&(_, priority)| priority)
    }

    /// Case-sensitive matches take priority, then specificity, then target priority.
    fn find_glob(&self, path: &Path, target: impl Fn(u32) -> Option<ModeId>) -> Option<ModeId> {
        let file_name = path.file_name()?.to_string_lossy();
        rules::names(&file_name).find_map(|name| {
            let full = path.with_file_name(name);
            let full_text = ned_platform::path::shown(&full);
            let exact = self.exact.matches(name, &full_text, Path::new(&*full_text));
            if let Some(found) = exact.into_iter().find_map(&target) {
                return Some(found);
            }
            let lower_name = name.to_lowercase();
            let lower_text = full_text.to_lowercase();
            self.folded
                .matches(&lower_name, &lower_text, Path::new(&lower_text))
                .into_iter()
                .find_map(&target)
        })
    }
}

impl GlobTable {
    fn reserve(&mut self, globs: usize) {
        self.suffixes.reserve(globs);
        self.names.reserve(globs);
    }

    fn add(&mut self, glob: &NameGlob, fold: bool, rank: Ranked) {
        match glob {
            NameGlob::Suffix(suffix) => {
                let Suffix { last, whole } = suffix.get(fold);
                self.suffixes.entry(last).or_default().push((whole, rank));
            }
            NameGlob::Name(name) => self.names.entry(name.get(fold)).or_default().push(rank),
            NameGlob::Path(path) => self.paths.entry(path.get(fold)).or_default().push(rank),
            NameGlob::Prefix(prefix) => self.prefixes.push((prefix.get(fold), rank)),
            NameGlob::PathEnd(end) => self.path_ends.push((end.get(fold), rank)),
            NameGlob::Other(matcher) => self.others.push((matcher.get(fold), rank)),
        }
    }

    fn matches(&self, name: &str, text: &str, path: &Path) -> SmallVec<[u32; 4]> {
        let mut found: SmallVec<[Ranked; 4]> = SmallVec::new();
        if let Some((_, last)) = name.rsplit_once('.')
            && let Some(suffixes) = self.suffixes.get(last)
        {
            let ends_with = |suffix: &str| name.strip_suffix(suffix).is_some_and(|rest| rest.ends_with('.'));
            found.extend(
                suffixes
                    .iter()
                    .filter(|(suffix, _)| ends_with(suffix))
                    .map(|&(_, rank)| rank),
            );
        }
        found.extend(self.names.get(name).into_iter().flatten().copied());
        found.extend(self.paths.get(text).into_iter().flatten().copied());
        let starting = self
            .prefixes
            .iter()
            .filter(|(prefix, _)| name.starts_with(&**prefix));
        found.extend(starting.map(|&(_, rank)| rank));
        let ending = self
            .path_ends
            .iter()
            .filter(|(end, _)| text.ends_with(&**end) || end.strip_prefix('/') == Some(text));
        found.extend(ending.map(|&(_, rank)| rank));
        found.extend(
            self.others
                .iter()
                .filter(|(matcher, _)| matcher.is_match(path))
                .map(|&(_, rank)| rank),
        );
        found.sort_unstable_by_key(|&(specificity, priority)| (Reverse(specificity), priority));
        found.into_iter().map(|(_, priority)| priority).collect()
    }
}

fn glob_matcher(pattern: &str, fold: bool) -> Option<GlobMatcher> {
    rules::file_glob(pattern, fold)
        .ok()
        .map(|glob| warmed(glob.compile_matcher(), |m, s| m.is_match(s)))
}

fn name_glob(pattern: &str) -> Option<NameGlob> {
    let literal = |s: &str| !s.is_empty() && !s.contains(['*', '?', '[', ']', '{', '}', '\\']);
    let name = |s: &str| literal(s) && !s.contains('/');
    let relative = pattern.strip_prefix("**/").unwrap_or(pattern);
    if let Some(suffix) = relative.strip_prefix("*.").filter(|s| name(s)) {
        return Some(NameGlob::Suffix(Cased {
            exact: Suffix::of(suffix),
            folded: Suffix::of(&suffix.to_lowercase()),
        }));
    }
    if name(relative) {
        return Some(NameGlob::Name(Cased::of(relative)));
    }
    if let Some(prefix) = relative.strip_suffix('*').filter(|s| name(s)) {
        return Some(NameGlob::Prefix(Cased::of(prefix)));
    }
    if literal(pattern)
        && (pattern.starts_with('/') || ned_platform::path::is_absolute_in(pattern, Style::HOST))
    {
        return Some(NameGlob::Path(Cased::of(pattern)));
    }
    if literal(relative) {
        return Some(NameGlob::PathEnd(Cased::of(&format!("/{relative}"))));
    }
    Some(NameGlob::Other(Cased {
        exact: Arc::new(glob_matcher(pattern, false)?),
        folded: Arc::new(glob_matcher(&pattern.to_lowercase(), false)?),
    }))
}

/// The regex cache is per thread. Registration runs on the same thread as detection,
/// so one search here avoids hundreds of cold searches on the first visit.
fn warmed<T>(pattern: T, search: impl FnOnce(&T, &str) -> bool) -> T {
    let _ = search(&pattern, WARM_UP);
    pattern
}

fn invalid(message: String) -> RegisterError {
    RegisterError::Invalid(Arc::from(message))
}

pub(crate) fn compile(detect: &Detect) -> Result<Patterns, RegisterError> {
    let globs = detect
        .files
        .iter()
        .map(|g| {
            name_glob(g)
                .map(|glob| (glob, rules::specificity(g)))
                .ok_or_else(|| invalid(format!("the file glob `{g}` does not compile")))
        })
        .collect::<Result<_, _>>()?;
    let (names, patterns): (Vec<&Arc<str>>, Vec<&Arc<str>>) = detect
        .interpreters
        .iter()
        .partition(|pattern| plain_names(pattern));
    let interpreter_names = names
        .into_iter()
        .flat_map(|names| names.split('|'))
        .map(Arc::from)
        .collect();
    let interpreters = patterns
        .into_iter()
        .map(|pattern| {
            rules::interpreter_pattern(pattern)
                .map(|re| Arc::new(warmed(re, |re, s| re.is_match(s))))
                .map_err(|err| {
                    invalid(format!(
                        "the interpreter pattern `{pattern}` does not compile: {err}"
                    ))
                })
        })
        .collect::<Result<_, _>>()?;
    let first_line = detect
        .first_line
        .as_deref()
        .map(|pattern| Regex::new(pattern).map(|re| Arc::new(warmed(re, |re, s| re.is_match(s)))))
        .transpose()
        .map_err(|err| invalid(format!("the first-line pattern does not compile: {err}")))?;
    let sniff = detect.sniff.as_ref().map(compile_sniff).transpose()?;
    Ok(Patterns {
        globs,
        interpreter_names,
        interpreters,
        first_line,
        sniff,
    })
}

fn plain_names(pattern: &str) -> bool {
    pattern.split('|').all(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn compile_sniff(sniff: &Sniff) -> Result<Arc<Sniffer>, RegisterError> {
    let (mut names, mut paths) = (Vec::new(), Vec::new());
    for g in &sniff.files {
        let glob =
            glob_matcher(g, true).ok_or_else(|| invalid(format!("the file glob `{g}` does not compile")))?;
        if g.contains('/') { &mut paths } else { &mut names }.push(glob);
    }
    let head = RegexBuilder::new(&sniff.head)
        .multi_line(true)
        .build()
        .map_err(|err| invalid(format!("the content pattern does not compile: {err}")))?;
    Ok(Arc::new(Sniffer { names, paths, head }))
}

fn compile_rule(rule: &FileRule) -> Result<Patterns, RegisterError> {
    if rule.mode.is_empty() {
        return Err(invalid(String::from("a file type rule needs a mode")));
    }
    let mut detect = Detect::default();
    match &rule.matcher {
        Matcher::Glob(pattern) => detect.files.push(Arc::clone(pattern)),
        Matcher::Interpreter(name) if name.is_empty() => {
            return Err(invalid(String::from("an empty interpreter name")));
        }
        Matcher::Interpreter(name) => detect.interpreters.push(Arc::clone(name)),
        Matcher::FirstLine(pattern) => detect.first_line = Some(Arc::clone(pattern)),
    }
    compile(&detect)
}

pub(crate) fn detect_buffer(ed: &mut Editor, buffer: BufferId) -> Option<ModeId> {
    let b = ed.buffers.get(buffer)?;
    let path = b.file.as_ref().map(|f| f.path.clone());
    let text = b.text().clone();
    detect(ed, path.as_deref(), &text)
}

pub const TEXT_MODE: &str = "text";

/// Leave logs and tables unwrapped because each line is a record.
const UNWRAPPED: [&str; 2] = ["log", "csv"];

pub(crate) fn plain(ed: &mut Editor, buffer: BufferId) -> Option<ModeId> {
    ed.buffers.get(buffer)?.file.as_ref()?;
    plain_file(ed, buffer)
}

pub(crate) fn plain_file(ed: &mut Editor, buffer: BufferId) -> Option<ModeId> {
    let plain = super::named(ed, TEXT_MODE)?;
    let b = ed.buffers.get_mut(buffer)?;
    b.ext.insert(PlainFallback);
    Some(plain)
}

struct PlainFallback;

pub(crate) fn detected(ed: &mut Editor, buffer: BufferId) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.ext.remove::<PlainFallback>();
    }
}

/// Saving a file in fallback plain-text mode adds no final line break.
pub fn plain_fallback(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers.get(buffer).is_some_and(|b| {
        b.ext.get::<PlainFallback>().is_some() && super::named(ed, TEXT_MODE) == Some(b.major)
    })
}

pub(crate) fn unwrapped(ed: &Editor, buffer: BufferId) -> bool {
    ed.buffers
        .get(buffer)
        .and_then(|b| {
            b.file
                .as_ref()?
                .path
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
        })
        .is_some_and(|ext| UNWRAPPED.contains(&ext.as_str()))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(globs: &[&str]) -> Index {
        let mut index = Index::new(0);
        for (i, glob) in globs.iter().enumerate() {
            let detect = Detect {
                files: vec![Arc::from(*glob)],
                ..Detect::default()
            };
            let id = ModeId(u32::try_from(i).expect("few globs"));
            index.add(Target::Mode(id), &compile(&detect).expect("compiles"));
        }
        index
    }

    #[test]
    fn globs_match_names_or_path_ends_and_fold_case_last() {
        let index = index(&[
            "*.rs",
            ".git/COMMIT_EDITMSG",
            "*.md",
            "*.MD",
            "*.tar.gz",
            "Makefile",
            "*.[ch]",
            "Dockerfile*",
            "/etc/hosts",
            "**/.ssh/config",
        ]);
        let found = |path: &str| {
            index.find_glob(Path::new(path), |p| match index.targets.get(p as usize)? {
                Target::Mode(m) => Some(*m),
                Target::Named(_) => None,
            })
        };
        assert_eq!(found("/src/main.rs"), Some(ModeId(0)));
        assert_eq!(found("/src/main.rs~"), Some(ModeId(0)), "a backup");
        assert_eq!(found("/src/main.rs.~2~"), Some(ModeId(0)), "a numbered backup");
        assert_eq!(found("/repo/.git/COMMIT_EDITMSG"), Some(ModeId(1)));
        assert_eq!(found(".git/COMMIT_EDITMSG"), Some(ModeId(1)));
        assert_eq!(found("other.git/COMMIT_EDITMSG"), None);
        assert_eq!(
            found("/repo/COMMIT_EDITMSG"),
            None,
            "the glob names the directory too"
        );
        assert_eq!(found("/README.MD"), Some(ModeId(3)), "an exact match first");
        assert_eq!(
            found("/NOTES.Md"),
            Some(ModeId(2)),
            "then ignoring case, by priority"
        );
        assert_eq!(found("/x/a.tar.gz"), Some(ModeId(4)), "a suffix with a dot");
        assert_eq!(found("/x/a.gz"), None);
        assert_eq!(found("/x/Makefile"), Some(ModeId(5)), "a literal name");
        assert_eq!(
            found("/x/makefile"),
            Some(ModeId(5)),
            "a literal name ignoring case"
        );
        assert_eq!(found("/x/main.c"), Some(ModeId(6)), "another glob");
        assert_eq!(found("/x/MAIN.H"), Some(ModeId(6)), "another glob ignoring case");
        assert_eq!(found("/x/Dockerfile.dev"), Some(ModeId(7)), "a literal prefix");
        assert_eq!(
            found("/x/dockerfile"),
            Some(ModeId(7)),
            "a literal prefix ignoring case"
        );
        assert_eq!(found("/etc/hosts"), Some(ModeId(8)), "an absolute path");
        assert_eq!(found("/x/etc/hosts"), None, "only that path");
        assert_eq!(found("/home/u/.ssh/config"), Some(ModeId(9)), "a path end");
        assert_eq!(found("/home/u/ssh/config"), None);
        assert_eq!(found("/main.go"), None);
        assert_eq!(found("/.rs"), Some(ModeId(0)), "`*` matches nothing too");
        if Style::HOST == Style::Windows {
            // Globs match the shown form, whatever separators the path has.
            assert_eq!(found(r"C:\repo\.git\COMMIT_EDITMSG"), Some(ModeId(1)));
            assert_eq!(found(r"C:\Users\u\.ssh\config"), Some(ModeId(9)), "a path end");
        }
    }
}
