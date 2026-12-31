// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Match Linux fontconfig's choices for PNG goldens on other platforms.
//! Only the subset of fontconfig syntax used in `tests/fonts/` is supported.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use super::parse::{FaceInfo, faces_of};
use super::{
    Coverage, FaceRef, FallbackFace, FontError, FontSource, FontSpec, load_face, nul_free, same_family,
    sort_families,
};

#[derive(Debug)]
struct Face {
    path: PathBuf,
    info: FaceInfo,
    coverage: Arc<Coverage>,
}

#[derive(Debug, Default, PartialEq)]
struct Config {
    dirs: Vec<PathBuf>,
    rejects: Vec<String>,
    aliases: Vec<(String, Vec<String>)>,
}

#[derive(Debug)]
pub struct PinnedSource {
    aliases: Vec<(String, Vec<String>)>,
    faces: Mutex<Vec<Arc<Face>>>,
}

impl PinnedSource {
    pub fn from_config(config: &Path) -> Result<Self, FontError> {
        let text = fs::read_to_string(config)
            .map_err(|err| FontError::Init(format!("cannot read {}: {err}", config.display())))?;
        let base = config.parent().unwrap_or(Path::new("."));
        let config = parse_config(&text, base);
        let mut files = Vec::new();
        for dir in &config.dirs {
            scan(dir, &mut files, &mut Vec::new());
        }
        let faces = files
            .into_iter()
            .filter(|path| {
                // fontconfig's globs are written with `/`, which a Windows path shows as well.
                let name = crate::path::shown(path);
                !config.rejects.iter().any(|glob| glob_matches(glob, &name))
            })
            .flat_map(|path| faces_in(&path).unwrap_or_default())
            .collect();
        Ok(Self {
            aliases: config.aliases,
            faces: Mutex::new(faces),
        })
    }

    /// Track the current expansion path to break alias cycles.
    fn expand(&self, family: &str, into: &mut Vec<String>, visiting: &mut Vec<String>) {
        if into
            .iter()
            .chain(visiting.iter())
            .any(|known| same_family(known, family))
        {
            return;
        }
        if let Some((_, prefer)) = self.aliases.iter().find(|(alias, _)| same_family(alias, family)) {
            visiting.push(family.to_owned());
            for preferred in prefer {
                self.expand(preferred, into, visiting);
            }
            visiting.pop();
        }
        into.push(family.to_owned());
    }

    fn families_of(&self, family: &str) -> Vec<String> {
        let mut families = Vec::new();
        self.expand(family, &mut families, &mut Vec::new());
        families
    }

    fn snapshot(&self) -> Vec<Arc<Face>> {
        self.faces.lock().clone()
    }
}

fn faces_in(path: &Path) -> Result<Vec<Arc<Face>>, FontError> {
    let data = load_face(path)?;
    Ok(faces_of(data.as_ref())
        .into_iter()
        .map(|info| {
            Arc::new(Face {
                path: path.to_owned(),
                coverage: Arc::new(info.coverage.clone()),
                info,
            })
        })
        .collect())
}

/// Scan order breaks ties. Visit files before subdirectories.
fn scan(dir: &Path, files: &mut Vec<PathBuf>, ancestors: &mut Vec<PathBuf>) {
    let Ok(real) = dir.canonicalize() else { return };
    if ancestors.contains(&real) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    ancestors.push(real);
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    let mut subdirs = Vec::new();
    for path in entries {
        if path.is_dir() {
            subdirs.push(path);
        } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            ["ttf", "otf", "ttc", "otc"]
                .iter()
                .any(|known| e.eq_ignore_ascii_case(known))
        }) {
            files.push(path);
        }
    }
    for dir in subdirs {
        scan(&dir, files, ancestors);
    }
    ancestors.pop();
}

