// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `deps` enforces the layering in this table and `skeleton` writes the crate roots from it.

#[derive(Debug)]
pub struct CrateInfo {
    pub name: &'static str,
    pub layer: u8,
    pub purpose: &'static str,
    pub threads: &'static str,
    /// `skeleton` takes the feature type name from the backticked names here.
    pub types: &'static str,
    /// The crate root calls each module's `install` hook.
    pub registers: bool,
    /// Implements `Feature` in `feature.rs` and is listed in `ned-app`'s `features.rs`.
    pub feature: bool,
    /// Its code runs on the core or UI thread, so its `clippy.toml` bans blocking calls.
    pub core_thread: bool,
}

pub const LAYER_NAMES: [&str; 7] = [
    "vocabulary",
    "foundation",
    "engines",
    "editor",
    "editor+",
    "features",
    "assembly",
];

/// Allowed same-layer edges, as (dependent, dependency).
pub const SAME_LAYER_EDGES: &[(&str, &str)] = &[
    ("ned-display", "ned-text"),
    ("ned-platform", "ned-display"),
    ("ned-store", "ned-platform"),
    ("ned-store", "ned-display"),
    ("ned-git", "ned-proc"),
    ("ned-lsp", "ned-proc"),
    ("ned-acp", "ned-proc"),
    ("ned-ext", "ned-api-proto"),
    ("ned-complete", "ned-lua"),
    ("ned-api", "ned-lua"),
    ("ned-agents", "ned-term"),
    ("ned-agents", "ned-git-ui"),
    ("ned", "ned-app"),
    ("ned", "ned-cli"),
    ("ned", "ned-ui"),
];

pub fn find(name: &str) -> Option<&'static CrateInfo> {
    CRATES.iter().find(|c| c.name == name)
}

const fn plain(
    name: &'static str,
    layer: u8,
    purpose: &'static str,
    threads: &'static str,
    types: &'static str,
) -> CrateInfo {
    CrateInfo {
        name,
        layer,
        purpose,
        threads,
        types,
        registers: false,
        feature: false,
        core_thread: false,
    }
}

const fn editor(
    name: &'static str,
    layer: u8,
    purpose: &'static str,
    threads: &'static str,
    types: &'static str,
) -> CrateInfo {
    CrateInfo {
        name,
        layer,
        purpose,
        threads,
        types,
        registers: true,
        feature: false,
        core_thread: true,
    }
}

const fn feature(name: &'static str, purpose: &'static str, types: &'static str) -> CrateInfo {
    CrateInfo {
        name,
        layer: 5,
        purpose,
        threads: "the core thread; workers on the CPU pool and service tasks where a module says so",
        types,
        registers: true,
        feature: true,
        core_thread: true,
    }
}

