// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! DirectWrite has no ordered fallback list. Sample `MapCharacters` across scripts
//! and cache the result per collection, since mapping takes tens of milliseconds per style.
//! Check HRESULTs directly because dwrote's constructors can panic on failure.

#![allow(
    unsafe_code,
    reason = "DirectWrite is COM: each call's preconditions are named where it is made"
)]

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::mem;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use dwrote::{
    Font, FontCollection, FontFace, FontFamily, FontFile, FontStretch, FontStyle, FontWeight,
    TextAnalysisSource, TextAnalysisSourceMethods,
};
use winapi::Interface;
use winapi::shared::winerror::{HRESULT, S_OK};
use winapi::um::dwrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_READING_DIRECTION, DWRITE_READING_DIRECTION_LEFT_TO_RIGHT,
    DWriteCreateFactory, IDWriteFactory, IDWriteFont, IDWriteFontCollection, IDWriteFontCollectionLoader,
    IDWriteFontFace,
};
use winapi::um::dwrite_1::{DWRITE_UNICODE_RANGE, IDWriteFontFace1};
use winapi::um::dwrite_2::{IDWriteFactory2, IDWriteFontFace2, IDWriteFontFallback};
use winapi::um::dwrite_3::{DWRITE_FONT_AXIS_VALUE, IDWriteFontFace5};
use winapi::um::unknwnbase::IUnknown;
use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
use windows_sys::Win32::System::SystemServices::LOCALE_NAME_MAX_LENGTH;
use wio::com::ComPtr;

use super::fallback_order::{Run, han_families, preferred_order, samples};
use super::parse::instance_of;
use super::{
    Coverage, FaceRef, FallbackFace, FontError, FontSource, FontSpec, WEIGHT_BOLD, cached_coverage,
    load_face, nul_free, sort_families, trim_fallbacks,
};

const MONOSPACE: &[&str] = &["Cascadia Mono", "Consolas"];

const SANS: &[&str] = &["Segoe UI"];

fn generic(family: &str) -> Option<&'static [&'static str]> {
    match family.to_ascii_lowercase().as_str() {
        "monospace" => Some(MONOSPACE),
        "sans-serif" | "sans" => Some(SANS),
        "serif" => Some(&["Times New Roman"]),
        _ => None,
    }
}

