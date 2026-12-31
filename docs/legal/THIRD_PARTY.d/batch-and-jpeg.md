# Batch queries and JPEG decoding

## helix queries of the batch pack (MPL-2.0)

Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc,
`runtime/queries/batch/<kind>.scm`, for the `batch` pack. Each file keeps its MPL-2.0 licence as a separate
file of the work and starts with an SPDX line and a provenance comment naming its source path.
The injections, rainbows and text objects are unmodified. As their headers note, ned adapts the highlights
and tags for Emacs's bat-mode. It omits Helix's indent query.

- `runtime/queries/helix/batch/**`
- `runtime/queries/ned/batch/**`

## tree-sitter-batch (MIT)

Source: https://github.com/wharflab/tree-sitter-batch, commit 5fc5f54267ef9a78e7a5319b80e092194252aabf (helix's
pin). Unmodified: the generated C of the `batch` pack's grammar, with the upstream licence file and a
`PROVENANCE.toml` (upstream, revision, licence, fetch command, SHA-256 of every file), from which the packs
scenarios make a local `file://` repository so the fetch and the build run without network.

- `tests/data/grammars/batch/**`

## jpeg-decoder (MIT OR Apache-2.0)

Source: https://github.com/image-rs/jpeg-decoder, version 0.3.2 from crates.io (Cargo.lock's checksum).
ned-core links the unmodified decoder with only the `rayon` default feature. `image::decode` decodes a JPEG
with it at the eighth of its size the view needs; its CMYK-to-RGB conversion is the `image` crate's formula.

- `crates/ned-core/src/image/decode.rs`
