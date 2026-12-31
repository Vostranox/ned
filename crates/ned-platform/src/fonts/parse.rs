// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read font tables for native face lookup and pinned font matching.

use std::collections::BTreeMap;

use super::Coverage;

/// CoreText may give an instance name such as `PingFangTC-Regular` that no face
/// lists under name ID 6. Check instance names after face names.
#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "only CoreText hands a PostScript name over; the tests read it everywhere"
    )
)]
pub(crate) fn face_index_of(data: &[u8], postscript: &str) -> Option<u32> {
    let offsets = font_offsets(data);
    offsets
        .iter()
        .position(|&offset| postscript_name(data, offset).is_some_and(|name| name == postscript))
        .or_else(|| {
            offsets
                .iter()
                .position(|&offset| instance_names(data, offset).iter().any(|name| name == postscript))
        })
        .and_then(|index| u32::try_from(index).ok())
}

#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "only CoreText's rasterizer opens descriptors by name; tested everywhere"
    )
)]
pub(crate) fn face_postscript_names(data: &[u8], index: u32) -> Vec<String> {
    let Some(offset) = face_offset(data, index) else {
        return Vec::new();
    };
    postscript_name(data, offset)
        .into_iter()
        .chain(instance_names(data, offset))
        .collect()
}

/// When `fvar` omits the PostScript name, CoreText builds it per Adobe TN 5902.
fn instance_names(data: &[u8], offset: usize) -> Vec<String> {
    let (_, instances) = variations(data, offset);
    if instances.is_empty() {
        return Vec::new();
    }
    let plain = |s: &str| s.chars().filter(char::is_ascii_alphanumeric).collect::<String>();
    // Name ID 25 is the variations prefix. Fall back to the typographic or legacy family.
    let prefix = name_string(data, offset, 25)
        .or_else(|| name_string(data, offset, 16))
        .or_else(|| name_string(data, offset, 1))
        .map(|name| plain(&name))
        .unwrap_or_default();
    instances
        .into_iter()
        .map(|instance| {
            instance
                .postscript
                .unwrap_or_else(|| format!("{prefix}-{}", plain(&instance.style)))
        })
        .collect()
}

fn postscript_name(data: &[u8], offset: usize) -> Option<String> {
    name_string(data, offset, 6)
}

fn table<'a>(data: &'a [u8], offset: usize, tag: &[u8; 4]) -> Option<&'a [u8]> {
    let tables = usize::from(be_u16(data, offset + 4)?);
    (0..tables).find_map(|i| {
        let record = offset + 12 + 16 * i;
        if data.get(record..record + 4)? != tag {
            return None;
        }
        let start = be_u32(data, record + 8)? as usize;
        let len = be_u32(data, record + 12)? as usize;
        data.get(start..start.checked_add(len)?)
    })
}

/// Prefer the Windows US English name (0x0409), then Unicode or Windows UTF-16BE, then Macintosh ASCII.
fn name_string(data: &[u8], offset: usize, id: u16) -> Option<String> {
    let name = table(data, offset, b"name")?;
    let count = usize::from(be_u16(name, 2)?);
    let strings = usize::from(be_u16(name, 4)?);
    let mut best: Option<(u8, String)> = None;
    for i in 0..count {
        let record = 6 + 12 * i;
        if be_u16(name, record + 6)? != id {
            continue;
        }
        let platform = be_u16(name, record)?;
        let language = be_u16(name, record + 4)?;
        let len = usize::from(be_u16(name, record + 8)?);
        let start = strings + usize::from(be_u16(name, record + 10)?);
        let Some(bytes) = name.get(start..start + len) else {
            continue;
        };
        let (rank, text) = match platform {
            0 | 3 => {
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_be_bytes(*pair))
                    .collect();
                let Ok(text) = String::from_utf16(&units) else {
                    continue;
                };
                (if platform == 3 && language == 0x409 { 0 } else { 1 }, text)
            }
            1 if bytes.is_ascii() => (2, String::from_utf8_lossy(bytes).into_owned()),
            _ => continue,
        };
        if best.as_ref().is_none_or(|(r, _)| rank < *r) {
            best = Some((rank, text));
        }
    }
    best.map(|(_, text)| text)
}

