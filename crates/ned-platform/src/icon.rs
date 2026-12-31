// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep this file std-only. Build scripts and xtask include it by path.

pub const BODY: [u8; 3] = [0x26, 0x2b, 0x36];

pub const CARET: [u8; 3] = [0xe0, 0xa4, 0x58];

/// The caret in the body, as fractions of the body's side: left, top, right, bottom.
const CARET_BOX: [f64; 4] = [0.325, 0.25, 0.425, 0.75];

pub const ICO_SIZES: [u32; 6] = [16, 24, 32, 48, 64, 256];

/// Where the corner's curve leaves the straight edge, in corner radii (Apple's continuous corner).
const CORNER_EXTENT: f64 = 1.528_664_83;

/// AppKit and UIKit continuous corner, from top to right. Bézier coordinates are distances
/// from the right and top edges in units of the corner radius.
const CORNER: [[(f64, f64); 3]; 3] = [
    [
        (1.088_493_23, 0.0),
        (0.868_406_89, 0.0),
        (0.631_493_99, 0.074_911_00),
    ],
    [
        (0.372_823_92, 0.169_058_99),
        (0.169_058_99, 0.372_823_92),
        (0.074_911_00, 0.631_493_99),
    ],
    [(0.0, 0.868_406_89), (0.0, 1.088_493_23), (0.0, CORNER_EXTENT)],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// Apple's macOS app icon grid: the body 824 of 1024 pixels, centred, with the continuous corner.
    Mac,
    Square,
}

impl Shape {
    /// The body's margin and its corner radius, as fractions of the canvas's side.
    fn frame(self) -> (f64, f64) {
        match self {
            Shape::Mac => (100.0 / 1024.0, 185.4 / 1024.0),
            Shape::Square => (0.0, 0.08),
        }
    }
}

struct Geometry {
    low: f64,
    high: f64,
    radius: f64,
    caret: [u32; 4],
    /// The corner's boundary for radius 1: (distance from the side edge, distance from the top edge),
    /// the first ascending.
    curve: Vec<(f64, f64)>,
}

impl Geometry {
    fn new(size: u32, shape: Shape) -> Geometry {
        let side = f64::from(size);
        let (margin, radius) = shape.frame();
        let low = side * margin;
        let high = side - low;
        let body = high - low;
        let at = |fraction: f64| (low + body * fraction).round().max(0.0) as u32;
        let [left, top, right, bottom] = CARET_BOX;
        let (x0, y0) = (at(left), at(top));
        let caret = [x0, y0, at(right).max(x0 + 1), at(bottom).max(y0 + 1)];
        Geometry {
            low,
            high,
            radius: side * radius,
            caret,
            curve: corner_curve(),
        }
    }

    fn inside(&self, x: f64, y: f64) -> bool {
        let u = (x - self.low).min(self.high - x);
        let v = (y - self.low).min(self.high - y);
        if u < 0.0 || v < 0.0 {
            return false;
        }
        let extent = CORNER_EXTENT * self.radius;
        if u >= extent || v >= extent || self.radius <= 0.0 {
            return true;
        }
        v >= self.radius * self.boundary(u / self.radius)
    }

    /// In corner radii, `u` measures from the side and the result measures from the top.
    fn boundary(&self, u: f64) -> f64 {
        let at = self.curve.partition_point(|&(cu, _)| cu < u);
        if at == 0 {
            return self.curve[0].1;
        }
        let Some(&(u1, v1)) = self.curve.get(at) else {
            return 0.0;
        };
        let (u0, v0) = self.curve[at - 1];
        if u1 <= u0 {
            return v1;
        }
        v0 + (v1 - v0) * (u - u0) / (u1 - u0)
    }
}

/// `boundary` needs the samples in increasing distance from the side edge.
fn corner_curve() -> Vec<(f64, f64)> {
    const STEPS: u32 = 64;
    let mut points = vec![(CORNER_EXTENT, 0.0)];
    let mut start = (CORNER_EXTENT, 0.0);
    for [c1, c2, end] in CORNER {
        for step in 1..=STEPS {
            let t = f64::from(step) / f64::from(STEPS);
            let s = 1.0 - t;
            let (a, b, c, d) = (s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t);
            points.push((
                a * start.0 + b * c1.0 + c * c2.0 + d * end.0,
                a * start.1 + b * c1.1 + c * c2.1 + d * end.1,
            ));
        }
        start = end;
    }
    points.reverse();
    points
}