fn parse_config(text: &str, base: &Path) -> Config {
    let text = without_comments(text);
    let mut config = Config::default();
    for (attrs, dir) in elements(&text, "dir") {
        let dir = dir.trim();
        let path = Path::new(dir);
        config
            .dirs
            .push(if path.is_absolute() && !attrs.contains("relative") {
                path.to_owned()
            } else {
                base.join(path)
            });
    }
    for (_, reject) in elements(&text, "rejectfont") {
        config
            .rejects
            .extend(elements(reject, "glob").map(|(_, glob)| glob.trim().to_owned()));
    }
    for (_, alias) in elements(&text, "alias") {
        let (name, rest) = alias.split_once("<prefer>").unwrap_or((alias, ""));
        let Some((_, name)) = elements(name, "family").next() else {
            continue;
        };
        let prefer = elements(rest, "family")
            .map(|(_, family)| family.trim().to_owned())
            .collect();
        config.aliases.push((name.trim().to_owned(), prefer));
    }
    config
}

fn without_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        rest = rest[start..]
            .find("-->")
            .map_or("", |end| &rest[start + end + 3..]);
    }
    out.push_str(rest);
    out
}

fn elements<'a>(text: &'a str, tag: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut rest = text;
    std::iter::from_fn(move || {
        loop {
            let start = rest.find(&open)?;
            let after = &rest[start + open.len()..];
            // `<dir` must not match `<dirs>`: the name ends at a blank or `>`.
            if !after.starts_with(|c: char| c == '>' || c.is_whitespace()) {
                rest = after;
                continue;
            }
            let head_end = after.find('>')?;
            let attrs = &after[..head_end];
            let body = &after[head_end + 1..];
            let end = body.find(&close)?;
            rest = &body[end + close.len()..];
            return Some((attrs, &body[..end]));
        }
    })
}

