// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Use `FcFontSort` once per style, language and colour to avoid a match per character.
//! Language selects Han forms. Without `color`, emoji can resolve to monochrome symbols.

#![allow(
    unsafe_code,
    reason = "fontconfig has no safe wrapper that takes an explicit configuration; the FFI is confined here, \
              behind owning types that destroy what they own exactly once"
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_int};
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::Arc;

use fontconfig_sys as sys;
use fontconfig_sys::constants::{
    FC_CHARSET, FC_CHARSET_DONE, FC_COLOR, FC_DUAL, FC_FAMILY, FC_FILE, FC_FULLNAME, FC_INDEX, FC_LANG,
    FC_SLANT, FC_SLANT_ITALIC, FC_SLANT_ROMAN, FC_SPACING, FC_WEIGHT,
};

use super::{
    Coverage, FaceRef, FallbackFace, FontError, FontSource, FontSpec, cached_coverage, same_family,
    sort_families,
};

const FC_TRUE: sys::FcBool = 1;

pub struct FontconfigSource {
    config: Config,
    coverage: RefCell<HashMap<(PathBuf, u32), Arc<Coverage>>>,
}

impl FontconfigSource {
    pub fn system() -> Result<Self, FontError> {
        // SAFETY: no preconditions; the result is a new configuration with one reference, or null.
        let raw = unsafe { sys::FcInitLoadConfigAndFonts() };
        let config =
            Config::own(raw).ok_or_else(|| FontError::Init("cannot load the configuration".into()))?;
        Ok(Self::with_config(config))
    }

    /// Only the fonts the configuration file `path` lists.
    pub fn from_file(path: &Path) -> Result<Self, FontError> {
        let file = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| FontError::InvalidName(path.display().to_string()))?;
        // SAFETY: no preconditions; the result is a new, empty configuration with one reference, or null.
        let config = Config::own(unsafe { sys::FcConfigCreate() })
            .ok_or_else(|| FontError::Init("cannot create a configuration".into()))?;
        // SAFETY: the configuration is live and `file` is a NUL-terminated path that outlives the call;
        // `complain` makes fontconfig report a missing file instead of ignoring it.
        let parsed = unsafe { sys::FcConfigParseAndLoad(config.as_ptr(), file.as_ptr().cast(), FC_TRUE) };
        if parsed == 0 {
            return Err(FontError::Init(format!("cannot parse {}", path.display())));
        }
        // SAFETY: the configuration is live; this scans the directories it lists.
        if unsafe { sys::FcConfigBuildFonts(config.as_ptr()) } == 0 {
            return Err(FontError::Init(format!(
                "cannot scan the fonts of {}",
                path.display()
            )));
        }
        Ok(Self::with_config(config))
    }

    fn with_config(config: Config) -> Self {
        Self {
            config,
            coverage: RefCell::new(HashMap::new()),
        }
    }

    /// The first family name is the face's own. Later names are translations.
    fn list_families(&self) -> Result<Vec<(String, bool)>, FontError> {
        // SAFETY: no preconditions; the result is a new, empty pattern or null.
        let all = Pattern::own(unsafe { sys::FcPatternCreate() })
            .ok_or_else(|| FontError::Init("out of memory".into()))?;
        let objects = ObjectSet::of(&[FC_FAMILY, FC_SPACING])?;
        // SAFETY: the configuration, the empty pattern (it matches every face) and the object set are
        // live; the result is a new font set or null.
        let set = unsafe { sys::FcFontList(self.config.as_ptr(), all.as_ptr(), objects.as_ptr()) };
        let Some(set) = FontSet::own(set) else {
            return Ok(Vec::new());
        };
        let mut families: HashMap<String, bool> = HashMap::new();
        for pattern in set.patterns() {
            let Some(family) = pattern.string(FC_FAMILY) else {
                continue;
            };
            let fixed = pattern
                .integer(FC_SPACING)
                .is_some_and(|spacing| spacing >= FC_DUAL);
            *families.entry(family).or_default() |= fixed;
        }
        Ok(families.into_iter().collect())
    }
}