fn checked(hr: HRESULT, call: &str) -> Result<(), FontError> {
    if hr == S_OK {
        Ok(())
    } else {
        Err(FontError::Init(format!("{call} failed: HRESULT {hr:#010x}")))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ListKey {
    primary: Option<(PathBuf, u32)>,
    family: String,
    weight: u32,
    style: u32,
    stretch: u32,
    locale: String,
}

/// Hold the actual collection alive so a new snapshot cannot reuse its address.
struct Snapshot(ComPtr<IDWriteFontCollection>);

// SAFETY: DirectWrite collections are free-threaded. This reference is only compared and released.
unsafe impl Send for Snapshot {}

#[derive(Default)]
struct Lists {
    snapshot: Option<Snapshot>,
    lists: HashMap<ListKey, Arc<Vec<FallbackFace>>>,
}

static LISTS: LazyLock<Mutex<Lists>> = LazyLock::new(Mutex::default);

pub struct DirectWriteSource {
    factory: ComPtr<IDWriteFactory>,
    system: FontCollection,
    private: RefCell<Option<FontCollection>>,
    private_lists: Mutex<Lists>,
    /// Each registration rebuilds the collection from all files.
    private_files: RefCell<Vec<(PathBuf, FontFile)>>,
    fallback: RefCell<Option<ComPtr<IDWriteFontFallback>>>,
    coverage: RefCell<HashMap<(PathBuf, u32), Arc<Coverage>>>,
}

impl DirectWriteSource {
    /// Check for fonts installed since the last listing.
    pub fn system() -> Result<Self, FontError> {
        let mut factory: *mut IDWriteFactory = ptr::null_mut();
        // SAFETY: the out-pointer is valid for a pointer to the interface the IID names.
        let hr = unsafe {
            DWriteCreateFactory(
                DWRITE_FACTORY_TYPE_SHARED,
                &IDWriteFactory::uuidof(),
                (&raw mut factory).cast::<*mut IUnknown>(),
            )
        };
        checked(hr, "DWriteCreateFactory")?;
        if factory.is_null() {
            return Err(FontError::Init("DWriteCreateFactory gave no factory".to_owned()));
        }
        // SAFETY: a factory DirectWrite just created, whose reference this takes over.
        let factory = unsafe { ComPtr::from_raw(factory) };
        let mut native: *mut IDWriteFontCollection = ptr::null_mut();
        // SAFETY: the factory is live and the out-pointer valid; `checkForUpdates` is TRUE.
        let hr = unsafe { factory.GetSystemFontCollection(&raw mut native, 1) };
        checked(hr, "GetSystemFontCollection")?;
        if native.is_null() {
            return Err(FontError::Init(
                "DirectWrite gave no system font collection".to_owned(),
            ));
        }
        Ok(Self {
            factory,
            // SAFETY: a collection DirectWrite just created, whose reference this takes over.
            system: FontCollection::take(unsafe { ComPtr::from_raw(native) }),
            private: RefCell::new(None),
            private_lists: Mutex::default(),
            private_files: RefCell::new(Vec::new()),
            fallback: RefCell::new(None),
            coverage: RefCell::new(HashMap::new()),
        })
    }

    fn collections(&self) -> Vec<FontCollection> {
        let private = self.private.borrow();
        let mut all = Vec::with_capacity(2);
        if let Some(private) = private.as_ref() {
            // SAFETY: the collection is live; the clone takes a reference of its own.
            all.push(FontCollection::take(unsafe { clone_com(private.as_ptr()) }));
        }
        // SAFETY: as above.
        all.push(FontCollection::take(unsafe { clone_com(self.system.as_ptr()) }));
        all
    }

    fn family_named(&self, name: &str) -> Option<FontFamily> {
        self.collections()
            .iter()
            .find_map(|collection| collection.font_family_by_name(name).ok().flatten())
    }

    fn first_named(&self, families: &[&str]) -> Option<FontFamily> {
        families.iter().find_map(|name| self.family_named(name))
    }

    fn font_of(&self, spec: &FontSpec) -> Result<Font, FontError> {
        nul_free(&spec.family)?;
        let family = match generic(&spec.family) {
            Some(families) => self.first_named(families),
            None => self.family_named(&spec.family),
        };
        let family = family
            .or_else(|| self.first_named(if spec.proportional { SANS } else { MONOSPACE }))
            .ok_or_else(|| FontError::NoMatch(spec.family.clone()))?;
        let weight = if spec.weight >= WEIGHT_BOLD {
            FontWeight::Bold
        } else {
            FontWeight::from_u32(u32::from(spec.weight))
        };
        let style = if spec.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };
        family
            .first_matching_font(weight, FontStretch::Normal, style)
            .map_err(|hr| FontError::Init(format!("GetFirstMatchingFont failed: HRESULT {hr:#010x}")))
    }

    fn face_of(&self, font: &Font) -> Option<(FaceRef, ComPtr<IDWriteFontFace>)> {
        let mut native: *mut IDWriteFontFace = ptr::null_mut();
        // SAFETY: the font is live and the out-pointer valid.
        let hr = unsafe { (*font.as_ptr()).CreateFontFace(&raw mut native) };
        if hr != S_OK || native.is_null() {
            return None;
        }
        // SAFETY: a face DirectWrite just created, whose reference this takes over.
        let native = unsafe { ComPtr::from_raw(native) };
        let face = FontFace::take(native.clone());
        let path = face.files().ok()?.first()?.font_file_path().ok().or_else(|| {
            // Private files have no local loader path. Recover it from the loader key.
            let key = private_file_key(&native)?;
            self.private_files
                .borrow()
                .iter()
                // dwrote allocates keys from zero and represents zero as None.
                .find(|(_, file)| file.data_key().unwrap_or_default() == key)
                .map(|(path, _)| path.clone())
        })?;
        let name = format!("{} {}", font.family_name(), font.face_name());
        let index = face.get_index();
        let instance = named_instance(&native, &path, index);
        Some((
            FaceRef {
                path,
                index,
                instance,
                name,
            },
            native,
        ))
    }

    fn fallback_face(&self, font: &Font) -> Option<FallbackFace> {
        let (face, native) = self.face_of(font)?;
        self.fallback_face_of(face, &native)
    }

    fn fallback_face_of(&self, face: FaceRef, native: &ComPtr<IDWriteFontFace>) -> Option<FallbackFace> {
        let coverage = cached_coverage(&mut self.coverage.borrow_mut(), &face, || {
            unicode_coverage(native)
        });
        if coverage.is_empty() {
            // The read failed: the next list tries again.
            let key = (face.path.clone(), face.index);
            self.coverage.borrow_mut().remove(&key);
        }
        let color = native
            .cast::<IDWriteFontFace2>()
            // SAFETY: the face is live.
            .is_ok_and(|face2| unsafe { face2.IsColorFont() } != 0);
        Some(FallbackFace {
            face,
            coverage,
            color,
            han_first: false,
        })
    }

    fn system_fallback(&self) -> Result<ComPtr<IDWriteFontFallback>, FontError> {
        if let Some(fallback) = self.fallback.borrow().as_ref() {
            return Ok(fallback.clone());
        }
        let factory2 = self.factory.cast::<IDWriteFactory2>().map_err(|hr| {
            FontError::Init(format!(
                "no IDWriteFactory2 (Windows 8.1 or later): HRESULT {hr:#010x}"
            ))
        })?;
        let mut native: *mut IDWriteFontFallback = ptr::null_mut();
        // SAFETY: the factory is live and the out-pointer valid.
        let hr = unsafe { factory2.GetSystemFontFallback(&raw mut native) };
        checked(hr, "GetSystemFontFallback")?;
        if native.is_null() {
            return Err(FontError::Init("DirectWrite gave no system fallback".to_owned()));
        }
        // SAFETY: a fallback DirectWrite just created, whose reference this takes over.
        let fallback = unsafe { ComPtr::from_raw(native) };
        *self.fallback.borrow_mut() = Some(fallback.clone());
        Ok(fallback)
    }

    /// Never cache a list with missing coverage. The next lookup must retry the read.
    fn ordered_list(&self, font: &Font, locale: String) -> Result<Arc<Vec<FallbackFace>>, FontError> {
        let primary = self.face_of(font);
        // SAFETY: the font is live.
        let (weight, style, stretch) = unsafe {
            let native = &*font.as_ptr();
            (native.GetWeight(), native.GetStyle(), native.GetStretch())
        };
        let key = ListKey {
            primary: primary.as_ref().map(|(face, _)| (face.path.clone(), face.index)),
            family: font.family_name(),
            weight,
            style,
            stretch,
            locale,
        };
        let cache = if key
            .primary
            .as_ref()
            .is_some_and(|(path, _)| self.private_files.borrow().iter().any(|(file, _)| file == path))
        {
            &self.private_lists
        } else {
            &*LISTS
        };
        // SAFETY: self retains its DirectWrite collection for this call.
        let snapshot = unsafe { self.system.as_ptr() };
        {
            let mut lists = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if !lists.snapshot.as_ref().is_some_and(|s| s.0.as_raw() == snapshot) {
                // SAFETY: the live collection lends its pointer and the cache takes a reference.
                lists.snapshot = Some(Snapshot(unsafe { clone_com(snapshot) }));
                lists.lists.clear();
            }
            if let Some(list) = lists.lists.get(&key) {
                return Ok(Arc::clone(list));
            }
        }
        let mut faces: Vec<FallbackFace> = primary
            .and_then(|(face, native)| self.fallback_face_of(face, &native))
            .into_iter()
            .collect();
        if let Some(primary) = faces.first_mut() {
            primary.han_first = true;
        }
        let (fonts, runs) = self.mapped_fonts(font, &key.locale)?;
        let mut face_of_font: Vec<Option<usize>> = Vec::with_capacity(fonts.len());
        for mapped in &fonts {
            let face = self.fallback_face(mapped);
            face_of_font.push(face.map(|face| index_in(&mut faces, face)));
        }
        let added = self.mark_own_han_faces(font, &key.locale, &fonts, &face_of_font, &mut faces);
        let runs: Vec<Run> = runs
            .into_iter()
            .filter_map(|run| {
                Some(Run {
                    font: face_of_font.get(run.font).copied().flatten()?,
                    ..run
                })
            })
            .collect();
        let whole = faces.iter().all(|face| !face.coverage.is_empty());
        let list = Arc::new(preferred_order(faces, &runs, added));
        let mut lists = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if lists.snapshot.as_ref().is_some_and(|s| s.0.as_raw() == snapshot) {
            // Another thread may have made the same list meanwhile: every caller shares the first one.
            if let Some(first) = lists.lists.get(&key) {
                return Ok(Arc::clone(first));
            }
            if whole {
                lists.lists.insert(key, Arc::clone(&list));
            }
        }
        Ok(list)
    }

    /// If fallback skipped the locale's Han families, add the first readable one
    /// so the letter forms still match the language.
    fn mark_own_han_faces(
        &self,
        font: &Font,
        locale: &str,
        fonts: &[Font],
        face_of_font: &[Option<usize>],
        faces: &mut Vec<FallbackFace>,
    ) -> Option<FallbackFace> {
        // Names are compared as DirectWrite gives them, in the system's language.
        let families: Vec<FontFamily> = han_families(locale)
            .iter()
            .filter_map(|name| self.system.font_family_by_name(name).ok().flatten())
            .collect();
        let names: Vec<String> = families
            .iter()
            .filter_map(|family| family.family_name().ok())
            .collect();
        let mut named = false;
        for (font, face) in fonts.iter().zip(face_of_font) {
            if let Some(face) = face.map(|face| &mut faces[face])
                && !face.coverage.is_empty()
                && names.contains(&font.family_name())
            {
                face.han_first = true;
                named = true;
            }
        }
        if named {
            return None;
        }
        let mut own = families.iter().find_map(|family| {
            let font = family
                .first_matching_font(font.weight(), font.stretch(), font.style())
                .ok()?;
            self.fallback_face(&font).filter(|face| !face.coverage.is_empty())
        })?;
        own.han_first = true;
        if faces.iter().any(|face| face.face == own.face) {
            // The fallback named it, but its first read failed.
            let face = index_in(faces, own);
            faces[face].han_first = true;
            return None;
        }
        Some(own)
    }

    fn mapped_fonts(&self, font: &Font, locale: &str) -> Result<(Vec<Font>, Vec<Run>), FontError> {
        let fallback = self.system_fallback()?;
        let chars: Vec<char> = samples().collect();
        let mut text: Vec<u16> = Vec::with_capacity(chars.len() * 2);
        // MapCharacters counts UTF-16 code units, but runs are weighted by character count.
        let mut starts: Vec<u32> = Vec::with_capacity(chars.len());
        for c in &chars {
            starts.push(u32::try_from(text.len()).unwrap_or(u32::MAX));
            text.extend_from_slice(c.encode_utf16(&mut [0; 2]));
        }
        let length = u32::try_from(text.len()).unwrap_or(u32::MAX);
        let source = TextAnalysisSource::from_text(
            Box::new(Locale {
                name: locale.to_owned(),
                length,
            }),
            Cow::Owned(text),
        );
        let mut family: Vec<u16> = font.family_name().encode_utf16().chain([0]).collect();
        // SAFETY: the font is live.
        let (weight, style, stretch) = unsafe {
            let native = &*font.as_ptr();
            (native.GetWeight(), native.GetStyle(), native.GetStretch())
        };
        let mut fonts: Vec<Font> = Vec::new();
        let mut runs: Vec<Run> = Vec::new();
        let mut position = 0;
        while position < length {
            let mut mapped_length = 0;
            let mut mapped: *mut IDWriteFont = ptr::null_mut();
            let mut scale = 0.0;
            // SAFETY: the source, the collection and the family name live through the call, the range
            // lies in the source's text and the out-pointers are valid.
            let hr = unsafe {
                fallback.MapCharacters(
                    source.as_ptr(),
                    position,
                    length - position,
                    self.system.as_ptr(),
                    family.as_mut_ptr(),
                    weight,
                    style,
                    stretch,
                    &raw mut mapped_length,
                    &raw mut mapped,
                    &raw mut scale,
                )
            };
            checked(hr, "MapCharacters")?;
            // A mapped length of 0 would never end: step over one code unit.
            let end = position + mapped_length.max(1);
            if !mapped.is_null() {
                // SAFETY: a font DirectWrite just returned, whose reference this takes over.
                let mapped = Font::take(unsafe { ComPtr::from_raw(mapped) });
                // SAFETY: both fonts are live.
                let index = match fonts
                    .iter()
                    .position(|f| unsafe { f.as_ptr() == mapped.as_ptr() })
                {
                    Some(index) => index,
                    None => {
                        fonts.push(mapped);
                        fonts.len() - 1
                    }
                };
                let first = starts.partition_point(|&start| start < position);
                let last = starts
                    .partition_point(|&start| start < end)
                    .saturating_sub(1)
                    .max(first);
                if let Some(run) = chars.get(first..=last) {
                    runs.push(Run {
                        font: index,
                        chars: [run[0], run[run.len() / 2], run[run.len() - 1]],
                        samples: u32::try_from(run.len()).unwrap_or(u32::MAX),
                    });
                }
            }
            position = end;
        }
        Ok((fonts, runs))
    }

    fn list_families(&self) -> Vec<(String, bool)> {
        self.collections()
            .iter()
            .flat_map(FontCollection::families_iter)
            .filter_map(|family| {
                let name = family.family_name().ok()?;
                let fixed = family
                    .first_matching_font(FontWeight::Regular, FontStretch::Normal, FontStyle::Normal)
                    .ok()
                    .and_then(|font| font.is_monospace())
                    .unwrap_or(false);
                Some((name, fixed))
            })
            .collect()
    }

    fn custom_collection(&self, files: &[FontFile]) -> Result<FontCollection, FontError> {
        let loader: ComPtr<IDWriteFontCollectionLoader> = dwrote::CustomFontCollectionLoaderImpl::new(files);
        // SAFETY: the factory and the loader are live; the factory takes a reference of its own.
        let hr = unsafe { self.factory.RegisterFontCollectionLoader(loader.as_raw()) };
        checked(hr, "RegisterFontCollectionLoader")?;
        // The loader enumerates its own files whatever the key; the key only has to be non-empty.
        let key = 0u32;
        let mut native: *mut IDWriteFontCollection = ptr::null_mut();
        // SAFETY: the factory and the loader are live, the key lives through the call and the out-pointer
        // is valid.
        let hr = unsafe {
            self.factory.CreateCustomFontCollection(
                loader.as_raw(),
                (&raw const key).cast(),
                mem::size_of_val(&key) as u32,
                &raw mut native,
            )
        };
        // The collection has read its files; unregistered, the factory lets the loader go.
        // SAFETY: the loader was registered above.
        let _ = unsafe { self.factory.UnregisterFontCollectionLoader(loader.as_raw()) };
        checked(hr, "CreateCustomFontCollection")?;
        if native.is_null() {
            return Err(FontError::Init(
                "DirectWrite gave no custom collection".to_owned(),
            ));
        }
        // SAFETY: a collection DirectWrite just created, whose reference this takes over.
        Ok(FontCollection::take(unsafe { ComPtr::from_raw(native) }))
    }
}

fn index_in(faces: &mut Vec<FallbackFace>, face: FallbackFace) -> usize {
    let Some(at) = faces.iter().position(|f| f.face == face.face) else {
        faces.push(face);
        return faces.len() - 1;
    };
    if faces[at].coverage.is_empty() {
        faces[at].coverage = face.coverage;
    }
    at
}

fn private_file_key(face: &ComPtr<IDWriteFontFace>) -> Option<usize> {
    let mut count = 1;
    let mut file = ptr::null_mut();
    // SAFETY: there is room for one file pointer. Each registered private face uses one file.
    if unsafe { face.GetFiles(&raw mut count, &raw mut file) } != S_OK || count != 1 || file.is_null() {
        return None;
    }
    // SAFETY: GetFiles returned an owned reference.
    let file = unsafe { ComPtr::from_raw(file) };
    let mut key = ptr::null();
    let mut size = 0;
    // SAFETY: the outputs are valid and the file owns the key until its reference is released.
    if unsafe { file.GetReferenceKey(&raw mut key, &raw mut size) } != S_OK
        || size as usize != size_of::<usize>()
        || key.is_null()
    {
        return None;
    }
    // SAFETY: dwrote stores its usize data_key in the reference key of this size.
    Some(unsafe { key.cast::<usize>().read_unaligned() })
}

/// `native` with a reference of its own.
///
/// # Safety
///
/// `native` points to a live COM object.
unsafe fn clone_com<T: Interface>(native: *mut T) -> ComPtr<T> {
    // SAFETY: the caller's object is live; AddRef takes the reference the new ComPtr releases.
    unsafe {
        (*native.cast::<IUnknown>()).AddRef();
        ComPtr::from_raw(native)
    }
}

/// DirectWrite lists named instances as separate fonts. Match their axis values
/// against `fvar`. Windows before 10 version 1709 lacks `IDWriteFontFace5`.
fn named_instance(native: &ComPtr<IDWriteFontFace>, path: &Path, index: u32) -> u16 {
    let Ok(face5) = native.cast::<IDWriteFontFace5>() else {
        return 0;
    };
    // SAFETY: the face is live.
    if unsafe { face5.HasVariations() } == 0 {
        return 0;
    }
    // SAFETY: the face is live.
    let count = unsafe { face5.GetFontAxisValueCount() };
    let mut values = vec![
        DWRITE_FONT_AXIS_VALUE {
            axisTag: 0,
            value: 0.0,
        };
        count as usize
    ];
    // SAFETY: the face is live and `values` holds `count` entries.
    let hr = unsafe { face5.GetFontAxisValues(values.as_mut_ptr(), count) };
    if hr != S_OK || values.is_empty() {
        return 0;
    }
    // DirectWrite's tags are the four characters in memory order (`DWRITE_MAKE_FONT_AXIS_TAG`), `fvar`'s
    // big-endian.
    let coords: Vec<(u32, f32)> = values
        .iter()
        .map(|axis| (axis.axisTag.swap_bytes(), axis.value))
        .collect();
    load_face(path).map_or(0, |data| instance_of(data.as_ref(), index, &coords, "", ""))
}

/// Concurrent `GetUnicodeRanges` calls on a shared face can omit ranges or report
/// the wrong count, leaving gaps in cached coverage.
static RANGES: Mutex<()> = Mutex::new(());

fn unicode_coverage(face: &ComPtr<IDWriteFontFace>) -> Coverage {
    let Ok(face1) = face.cast::<IDWriteFontFace1>() else {
        return Coverage::default();
    };
    let _reading = RANGES.lock().unwrap_or_else(PoisonError::into_inner);
    let mut count = 0;
    // SAFETY: the face is live; with no buffer it only counts the ranges (E_NOT_SUFFICIENT_BUFFER).
    let _ = unsafe { face1.GetUnicodeRanges(0, ptr::null_mut(), &raw mut count) };
    let mut ranges = vec![DWRITE_UNICODE_RANGE { first: 0, last: 0 }; count as usize];
    // SAFETY: the buffer holds `count` ranges.
    let hr = unsafe { face1.GetUnicodeRanges(count, ranges.as_mut_ptr(), &raw mut count) };
    if hr != S_OK {
        return Coverage::default();
    }
    ranges.truncate(count as usize);
    Coverage::from_ranges(ranges.iter().map(|range| (range.first, range.last)))
}

struct Locale {
    name: String,
    length: u32,
}

impl TextAnalysisSourceMethods for Locale {
    fn get_locale_name(&self, _: u32) -> (Cow<'_, str>, u32) {
        (Cow::Borrowed(&self.name), self.length)
    }

    fn get_paragraph_reading_direction(&self) -> DWRITE_READING_DIRECTION {
        DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
    }
}

fn user_locale() -> String {
    let mut name = [0u16; LOCALE_NAME_MAX_LENGTH as usize];
    // SAFETY: the buffer holds LOCALE_NAME_MAX_LENGTH characters, as the call is told.
    let length = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), LOCALE_NAME_MAX_LENGTH.cast_signed()) };
    match usize::try_from(length) {
        Ok(length) if length > 1 => String::from_utf16_lossy(&name[..length - 1]),
        _ => "en-US".to_owned(),
    }
}