fn font_offsets(data: &[u8]) -> Vec<usize> {
    if data.get(..4) == Some(b"ttcf") {
        let count = be_u32(data, 8).unwrap_or(0).min(1 << 12);
        (0..count)
            .map_while(|i| be_u32(data, 12 + 4 * i as usize).map(|at| at as usize))
            .collect()
    } else if data.len() >= 12 {
        vec![0]
    } else {
        Vec::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Axis {
    /// The axis tag (`wght`, `ital`), big-endian.
    pub tag: u32,
    pub min: f32,
    pub default: f32,
    pub max: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Instance {
    pub style: String,
    pub postscript: Option<String>,
    /// Its coordinates, one per axis, in the axes' order.
    pub coords: Vec<f32>,
}

fn variations(data: &[u8], offset: usize) -> (Vec<Axis>, Vec<Instance>) {
    let read = || -> Option<(Vec<Axis>, Vec<Instance>)> {
        let fvar = table(data, offset, b"fvar")?;
        let axes_at = usize::from(be_u16(fvar, 4)?);
        let axis_count = usize::from(be_u16(fvar, 8)?);
        let axis_size = usize::from(be_u16(fvar, 10)?);
        let instance_count = usize::from(be_u16(fvar, 12)?);
        let instance_size = usize::from(be_u16(fvar, 14)?);
        if axes_at < 16 || axis_size < 20 || instance_size < 4 + 4 * axis_count {
            return None;
        }
        let first = axes_at.checked_add(axis_count.checked_mul(axis_size)?)?;
        fvar.get(..first.checked_add(instance_count.checked_mul(instance_size)?)?)?;
        let fixed = |at: usize| be_u32(fvar, at).map(|v| v as i32 as f32 / 65536.0);
        let axes = (0..axis_count)
            .map(|i| {
                let at = axes_at + i * axis_size;
                Some(Axis {
                    tag: be_u32(fvar, at)?,
                    min: fixed(at + 4)?,
                    default: fixed(at + 8)?,
                    max: fixed(at + 12)?,
                })
            })
            .collect::<Option<Vec<Axis>>>()?;
        let instances = (0..instance_count)
            .map(|i| {
                let at = first + i * instance_size;
                let style_id = be_u16(fvar, at)?;
                let coords = (0..axis_count)
                    .map(|a| fixed(at + 4 + 4 * a))
                    .collect::<Option<Vec<f32>>>()?;
                let postscript = (instance_size >= 6 + 4 * axis_count)
                    .then(|| be_u16(fvar, at + 4 + 4 * axis_count))
                    .flatten()
                    .filter(|&id| id != 0xffff)
                    .and_then(|id| name_string(data, offset, id));
                Some(Instance {
                    style: name_string(data, offset, style_id).unwrap_or_default(),
                    postscript,
                    coords,
                })
            })
            .collect::<Option<Vec<Instance>>>()?;
        Some((axes, instances))
    };
    read().unwrap_or_default()
}

/// Instances start at 1. As in fontconfig, default coordinates give 0 even if
/// a named instance shares them. Unmatched instances also give 0.
#[cfg_attr(
    not(any(target_os = "macos", windows)),
    allow(
        dead_code,
        reason = "only CoreText and DirectWrite hand coordinates over; the tests read them everywhere"
    )
)]
pub(crate) fn instance_of(
    data: &[u8],
    index: u32,
    coords: &[(u32, f32)],
    postscript: &str,
    style: &str,
) -> u16 {
    let Some(offset) = face_offset(data, index) else {
        return 0;
    };
    let (axes, instances) = variations(data, offset);
    if instances.is_empty() {
        return 0;
    }
    let number = |i: usize| u16::try_from(i + 1).unwrap_or(0);
    if !coords.is_empty() {
        let at: Vec<f32> = axes
            .iter()
            .map(|axis| {
                coords
                    .iter()
                    .find(|(tag, _)| *tag == axis.tag)
                    .map_or(axis.default, |(_, value)| *value)
            })
            .collect();
        let near = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.5);
        let defaults: Vec<f32> = axes.iter().map(|axis| axis.default).collect();
        if near(&at, &defaults) {
            return 0;
        }
        return instances
            .iter()
            .position(|instance| near(&instance.coords, &at))
            .map_or(0, number);
    }
    let named = instances
        .iter()
        .position(|instance| instance.postscript.as_deref() == Some(postscript))
        .or_else(|| {
            instances
                .iter()
                .position(|instance| instance.style.eq_ignore_ascii_case(style))
        });
    match named {
        Some(i) if instances[i].coords != axes.iter().map(|axis| axis.default).collect::<Vec<_>>() => {
            number(i)
        }
        _ => 0,
    }
}

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "the CoreText tests name instances by it")
)]
pub(crate) fn face_offset(data: &[u8], index: u32) -> Option<usize> {
    font_offsets(data).get(index as usize).copied()
}

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "the CoreText tests name instances by it")
)]
pub(crate) fn instance_style(data: &[u8], offset: usize, instance: u16) -> Option<String> {
    let (_, instances) = variations(data, offset);
    Some(
        instances
            .get(usize::from(instance).checked_sub(1)?)?
            .style
            .clone(),
    )
}