impl FontSource for FontconfigSource {
    fn resolve(&self, spec: &FontSpec) -> Result<FaceRef, FontError> {
        let mut pattern = Pattern::of_spec(spec)?;
        // Without a second family, 49-sansserif.conf gives the grid a proportional fallback.
        let fallback = if spec.proportional {
            "sans-serif"
        } else {
            "monospace"
        };
        pattern.add_string(FC_FAMILY, fallback)?;
        pattern.substitute(&self.config);
        let mut result = sys::FcResultNoMatch;
        // SAFETY: the configuration and the pattern are live; the result is a new pattern or null.
        let matched = unsafe { sys::FcFontMatch(self.config.as_ptr(), pattern.as_ptr(), &raw mut result) };
        let matched = Pattern::own(matched).ok_or_else(|| FontError::NoMatch(spec.family.clone()))?;
        face_ref(&matched.borrow()).ok_or_else(|| FontError::NoMatch(spec.family.clone()))
    }

    fn has_family(&self, family: &str) -> Result<bool, FontError> {
        let mut pattern = Pattern::of_family(family)?;
        let listed = {
            // SAFETY: the configuration and the pattern are live, and a null object set lists every object;
            // the result is a new font set or null.
            let set = unsafe { sys::FcFontList(self.config.as_ptr(), pattern.as_ptr(), ptr::null_mut()) };
            FontSet::own(set).is_some_and(|set| set.patterns().next().is_some())
        };
        if listed {
            return Ok(true);
        }
        // An alias puts the families it prefers before itself; a family that is not installed stays
        // first, followed only by what the configuration appends to every pattern.
        pattern.substitute(&self.config);
        let first = pattern.borrow().string(FC_FAMILY).unwrap_or_default();
        Ok(!same_family(&first, family))
    }

    fn fallback_list(
        &self,
        spec: &FontSpec,
        lang: Option<&str>,
        color: bool,
    ) -> Result<Vec<FallbackFace>, FontError> {
        let mut pattern = Pattern::of_spec(spec)?;
        if let Some(lang) = lang {
            pattern.add_string(FC_LANG, lang)?;
        }
        if color {
            pattern.add_bool(FC_COLOR, true)?;
        }
        pattern.substitute(&self.config);
        let mut result = sys::FcResultNoMatch;
        // SAFETY: the configuration and the pattern are live; `trim` drops fonts that add no coverage, no
        // coverage out-parameter is requested, and the result is a new font set or null.
        let set = unsafe {
            sys::FcFontSort(
                self.config.as_ptr(),
                pattern.as_ptr(),
                FC_TRUE,
                ptr::null_mut(),
                &raw mut result,
            )
        };
        let Some(set) = FontSet::own(set) else {
            return Ok(Vec::new());
        };
        Ok(set
            .patterns()
            .filter_map(|pattern| {
                let face = face_ref(&pattern)?;
                let coverage = cached_coverage(&mut self.coverage.borrow_mut(), &face, || pattern.coverage());
                let color = pattern.boolean(FC_COLOR).unwrap_or(false);
                Some(FallbackFace {
                    face,
                    coverage,
                    color,
                    han_first: false,
                })
            })
            .collect())
    }

