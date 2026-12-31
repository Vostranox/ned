## Helix language pack queries (MPL-2.0; MIT)

Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc.
Each query header records its path in that tree. The grammar repository, revision and subdirectory in
each pack come from the language and grammar entries in languages.toml at the same commit.

The D highlights retain Garrett D’Amore’s MIT notice and use ned’s plain-text capture after the
end-of-file marker. The Nushell highlights mark a predicate-only capture as private. Svelte’s highlights
leave plain text in the buffer face. The tags queries listed below adapt
Helix’s definitions to ned’s symbol index. Other query bodies are unchanged.

- `runtime/queries/helix/c3/**`
- `runtime/queries/helix/d/**`
- `runtime/queries/helix/devicetree/**`
- `runtime/queries/helix/env/**`
- `runtime/queries/helix/erlang/**`
- `runtime/queries/helix/gas/**`
- `runtime/queries/helix/gdscript/**`
- `runtime/queries/helix/git-attributes/**`
- `runtime/queries/helix/git-config/**`
- `runtime/queries/helix/git-ignore/**`
- `runtime/queries/helix/git-rebase/**`
- `runtime/queries/helix/gleam/**`
- `runtime/queries/helix/graphql/**`
- `runtime/queries/helix/hare/**`
- `runtime/queries/helix/hcl/**`
- `runtime/queries/helix/ini/**`
- `runtime/queries/helix/just/**`
- `runtime/queries/helix/kconfig/**`
- `runtime/queries/helix/kdl/**`
- `runtime/queries/helix/llvm/**`
- `runtime/queries/helix/meson/**`
- `runtime/queries/helix/nasm/**`
- `runtime/queries/helix/nim/**`
- `runtime/queries/helix/nu/**`
- `runtime/queries/helix/ocaml/**`
- `runtime/queries/helix/odin/**`
- `runtime/queries/helix/php/**`
- `runtime/queries/helix/scss/**`
- `runtime/queries/helix/starlark/**`
- `runtime/queries/helix/svelte/**`
- `runtime/queries/helix/vue/**`
- `runtime/queries/ned/erlang/tags.scm`
- `runtime/queries/ned/gdscript/tags.scm`
- `runtime/queries/ned/git-config/tags.scm`
- `runtime/queries/ned/ini/tags.scm`
- `runtime/queries/ned/just/tags.scm`
- `runtime/queries/ned/kdl/tags.scm`
- `runtime/queries/ned/php/tags.scm`
- `runtime/queries/ned/svelte/tags.scm`
