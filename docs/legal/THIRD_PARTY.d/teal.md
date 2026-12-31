# Teal queries

## helix queries of the teal pack (MPL-2.0)

Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc,
`runtime/queries/teal/{highlights,locals,folds}.scm`, for the `teal` pack. Unmodified: each file keeps
its MPL-2.0 licence as a separate file of the work and starts with an SPDX line and a provenance comment
naming its source path. Its captures already match ned's face names.

- `runtime/languages/teal/queries/**`

## tree-sitter-teal (MIT)

Source: https://github.com/euclidianAce/tree-sitter-teal, commit 3db655924b2ff1c54fdf6371b5425ea6b5dccefe
(helix's pin). Unmodified: the generated C of the `teal` pack's grammar (its parser, external scanner and
tree-sitter headers), with the upstream licence file and a `PROVENANCE.toml` (upstream, revision, licence,
fetch command, SHA-256 of every file), from which the language-pack scenarios make a local `file://`
repository so the fetch and the build run without network.

- `tests/scenarios/language-pack/grammars/teal/**`
