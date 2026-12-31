// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! CoreText may identify a variable face by an instance's PostScript name.
//! Match both the face and its named instances when looking up a collection index.

#![allow(
    unsafe_code,
    reason = "CoreText's bindings are unsafe functions; each call's preconditions are named where it is made"
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

use objc2_core_foundation::{CFArray, CFCharacterSet, CFNumber, CFRetained, CFString, CFURL, CGFloat};
use objc2_core_text::{
    CTFont, CTFontDescriptor, CTFontManagerCopyAvailableFontFamilyNames, CTFontManagerRegisterFontsForURL,
    CTFontManagerScope, CTFontSymbolicTraits, kCTFontStyleNameKey, kCTFontURLAttribute,
};

use super::parse::{coverage_of_bitmap, face_index_of, instance_of, styled_instance};
use super::{
    Coverage, FaceRef, FallbackFace, FontError, FontSource, FontSpec, WEIGHT_BOLD, cached_coverage,
    load_face, nul_free, sort_families, trim_fallbacks,
};

/// The size fonts are made at to be queried. The properties queried here do not depend on it.
const PROBE_SIZE: CGFloat = 12.0;

fn generic(family: &str) -> Option<&'static str> {
    match family.to_ascii_lowercase().as_str() {
        "monospace" => Some("Menlo"),
        "sans-serif" | "sans" => Some("Helvetica"),
        "serif" => Some("Times"),
        _ => None,
    }
}

pub struct CoreTextSource {
    coverage: RefCell<HashMap<(PathBuf, u32), Arc<Coverage>>>,
}

impl Default for CoreTextSource {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreTextSource {
    pub fn new() -> Self {
        Self {
            coverage: RefCell::new(HashMap::new()),
        }
    }

    /// The bool distinguishes a match from CoreText's default face for an unknown name.
    fn font_named(name: &str) -> (CFRetained<CTFont>, bool) {
        let cf = CFString::from_str(name);
        // SAFETY: a null matrix asks for the identity transform.
        let font = unsafe { CTFont::with_name(&cf, PROBE_SIZE, ptr::null()) };
        // SAFETY: the font is live.
        let family = unsafe { font.family_name() }.to_string();
        // SAFETY: the font is live.
        let postscript = unsafe { font.post_script_name() }.to_string();
        // SAFETY: the font is live.
        let full = unsafe { font.full_name() }.to_string();
        let same = family.eq_ignore_ascii_case(name) || postscript == name || full.eq_ignore_ascii_case(name);
        (font, same)
    }

    fn font_of(spec: &FontSpec) -> Result<CFRetained<CTFont>, FontError> {
        nul_free(&spec.family)?;
        let family = generic(&spec.family).unwrap_or(&spec.family);
        let (font, found) = Self::font_named(family);
        let font = if found {
            font
        } else {
            Self::font_named(if spec.proportional { "Helvetica" } else { "Menlo" }).0
        };
        let mut traits = CTFontSymbolicTraits::empty();
        if spec.weight >= WEIGHT_BOLD {
            traits |= CTFontSymbolicTraits::TraitBold;
        }
        if spec.italic {
            traits |= CTFontSymbolicTraits::TraitItalic;
        }
        if traits.is_empty() {
            return Ok(font);
        }
        let mask = CTFontSymbolicTraits::TraitBold | CTFontSymbolicTraits::TraitItalic;
        // SAFETY: the font is live, a null matrix keeps its transform and a size of 0 keeps its size.
        let styled = unsafe { font.copy_with_symbolic_traits(0.0, ptr::null(), traits, mask) };
        Ok(styled.unwrap_or(font))
    }