/// Convert F2Dot14 coordinates to CoreText axis units. Skipping `avar` remapping
/// can affect intermediate values but preserves endpoints and defaults.
#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "only CoreText's rasterizer takes the axes' units; tested everywhere"
    )
)]
pub(crate) fn user_coords(data: &[u8], index: u32, normalized: &[i16]) -> Vec<(u32, f32)> {
    let Some(offset) = face_offset(data, index) else {
        return Vec::new();
    };
    let (axes, _) = variations(data, offset);
    axes.iter()
        .enumerate()
        .map(|(i, axis)| {
            let n = f32::from(normalized.get(i).copied().unwrap_or(0)) / 16384.0;
            let value = if n >= 0.0 {
                axis.default + n * (axis.max - axis.default)
            } else {
                axis.default + n * (axis.default - axis.min)
            };
            (axis.tag, value)
        })
        .collect()
}

#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "only CoreText answers a style with the default instance; tested everywhere"
    )
)]
pub(crate) fn styled_instance(data: &[u8], index: u32, bold: bool, italic: bool) -> Option<(u16, String)> {
    let wanted = match (bold, italic) {
        (true, true) => "Bold Italic",
        (true, false) => "Bold",
        (false, true) => "Italic",
        (false, false) => return None,
    };
    let (axes, instances) = variations(data, face_offset(data, index)?);
    let defaults: Vec<f32> = axes.iter().map(|axis| axis.default).collect();
    let i = instances
        .iter()
        .position(|instance| instance.style.eq_ignore_ascii_case(wanted) && instance.coords != defaults)?;
    Some((u16::try_from(i + 1).ok()?, instances[i].style.clone()))
}

#[derive(Clone, Debug)]
pub(crate) struct FaceInfo {
    pub index: u32,
    /// The named instance, from 1; 0 for the default instance.
    pub instance: u16,
    /// Its family names: the typographic family (name id 16), then the legacy one (1) when it differs.
    pub families: Vec<String>,
    pub full: String,
    pub weight: u16,
    pub italic: bool,
    pub fixed: bool,
    pub color: bool,
    /// Its version (`head.fontRevision`, 16.16): fontconfig prefers the newest of faces that tie.
    pub revision: u32,
    pub coverage: Coverage,
}

