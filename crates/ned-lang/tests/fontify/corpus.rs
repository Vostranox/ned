// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Keep the corpora deterministic so `perf-ab` compares the same text in every tree.

#![allow(dead_code, reason = "each test target uses the corpora it needs")]

use std::fmt::Write as _;

pub struct Rng(pub u64);

impl Rng {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

pub fn cpp_corpus(bytes: usize) -> String {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut out = String::with_capacity(bytes + 512);
    out.push_str("#include <vector>\n#include \"util.h\"\n\n");
    let mut n = 0usize;
    while out.len() < bytes {
        n += 1;
        let _ = match rng.below(9) {
            0 => writeln!(out, "// Item {n}: what it holds and why.\n"),
            1 => writeln!(out, "/* Block {n}:\n * the second line of it.\n */"),
            2 => writeln!(out, "#define LIMIT_{n} ({n} * 4)"),
            3 => writeln!(
                out,
                "static const char* name_{n} = \"item {n}: \\\"quoted\\\"\\n\";"
            ),
            4 => writeln!(
                out,
                "int compute_{n}(int a, int b) {{\n    return a * {n} + b; // scaled\n}}\n"
            ),
            5 => writeln!(
                out,
                "template <typename T>\nT larger_{n}(T a, T b) {{\n    return a < b ? b : a;\n}}\n"
            ),
            6 => writeln!(
                out,
                "class Shape{n} {{\npublic:\n    explicit Shape{n}(int w) : width_(w) {{}}\n    \
                 int area() const {{ return width_ * {n}; }}\nprivate:\n    int width_;\n}};\n"
            ),
            7 => writeln!(out, "std::vector<int> list_{n} = {{1, 2, {n}}};"),
            _ => writeln!(out, "char sep_{n} = '\\t'; char quote_{n} = '\\'';"),
        };
    }
    out
}

pub fn cpp_unity(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes + 512);
    let mut n = 0usize;
    while out.len() < bytes {
        n += 1;
        for i in 0..6 {
            let _ = writeln!(out, "#include \"module_{n}/part_{i}.h\"");
        }
        let _ = writeln!(out, "#include <cstdint>\n#define MODULE_{n}_VERSION ({n} + 1)");
        let _ = writeln!(out, "namespace module_{n} {{");
        for i in 0..8 {
            let _ = writeln!(
                out,
                "inline constexpr int value_{i} = MODULE_{n}_VERSION * {i};\nint call_{i}(int x);\n\
                 struct Record_{i} {{ int id; const char* label = \"r{i}\"; }};"
            );
        }
        let _ = writeln!(out, "}} // namespace module_{n}");
    }
    out
}

/// Keep each construct large enough for a chunk to start and end inside it.
pub fn cpp_tables(bytes: usize) -> String {
    let quarter = bytes / 4;
    let mut out = String::with_capacity(bytes + 1024);
    out.push_str("#include <cstdint>\n\nstatic const std::uint8_t kBytes[] = {\n");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    while out.len() < quarter {
        out.push_str("   ");
        for _ in 0..12 {
            let _ = write!(out, " 0x{:02x},", rng.below(256));
        }
        out.push('\n');
    }
    out.push_str("};\n\nstatic const char* const kNames[] = {\n");
    let mut n = 0usize;
    while out.len() < 2 * quarter {
        n += 1;
        let _ = writeln!(out, "    \"name {n}\", \"label\\t{n}\", \"path/to/{n}\",");
    }
    out.push_str("};\n\nenum class Opcode : std::uint16_t {\n");
    for i in 0..2_000 {
        let _ = writeln!(out, "    Op{i} = {i},");
    }
    out.push_str("};\n\nclass Machine {\npublic:\n");
    n = 0;
    while out.len() < bytes {
        n += 1;
        let _ = writeln!(
            out,
            "    int field_{n} = {n};\n    int get_{n}() const {{ return field_{n}; }} // getter\n    \
             void set_{n}(int v) {{ field_{n} = v; }}"
        );
    }
    out.push_str("};\n");
    out
}

/// The one-line arrays test windows that hit the size limit before the line ends.
/// Punctuation inside strings must not end a window.
pub fn one_line_json(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes + 256);
    out.push('[');
    let mut n = 0usize;
    while out.len() < bytes {
        if n > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"id\":{n},\"name\":\"item {n}, [part] {{a: b}}\",\"path\":\"C:\\\\dir\\\\{n}\",\
             \"quote\":\"say \\\"{n}\\\"\",\"ok\":true,\"ratio\":{n}.5,\"none\":null}}"
        );
        n += 1;
    }
    out.push_str("]\n");
    out
}

pub fn one_line_cpp_array(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes + 64);
    out.push_str("// A table on one line.\nstatic const int kTable[] = {");
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    while out.len() < bytes {
        let _ = write!(out, " {},", rng.below(100_000));
    }
    out.push_str(" 0};\n");
    out
}