impl FontSource for DirectWriteSource {
    fn resolve(&self, spec: &FontSpec) -> Result<FaceRef, FontError> {
        let font = self.font_of(spec)?;
        self.face_of(&font)
            .map(|(face, _)| face)
            .ok_or_else(|| FontError::NoMatch(spec.family.clone()))
    }

    fn has_family(&self, family: &str) -> Result<bool, FontError> {
        nul_free(family)?;
        Ok(generic(family).is_some() || self.family_named(family).is_some())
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
        let font = self.font_of(spec)?;
        let locale = lang.map_or_else(user_locale, str::to_owned);
        let faces = self.ordered_list(&font, locale)?.to_vec();
        Ok(trim_fallbacks(faces, color))
    }

    fn families(&self) -> Result<Vec<String>, FontError> {
        let mut families: Vec<String> = self.list_families().into_iter().map(|(name, _)| name).collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn monospace_families(&self) -> Result<Vec<String>, FontError> {
        let mut families: Vec<String> = self
            .list_families()
            .into_iter()
            .filter_map(|(name, fixed)| fixed.then_some(name))
            .collect();
        sort_families(&mut families);
        Ok(families)
    }

    fn register_private(&self, file: &Path) -> Result<(), FontError> {
        let bytes = load_face(file)?;
        let font = FontFile::new_from_buffer(Arc::new(bytes)).ok_or_else(|| FontError::Load {
            path: file.to_owned(),
            error: std::io::Error::new(std::io::ErrorKind::InvalidData, "not a font DirectWrite takes"),
        })?;
        let mut registered = self.private_files.borrow().clone();
        if let Some((_, previous)) = registered.iter_mut().find(|(path, _)| path == file) {
            *previous = font;
        } else {
            registered.push((file.to_owned(), font));
        }
        let files: Vec<_> = registered.iter().map(|(_, font)| font.clone()).collect();
        let collection = self.custom_collection(&files)?;
        *self.private.borrow_mut() = Some(collection);
        *self.private_files.borrow_mut() = registered;
        self.coverage.borrow_mut().retain(|(path, _), _| path != file);
        self.private_lists
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lists
            .clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{covering, is_han};
    use super::*;

    fn source() -> DirectWriteSource {
        DirectWriteSource::system().expect("DirectWrite starts")
    }

    #[test]
    fn a_variable_familys_bold_is_its_bold_named_instance() {
        // Older Windows versions may have Cascadia only if Windows Terminal is installed.
        let source = source();
        let Some(family) = ["Cascadia Mono", "Cascadia Code"]
            .into_iter()
            .find(|family| source.family_named(family).is_some())
        else {
            eprintln!("skipped: neither Cascadia Mono nor Cascadia Code is installed");
            return;
        };
        let regular = source.resolve(&FontSpec::regular(family)).unwrap();
        let bold = source
            .resolve(&FontSpec {
                weight: WEIGHT_BOLD,
                ..FontSpec::regular(family)
            })
            .unwrap();
        assert_eq!(regular.path, bold.path, "one variable file: {regular:?} {bold:?}");
        assert_eq!(regular.instance, 0, "the default instance: {regular:?}");
        assert!(bold.instance > 0, "bold is a named instance: {bold:?}");
        let data = load_face(&bold.path).unwrap();
        let offset = super::super::parse::face_offset(data.as_ref(), bold.index).unwrap();
        assert_eq!(
            super::super::parse::instance_style(data.as_ref(), offset, bold.instance).as_deref(),
            Some("Bold"),
            "{bold:?}"
        );
        let consolas = source
            .resolve(&FontSpec {
                weight: WEIGHT_BOLD,
                ..FontSpec::regular("Consolas")
            })
            .unwrap();
        assert_eq!(consolas.instance, 0, "{consolas:?}");
    }

    #[test]
    fn another_languages_face_draws_no_han_character_the_language_has() {
        let source = source();
        let mut wrong = Vec::new();
        for lang in ["ja-JP", "ko-KR", "zh-CN", "zh-TW"] {
            let list = source
                .fallback_list(&FontSpec::regular("Consolas"), Some(lang), false)
                .unwrap();
            let own = |face: &FallbackFace| {
                han_families(lang).iter().any(|family| {
                    let style = face.face.name.strip_prefix(family);
                    style.is_some_and(|style| style.starts_with(' '))
                })
            };
            assert!(
                list.iter().any(own),
                "{lang}: a face of the language is in the list"
            );
            let foreign: Vec<(char, &str)> = (0x3400..0x3_23b0)
                .filter_map(char::from_u32)
                .filter(|&c| is_han(c) && list.iter().any(|face| own(face) && face.coverage.contains(c)))
                .filter_map(|c| covering(&list, c).next().map(|face| (c, face)))
                .filter(|(_, face)| !own(face))
                .map(|(c, face)| (c, face.face.name.as_str()))
                .collect();
            if !foreign.is_empty() {
                let some: Vec<_> = foreign.iter().take(40).collect();
                let names: Vec<_> = list.iter().map(|face| &face.face.name).collect();
                wrong.push(format!(
                    "{lang}: {} characters: {some:?} in {names:?}",
                    foreign.len()
                ));
            }
        }
        assert!(wrong.is_empty(), "drawn in another language's forms: {wrong:#?}");
    }

    #[test]
    fn coverages_read_on_several_threads_at_once_are_whole() {
        const FAMILIES: [&str; 7] = [
            "Yu Gothic UI",
            "Malgun Gothic",
            "Microsoft JhengHei UI",
            "Microsoft YaHei UI",
            "Nirmala UI",
            "Segoe UI",
            "Segoe UI Symbol",
        ];
        let read = |start: &std::sync::Barrier| {
            let source = source();
            start.wait();
            FAMILIES.map(|family| {
                let font = source.font_of(&FontSpec::regular(family)).unwrap();
                let face = source.fallback_face(&font).unwrap();
                assert!(face.face.name.starts_with(family), "{}", face.face.name);
                face.coverage
            })
        };
        let start = std::sync::Barrier::new(6);
        let at_once: Vec<_> = std::thread::scope(|scope| {
            let threads = [(); 6].map(|()| scope.spawn(|| read(&start)));
            threads.map(|thread| thread.join().unwrap()).into()
        });
        // Reading the baseline first would warm the cache for the other threads.
        let alone = read(&std::sync::Barrier::new(1));
        for coverages in at_once {
            for ((family, coverage), whole) in FAMILIES.iter().zip(coverages).zip(&alone) {
                assert!(!whole.is_empty(), "{family}");
                assert!(
                    coverage == *whole,
                    "{family}: {}",
                    if coverage.is_empty() {
                        "not read"
                    } else {
                        "some characters are missing"
                    }
                );
            }
        }
    }
}
