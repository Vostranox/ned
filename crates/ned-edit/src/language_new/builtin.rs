// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::LanguageId;
use ned_core::syntax::languages::builtin_languages;
use ned_lang::{grammar::VENDORED_UPSTREAMS, pack};

pub(super) struct Builtin {
    pub name: String,
    pub mode: String,
    pub hint: String,
    pub path: String,
}

/// Exclude drive paths and git remote helpers.
pub(super) fn scp_remote(url: &str) -> Option<(&str, &str)> {
    let (host, path) = url.split_once(':')?;
    if host.is_empty() || host.contains(['/', '\\']) || host.len() == 1 || path.starts_with(':') {
        return None;
    }
    // `htps:/host/repo` is a mistyped URL, not the ssh host `htps`.
    if path.starts_with('/') && !host.contains(['.', '@']) {
        return None;
    }
    Some((host, path))
}

/// The same repository can be cloned over HTTPS, the git protocol or SSH.
fn repo_key(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let remote = if let Some((_, remote)) = url.split_once("://") {
        remote.split_once('/')
    } else {
        scp_remote(url)
    };
    let Some((host, path)) = remote else {
        return url.to_owned();
    };
    let host = host.rsplit('@').next().unwrap_or(host);
    if host.eq_ignore_ascii_case("github.com") {
        format!("github.com/{}", path.to_ascii_lowercase())
    } else {
        format!("{}/{path}", host.to_ascii_lowercase())
    }
}

pub(super) fn find(url: &str) -> Option<Builtin> {
    let key = repo_key(url);
    let packs = pack::repositories().iter().filter_map(|(p, git, path)| {
        if repo_key(git) != key {
            return None;
        }
        let head = p.head(LanguageId(0));
        Some((std::sync::Arc::new(head.def), head.mode.name, path.as_str()))
    });
    let bundled = VENDORED_UPSTREAMS
        .iter()
        .filter(|(_, git, ..)| repo_key(git) == key)
        .flat_map(|&(name, _, path, _)| {
            builtin_languages()
                .iter()
                .filter(move |def| def.grammar.as_ref().is_some_and(|g| g.name.as_ref() == name))
                .map(move |def| (def.clone(), None, path))
        });
    // Prefer a language with files and the repository's own name over sibling dialects and injections.
    let basename = key.rsplit('/').next()?.trim_start_matches("tree-sitter-");
    let (def, mode, path) = packs
        .chain(bundled)
        .min_by_key(|(def, _, _)| (def.detect.files.is_empty(), def.name.as_ref() != basename))?;
    let example = def
        .detect
        .files
        .iter()
        .find_map(|f| f.strip_prefix("*."))
        .map(|ext| format!("open a .{ext} file"))
        .or_else(|| def.detect.files.first().map(|f| format!("open {f}")))
        .unwrap_or_else(|| "available in embedded code".to_owned());
    Some(Builtin {
        name: def.name.to_string(),
        mode: mode.unwrap_or_else(|| def.name.clone()).to_string(),
        hint: format!("{} is built in: {example}", def.display_name),
        path: path.to_owned(),
    })
}