    /// Bold can share the regular face's index. Its variation coordinates identify the instance.
    fn face_of(font: &CTFont) -> Option<FaceRef> {
        // SAFETY: the font is live and the attribute name is CoreText's own constant.
        let url = unsafe { font.attribute(kCTFontURLAttribute) }?;
        let path = url.downcast::<CFURL>().ok()?.to_file_path()?;
        // SAFETY: the font is live.
        let postscript = unsafe { font.post_script_name() }.to_string();
        let data = load_face(&path).ok();
        let index = data
            .as_ref()
            .and_then(|data| face_index_of(data.as_ref(), &postscript))
            .unwrap_or(0);
        let instance = data.as_ref().map_or(0, |data| {
            // SAFETY: the font is live and the key is CoreText's own constant.
            let style = unsafe { font.name(kCTFontStyleNameKey) }
                .map(|s| s.to_string())
                .unwrap_or_default();
            instance_of(data.as_ref(), index, &variation_of(font), &postscript, &style)
        });
        Some(FaceRef {
            path,
            index,
            instance,
            // SAFETY: the font is live.
            name: unsafe { font.full_name() }.to_string(),
        })
    }

    fn fallback_face(&self, font: &CTFont) -> Option<FallbackFace> {
        let face = Self::face_of(font)?;
        let coverage = cached_coverage(&mut self.coverage.borrow_mut(), &face, || {
            character_coverage(font)
        });
        // SAFETY: the font is live.
        let traits = unsafe { font.symbolic_traits() };
        Some(FallbackFace {
            face,
            coverage,
            color: traits.contains(CTFontSymbolicTraits::TraitColorGlyphs),
            han_first: false,
        })
    }
}

fn variation_of(font: &CTFont) -> Vec<(u32, f32)> {
    // SAFETY: the font is live; the result is a new dictionary or null.
    let Some(variation) = (unsafe { font.variation() }) else {
        return Vec::new();
    };
    // SAFETY: CoreText documents the dictionary's keys as the axes' identifiers (the four-character tags as
    // numbers) and its values as their values, both CFNumbers.
    let variation = unsafe { variation.cast_unchecked::<CFNumber, CFNumber>() };
    let (axes, values) = variation.to_vecs();
    axes.iter()
        .zip(&values)
        .filter_map(|(axis, value)| Some((u32::try_from(axis.as_i64()?).ok()?, value.as_f64()? as f32)))
        .collect()
}

fn character_coverage(font: &CTFont) -> Coverage {
    // SAFETY: the font is live.
    let set: CFRetained<CFCharacterSet> = unsafe { font.character_set() };
    // SAFETY: the default allocator and a live set.
    let bitmap = unsafe { CFCharacterSet::new_bitmap_representation(None, Some(&set)) };
    bitmap.map_or_else(Coverage::default, |data| coverage_of_bitmap(&data.to_vec()))
}

impl FontSource for CoreTextSource {
    fn resolve(&self, spec: &FontSpec) -> Result<FaceRef, FontError> {
        let font = Self::font_of(spec)?;
        let mut face = Self::face_of(&font).ok_or_else(|| FontError::NoMatch(spec.family.clone()))?;
        // CoreText may miss a named instance such as Skia Bold when matching traits.
        if face.instance == 0
            && (spec.weight >= WEIGHT_BOLD || spec.italic)
            && let Ok(data) = load_face(&face.path)
            && let Some((instance, style)) =
                styled_instance(data.as_ref(), face.index, spec.weight >= WEIGHT_BOLD, spec.italic)
        {
            face.instance = instance;
            // SAFETY: the font is live.
            face.name = format!("{} {style}", unsafe { font.family_name() });
        }
        Ok(face)
    }

    fn has_family(&self, family: &str) -> Result<bool, FontError> {
        nul_free(family)?;
        Ok(generic(family).is_some() || Self::font_named(family).1)
    }