/// `*` also matches `/`.
fn glob_matches(glob: &str, name: &str) -> bool {
    let mut parts = glob.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// Approximate fontconfig's orthographies for the scripts the pinned fonts cover.
fn orthography(lang: &str) -> Option<Vec<char>> {
    let primary = lang.split(['-', '_']).next().unwrap_or(lang).to_ascii_lowercase();
    let range = |from: u32, to: u32| (from..=to).filter_map(char::from_u32).collect::<Vec<char>>();
    match primary.as_str() {
        "en" | "de" | "fr" | "es" | "it" | "nl" | "pt" | "sv" | "da" | "nb" | "nn" | "no" | "fi" => {
            let mut letters = range(u32::from('a'), u32::from('z'));
            letters.extend(range(u32::from('A'), u32::from('Z')));
            Some(letters)
        }
        "he" => Some(range(0x5d0, 0x5ea)),
        "ar" => Some(range(0x621, 0x63a)),
        "ja" => Some(
            [
                range(0x3041, 0x3093),
                range(0x30a1, 0x30f3),
                range(0x4e00, 0x4e10),
            ]
            .concat(),
        ),
        "zh" => Some(range(0x4e00, 0x4e10)),
        "ko" => Some(range(0xac00, 0xac10)),
        _ => None,
    }
}

fn default_lang() -> String {
    ["FC_LANG", "LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()))
        .map(|locale| locale.split(['.', '@']).next().unwrap_or("").to_owned())
        .filter(|locale| !locale.is_empty() && locale != "C" && locale != "POSIX")
        .unwrap_or_else(|| "en".to_owned())
}

fn style_distance(face: &FaceInfo, spec: &FontSpec) -> (bool, u16) {
    (face.italic != spec.italic, face.weight.abs_diff(spec.weight))
}

fn family_rank(face: &FaceInfo, families: &[String]) -> usize {
    families
        .iter()
        .position(|family| face.families.iter().any(|f| same_family(f, family)))
        .unwrap_or(usize::MAX)
}

fn face_ref(face: &Face) -> FaceRef {
    FaceRef {
        path: face.path.clone(),
        index: face.info.index,
        instance: face.info.instance,
        name: face.info.full.clone(),
    }
}

impl FontSource for PinnedSource {
    fn resolve(&self, spec: &FontSpec) -> Result<FaceRef, FontError> {
        nul_free(&spec.family)?;
        let mut families = self.families_of(&spec.family);
        self.expand(
            if spec.proportional {
                "sans-serif"
            } else {
                "monospace"
            },
            &mut families,
            &mut Vec::new(),
        );
        let faces = self.snapshot();
        faces
            .iter()
            .enumerate()
            .min_by_key(|(order, face)| {
                let info = &face.info;
                (family_rank(info, &families), style_distance(info, spec), *order)
            })
            .map(|(_, face)| face_ref(face))
            .ok_or_else(|| FontError::NoMatch(spec.family.clone()))
    }

    fn has_family(&self, family: &str) -> Result<bool, FontError> {
        nul_free(family)?;
        let installed = self
            .snapshot()
            .iter()
            .any(|face| face.info.families.iter().any(|f| same_family(f, family)));
        Ok(installed || self.aliases.iter().any(|(alias, _)| same_family(alias, family)))
    }

    fn fallback_list(
        &self,
        spec: &FontSpec,
        lang: Option<&str>,
        color: bool,
    ) -> Result<Vec<FallbackFace>, FontError> {
        nul_free(&spec.family)?;
        if let Some(lang) = lang {
            nul_free(lang)?;
        }
        let families = self.families_of(&spec.family);
        // fontconfig appends the locale's language even when a language was requested.
        let mut langs: Vec<Vec<char>> = Vec::new();
        for lang in lang.map(str::to_owned).into_iter().chain([default_lang()]) {
            if let Some(chars) = orthography(&lang)
                && !langs.contains(&chars)
            {
                langs.push(chars);
            }
        }
        let faces = self.snapshot();
        let supports = |face: &Face, lang: &[char]| lang.iter().all(|&c| face.coverage.contains(c));
        // With colour off, fontconfig prefers monochrome faces even over a closer family match.
        let key = |order: usize, lang: usize| {
            let face: &Face = &faces[order];
            (
                face.info.color != color,
                family_rank(&face.info, &families),
                lang,
                style_distance(&face.info, spec),
                std::cmp::Reverse(face.info.revision),
                order,
            )
        };
        let first_lang = |face: &Face| {
            langs
                .iter()
                .position(|lang| supports(face, lang))
                .unwrap_or(langs.len())
        };
        let mut sorted: Vec<usize> = (0..faces.len()).collect();
        sorted.sort_by_key(|&i| key(i, first_lang(&faces[i])));
        // As `FcFontSetSort`: only the first face of the sorted list that supports a language keeps its
        // rank for it; the others are sorted as if they supported none.
        let mut satisfied = vec![false; langs.len()];
        let mut rank = vec![usize::MAX; faces.len()];
        for &i in &sorted {
            for (j, lang) in langs.iter().enumerate() {
                if !satisfied[j] && supports(&faces[i], lang) {
                    satisfied[j] = true;
                    rank[i] = rank[i].min(j);
                }
            }
        }
        sorted.sort_by_key(|&i| key(i, rank[i]));
        let mut kept: Vec<FallbackFace> = Vec::new();
        for face in sorted.into_iter().map(|i| &faces[i]) {
            if face.coverage.adds_to(kept.iter().map(|k| &*k.coverage)) {
                kept.push(FallbackFace {
                    face: face_ref(face),
                    coverage: Arc::clone(&face.coverage),
                    color: face.info.color,
                    han_first: false,
                });
            }
        }
        Ok(kept)
    }

    fn families(&self) -> Result<Vec<String>, FontError> {
        let mut families: Vec<String> = self
            .snapshot()
            .iter()
            .filter_map(|face| face.info.families.first().cloned())
            .collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn monospace_families(&self) -> Result<Vec<String>, FontError> {
        let mut families: Vec<String> = self
            .snapshot()
            .iter()
            .filter(|face| face.info.fixed)
            .filter_map(|face| face.info.families.first().cloned())
            .collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn register_private(&self, file: &Path) -> Result<(), FontError> {
        let added = faces_in(file)?;
        if added.is_empty() {
            return Err(FontError::Load {
                path: file.to_owned(),
                error: std::io::Error::new(std::io::ErrorKind::InvalidData, "no face in the file"),
            });
        }
        let mut faces = self.faces.lock();
        faces.retain(|face| face.path != file);
        faces.extend(added);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alias_cycle_ends() {
        let source = PinnedSource {
            aliases: vec![
                ("A".into(), vec!["B".into()]),
                ("B".into(), vec!["A".into(), "C".into()]),
            ],
            faces: Mutex::new(Vec::new()),
        };
        assert_eq!(source.families_of("A"), ["C", "B", "A"]);
        assert_eq!(source.families_of("b"), ["A", "C", "b"]);
    }

    #[cfg(unix)]
    #[test]
    fn font_scanning_skips_ancestor_links() {
        let dir = crate::test_tools::Scratch::new("font-cycle").unwrap();
        fs::write(dir.join("font.ttf"), "").unwrap();
        std::os::unix::fs::symlink(&*dir, dir.join("loop")).unwrap();
        let mut files = Vec::new();
        scan(&dir, &mut files, &mut Vec::new());
        assert_eq!(files, [dir.join("font.ttf")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fontconfig_and_the_pinned_source_agree() {
        use crate::fonts::fontconfig::FontconfigSource;

        fn fonts_dir() -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fonts")
        }

        fn pinned(conf: &str) -> PinnedSource {
            PinnedSource::from_config(&fonts_dir().join(conf)).expect("the pinned configuration loads")
        }

        fn file_name(face: &FaceRef) -> String {
            face.path.file_name().unwrap().to_string_lossy().into_owned()
        }

        fn spec(family: &str, weight: u16, italic: bool, proportional: bool) -> FontSpec {
            FontSpec {
                family: family.into(),
                weight,
                italic,
                proportional,
            }
        }

        let key = |face: &FaceRef| (file_name(face), face.index, face.instance);
        for conf in ["fonts.conf", "render.conf"] {
            let ours = pinned(conf);
            let theirs = FontconfigSource::from_file(&fonts_dir().join(conf)).unwrap();
            assert_eq!(ours.families().unwrap(), theirs.families().unwrap(), "{conf}");
            assert_eq!(
                ours.monospace_families().unwrap(),
                theirs.monospace_families().unwrap(),
                "{conf}"
            );
            let faces = ours.snapshot();
            let chars: Vec<char> = (0..0x11_0000)
                .filter_map(char::from_u32)
                .filter(|&c| faces.iter().any(|face| face.coverage.contains(c)))
                .collect();
            for family in [
                "JetBrainsMono Nerd Font Mono",
                "monospace",
                "sans-serif",
                "Noto Sans",
                "Nope",
            ] {
                for (weight, italic) in [(400, false), (700, false), (400, true), (700, true)] {
                    for proportional in [false, true] {
                        let spec = spec(family, weight, italic, proportional);
                        assert_eq!(
                            key(&ours.resolve(&spec).unwrap()),
                            key(&theirs.resolve(&spec).unwrap()),
                            "{conf} {spec:?}"
                        );
                        for lang in [None, Some("en"), Some("he"), Some("ja")] {
                            for color in [false, true] {
                                let a = ours.fallback_list(&spec, lang, color).unwrap();
                                let b = theirs.fallback_list(&spec, lang, color).unwrap();
                                let pick = |list: &[FallbackFace], code: char| {
                                    list.iter()
                                        .find(|f| f.coverage.contains(code))
                                        .map(|f| key(&f.face))
                                };
                                let differ: Vec<String> = chars
                                    .iter()
                                    .filter(|&&code| pick(&a, code) != pick(&b, code))
                                    .map(|&code| {
                                        format!(
                                            "U+{:04X} {:?} {:?}",
                                            u32::from(code),
                                            pick(&a, code),
                                            pick(&b, code)
                                        )
                                    })
                                    .collect();
                                assert!(
                                    differ.is_empty(),
                                    "{conf} {spec:?} {lang:?} colour {color}: {} differ: {:?}\nours {:?}\ntheirs {:?}",
                                    differ.len(),
                                    &differ[..differ.len().min(40)],
                                    a.iter().map(|f| key(&f.face)).collect::<Vec<_>>(),
                                    b.iter().map(|f| key(&f.face)).collect::<Vec<_>>()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