/// RGBA8 with straight alpha, rows from the top.
pub fn rgba(size: u32, shape: Shape) -> Vec<u8> {
    const SAMPLES: u32 = 8;
    let geometry = Geometry::new(size, shape);
    let n = size as usize;
    // Convexity and long edges let us sample only pixels with a mix of inside and outside corners.
    let corners: Vec<bool> = (0..=n)
        .flat_map(|y| (0..=n).map(move |x| (x, y)))
        .map(|(x, y)| geometry.inside(x as f64, y as f64))
        .collect();
    let corner = |x: usize, y: usize| corners[y * (n + 1) + x];
    let [cx0, cy0, cx1, cy1] = geometry.caret;
    let mut pixels = Vec::with_capacity(n * n * 4);
    for y in 0..n {
        for x in 0..n {
            let ins = [
                corner(x, y),
                corner(x + 1, y),
                corner(x, y + 1),
                corner(x + 1, y + 1),
            ];
            let alpha = if ins.iter().all(|&i| i) {
                1.0
            } else if ins.iter().all(|&i| !i) {
                0.0
            } else {
                let mut hits = 0u32;
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let px = x as f64 + (f64::from(sx) + 0.5) / f64::from(SAMPLES);
                        let py = y as f64 + (f64::from(sy) + 0.5) / f64::from(SAMPLES);
                        hits += u32::from(geometry.inside(px, py));
                    }
                }
                f64::from(hits) / f64::from(SAMPLES * SAMPLES)
            };
            let (xu, yu) = (x as u32, y as u32);
            let on_caret = xu >= cx0 && xu < cx1 && yu >= cy0 && yu < cy1;
            pixels.extend_from_slice(if on_caret { &CARET } else { &BODY });
            pixels.push((alpha * 255.0).round() as u8);
        }
    }
    pixels
}