pub(crate) fn faces_of(data: &[u8]) -> Vec<FaceInfo> {
    let mut faces = Vec::new();
    for (index, offset) in font_offsets(data).into_iter().enumerate() {
        let Ok(index) = u32::try_from(index) else {
            break;
        };
        let mut families: Vec<String> = Vec::new();
        for id in [16, 1] {
            if let Some(name) = name_string(data, offset, id)
                && !families.contains(&name)
            {
                families.push(name);
            }
        }
        let Some(family) = families.first().cloned() else {
            continue;
        };
        let os2 = table(data, offset, b"OS/2");
        let weight = os2.and_then(|t| be_u16(t, 4)).unwrap_or(400);
        let selection = os2.and_then(|t| be_u16(t, 62)).unwrap_or(0);
        let head = table(data, offset, b"head");
        let mac_style = head.and_then(|t| be_u16(t, 44)).unwrap_or(0);
        let revision = head.and_then(|t| be_u32(t, 4)).unwrap_or(0);
        // The OS/2 selection flags cover both italic and oblique.
        let italic = selection & 0x0201 != 0 || mac_style & 2 != 0;
        let fixed = table(data, offset, b"post")
            .and_then(|t| be_u32(t, 12))
            .unwrap_or(0)
            != 0;
        let color = [b"CBDT", b"sbix", b"COLR"]
            .iter()
            .any(|tag| table(data, offset, tag).is_some());
        let coverage = cmap_coverage(data, offset);
        let full = name_string(data, offset, 4).unwrap_or_else(|| family.clone());
        let (axes, instances) = variations(data, offset);
        let defaults: Vec<f32> = axes.iter().map(|axis| axis.default).collect();
        let face = FaceInfo {
            index,
            instance: 0,
            families,
            full,
            weight,
            italic,
            fixed,
            color,
            revision,
            coverage,
        };
        let wght = axes
            .iter()
            .position(|axis| axis.tag == u32::from_be_bytes(*b"wght"));
        let ital = axes
            .iter()
            .position(|axis| axis.tag == u32::from_be_bytes(*b"ital"));
        let slnt = axes
            .iter()
            .position(|axis| axis.tag == u32::from_be_bytes(*b"slnt"));
        faces.push(face.clone());
        for (i, instance) in instances.iter().enumerate() {
            // Like fontconfig, list the default only once but retain the other `fvar` instance numbers.
            if instance.coords == defaults {
                continue;
            }
            let Ok(number) = u16::try_from(i + 1) else {
                break;
            };
            let coord = |axis: Option<usize>| axis.and_then(|a| instance.coords.get(a)).copied();
            faces.push(FaceInfo {
                instance: number,
                full: format!("{family} {}", instance.style),
                weight: coord(wght).map_or(face.weight, |w| w.round().clamp(1.0, 1000.0) as u16),
                italic: coord(ital).is_some_and(|v| v >= 0.5)
                    || coord(slnt).is_some_and(|v| v != 0.0)
                    || (ital.is_none() && slnt.is_none() && face.italic),
                ..face.clone()
            });
        }
    }
    faces
}

