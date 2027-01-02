<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Updating ned

| Part | Where | How often it is worth a look | Effort |
| --- | --- | --- | --- |
| [ned and releases](#ned-and-releases) | `Cargo.toml` | Each release | Medium |
| [Rust](#rust) | `.github/workflows/` | Each stable release | Small |
| [Rust libraries](#rust-libraries) | `Cargo.toml`, `xtask/src/deps.rs` | Monthly | Varies |
| [Patched crates](#patched-crates) | `vendor/` | Relevant upstream fixes | Medium |
| [Ghostty](#ghostty) | `vendor/libghostty-vt/` | Terminal fixes or new releases | Large |
| [Zig](#zig) | Ghostty's `build.zig.zon` | With Ghostty | Medium |
| [Grammars and queries](#grammars-and-queries) | `vendor/grammars/`, `runtime/queries/` | Parser fixes or quarterly | Large |
| [Language packs](#language-packs) | `runtime/languages/` | With queries | Medium |
| [Servers and tools](#servers-and-tools) | `crates/ned-lsp/`, `crates/ned-code/` | When a tool changes | Small |
| [Agents](#agents) | `runtime/agents/` | When output or the protocol changes | Medium |
| [Fonts, icons and themes](#fonts-icons-and-themes) | `tests/fonts/`, `runtime/themes/` | When a glyph or colour needs work | Medium |
| [Unicode](#unicode) | `tests/vectors/` | When refreshing reference data | Medium |
| [Actions and runners](#actions-and-runners) | `.github/workflows/` | Monthly and before image retirement | Small |
| [Licences](#licences) | `docs/legal/THIRD_PARTY.d/`, `xtask/dist/licenses/` | Every import | Varies |
| [Generated files](#generated-files) | `xtask/src/`, `tests/golden/` | With their inputs | Varies |

## The way for every update

1. Start a clean branch for one part. Save the starting commit with `git rev-parse HEAD`. Read upstream's release notes, including build requirements, behaviour changes and licences.
   - If the new Ghostty requires a different Zig, treat them as one part. Update, test, commit and revert them together.
2. Use a Linux shell at the repository root unless directed elsewhere. Set `old` to the current version or commit and run `git grep -n -F "$old"`. Separate live pins from examples and recorded results.
3. Update notices and generated files with their inputs. With `NED_BLESS` unset, run the part's checks, then `cargo xtask ci` (fast subset) and `cargo xtask scenarios` (including slow scenarios).
4. Review `git diff --stat` and `git diff --text -- Cargo.lock`. Make one commit per part. For C, C++ or Zig builds or window changes, start `windows` and `macos` by hand in Actions on that branch.
5. Inspect each architecture, even if the workflow stays green. To roll back, start from the saved commit or revert the update, restore the previous tools and repeat the checks.

Agents should report the old and new versions, user-visible upstream changes, patches changed or dropped, and each check's result or reason for skipping. Leave commits and remote runs to the maintainer. Never push or publish. Stop at a licence change.

## ned and releases
**Where** — `[workspace.package]` in `Cargo.toml` supplies `crates/*/Cargo.toml` and `xtask/Cargo.toml`. `Cargo.lock` records each member. `.github/workflows/release.yml` and `.github/check-release-tag.sh` guard the tag.

**Steps**
1. Change the workspace `version`. Run `cargo check -p ned`. Expect only member versions to change in the lock. Review the example tags in `.github/workflows/{windows,macos}.yml`.
2. Set `tag` to `v` followed by that exact version. Run `cargo xtask dist --check --tag "$tag"` with GNU tar, zstd and sha256sum. Inspect the archive and checksum under `target/archive/` (or `$CARGO_TARGET_DIR/archive/`).
3. After checks, the maintainer can push that tag or dispatch `release` on the intended commit. A tag includes the Linux arm64 attempt. On a branch select `aarch64` to include it.
4. The workflow runs `fast` and builds Linux, Windows and macOS archives, plus source for a private repository. It verifies checksums and creates a draft with every file. A pushed tag then publishes it at once. A dispatch on a branch leaves the draft: review notes, commit and downloads, then publish it by hand.

**Check** — `cargo test -p xtask --test dist_cli` proves a wrong tag fails. Expect x86_64 Linux and Windows and aarch64 macOS in the draft, each with a `.sha256` file.

**Watch out**
- A dispatch accepts a missing tag or one on that commit. Reruns replace draft edits. Use a new version for an already published release.
- The plugin and wire versions in `crates/ned-lua/src/plugin/mod.rs` and `crates/ned-api-proto/src/lib.rs` change separately.

## Rust
**Where** — Under `.github/workflows/` check `cross.yml`, `fast.yml`, `full.yml`, `macos.yml`, `release.yml` and `windows.yml`. There is no `rust-toolchain*` file. `Cargo.toml` sets `rust-version`, the minimum supported Rust version (MSRV), repeated as `RUST_VERSION` in `xtask/src/doctor.rs`.

**Steps**
1. Set `rust` to the new stable version. Run `rustup toolchain install "$rust" --profile minimal --component clippy,rustfmt` then `export RUSTUP_TOOLCHAIN="$rust"` in this shell. Verify `rustc --version`.
2. Change every workflow's `RUSTUP_TOOLCHAIN`, step names, install and default commands, cache keys and restore prefixes. Include all macOS jobs.
3. Set `msrv` to the stated minimum. Install it with `rustup toolchain install "$msrv" --profile minimal` and run `RUSTUP_TOOLCHAIN="$msrv" cargo check --locked --workspace`. If raising the minimum, change both places and retest.
4. With Zig on `PATH`, run `cargo xtask check-targets` for macOS and Windows and `cargo xtask ci --full` with the [PNG setup](#generated-files). Fix warnings. Review `[workspace.lints.clippy]`, `.clippy.toml`, `crates/*/clippy.toml` and `.rustfmt.toml`.

**Check** — `cargo clippy --version` identifies the selected Clippy. `cargo fmt --all -- --check` should print no diff.

**Watch out** — CI treats Clippy warnings as errors. Compiler versions in `xtask/src/check_targets/tests.rs`
and `tests/data/lsp/completion/PROVENANCE.toml` describe fixtures.

## Rust libraries
**Where** — `[workspace.dependencies]` in `Cargo.toml` and `Cargo.lock`. Each direct pin has one approval, in `PINNED_DEPENDENCIES` in `xtask/src/deps.rs` or `[workspace.metadata.ned.approved-dependencies]` in `Cargo.toml`. Cargo's `=` prevents a fresh resolution from silently taking a later release. The lock fixes indirect versions too.

**Steps**
1. Pick a compatible group. Check each crate's own release number, minimum Rust and enabled features.
   - For ripgrep review `grep-matcher`, `grep-searcher`, `grep-regex`, `grep-pcre2`, `pcre2`, `ignore` and `globset`. `.cargo/config.toml` sets `PCRE2_SYS_STATIC` for a static build.
   - Check `regex`, `regex-automata` and `regex-syntax` against `regex-cursor` and `fancy-regex`. Try replacement, Unicode and multiline matches.
   - Pair `tree-sitter` with `tree-sitter-language` and check the [grammar ABI](#grammars-and-queries). For `gix` review the resolved `gix-*` crates, status, revisions and blob diffs.
   - Match `wgpu-hal` to `wgpu` and its DXGI types to `windows`. Check `raw-window-metal` and validate both
     WGSL blending paths in `crates/ned-render/src/shaders/` against the renderer. Review
     `docs/legal/THIRD_PARTY.d/shaders.md`.
   - Match `winit` with `raw-window-handle`, Wayland crates and `x11rb` for blur and clipboard access. Review the Windows and Objective-C type families in the manifest together.
   - Keep `mlua` vendored. `crates/ned-lua/Cargo.toml` selects Lua 5.4 (`lua54`) or LuaJIT (`luajit`). Only Lua 5.4 embeds bytecode. Check `crates/ned-lua/{build.rs,src/embed.rs}` and the locked `mlua-sys`, `lua-src` and `luajit-src`.
   - For a Lua upgrade check LuaLS in `crates/ned-edit/src/help/lua_ls.rs` and `crates/ned-lsp/src/registry.rs`, the crate description in `xtask/src/workspace.rs` and feature selections in `crates/*/Cargo.toml` and `xtask/src/{cargo,ci,check_targets/mod}.rs`.
2. Change each `=` requirement and its approval (bare version). Run `cargo check --workspace`. For one indirect change set `crate` to the package name and `new` to the version, then run `cargo update -p "$crate" --precise "$new"`.
3. Check `cargo tree --locked --duplicates` for multiple versions of shared types. Review `xtask/dist/licenses/supplied.toml` and the JPEG notice in `docs/legal/THIRD_PARTY.d/batch-and-jpeg.md`. Run `cargo xtask ci --full` with the [PNG setup](#generated-files).
4. For GPU or window updates run `cargo xtask window-smoke blur render-backend` on Linux. Look for lost blur, drawing errors and backend failures.

**Check** — `cargo xtask deps` checks pins, layers and native dependencies. `cargo test -p ned-search --test ignore` compares file sets with fd and rg recordings documented in `tests/data/oracles/regex/PROVENANCE.toml`. `cargo xtask golden regex` and `cargo xtask golden git-status` compare search and Git results with fixtures.

**Watch out** — `ci --full` tests each Lua engine separately. Enabling both fails. The probe in
`tests/data/oracles/targets/xcheck/` has its own `Cargo.toml` and `Cargo.lock`.

## Patched crates
**Where** — `[patch.crates-io]` and the Rust pins above, `vendor/smithay-clipboard/` and `vendor/raw-window-metal/`. Each has `Cargo.toml` and `PROVENANCE.toml`. Check Metal's `src/lib.rs` documentation URL and `docs/legal/THIRD_PARTY.d/clipboard.md` and `docs/legal/THIRD_PARTY.d/metal.md`.

**Steps**
1. Download the old and new `.crate` archives from crates.io. For each, set `archive` to its path, compare `sha256sum "$archive"` with the registry checksum, then unpack separately with `tar -xf "$archive"` in scratch space.
2. Compare the old clean source with ned's copy. Keep provenance and patch files. Replace upstream files with the clean new ones, repeating the omissions in `left_out`, including Smithay's example dependency.
3. For each Smithay `[[patch]]` in order, skip changes upstream now covers. Set `patch` to its repository-relative file and run `git apply --directory=vendor/smithay-clipboard "$patch"`. Resolve conflicts and refresh each diff before the next patch.
4. Metal has no patch file. Port the weak `DrawableReader` used by `crates/ned-platform/src/gui/macos/presentation.rs` if still needed. Update the version, checksum, changes, notices and Rust pins, then run `cargo check --workspace`.
5. On Linux run `cargo xtask window-smoke clipboard clipboard-keep` for paste and exit in private Sway. Check presentation timing on macOS.

**Check** — `cargo tree --locked -i smithay-clipboard` on Linux and `cargo tree --locked -i raw-window-metal` on macOS should show local paths while the overrides remain.

**Watch out** — Path packages lack registry checksums in the lock. When the last patch goes, drop the path override and vendor copy together.

## Ghostty
**Where** — In `vendor/libghostty-vt/` read `PROVENANCE.toml`, `VERSION`, `build.zig.zon` and
`patches/README.md`. Check `docs/legal/THIRD_PARTY.d/terminal.md` and `crates/ned-vt-sys/`. Cargo uses the
patched sources directly.

**Steps**
1. In a clean checkout of `upstream`, confirm the Ghostty commit with `git rev-parse HEAD`. Read its `build.zig.zon`. Use [Zig](#zig) steps 1–2 to put a compatible compiler on `PATH`, keeping ned's pin if possible.
2. Run `zig build dist -Demit-lib-vt` in that checkout. Unpack the `libghostty-vt-*.tar.gz` it writes below `zig-out` in a temporary folder. The library archive adds `VERSION` and excludes application files. Compare any herdr snapshot against it for patches already applied.
3. Save ned's `patches/` and `PROVENANCE.toml`, replace the vendored sources and restore both. Repeat `left_out` for agent files, CI, iTerm2 themes and the test font missing its licence text. Record any differences.
4. Record `upstream`, full `commit`, `version` exactly as in `VERSION`, `licence`, `licence_file`, fetch date `fetched`, actual archive and revision in `fetched_from`, and static `link`. For a compiler change complete [Zig](#zig) steps 3–5 now.
5. From ned's root replay remaining `[[patch]]` entries in order, 0002 then 0004 through 0013. Set `patch` to `vendor/libghostty-vt/` plus the recorded `file`. Run `git apply --check "$patch"` then `git apply "$patch"` for each missing change.
   - Retire a patch only after verifying its removal conditions and running its checks without it. Keep unverified patches. Refresh diffs, README bases and tests, `modified`, `modification`, each `file` and `summary`.
   - For 0002 and 0004–0007 run the README's `just` recipes in herdr with the candidate library. In ned, `input_modes_follow_what_programs_set` checks 0002. For 0008 check that erased rows invalidate tracked cells even without scrollback.
   - For 0004 cross-build with `LIBGHOSTTY_VT_WINDOWS_LIBC` in herdr. Check Wuffs forwards `--libc` to translate-c. Run herdr's hosted Linux Rust test with `LIBGHOSTTY_VT_SIMD=false` and check allocations succeed. The ned build forces SIMD on.
6. In a fresh temporary copy of the patched library without `zig-pkgs/`, build online on x86_64 GNU/Linux. Export `ZIG_GLOBAL_CACHE_DIR` pointing to an empty absolute directory.
   ```sh
   zig build -Demit-lib-vt -Demit-xcframework=false -Demit-themes=false -Dsimd=true -Doptimize=ReleaseFast -Dversion-string="$(cat VERSION)"
   ```
7. For each resolved package take `url` and `hash` from the root or nested `build.zig.zon`. Require `zig fetch --global-cache-dir "$ZIG_GLOBAL_CACHE_DIR" "$url"` to print that hash. Confirm the cache layout in `build.zig.zon.nix` still applies before extracting.
   ```sh
   mkdir -p "zig-pkgs/$hash" && tar -xzf "$ZIG_GLOBAL_CACHE_DIR/p/$hash.tar.gz" -C "zig-pkgs/$hash" --strip-components=1
   ```
8. Apply the Highway, Wuffs and zlib cuts in `left_out`. Replace ned's `zig-pkgs/` with the fresh tree. Restore uucode's decoder and Unicode notices and the licences for `pkg/simdutf/vendor/` from matching revisions.
9. For every `[[package]]` record `name`, relative `dir`, exact archive `url`, `licence` and whether code is `linked`. Include build-only inputs and in-tree simdutf. Match the paths and notices in `docs/legal/THIRD_PARTY.d/terminal.md`.
10. If headers changed, use the herdr bindgen recipe named in `crates/ned-vt-sys/src/bindings.rs` on patched `include/ghostty/vt.h`. Preserve attribution and mapped resize declarations. Check layouts and symbols, then adapt `crates/ned-vt/`.
11. In step 6's temporary folder, use Python 3 with `jsonschema` to read `ghostty_type_json()` from the new
    shared library. Print just the fields used in `tests/data/vt/cell-layout.json`.
    ```sh
    python3 - <<'PY'
    import json, runpy
    from pathlib import Path
    load = runpy.run_path("src/terminal/c/types-schema-verify.py")["load_native_manifest"]
    manifest = json.loads(load(Path("zig-out/lib/libghostty-vt.so")))
    fixture = {k: manifest[k] for k in ("schema", "abi", "library_version", "commit")}
    fixture["types"] = {"GhosttyCell": manifest["types"]["GhosttyCell"]}
    print(json.dumps(fixture, indent=2))
    PY
    ```
12. Review the diff against the fixture. For intended changes replace it with that output. Back in ned, run the checks below. Confirm `the_checked_in_cell_layout_is_the_linked_builds` passes against the static library.

**Check** — `cargo test -p ned-vt-sys --test link` checks the key and OSC null arguments (0010). `cargo test -p ned-vt --features ghostty` covers layout, keys, OSC, extraction, input modes and reflow (0009, 0011, 0012). `cargo test -p ned-term --features ghostty --test copy_mode` checks selections across wraps (0009). Run `cargo xtask scenarios term terminal-copy` for editing and copying, then the [Zig cross-check](#zig).

**Watch out**
- `crates/ned-vt-sys/build.rs` uses `--system zig-pkgs`. Missing packages must be fixed in the tree.
- `NED_LIBGHOSTTY_CACHE` overrides `$XDG_CACHE_HOME/ned/libghostty` or `$HOME/.cache/ned/libghostty`. The prebuilt archive key covers `SOURCES`, provenance, target, optimisation, Zig digest and `RECIPE`. Bump `RECIPE` for invocation changes.
- For a cold build set both `CARGO_TARGET_DIR` and `NED_LIBGHOSTTY_CACHE` to fresh directories. Changing the cache path alone need not rerun the build script.

## Zig
**Where** — Ghostty's `build.zig` and `src/build/zig.zig` require the same major and minor and at least the patch in `build.zig.zon` (`minimum_zig_version`). ned pins the exact compiler in `vendor/libghostty-vt/PROVENANCE.toml`, `crates/ned-vt-sys/build.rs` and `xtask/src/doctor.rs`.

**Steps**
1. Choose a release that fits Ghostty. From the `[zig]` index in the provenance file, get the matching host archive. Set `archive` to its path and compare `sha256sum "$archive"` with the index before extraction.
2. Put that release first on `PATH`. Unset any stale `ZIG`. Use `zig version` and `zig env` to confirm the compiler and its library. Check `zig cc --version` for Clang.
3. Set `[zig]` fields `version` and `index`. Copy archive names and hashes into `[zig.tarball_sha256]` for x86_64 and aarch64 on Linux, macOS and Windows. Match `ZIG_VERSION` in both Rust files.
   - Update the host tests and Linux checksum in `crates/ned-vt-sys/build/toolchain.rs`. For each trusted build set `exe` to `zig_exe` from `zig env`. Match `sha256sum "$exe"` in `[zig.binary_sha256]` and `KNOWN_ZIG_SHA256`.
4. Update `README.md`, `crates/ned-vt-sys/Cargo.toml`, the build script header, `xtask/src/workspace.rs`, `xtask/src/check_targets/mod.rs` and the doctor fixtures. The cross workflow reads the version and archive checksum from `PROVENANCE.toml`. Update `docs/legal/THIRD_PARTY.d/terminal.md` when re-extracting packages.
   - Check Ghostty's `flake.nix`. Run `git grep -n -E 'zig_[0-9]+_[0-9]+' -- vendor/libghostty-vt` for the separate compiler choices in `nix/libghostty-vt.nix`, `nix/package.nix` and the generated `build.zig.zon.nix`. Take generated files from upstream.
5. With Clang 22 or newer, drop `0013-visual-studio-2026.patch` and its records. Remove `_ALLOW_COMPILER_AND_STL_VERSION_MISMATCH` from `pkg/{highway,simdutf}/build.zig` and `src/build/SharedDeps.zig`. Follow the [Windows runner change](#actions-and-runners).
6. Check the imported `zig-pkgs/*/build.zig.zon` requirements. Run `cargo xtask doctor` then `cargo xtask check-targets --vt` with `llvm-nm` and `llvm-objdump`. Allow target downloads. Check macOS and Windows GNU archive formats and exports, and the Windows GNU link.
7. In a separate Linux shell keep `curl`, `tar` and `xz` available, unset `ZIG` and exclude Zig from `PATH`. Give `NED_TOOLCHAIN_CACHE`, `NED_LIBGHOSTTY_CACHE` and `CARGO_TARGET_DIR` fresh directories. Run `cargo test -p ned-vt-sys --test link`. Expect `downloading Zig` and passing tests.

**Check** — `cargo test -p xtask --bin xtask doctor::` checks host pins, tool selection and cache invalidation. Repeat the Ghostty tests.

**Watch out**
- The [Windows ARM64 compiler crashes with Zig 0.16.0](https://ziglang.org/download/0.17.0/release-notes.html#Target-Support). On ARM64, `ned-vt-sys` downloads x64 Zig for Windows 11 to run under emulation. When upgrading Zig, test the native compiler before removing the workaround in `crates/ned-vt-sys/build/toolchain.rs` and its test in `build.rs`.
- Patch 0013 avoids STL1000 with Visual Studio 2026. Check Clang in Zig, even if the system compiler is newer.
- Keep `commit`, `index` and archive hashes on single lines with the existing quotes and spacing. The build reads them as text.
- An explicit `ZIG` must work. With `ZIG` unset, the build tries `PATH`, then a pinned download (`NED_TOOLCHAIN_CACHE`).
- Downloads use the archive hash. An unrecognised executable hash warns and gets a separate cache entry. Remove obsolete hashes.
- Leave compiler versions in `tests/data/oracles/{targets,locus}/PROVENANCE.toml` and
  `tests/data/oracles/targets/scripts/ghostty-x.sh` with their recordings.

## Grammars and queries
**Where** — `vendor/grammars/*/PROVENANCE.toml`, `runtime/languages/*.toml`,
`runtime/languages/*/language.toml`, `runtime/queries/{helix,nvim,ned}/` and
`docs/legal/THIRD_PARTY.d/grammars.md`. Query headers name their sources.

**Steps**
1. Follow `upstream` and `pinned_by`. Check Helix's `languages.toml`, nvim-treesitter's `parsers.lua` for HLSL and the Vostranox Slang fork. Check whether upstream now handles the fork's attributes, semicolons and function parsing.
2. Fetch the chosen full `rev` as in `fetched_with`. Copy the licence, generated `src/parser.c`, scanner, supporting files and that parser's headers. Take both Markdown parsers. Replay Markdown and Python scanner patches unless deep nesting works without them.
3. Record source, dates, licence, modifications and each `[[grammar]]` name, symbol, directory and ABI. Set `file` to each retained file except the record and use `sha256sum "$file"` to refresh `[sha256]`.
4. Check the parser ABI against the range in `crates/ned-lang/src/grammar/mod.rs`. Set `link = "static"` for bundled grammars and add them in sorted order to `STATIC_CORE` in `crates/ned-lang/build.rs` and `crates/ned-lang/src/grammar/builtin.rs`. This keeps releases usable without a C compiler.
5. Update queries with the grammar. Refresh source revisions in headers and notices. Preserve local adaptations, `inherits`, captures, injections and `runtime/indent/` rules. Each `skip` must still point to the first line of the intended pattern.
6. For `runtime/queries/helix/ecma/highlights.scm` update `skip` in `runtime/languages/{javascript,typescript,tsx}/language.toml` together. After any shared query or exclusion change run `cargo xtask packs --require-network`. Expect `ok` and highlight spans for every affected pack, including all three for ECMA.
7. Run the checks below. Compare failures with `tests/vectors/lang/golden/` and `tests/vectors/match/`. Fix the parser or query first. Explain intentional differences in `tests/vectors/{lang,match}/overrides.json` and remove obsolete overrides.

**Check** — `cargo test -p ned-lang` checks vendored grammars and skips the online pack test. `cargo xtask golden lang` compares motions and edits including CRLF. `cargo test -p ned-edit --test textobj` checks selections. `cargo xtask scenarios lang fontify` checks editing and highlights.

**Watch out** — Verify the digests in `[sha256]` against the vendored files. Run `cargo xtask dist --check` after changing the file list.

## Language packs
**Where** — `runtime/languages/*/language.toml`, adjacent `queries/` or `runtime/queries/` and `tests/data/languages/`. Check `docs/legal/THIRD_PARTY.d/` entries in `language-packs.md`, `pack-queries-grammars.md`, `batch-and-jpeg.md`, `jai.md`, `teal.md` and `ini-example.md`.

**Steps**
1. Update `[grammar]` fields `git`, `rev` and any `subpath`, `name` or `injects`. Check shared pins for TSX and TypeScript, env and Bash, Starlark and Python, and `examples/mode-lua/languages/ini/`.
2. Refresh matching offline sources and provenance under `tests/data/grammars/` and `tests/scenarios/language-pack/grammars/teal/`. Check each sample. Online, run `cargo xtask packs --require-network` to build, compile queries and highlight samples.
3. To test another revision, set `language.grammar_sources` by pack name to `git`, `rev` and optional `subpath`. With Git and a C compiler available, accept the first-use offer or run `\[language.install]`. Stop with `\[language.install_cancel]`.
4. Reopen offline and check `\[help.describe_syntax]`. Check where `language.grammar_dir` stores the build. To go back, remove the override, reinstall if the pack downloads its grammar and restart.

**Check** — `cargo xtask scenarios packs language-pack` exercises prompting, installation, failures and cancellation with local sources.

**Watch out** — A source override keeps the pack's queries. For renamed nodes supply matching queries in a user pack under `language.packs_dir`.

## Servers and tools
**Where** — `Registry::builtin` in `crates/ned-lsp/src/registry.rs`, `crates/ned-code/src/{attach,servers,format}.rs`, `crates/ned-compile/src/checkers.rs` and `formatter` in `runtime/languages/*.toml`. These name installed programs, without version pins.

**Steps**
1. Check upstream command lines, stdio flags, diagnostic exit codes and settings. Keep servers in order. The first installed one wins. Match `docs/guides/languages.md` to the defaults. Try the tool on the project host, including SSH.
2. Run `cargo xtask live lsp` with clangd, rust-analyzer or zls installed. Enable `lsp.enable`, open a matching file and check `\[lsp.list]`, `\[lsp.restart]`, `\[lsp.diagnostics_check]` and `\[format.buffer]` in ned.

**Check** — `cargo xtask scenarios lsp format` checks server and formatter behaviour with test programs.

**Watch out** — Live tests can skip missing tools. `lsp.server_programs` and trusted project settings can hide the built-in choice.

## Agents
**Where** — `runtime/agents/manifests/*.toml` and `runtime/agents/adapters/{claude,codex}/`. In `crates/ned-agents/` check `src/detect/`, `src/acp/launch.rs`, `src/acp/installer.rs` and `tests/acp_install.rs`.

**Steps**
1. For CLI changes check argument matching in `src/detect/identify.rs` and registration and `ENGINE` in `src/detect/manifest.rs`. Update dotted `version` and `updated_at`. Check `min_engine_version`, rule regions, priority and `[reply]` against idle, working, blocked and completed screens.
2. Compare `tests/data/oracles/agents/` and `docs/legal/THIRD_PARTY.d/agent-detection.md`. For protocol changes review `agent-client-protocol-schema`, `crates/ned-acp/tests/data/handshakes.json` and `codex.ndjson`. Recapture changed exchanges without personal data.
3. Before changing a pin, use a private Linux display with Node and npm. Run `profile=$(mktemp -d) && mkdir "$profile/config" "$profile/tmp"`. Check `profile` is absolute. For Claude put `ned.opt.append("agents.use_acp", "claude")` in `$profile/config/init.lua`.
4. Build and run the editor in that profile. Choose the adapter with `\[agents.install_adapter]`. Verify the current version and private destination, accept and quit after installation finishes.
   ```sh
   cargo build -p ned --bin ned-editor &&
   HOME="${profile:?}" NED_APPNAME="ned-acp-$$" TEMP="$profile/tmp" TMP="$profile/tmp" TMPDIR="$profile/tmp" \
   NED_CONFIG_DIR="$profile/config" NED_STATE_DIR="$profile/state" XDG_STATE_HOME="$profile/state" \
   NED_DATA_DIR="$profile/data" NED_CACHE_DIR="$profile/cache" "${CARGO_TARGET_DIR:-target}/debug/ned-editor"
   ```
5. Pin `@agentclientprotocol/codex-acp` or `@agentclientprotocol/claude-agent-acp` exactly in the adapter's `package.json`. Regenerate `package-lock.json` using npm's documented lockfile-only procedure with scripts disabled. Review integrity values, platform packages, Node requirements and licences.
6. In a clean temporary copy of that directory run `HOME="$profile" npm_config_engine_strict=true npm ci --ignore-scripts --no-audit --no-fund`. Verify the entry script. Update `PACKAGES` in `installer.rs`, launch arguments, install tests and `docs/guides/agents.md`. Check the download size.
7. Repeat step 4 from ned's root in the same shell. Expect an `Update` prompt. Under `$profile/data/agents/<kind>/` verify the new version's script and lockfile and that the old version is gone. Discard the profile after quitting.

**Check** — Run `cargo xtask scenarios agents agents-acp` first for conversations and to build `ned-test-acp`. Then `cargo test -p ned-agents --features ghostty --test detect_fixtures --test acp_install` checks detection, install, repair and cancellation.

**Watch out**
- The highest priority wins. Ties follow file order. Check narrow windows as well as a full terminal.
- The installer finds and removes older copies by entry script path. If it offers `Install` instead of `Update`, check that path. Configured commands and `PATH` take priority when starting a conversation.

## Fonts, icons and themes
**Where** — `crates/ned-render/fonts/` and `crates/ned-render/src/font/book.rs` hold the symbol fallback. `tests/fonts/README.md` lists test versions and digests. See `docs/legal/THIRD_PARTY.d/{fonts,noto-sans,themes,solarized-and-gruber,gruber-material-dark-intense}.md` and `runtime/themes/*.toml`.

**Steps**
1. Verify release hashes and icon set notices. Replace fonts and licences. Follow the README's CJK and emoji subset recipes. Refresh hashes and the version in `book.rs`. Check glyphs in `crates/ned-display/src/icon.rs`, cell dimensions, fallback and ligatures.
2. For the app icon or product name edit `crates/ned-platform/src/{icon,product}.rs`. Run `cargo xtask icons`
   to refresh `xtask/dist/linux/` icons, desktop entry and service. Windows and macOS generate theirs at build
   time.
3. Update palette sources and role mappings together. Check theme registration in `crates/ned-core/src/face/theme.rs`. Use `\[theme.check]` to find skipped entries. Compare the reference pictures below.

**Check** — `cargo xtask icons --check` compares pixels, SVG and names. `cargo xtask scenarios themes` tests theme loading and switching.

**Watch out** — Test fonts stay out of the binary. Keep the JetBrains Mono cell size specified in `tests/fonts/README.md`.

## Unicode
**Where** — `tests/vectors/lang/data/unicode-{syntax,script}.json` from Emacs and `tests/vectors/word-classes.lua` for Neovim.

**Steps**
1. For new Emacs data follow `tests/vectors/lang/PROVENANCE.toml`. Record the capture and run `cargo xtask unicode-tables --write`. Review `crates/ned-lang/src/syntax/unicode.rs`, `crates/ned-search/src/regex/standard.rs` and `crates/ned-match/src/matchers/nonword.rs`.
2. For Neovim word classes run `nvim --headless -u NONE -i NONE -n -l tests/vectors/word-classes.lua`. Review stdout before replacing `crates/ned-edit/src/word_classes.rs`.

**Check** — `cargo xtask unicode-tables` reports stale Emacs tables. Recheck `cargo xtask golden lang` and `cargo xtask golden regex` for word boundaries.

**Watch out** — Changing `unicode-width` or `unicode-segmentation` alone does not refresh either reference source.

## Actions and runners
**Where** — `.github/workflows/*.yml`, including `runs-on`, matrix `runner` values and the JSON in `release.yml`. `fast.yml` and `full.yml` pin eza. `xtask/tests/dist_workflows.rs` names its step.

**Steps**
1. Set `repo` to the action's repository URL and `tag` to its release tag. Run `git ls-remote "$repo" "refs/tags/$tag" "refs/tags/$tag^{}"`. Use the peeled commit for annotated tags.
2. Replace the full hash after `@` and the version comment together. Match `actions/cache` with its restore and save steps. Keep local workflow calls relative.
3. Check runner availability by architecture, installed tools, packages, SDKs and cache keys. Update eza's URL, step name, test and archive SHA-256 together. Compare `tests/data/dir/eza/PROVENANCE.toml` before refreshing recordings.
4. In `windows.yml` keep x86_64 on `windows-2022` (Visual Studio 2022) and ARM64 on `windows-11-arm` (Visual Studio 2026 with patch 0013). When [Zig](#zig) bundles Clang 22 or newer, remove 0013 and return x86_64 to a newer image.
5. Run `fast`, `full` without `bless-png`, `cross`, `windows` and `macos` by hand. Review downloads, cache reuse, compiler versions, target results and archive checks.

**Check** — `cargo test -p xtask --test dist_workflows` checks full commit IDs, eza and Zig checksum failures, tag handling and draft assets with stand-ins. `cargo xtask golden dir-eza` compares recorded listings.

**Watch out**
- Verify both native Windows packages after removing 0013. ARM failure can leave the workflow green and `check-targets --vt` skips MSVC.
- Recheck glibc and macOS minima in `release.yml`. Match `MACOSX_DEPLOYMENT_TARGET` to
  `xtask/src/dist/macos.rs`, `xtask/src/check_targets/{mod,tests}.rs`, `xtask/src/main.rs` and
  `xtask/dist/macos/README.md`.

## Licences
**Where** — `docs/legal/THIRD_PARTY.d/README.md`, `docs/legal/CREDITS.md`, `docs/legal/LICENSES/`,
`xtask/dist/licenses/supplied.toml`, `xtask/src/license.rs` and `xtask/src/dist/notices.rs`.

**Steps**
1. Compare upstream terms, notice files and bundled code. In `docs/legal/THIRD_PARTY.d/` give each source a heading ending in its parenthesised SPDX expression. Record the revision, modifications and matching file globs. Match source headers, credits and provenance.
2. Keep licence texts and `xtask/data/dist-files.txt` in sync. For crates with missing notices, update `supplied.toml` from the publishing commit, including versions, repository, bundled code, file sources and hashes. Recheck Lua, PCRE2 and Objective-C crates.
3. Make sure Git tracks the notices, licence files, provenance and patches. Run `cargo xtask dist --check` and inspect `THIRD_PARTY-LICENSES.md` in the archive for the target's actual dependencies.

**Check** — `cargo xtask tracked` checks the root and docs allowlist in a Git checkout. `cargo xtask license` checks headers, dependencies, texts and credits and assembles `target/THIRD_PARTY.md`. Expect no problems.

**Watch out** — `ci` only reports untracked licence files. The standalone check fails on them.

## Generated files
**Where** — `runtime/lua/meta/`, `xtask/data/modules.txt`, `tests/data/oracles/`, `tests/golden/{screen,png}/`
and `tests/scenes/`.

**Steps**
1. For Lua API, command, event, option or registry doc changes run `cargo xtask stubs`. Update `docs/plugins/changelog.md` for plugin API changes. Review `xtask/data/modules.txt` for new modules. Follow the icon and Unicode steps above for those inputs.
2. Pick a test target from `cargo xtask golden --list`. Run `cargo xtask golden term-keys` after key encoding changes. For intended differences only, run `cargo xtask bless term-keys` then repeat the comparison.
3. Check `crates/ned-api-proto/tests/golden/ned-api.schema.json` with `cargo xtask golden api-schema`. Accept reviewed additions with `cargo xtask bless api-schema`. For screen text compare the affected area, for example `cargo xtask scenarios help`. After review use `NED_BLESS=1 cargo xtask scenarios help`.
4. After recapturing language or match vectors, follow the generators in `tests/data/oracles/match/scripts/`
   named by `tests/scenarios/lang/{glang,surround}_vectors.lua`. Recheck the affected scenarios.
5. For fonts, themes, shaders, layout or window changes export `NED_LAVAPIPE_ICD` pointing to the lavapipe ICD manifest. Run `cargo build -p ned --bin ned-editor` then `cargo xtask png --all`.
6. Inspect the originals, `*.actual.png` and `*.diff.png`. Bless only reviewed areas, for example `cargo xtask png --bless render`, then run `cargo xtask png render` again and review the diff.

**Check** — `cargo xtask stubs --check` and `cargo xtask skeleton --check` should find nothing stale or missing. `cargo xtask golden --list` checks provenance without running suites.

**Watch out**
- Even `NED_BLESS=0` can overwrite results. Only tests with explicit support can bless. Recapture independent references from the sources in each `PROVENANCE.toml`.
- In `full.yml`, `bless-png` skips the normal checks and uploads `png-goldens-lavapipe`. Review the pictures before accepting them.
