# Terminal engine

## herdr (Apache-2.0)

Source: https://github.com/herdrdev/herdr, commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3. Modified: herdr's
libghostty binding (its crates/ghostty-vt crate) as ned's engine behind `TerminalBackend`: the build script builds
offline from vendored Zig packages into a prebuild cache keyed by the vendored tree and the zig binary; the
terminal records every effect, answers XTVERSION as ned, finds OSC 133 marks, reads the scrollback a page
at a time and owns tracked grid references; the bindgen output is herdr's with ned's mapped resize added; herdr's
patches to libghostty-vt are kept as the record of the vendored tree's changes.

- `crates/ned-vt-sys/build.rs`
- `crates/ned-vt-sys/src/bindings.rs`
- `crates/ned-vt/src/terminal/mod.rs`
- `crates/ned-vt/src/effects/callbacks.rs`
- `vendor/libghostty-vt/patches/**`

## libghostty-vt (MIT)

Source: https://github.com/ghostty-org/ghostty, commit 44f2a44df7e8c4a0c6df3f7d872ef3d7ead88e51
(`1.3.2-HEAD`), the dist archive as herdr vendors it, © Mitchell Hashimoto and the Ghostty contributors.
Modified by herdr's patches 0002 and 0004–0007 (`vendor/libghostty-vt/patches/`, listed in
`vendor/libghostty-vt/PROVENANCE.toml`); the files that record names under `left_out` are left out. Linked
statically into builds with the `ghostty` feature.

- `vendor/libghostty-vt/**`

## simdutf (Apache-2.0 OR MIT; BSD-3-Clause)

Source: https://github.com/simdutf/simdutf, version 9.0.0, © the simdutf authors, as Ghostty vendors it: one
source file and one header, generated with the features Ghostty uses. Its licence files were added from the
same version. The header's CPU detection comes from PyTorch under BSD-3-Clause, © Facebook, Idiap Research
Institute, DeepMind Technologies, NEC Laboratories America and NYU; `LICENSE-BSD3` holds that notice.
Compiled into `libghostty-vt.a`.

- `vendor/libghostty-vt/pkg/simdutf/vendor/**`

## Zig packages of libghostty-vt's build

Extracted by Zig 0.16.0 from the archives `build.zig.zon` pins (hash-verified); each keeps its licence files.
The files are unmodified; documentation, tests, examples and old releases are left out, as
`vendor/libghostty-vt/PROVENANCE.toml` lists. uucode, Highway and Wuffs are compiled into `libghostty-vt.a`;
zlib, translate-c, Aro and the test pixels are only read by the build.

- `vendor/libghostty-vt/zig-pkgs/uucode-0.2.0-ZZjBPlK5VADj7fdoq7G8LIHzD5o6FSkcBXXrRWr4jnrA/**` — uucode
  (MIT, Unicode data under Unicode-3.0). Both Ghostty and uucode use Bjoern Hoehrmann's UTF-8 decoder
  (MIT, © 2008–2009 Bjoern Hoehrmann). The decoder and Unicode notices come from the same uucode revision.
- `vendor/libghostty-vt/zig-pkgs/N-V-__8AAGmZhABbsPJLfbqrh6JTHsXhY6qCaLAQyx25e0XE/**` — Highway (Apache-2.0
  or BSD-3-Clause)
- `vendor/libghostty-vt/zig-pkgs/N-V-__8AAP5JWgCGP_AD0teWpa4krRvE9VPZzvviGdbmN4jI/**` — Wuffs (Apache-2.0 or
  MIT)
- `vendor/libghostty-vt/zig-pkgs/N-V-__8AAB0eQwD-0MdOEBmz7intriBReIsIDNlukNVoNu6o/**` — zlib (Zlib)
- `vendor/libghostty-vt/zig-pkgs/translate_c-0.0.0-Q_BUWhVNBwDOEcIqub4VFPJPB6D9dgwzUMHTX5KWr8Xr/**` —
  translate-c (MIT)
- `vendor/libghostty-vt/zig-pkgs/aro-0.0.0-JSD1Qk6lNgDdcDV4Vh7Sfy-34m2TluIVOdPzMmj_0BjX/**` — Aro (MIT)
- `vendor/libghostty-vt/zig-pkgs/N-V-__8AADYiAAB_80AWnH1AxXC0tql9thT-R-DYO1gBqTLc/**` — pixels (CC0-1.0)