/// Prefer format 12 for all Unicode planes. Format 4 covers only the BMP.
fn cmap_coverage(data: &[u8], offset: usize) -> Coverage {
    let Some(cmap) = table(data, offset, b"cmap") else {
        return Coverage::default();
    };
    let count = usize::from(be_u16(cmap, 2).unwrap_or(0));
    let mut best: Option<(u8, usize)> = None;
    for i in 0..count {
        let record = 4 + 8 * i;
        let (Some(platform), Some(encoding), Some(at)) = (
            be_u16(cmap, record),
            be_u16(cmap, record + 2),
            be_u32(cmap, record + 4),
        ) else {
            break;
        };
        let at = at as usize;
        let format = be_u16(cmap, at).unwrap_or(0);
        let rank = match (platform, encoding, format) {
            (3, 10, 12) | (0, 4 | 6, 12) => 0,
            (3, 1, 4) | (0, 3, 4) => 1,
            (3, 0, 4) => 2,
            _ => continue,
        };
        if best.is_none_or(|(r, _)| rank < r) {
            best = Some((rank, at));
        }
    }
    let Some((_, at)) = best else {
        return Coverage::default();
    };
    let mut pages: BTreeMap<u32, [u32; 8]> = BTreeMap::new();
    let mut add = |code: u32| {
        // Control characters are never drawn: fontconfig leaves out their empty glyphs too (U+0000, CR).
        if code < 0x20 || (0x7f..=0x9f).contains(&code) {
            return;
        }
        let page = pages.entry(code & !0xff).or_default();
        page[((code & 0xff) / 32) as usize] |= 1 << (code % 32);
    };
    match be_u16(cmap, at) {
        Some(12) => {
            let groups = be_u32(cmap, at + 12).unwrap_or(0) as usize;
            for g in 0..groups {
                let group = at + 16 + 12 * g;
                let (Some(start), Some(end), Some(glyph)) = (
                    be_u32(cmap, group),
                    be_u32(cmap, group + 4),
                    be_u32(cmap, group + 8),
                ) else {
                    break;
                };
                for code in start..=end.min(0x10_ffff) {
                    if glyph.wrapping_add(code - start) != 0 {
                        add(code);
                    }
                }
            }
        }
        Some(4) => {
            let segments = usize::from(be_u16(cmap, at + 6).unwrap_or(0) / 2);
            let ends = at + 14;
            let starts = ends + 2 * segments + 2;
            let deltas = starts + 2 * segments;
            let ranges = deltas + 2 * segments;
            for s in 0..segments {
                let (Some(end), Some(start), Some(delta), Some(range)) = (
                    be_u16(cmap, ends + 2 * s),
                    be_u16(cmap, starts + 2 * s),
                    be_u16(cmap, deltas + 2 * s),
                    be_u16(cmap, ranges + 2 * s),
                ) else {
                    break;
                };
                for code in start..=end {
                    if code == 0xffff {
                        break;
                    }
                    let glyph = if range == 0 {
                        code.wrapping_add(delta)
                    } else {
                        let at = ranges + 2 * s + usize::from(range) + 2 * usize::from(code - start);
                        match be_u16(cmap, at) {
                            Some(0) | None => 0,
                            Some(g) => g.wrapping_add(delta),
                        }
                    };
                    if glyph != 0 {
                        add(u32::from(code));
                    }
                }
            }
        }
        _ => {}
    }
    Coverage::from_pages(pages)
}

fn be_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

/// The bytes of one plane's bitmap: a bit per character of the 65 536.
const PLANE: usize = 8192;

