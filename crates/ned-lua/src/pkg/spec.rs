// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::{Path, PathBuf};

use ned_core::keymap::map::SlotKey;
use ned_core::keymap::resolve::GLOBAL_MAP;
use ned_core::registry::{RegisterError, Registrar};
use semver::{Version as SemVer, VersionReq};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Git(String),
    /// A local checkout, used in place and never cloned (`file:`).
    Local(PathBuf),
}

impl Source {
    pub fn locator(&self) -> String {
        match self {
            Source::Git(url) => url.clone(),
            Source::Local(dir) => format!("file:{}", dir.display()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Version {
    /// The default branch.
    Default,
    Range(VersionReq),
    Tag(String),
    Branch(String),
    Commit(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LazyKey {
    pub map: String,
    pub keys: String,
    pub command: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lazy {
    pub commands: Vec<String>,
    pub modes: Vec<String>,
    /// The modes the package's own manifest adds, each with its line there.
    pub manifest_modes: Vec<(String, usize)>,
    pub events: Vec<String>,
    pub keys: Vec<LazyKey>,
    /// The global keys its manifest lists, which run what the package binds them to.
    pub global_keys: Vec<String>,
}

impl Lazy {
    pub fn any(&self) -> bool {
        !(self.commands.is_empty()
            && self.modes.is_empty()
            && self.events.is_empty()
            && self.keys.is_empty()
            && self.global_keys.is_empty())
    }

    /// Spec bindings take precedence over manifest keys.
    pub(crate) fn add_global_keys(&mut self, keys: Vec<String>) {
        for key in keys {
            let same = |other: &str| match (SlotKey::parse(other), SlotKey::parse(&key)) {
                (Ok(a), Ok(b)) => a == b,
                _ => other == key,
            };
            let bound = self.keys.iter().any(|k| k.map == GLOBAL_MAP && same(&k.keys));
            if !bound && !self.global_keys.iter().any(|k| same(k)) {
                self.global_keys.push(key);
            }
        }
    }

    pub fn stub_commands(&self) -> Vec<String> {
        let mut all = self.commands.clone();
        for key in &self.keys {
            if !all.contains(&key.command) {
                all.push(key.command.clone());
            }
        }
        all
    }
}

/// A package spec without its `config` function (which stays in Lua).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    pub name: String,
    pub source: Source,
    pub version_text: Option<String>,
    pub version: Version,
    pub enabled: bool,
    /// The packages it needs, added before it. Each parent supplies its own source.
    pub deps: Vec<(String, Source)>,
    pub lazy: Lazy,
    /// The argv run in its directory after an install or update.
    pub build: Vec<String>,
}

fn forge(host: &str, path: &str) -> Option<String> {
    let mut parts = path.split('/');
    let valid = matches!((parts.next(), parts.next(), parts.next()), (Some(o), Some(r), None) if !o.is_empty() && !r.is_empty());
    valid.then(|| format!("https://{host}/{path}"))
}

/// Resolve relative `file:` paths from the configuration directory.
pub fn parse_source(text: &str, base: &Path) -> Result<Source, String> {
    let text = text.trim();
    if let Some(dir) = text.strip_prefix("file:") {
        if dir.is_empty() {
            return Err("`file:` names no directory".to_owned());
        }
        return Ok(Source::Local(ned_core::files::visit::resolve_path(
            base,
            Path::new(dir),
        )));
    }
    let shorthands = [
        ("github:", "github.com"),
        ("gitlab:", "gitlab.com"),
        ("codeberg:", "codeberg.org"),
    ];
    for (prefix, host) in shorthands {
        if let Some(path) = text.strip_prefix(prefix) {
            return forge(host, path)
                .map(Source::Git)
                .ok_or_else(|| format!("`{text}`: write {prefix}OWNER/REPO"));
        }
    }
    if text.starts_with('-') {
        // git would read it as an option.
        return Err(format!("`{text}` is no source: it starts with `-`"));
    }
    let url_like = text.contains("://") || text.starts_with("git@") || Path::new(text).is_absolute();
    if url_like {
        Ok(Source::Git(text.to_owned()))
    } else {
        Err(format!(
            "`{text}` is no source (github:, gitlab:, codeberg:, a git URL or file:)"
        ))
    }
}

pub fn default_name(source: &Source) -> String {
    let text = match source {
        Source::Git(url) if Path::new(url).is_absolute() => ned_platform::path::shown(Path::new(url)),
        Source::Git(url) => std::borrow::Cow::Borrowed(url.as_str()),
        Source::Local(dir) => ned_platform::path::shown(dir),
    };
    let last = text
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default();
    let last = last.strip_suffix(".git").unwrap_or(last);
    last.strip_prefix("ned-").unwrap_or(last).to_owned()
}

/// The name must also be safe as a single checkout directory name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub fn tag_version(tag: &str) -> Option<SemVer> {
    SemVer::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

/// `v1.2.3` pins a tag, while `1.2.3` is a semver range.
/// Unrecognized versions fall back to branches, which git checks later.
pub fn parse_version(text: Option<&str>) -> Result<Version, String> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(Version::Default);
    };
    if super::lock::is_commit(text) {
        return Ok(Version::Commit(text.to_ascii_lowercase()));
    }
    if text.starts_with('v') && tag_version(text).is_some() {
        return Ok(Version::Tag(text.to_owned()));
    }
    let looks_like_range = text
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || "^~=<>*".contains(c));
    if looks_like_range {
        return VersionReq::parse(text)
            .map(Version::Range)
            .map_err(|err| format!("version `{text}`: {err}"));
    }
    if text.contains(char::is_whitespace) || text.starts_with('-') {
        return Err(format!("version `{text}` is no range, tag, branch or commit"));
    }
    Ok(Version::Branch(text.to_owned()))
}

/// A range admits a pre-release only when it names one.
pub fn pick_tag<'a>(version: &Version, tags: &'a [(String, String)]) -> Option<&'a (String, String)> {
    match version {
        Version::Range(req) => tags
            .iter()
            .filter_map(|t| tag_version(&t.0).filter(|v| req.matches(v)).map(|v| (v, t)))
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, t)| t),
        Version::Tag(name) => tags.iter().find(|t| t.0 == *name),
        _ => None,
    }
}