    fn families(&self) -> Result<Vec<String>, FontError> {
        let mut families: Vec<String> = self
            .list_families()?
            .into_iter()
            .map(|(family, _)| family)
            .collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn monospace_families(&self) -> Result<Vec<String>, FontError> {
        let mut families: Vec<String> = self
            .list_families()?
            .into_iter()
            .filter_map(|(family, fixed)| fixed.then_some(family))
            .collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn register_private(&self, file: &Path) -> Result<(), FontError> {
        let name = CString::new(file.as_os_str().as_bytes())
            .map_err(|_| FontError::InvalidName(file.display().to_string()))?;
        // SAFETY: the configuration is live and `name` is a NUL-terminated path that outlives the call;
        // fontconfig scans the file into this configuration's application fonts, which no other process
        // sees.
        let added = unsafe { sys::FcConfigAppFontAddFile(self.config.as_ptr(), name.as_ptr().cast()) };
        if added == 0 {
            return Err(FontError::Load {
                path: file.to_owned(),
                error: std::io::Error::new(std::io::ErrorKind::InvalidData, "not a font fontconfig reads"),
            });
        }
        // The faces' coverage is cached by file: a file registered again after it changed is read anew.
        self.coverage.borrow_mut().retain(|(path, _), _| path != file);
        Ok(())
    }
}

fn face_ref(pattern: &PatternRef<'_>) -> Option<FaceRef> {
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(pattern.bytes(FC_FILE)?));
    let (index, instance) = pattern.integer(FC_INDEX).map_or((0, 0), split_index);
    let name = pattern
        .string(FC_FULLNAME)
        .or_else(|| pattern.string(FC_FAMILY))
        .unwrap_or_default();
    Some(FaceRef {
        path,
        index,
        instance,
        name,
    })
}

/// `FC_INDEX` packs the face index in the low 16 bits and the named instance in the high 16.
fn split_index(fc_index: c_int) -> (u32, u16) {
    // A bit field, not a quantity: the sign bit is reinterpreted on purpose.
    let bits = fc_index as u32;
    (bits & 0xffff, (bits >> 16) as u16)
}

/// fontconfig's weight for a CSS (OpenType) weight: its `FcWeightFromOpenType` table, interpolated.
fn fc_weight(css: u16) -> c_int {
    const TABLE: [(u16, c_int); 13] = [
        (0, 0),
        (100, 0),
        (200, 40),
        (300, 50),
        (350, 55),
        (380, 75),
        (400, 80),
        (500, 100),
        (600, 180),
        (700, 200),
        (800, 205),
        (900, 210),
        (1000, 215),
    ];
    let css = css.min(1000);
    let upper = TABLE.partition_point(|(ot, _)| *ot < css).min(TABLE.len() - 1);
    let (hi_ot, hi_fc) = TABLE[upper];
    if hi_ot == css || upper == 0 {
        return hi_fc;
    }
    let (lo_ot, lo_fc) = TABLE[upper - 1];
    let span = c_int::from(hi_ot - lo_ot);
    lo_fc + (hi_fc - lo_fc) * c_int::from(css - lo_ot) / span
}

struct Config(NonNull<sys::FcConfig>);

impl Config {
    fn own(raw: *mut sys::FcConfig) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn as_ptr(&self) -> *mut sys::FcConfig {
        self.0.as_ptr()
    }
}

impl Drop for Config {
    fn drop(&mut self) {
        // SAFETY: `Config` owns exactly one reference, released here once.
        unsafe { sys::FcConfigDestroy(self.as_ptr()) }
    }
}

struct Pattern(NonNull<sys::FcPattern>);

impl Pattern {
    fn own(raw: *mut sys::FcPattern) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn of_family(family: &str) -> Result<Self, FontError> {
        // SAFETY: no preconditions; the result is a new, empty pattern or null.
        let mut pattern = Self::own(unsafe { sys::FcPatternCreate() })
            .ok_or_else(|| FontError::Init("out of memory".into()))?;
        pattern.add_string(FC_FAMILY, family)?;
        Ok(pattern)
    }

    fn of_spec(spec: &FontSpec) -> Result<Self, FontError> {
        let mut pattern = Self::of_family(&spec.family)?;
        pattern.add_integer(FC_WEIGHT, fc_weight(spec.weight))?;
        let slant = if spec.italic {
            FC_SLANT_ITALIC
        } else {
            FC_SLANT_ROMAN
        };
        pattern.add_integer(FC_SLANT, slant)?;
        Ok(pattern)
    }

    fn as_ptr(&self) -> *mut sys::FcPattern {
        self.0.as_ptr()
    }

    fn borrow(&self) -> PatternRef<'_> {
        PatternRef(self.0, PhantomData)
    }