pub const CRATES: &[CrateInfo] = &[
    plain(
        "ned-base",
        0,
        "Vocabulary shared by every ned crate: ids, positions, versions, cancellation, interrupts, \
         clocks, deferred drops, budget spans, errors, script references, the CPU pool and the producer \
         half of streams.",
        "any thread; every type is `Send + Sync`",
        "`CancelToken`, `InterruptState`, `Clock`, `ScriptRef`, `CpuPool`, `BatchSink`, `ErrorKind`",
    ),
    plain(
        "ned-vt-sys",
        0,
        "Raw FFI to libghostty-vt, which the build script builds from the vendored sources with Zig 0.16.0. \
         Only `ned-vt` uses it, behind its `ghostty` feature.",
        "the PTY threads and the UI thread, through `ned-vt`",
        "the libghostty-vt C API",
    ),
    plain(
        "ned-text",
        1,
        "The text data model: the rope facade, change sets, transaction maps, the change log, anchors, \
         interval and span trees, decorations, the undo tree and selections, with naive reference models.",
        "any thread; every type is `Send + Sync`",
        "`Text`, `ChangeSet`, `AnchorTree`, `IntervalTree`, `UndoTree`, `SelectionSet`",
    ),
    plain(
        "ned-display",
        1,
        "The UI-core contract: snapshots, rows and runs, styles, floats, the buffer index, the publisher, \
         input types with the key parser, hit testing, metrics, terminal routing and the clipboard client.",
        "published by the core thread, read by the UI thread",
        "`Snapshot`, `Publisher`, `InputSender`, `KeyInput`, `MetricsTable`, `TermRoute`",
    ),
    plain(
        "ned-platform",
        1,
        "The only crate with `cfg(target_os)`. `sys`: directories, the `Vfs` with atomic saves and file \
         operations, `WatchHub`, the spawner, PTYs, environment import, IPC, trash, notifications, thread \
         signals, instruction counters and the test-only syscall audit. `gui`: windows, surfaces, key \
         normalization, font sources, the clipboard and lifecycle.",
        "service tasks, `ned-spawn`, the PTY threads and `ned-watch`; `gui` on the UI thread",
        "`Vfs`, `WatchHub`, `FontSource`, `Clipboard`, `ChildInstructions`",
    ),
    plain(
        "ned-rpc",
        1,
        "One JSON-RPC 2.0 peer with Content-Length, NDJSON and WebSocket-text framings, cancellation and \
         limits.",
        "service tasks on the tokio runtime",
        "`Peer`, `Message`",
    ),
    plain(
        "ned-store",
        1,
        "Persistence: journals, documents, locks, atomic writes, migrations, the `StoreService` and the \
         `settings.toml` writer.",
        "service tasks; blocking I/O on the CPU pool's I/O class",
        "`Journal`, `Document`, `StoreService`",
    ),
    plain(
        "ned-layout",
        2,
        "The pure layout engine: wrapping, folds, virtual text, gutters, scrolling, motion and hit testing.",
        "the core thread during redisplay, and the CPU pool",
        "`ViewLayout`, `DisplayRow`",
    ),
    plain(
        "ned-render",
        2,
        "The quad renderer: fonts, the glyph atlas, sprites, the terminal painter and offscreen PNG \
         rendering.",
        "the UI thread; offscreen rendering on any thread",
        "`Gpu`, `Renderer`, `FontBook`",
    ),
    plain(
        "ned-lang",
        2,
        "The language engine: language definitions, grammars, queries, parsing, highlighting, injections, \
         syntax tables, things and indentation.",
        "the CPU pool; pure functions callable anywhere",
        "`LanguageDef`, `Grammar`, `Highlighter`",
    ),
    plain(
        "ned-search",
        2,
        "Search engines: regex flavours, rope search, fancy lines, grep, walking with a listing \
         cache and the locus error rules.",
        "the CPU pool and rayon",
        "`Regex`, `Searcher`, `LocusEngine`",
    ),
    plain(
        "ned-match",
        2,
        "Candidate matching with its streaming coordinator and history-based ranking.",
        "rayon and the `ned-match-<id>` coordinator threads",
        "`Pattern`, `Coordinator`, `MatchSnapshot`",
    ),
    plain(
        "ned-proc",
        2,
        "Jobs: specs, the registry, pipes, PTY sessions, output decoding and batching, kill escalation and \
         the environment policy.",
        "service tasks; every fork and exec on `ned-spawn`",
        "`Jobs`, `JobSpec`, `EnvPolicy`",
    ),
    plain(
        "ned-vt",
        2,
        "The safe libghostty binding: terminals, render states, cell extraction, input encoders and modes, \
         effects, scrollback pages and grid references; a `NullBackend` without the `ghostty` feature.",
        "the PTY threads, the UI thread (extraction) and materializers on any thread",
        "`VtTerminal`, `VtRenderState`, `VtInputModes`",
    ),
    plain(
        "ned-git",
        2,
        "The git engine: `GitService`, repository actors with lanes, the CLI runner, gix reads, parsers, \
         `RepoSnapshot`, `PatchBuilder`, gutter diffs and checkpoints.",
        "service tasks and the CPU pool",
        "`GitService`, `RepoSnapshot`, `PatchBuilder`",
    ),
    plain(
        "ned-lsp",
        2,
        "The LSP engine: `LspService`, server handles, document sync, position encodings and URIs; the \
         `ned-test-lsp` fake server.",
        "service tasks",
        "`LspService`, `ServerHandle`, `DocSync`",
    ),
    plain(
        "ned-acp",
        2,
        "The ACP engine: the adapter process, the ACP v1 connection, lenient decoding, the thread reducer \
         and the `ned-test-acp` fake agent; no editor types.",
        "service tasks",
        "`AcpClient`, `ClientCaps`, the thread reducer",
    ),
    plain(
        "ned-api-proto",
        2,
        "The ned-api v1 wire types (methods, events, errors), their schema types and the socket client; no \
         editor types.",
        "any thread",
        "the method and event types, `Client`",
    ),
    plain(
        "ned-ext",
        2,
        "The SDK of out-of-process Rust extensions: a typed client of ned-api's \
         `command.register`, `keymap.bind`, `option.define` and the extension lifecycle.",
        "the extension's own process, on its tokio runtime",
        "the extension client and its registrations",
    ),
    editor(
        "ned-core",
        3,
        "The editor: `Editor`, the `AsyncCx` door, the core runtime, buffers, views, transactions and \
         prepared changes, selections, the kill ring, commands, keymaps, modal states, modes, events, \
         options, faces, prompts, lists, sections, menus, display rules, syntax state, files, diagnostics, \
         projects, sessions, edit sessions, the API registry and redisplay.",
        "the core thread only (`Editor: !Send`)",
        "`Editor`, `AsyncCx`, `Cx`, `Registrar`, `Feature`",
    ),
    editor(
        "ned-lua",
        4,
        "The Lua 5.4 VM: the prelude, interrupt arming, tasks, load units, `require` with its cache, the \
         sandbox, `LuaModule`, the core `ned.*` namespaces, stubs and `ned.pkg`.",
        "the core thread",
        "the VM, `LuaFn`, `ScriptTask`",
    ),
    editor(
        "ned-complete",
        4,
        "Completion: sessions, sources, presenters, previews, pivots, actions, export, the pickers and \
         in-buffer completion.",
        "the core thread; matching through `ned-match`",
        "`Session`, `Source`, `Presenter`",
    ),
    editor(
        "ned-edit",
        4,
        "The command library, the help pages and the settings menu.",
        "the core thread",
        "the editing commands",
    ),
    CrateInfo {
        name: "ned-api",
        layer: 4,
        purpose: "The ned-api v1 server: identity, policy, per-caller FIFOs, events and the core methods.",
        threads: "service tasks; core methods on the core thread",
        types: "the server, the method registry",
        registers: true,
        feature: false,
        core_thread: true,
    },
    feature(
        "ned-term",
        "Terminal buffers: states, routing, the typing-bypass wiring, copy mode and text, links, lifecycle, \
         `ned.terminal` and the async shell.",
        "`TermFeature`",
    ),
    feature(
        "ned-compile",
        "Compilation: runs, the parsing worker, buffers, navigation, the rich profile, checkers, grep \
         exports and wgrep.",
        "`CompileFeature`",
    ),
    feature(
        "ned-dir",
        "Dir buffers: listings, marks, the operation queue, the name edit, subtrees, previews and Dirvish.",
        "`DirFeature`",
    ),
    feature(
        "ned-git-ui",
        "The git UI: status, staging, commits, diffs, revisions, logs, blame, menus, branches, remotes, \
         stash, rebase, merge, refs, worktrees, submodules and the gutter UI.",
        "`GitFeature`",
    ),
    feature(
        "ned-code",
        "LSP integration (completion, xref, symbols, rename, actions, format, hover) and the diagnostics UI.",
        "`CodeFeature`",
    ),
    feature(
        "ned-agents",
        "Agents: sessions, detection, `agents`, the Claude IDE server and plugin bundle, hooks, review and ACP.",
        "`AgentsFeature`",
    ),
    CrateInfo {
        name: "ned-ui",
        layer: 6,
        purpose: "The UI thread: the winit application, startup, input and C-g, the typing bypass, snapshot \
                  application, terminal extraction, IME, the clipboard and rescue.",
        threads: "the UI (main) thread, plus `ned-gpu-init`, `ned-font-init` and `ned-clip`",
        types: "the application handler",
        registers: false,
        feature: false,
        core_thread: true,
    },
    CrateInfo {
        name: "ned-app",
        layer: 6,
        purpose: "Assembly: the feature list, the threads, `--render`, `--check-config` and the headless harness.",
        threads: "starts every thread; the harness runs the core on the test thread",
        types: "`FEATURES`, the headless `Harness`",
        registers: false,
        feature: false,
        core_thread: true,
    },
    plain(
        "ned",
        6,
        "The editor process `ned-editor` and the entry point for the `ned` client.",
        "the editor's main thread becomes the UI thread",
        "`main`",
    ),
    plain(
        "ned-cli",
        6,
        "The thin client library: socket probe and hand-off (`ned FILE`), client subcommands, \
         `hook`, `mcp`, and the `ned-edit`/`ned-askpass` personalities; anything else execs `ned-editor`.",
        "the main thread",
        "`main`",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_complete_and_consistent() {
        assert_eq!(CRATES.len(), 34);
        for (a, b) in SAME_LAYER_EDGES {
            let (a, b) = (find(a).unwrap(), find(b).unwrap());
            assert_eq!(a.layer, b.layer, "{} -> {}", a.name, b.name);
        }
        assert_eq!(CRATES.iter().filter(|c| c.feature).count(), 6);
        assert!(CRATES.windows(2).all(|w| w[0].layer <= w[1].layer));
    }
}