    fn fallback_list(
        &self,
        spec: &FontSpec,
        lang: Option<&str>,
        color: bool,
    ) -> Result<Vec<FallbackFace>, FontError> {
        if let Some(lang) = lang {
            nul_free(lang)?;
        }
        let font = Self::font_of(spec)?;
        let languages = lang.map(|lang| CFArray::from_retained_objects(&[CFString::from_str(lang)]));
        // SAFETY: the font is live and the language list holds CFStrings, as CoreText asks.
        let cascade =
            unsafe { font.default_cascade_list_for_languages(languages.as_deref().map(CFArray::as_opaque)) };
        let mut faces: Vec<FallbackFace> = self.fallback_face(&font).into_iter().collect();
        if let Some(cascade) = cascade {
            // SAFETY: a cascade list holds font descriptors.
            let descriptors = unsafe { cascade.cast_unchecked::<CTFontDescriptor>() };
            for descriptor in descriptors.iter() {
                // SAFETY: the descriptor is live and a null matrix asks for the identity transform.
                let next = unsafe { CTFont::with_font_descriptor(&descriptor, PROBE_SIZE, ptr::null()) };
                faces.extend(self.fallback_face(&next));
            }
        }
        Ok(trim_fallbacks(faces, color))
    }

    fn families(&self) -> Result<Vec<String>, FontError> {
        // SAFETY: no preconditions; the result is a new array.
        let names = unsafe { CTFontManagerCopyAvailableFontFamilyNames() };
        // SAFETY: CoreText documents the array's values as the family names, CFStrings.
        let names = unsafe { names.cast_unchecked::<CFString>() };
        let mut families: Vec<String> = names
            .iter()
            .map(|name| name.to_string())
            // CoreText includes hidden system families such as `.SF NS`.
            .filter(|name| !name.starts_with('.'))
            .collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn monospace_families(&self) -> Result<Vec<String>, FontError> {
        Ok(self
            .families()?
            .into_iter()
            .filter(|family| {
                let (font, found) = Self::font_named(family);
                // SAFETY: the font is live.
                found && unsafe { font.symbolic_traits() }.contains(CTFontSymbolicTraits::TraitMonoSpace)
            })
            .collect())
    }

    fn register_private(&self, file: &Path) -> Result<(), FontError> {
        let url =
            CFURL::from_file_path(file).ok_or_else(|| FontError::InvalidName(file.display().to_string()))?;
        // SAFETY: the URL is live and a null error pointer asks for no error object.
        let added =
            unsafe { CTFontManagerRegisterFontsForURL(&url, CTFontManagerScope::Process, ptr::null_mut()) };
        if !added {
            return Err(FontError::Load {
                path: file.to_owned(),
                error: std::io::Error::new(std::io::ErrorKind::InvalidData, "not a font CoreText registers"),
            });
        }
        self.coverage.borrow_mut().retain(|(path, _), _| path != file);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bold(family: &str) -> FontSpec {
        FontSpec {
            weight: WEIGHT_BOLD,
            ..FontSpec::regular(family)
        }
    }

    fn style_of(face: &FaceRef) -> String {
        let data = load_face(&face.path).unwrap();
        let offset = super::super::parse::face_offset(data.as_ref(), face.index).unwrap();
        super::super::parse::instance_style(data.as_ref(), offset, face.instance).unwrap_or_default()
    }

    #[test]
    fn a_variable_familys_bold_is_its_bold_named_instance() {
        let source = CoreTextSource::new();
        let cantarell =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fonts/variable/Cantarell-VF.otf");
        source.register_private(&cantarell).unwrap();
        let regular = source.resolve(&FontSpec::regular("Cantarell")).unwrap();
        let heavy = source.resolve(&bold("Cantarell")).unwrap();
        assert_eq!(regular.path.file_name(), cantarell.file_name(), "{regular:?}");
        assert_eq!(
            (regular.path.clone(), regular.index),
            (heavy.path.clone(), heavy.index)
        );
        assert_eq!(regular.instance, 0, "the default instance: {regular:?}");
        assert!(heavy.instance > 0, "bold is a named instance: {heavy:?}");
        assert_eq!(style_of(&heavy), "Bold", "{heavy:?}");
    }
}