    fn add_string(&mut self, object: &CStr, value: &str) -> Result<(), FontError> {
        let value = CString::new(value).map_err(|_| FontError::InvalidName(value.replace('\0', "\\0")))?;
        // SAFETY: the pattern is live; fontconfig copies the NUL-terminated value.
        let added = unsafe { sys::FcPatternAddString(self.as_ptr(), object.as_ptr(), value.as_ptr().cast()) };
        added_or_oom(added)
    }

    fn add_integer(&mut self, object: &CStr, value: c_int) -> Result<(), FontError> {
        // SAFETY: the pattern is live and `object` is a NUL-terminated object name.
        added_or_oom(unsafe { sys::FcPatternAddInteger(self.as_ptr(), object.as_ptr(), value) })
    }

    fn add_bool(&mut self, object: &CStr, value: bool) -> Result<(), FontError> {
        // SAFETY: the pattern is live and `object` is a NUL-terminated object name.
        added_or_oom(unsafe { sys::FcPatternAddBool(self.as_ptr(), object.as_ptr(), value.into()) })
    }

    /// Applies the configuration's rules and fontconfig's defaults, as every match and sort needs first.
    fn substitute(&mut self, config: &Config) {
        // SAFETY: the configuration and the pattern are live. A failed substitution leaves the pattern as
        // it was, which still matches.
        unsafe {
            sys::FcConfigSubstitute(config.as_ptr(), self.as_ptr(), sys::FcMatchPattern);
            sys::FcDefaultSubstitute(self.as_ptr());
        }
    }
}

impl Drop for Pattern {
    fn drop(&mut self) {
        // SAFETY: `Pattern` owns the pattern and destroys it once.
        unsafe { sys::FcPatternDestroy(self.as_ptr()) }
    }
}

fn added_or_oom(added: sys::FcBool) -> Result<(), FontError> {
    if added == 0 {
        Err(FontError::Init("out of memory".into()))
    } else {
        Ok(())
    }
}

/// The owning pattern or font set must stay alive for `'a`.
struct PatternRef<'a>(NonNull<sys::FcPattern>, PhantomData<&'a ()>);

impl PatternRef<'_> {
    fn string(&self, object: &CStr) -> Option<String> {
        self.bytes(object)
            .map(|value| String::from_utf8_lossy(value).into_owned())
    }
    fn bytes(&self, object: &CStr) -> Option<&[u8]> {
        let mut value: *mut sys::FcChar8 = ptr::null_mut();
        // SAFETY: the pattern is live for `'a`; on a match `value` points into the pattern and is read
        // before the pattern can go away.
        let result = unsafe { sys::FcPatternGetString(self.0.as_ptr(), object.as_ptr(), 0, &raw mut value) };
        if result != sys::FcResultMatch || value.is_null() {
            return None;
        }
        // SAFETY: fontconfig strings are NUL-terminated and live as long as the pattern.
        let value = unsafe { CStr::from_ptr(value.cast()) };
        Some(value.to_bytes())
    }

    fn integer(&self, object: &CStr) -> Option<c_int> {
        let mut value: c_int = 0;
        // SAFETY: the pattern is live for `'a` and `value` is a valid out-parameter.
        let result = unsafe { sys::FcPatternGetInteger(self.0.as_ptr(), object.as_ptr(), 0, &raw mut value) };
        (result == sys::FcResultMatch).then_some(value)
    }

    fn boolean(&self, object: &CStr) -> Option<bool> {
        let mut value: sys::FcBool = 0;
        // SAFETY: the pattern is live for `'a` and `value` is a valid out-parameter.
        let result = unsafe { sys::FcPatternGetBool(self.0.as_ptr(), object.as_ptr(), 0, &raw mut value) };
        (result == sys::FcResultMatch).then_some(value != 0)
    }

    fn coverage(&self) -> Coverage {
        let mut charset: *mut sys::FcCharSet = ptr::null_mut();
        // SAFETY: the pattern is live for `'a`; on a match `charset` points into the pattern.
        let result =
            unsafe { sys::FcPatternGetCharSet(self.0.as_ptr(), FC_CHARSET.as_ptr(), 0, &raw mut charset) };
        if result != sys::FcResultMatch || charset.is_null() {
            return Coverage::default();
        }
        let mut pages = Vec::new();
        let mut bits = [0u32; 8];
        let mut next: sys::FcChar32 = 0;
        // SAFETY: the charset lives as long as the pattern; `bits` holds the FC_CHARSET_MAP_SIZE words a
        // page fills, and `next` is the iterator state fontconfig keeps between the calls.
        let mut first = unsafe { sys::FcCharSetFirstPage(charset, bits.as_mut_ptr(), &raw mut next) };
        while first != FC_CHARSET_DONE {
            pages.push((first, bits));
            // SAFETY: as above.
            first = unsafe { sys::FcCharSetNextPage(charset, bits.as_mut_ptr(), &raw mut next) };
        }
        Coverage::from_pages(pages)
    }
}