/// `CFCharacterSet` stores the BMP bitmap first, then a one-byte plane number
/// before each additional bitmap.
/// Within each plane, bit `c & 7` of byte `c >> 3` represents character `c`.
#[cfg_attr(
    not(target_os = "macos"),
    allow(
        dead_code,
        reason = "only CoreText hands a character set over; the tests read it everywhere"
    )
)]
pub(crate) fn coverage_of_bitmap(bytes: &[u8]) -> Coverage {
    let mut pages = Vec::new();
    let mut plane_pages = |plane: u32, bitmap: &[u8]| {
        for (page, bits) in bitmap.as_chunks::<32>().0.iter().enumerate() {
            if bits.iter().all(|&b| b == 0) {
                continue;
            }
            let mut words = [0u32; 8];
            for (word, four) in words.iter_mut().zip(bits.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*four);
            }
            pages.push(((plane << 16) | ((page as u32) << 8), words));
        }
    };
    if let Some(bmp) = bytes.get(..PLANE) {
        plane_pages(0, bmp);
    }
    let mut rest = bytes.get(PLANE..).unwrap_or_default();
    while let [plane, more @ ..] = rest {
        let Some(bitmap) = more.get(..PLANE) else {
            break;
        };
        plane_pages(u32::from(*plane), bitmap);
        rest = &more[PLANE..];
    }
    Coverage::from_pages(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend(0x0001_0000u32.to_be_bytes());
        out.extend((tables.len() as u16).to_be_bytes());
        out.extend([0; 6]);
        let mut at = 12 + 16 * tables.len();
        for (tag, bytes) in tables {
            out.extend(tag);
            out.extend(0u32.to_be_bytes());
            out.extend((at as u32).to_be_bytes());
            out.extend((bytes.len() as u32).to_be_bytes());
            at += bytes.len();
        }
        for (_, bytes) in tables {
            out.extend(bytes);
        }
        out
    }

    fn pinned(file: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fonts")
            .join(file);
        std::fs::read(path).expect("the pinned font")
    }

    #[test]
    fn variation_records_cannot_overlap_or_exceed_their_table() {
        let data = pinned("variable/Cantarell-VF.otf");
        let at = table(&data, 0, b"fvar").unwrap().as_ptr() as usize - data.as_ptr() as usize;
        for (field, value) in [(10, 0u16), (10, 19), (14, 4), (14, u16::MAX)] {
            let mut bad = data.clone();
            bad[at + field..at + field + 2].copy_from_slice(&value.to_be_bytes());
            assert!(variations(&bad, 0).0.is_empty());
        }
    }

    #[test]
    fn a_variable_faces_named_instances_are_found_by_coordinates_or_name() {
        let data = pinned("variable/Cantarell-VF.otf");
        let wght = u32::from_be_bytes(*b"wght");
        let (axes, instances) = variations(&data, 0);
        assert_eq!(axes.len(), 1);
        assert_eq!(axes[0].tag, wght);
        let bold = instances
            .iter()
            .position(|i| i.style == "Bold")
            .expect("a Bold instance") as u16
            + 1;
        assert_eq!(instance_of(&data, 0, &[(wght, 700.0)], "", ""), bold);
        assert_eq!(
            instance_of(&data, 0, &[(wght, axes[0].default)], "", ""),
            0,
            "the default"
        );
        assert_eq!(
            instance_of(&data, 0, &[], "", "Regular"),
            0,
            "the default, by name"
        );
        assert_eq!(instance_of(&data, 0, &[], "", "bold"), bold, "by its style name");
        assert_eq!(
            instance_of(&data, 0, &[(wght, 123.0)], "", ""),
            0,
            "no instance there"
        );
        assert_eq!(instance_of(&data, 1, &[(wght, 700.0)], "", ""), 0, "no such face");
        let plain = pinned("JetBrainsMonoNerdFontMono-Bold.ttf");
        assert_eq!(
            instance_of(&plain, 0, &[(wght, 700.0)], "", "Bold"),
            0,
            "not variable"
        );
        assert_eq!(instance_style(&data, 0, bold).as_deref(), Some("Bold"));
        assert_eq!(
            styled_instance(&data, 0, true, false),
            Some((bold, "Bold".to_owned()))
        );
        assert_eq!(
            styled_instance(&data, 0, false, false),
            None,
            "regular is the default"
        );
        assert_eq!(
            styled_instance(&data, 0, false, true),
            None,
            "Cantarell has no italic"
        );
        assert_eq!(styled_instance(&plain, 0, true, false), None, "not variable");
        let axis = &axes[0];
        assert!(axis.min < axis.default && axis.default < axis.max, "{axis:?}");
        assert_eq!(user_coords(&data, 0, &[0]), [(wght, axis.default)]);
        assert_eq!(user_coords(&data, 0, &[16384]), [(wght, axis.max)]);
        assert_eq!(user_coords(&data, 0, &[-16384]), [(wght, axis.min)]);
        assert!(user_coords(&plain, 0, &[16384]).is_empty(), "no axes");
    }

    #[test]
    fn a_malformed_cmap_group_does_not_overflow() {
        // Format 12, one group: 'A' and 'B' from glyph u32::MAX, so 'B' wraps to glyph 0.
        let mut cmap = Vec::new();
        for v in [0u16, 1, 3, 10] {
            cmap.extend(v.to_be_bytes());
        }
        cmap.extend(12u32.to_be_bytes());
        cmap.extend(12u16.to_be_bytes());
        cmap.extend(0u16.to_be_bytes());
        for v in [28u32, 0, 1, 0x41, 0x42, u32::MAX] {
            cmap.extend(v.to_be_bytes());
        }
        let data = sfnt(&[(*b"cmap", cmap)]);
        let coverage = cmap_coverage(&data, 0);
        assert!(coverage.contains('A') && !coverage.contains('B'));
    }
}