/// For `0.x`, a minor step counts as a major change.
pub fn crosses_major(old: Option<&str>, new: Option<&str>) -> bool {
    match (old.and_then(tag_version), new.and_then(tag_version)) {
        (Some(a), Some(b)) if a.major == 0 && b.major == 0 => a.minor != b.minor,
        (Some(a), Some(b)) => a.major != b.major,
        _ => false,
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_expand_their_shorthands() {
        let base = Path::new("/home/u/.config/ned");
        assert_eq!(
            parse_source("github:example/ned-glsl", base),
            Ok(Source::Git("https://github.com/example/ned-glsl".to_owned()))
        );
        assert_eq!(
            parse_source("codeberg:a/b", base),
            Ok(Source::Git("https://codeberg.org/a/b".to_owned()))
        );
        assert!(parse_source("gitlab:only-owner", base).is_err());
        assert!(parse_source("github:a/b/c", base).is_err());
        assert_eq!(
            parse_source("file:pkgs/x", base),
            Ok(Source::Local(PathBuf::from("/home/u/.config/ned/pkgs/x")))
        );
        let repo = if ned_platform::RUNNING_ON_WINDOWS {
            "C:/srv/git/ned-lib.git"
        } else {
            "/srv/git/ned-lib.git"
        };
        assert_eq!(parse_source(repo, base), Ok(Source::Git(repo.to_owned())));
        assert!(parse_source("glsl", base).is_err());
        assert!(
            parse_source("--upload-pack=touch x;://h/r", base).is_err(),
            "git would read it as an option"
        );
    }

    #[test]
    fn the_newest_matching_tag_wins() {
        let tags: Vec<(String, String)> =
            [("v1.1.0", "a"), ("v1.3.1", "b"), ("v2.0.0", "c"), ("v1.3.0", "d")]
                .iter()
                .map(|(t, r)| ((*t).to_owned(), (*r).to_owned()))
                .collect();
        let req = parse_version(Some("^1.2")).expect("a range");
        assert_eq!(pick_tag(&req, &tags).map(|t| t.1.as_str()), Some("b"));
        let exact = parse_version(Some("v1.1.0")).expect("a tag");
        assert_eq!(pick_tag(&exact, &tags).map(|t| t.1.as_str()), Some("a"));
        assert!(pick_tag(&parse_version(Some("^3")).expect("a range"), &tags).is_none());
        assert!(crosses_major(Some("v1.3.1"), Some("v2.0.0")));
        assert!(!crosses_major(Some("v1.1.0"), Some("v1.3.1")));
        assert!(crosses_major(Some("0.1.0"), Some("0.2.0")));
    }
}