struct ObjectSet(NonNull<sys::FcObjectSet>);

impl ObjectSet {
    fn of(objects: &[&CStr]) -> Result<Self, FontError> {
        // SAFETY: no preconditions; the result is a new, empty object set or null.
        let set = NonNull::new(unsafe { sys::FcObjectSetCreate() })
            .map(Self)
            .ok_or_else(|| FontError::Init("out of memory".into()))?;
        for object in objects {
            // SAFETY: the set is live; fontconfig keeps its own copy of the NUL-terminated name.
            added_or_oom(unsafe { sys::FcObjectSetAdd(set.as_ptr(), object.as_ptr()) })?;
        }
        Ok(set)
    }

    fn as_ptr(&self) -> *mut sys::FcObjectSet {
        self.0.as_ptr()
    }
}

impl Drop for ObjectSet {
    fn drop(&mut self) {
        // SAFETY: `ObjectSet` owns the set and destroys it once.
        unsafe { sys::FcObjectSetDestroy(self.as_ptr()) }
    }
}

struct FontSet(NonNull<sys::FcFontSet>);

impl FontSet {
    fn own(raw: *mut sys::FcFontSet) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn patterns(&self) -> impl Iterator<Item = PatternRef<'_>> {
        // SAFETY: the set is live; `fonts` holds `nfont` pattern pointers (and may be null when empty).
        let fonts: &[*mut sys::FcPattern] = unsafe {
            let set = &*self.0.as_ptr();
            match usize::try_from(set.nfont) {
                Ok(n) if n > 0 && !set.fonts.is_null() => std::slice::from_raw_parts(set.fonts, n),
                _ => &[],
            }
        };
        fonts
            .iter()
            .filter_map(|&pattern| NonNull::new(pattern).map(|p| PatternRef(p, PhantomData)))
    }
}

impl Drop for FontSet {
    fn drop(&mut self) {
        // SAFETY: `FontSet` owns the set (and with it its patterns) and destroys it once.
        unsafe { sys::FcFontSetDestroy(self.0.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matched_font_paths_keep_non_unicode_bytes() {
        let pattern = Pattern::of_family("test").unwrap();
        let file = c"/a\xff.ttf";
        // SAFETY: the live pattern copies the NUL-terminated path.
        added_or_oom(unsafe {
            sys::FcPatternAddString(pattern.as_ptr(), FC_FILE.as_ptr(), file.as_ptr().cast())
        })
        .unwrap();
        assert_eq!(
            face_ref(&pattern.borrow()).unwrap().path.as_os_str().as_bytes(),
            file.to_bytes()
        );
    }

    #[test]
    fn variable_styles_resolve_to_named_instances() {
        let conf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fonts/sans-default.conf");
        let source = FontconfigSource::from_file(&conf).expect("the pinned configuration loads");
        let regular = source.resolve(&FontSpec::regular("Cantarell")).unwrap();
        let bold = source
            .resolve(&FontSpec {
                family: "Cantarell".into(),
                weight: 700,
                ..FontSpec::regular("Cantarell")
            })
            .unwrap();
        assert_eq!(
            (regular.path.clone(), regular.index),
            (bold.path.clone(), bold.index)
        );
        assert_eq!(regular.instance, 0, "the default instance");
        assert!(bold.instance > 0, "bold is a named instance: {bold:?}");
    }
}