/// Store uncompressed blocks for fast builds. xtask compresses release icons separately.
pub fn png(size: u32, shape: Shape) -> Vec<u8> {
    let pixels = rgba(size, shape);
    let row = size as usize * 4;
    let mut raw = Vec::with_capacity(pixels.len() + size as usize);
    for line in pixels.chunks(row.max(1)) {
        raw.push(0);
        raw.extend_from_slice(line);
    }
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = png.len();
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let crc = crc32(&png[start..]);
    png.extend_from_slice(&crc.to_be_bytes());
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 65_535;
    const ADLER_MODULUS: u32 = 65_521;
    let mut out = Vec::with_capacity(data.len() + data.len() / BLOCK * 5 + 16);
    out.extend_from_slice(&[0x78, 0x01]);
    let blocks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(BLOCK).collect()
    };
    let last = blocks.len() - 1;
    for (index, block) in blocks.iter().enumerate() {
        out.push(u8::from(index == last));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    // Adler-32, the sums reduced once every 5552 bytes (zlib's NMAX: no overflow before).
    let (mut a, mut b) = (1u32, 0u32);
    for run in data.chunks(5552) {
        for &byte in run {
            a += u32::from(byte);
            b += a;
        }
        a %= ADLER_MODULUS;
        b %= ADLER_MODULUS;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, entry) in table.iter_mut().enumerate() {
        let mut crc = index as u32;
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
        *entry = crc;
    }
    let mut crc = !0u32;
    for &byte in data {
        crc = table[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// `.ico` and `RT_ICON` share the same 32-bit DIB and mask.
fn dib(size: u32) -> Vec<u8> {
    let pixels = rgba(size, Shape::Square);
    let n = size as usize;
    let mask_row = n.div_ceil(32) * 4;
    let image = n * n * 4 + mask_row * n;
    let mut dib = Vec::with_capacity(40 + image);
    for word in [40u32, size, size * 2] {
        dib.extend_from_slice(&word.to_le_bytes());
    }
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&32u16.to_le_bytes());
    for word in [0u32, image as u32, 0, 0, 0, 0] {
        dib.extend_from_slice(&word.to_le_bytes());
    }
    for y in (0..n).rev() {
        for x in 0..n {
            let at = (y * n + x) * 4;
            let [r, g, b, a] = [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]];
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    // The mask marks the clear pixels, for whatever ignores the alpha channel.
    for y in (0..n).rev() {
        let mut row = vec![0u8; mask_row];
        for x in 0..n {
            if pixels[(y * n + x) * 4 + 3] == 0 {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
        dib.extend_from_slice(&row);
    }
    dib
}

/// The `GRPICONDIRENTRY`/`ICONDIRENTRY` head both formats share: the size (0 for 256), no palette,
/// one plane, 32 bits, and the image's length.
fn entry_head(size: u32, len: usize) -> Vec<u8> {
    let side = if size >= 256 { 0 } else { size as u8 };
    let mut head = vec![side, side, 0, 0];
    head.extend_from_slice(&1u16.to_le_bytes());
    head.extend_from_slice(&32u16.to_le_bytes());
    head.extend_from_slice(&(len as u32).to_le_bytes());
    head
}

pub fn ico() -> Vec<u8> {
    let images: Vec<Vec<u8>> = ICO_SIZES.iter().map(|&size| dib(size)).collect();
    let mut ico = vec![0, 0, 1, 0];
    ico.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (&size, image) in ICO_SIZES.iter().zip(&images) {
        ico.extend_from_slice(&entry_head(size, image.len()));
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += image.len();
    }
    for image in &images {
        ico.extend_from_slice(image);
    }
    ico
}

const RT_ICON: u16 = 3;

const RT_GROUP_ICON: u16 = 14;

/// Explorer shows the first icon group. Match winit's `Icon::from_resource(1, …)`.
pub const RESOURCE_ID: u16 = 1;

/// In a `.res` file the icon group refers to each size by resource id.
pub fn windows_resource() -> Vec<u8> {
    let mut res = Vec::new();
    // A `.res` file starts with an empty entry.
    resource(&mut res, 0, 0, 0, &[]);
    let mut group = vec![0, 0, 1, 0];
    group.extend_from_slice(&(ICO_SIZES.len() as u16).to_le_bytes());
    for (index, &size) in ICO_SIZES.iter().enumerate() {
        let image = dib(size);
        let id = index as u16 + 1;
        group.extend_from_slice(&entry_head(size, image.len()));
        group.extend_from_slice(&id.to_le_bytes());
        resource(&mut res, RT_ICON, id, 0x1010, &image);
    }
    resource(&mut res, RT_GROUP_ICON, RESOURCE_ID, 0x1030, &group);
    res
}

/// Resource entries use ordinal type and name fields and must start on DWORD boundaries.
fn resource(res: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    let ordinal = |value: u16| -> [u8; 4] {
        let [lo, hi] = value.to_le_bytes();
        [0xff, 0xff, lo, hi]
    };
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&ordinal(kind));
    res.extend_from_slice(&ordinal(id));
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&flags.to_le_bytes()); // MemoryFlags
    res.extend_from_slice(&0u16.to_le_bytes()); // LanguageId: neutral
    res.extend_from_slice(&0u32.to_le_bytes()); // Version
    res.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    res.extend_from_slice(data);
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}

pub fn svg(shape: Shape) -> String {
    const SIDE: f64 = 1024.0;
    let (margin, radius) = shape.frame();
    let (low, high, r) = (SIDE * margin, SIDE - SIDE * margin, SIDE * radius);
    let body = high - low;
    let e = CORNER_EXTENT * r;
    let n = |value: f64| {
        let text = format!("{value:.2}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    // The path runs clockwise from the top edge. Each corner is [`CORNER`] in (distance from the edge
    // it reaches, distance from the edge it leaves), scaled by `r` and placed by `place`.
    let place = |corner: usize, u: f64, v: f64| -> (f64, f64) {
        match corner {
            0 => (high - u, low + v),
            1 => (high - v, high - u),
            2 => (low + u, high - v),
            _ => (low + v, low + u),
        }
    };
    let mut path = format!("M{} {}", n(low + e), n(low));
    for corner in 0..4 {
        let (x, y) = place(corner, e, 0.0);
        path.push_str(&format!(" L{} {}", n(x), n(y)));
        for segment in CORNER {
            path.push_str(" C");
            let points: Vec<String> = segment
                .iter()
                .map(|&(u, v)| {
                    let (x, y) = place(corner, u * r, v * r);
                    format!("{} {}", n(x), n(y))
                })
                .collect();
            path.push_str(&points.join(" "));
        }
    }
    path.push_str(" Z");
    let [left, top, right, bottom] = CARET_BOX;
    let hex = |[r, g, b]: [u8; 3]| format!("#{r:02x}{g:02x}{b:02x}");
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{side}\" height=\"{side}\" viewBox=\"0 0 {side} \
         {side}\">\n  <path fill=\"{body_fill}\" d=\"{path}\"/>\n  <rect fill=\"{caret_fill}\" x=\"{x}\" \
         y=\"{y}\" width=\"{w}\" height=\"{h}\"/>\n</svg>\n",
        side = n(SIDE),
        body_fill = hex(BODY),
        caret_fill = hex(CARET),
        x = n(low + body * left),
        y = n(low + body * top),
        w = n(body * (right - left)),
        h = n(body * (bottom - top)),
    )
}
