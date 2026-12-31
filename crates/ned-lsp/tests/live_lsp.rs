// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! `cargo xtask live lsp` runs installed language servers in a sandboxed `HOME`.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{CancelToken, CpuPool, PoolConfig};
use ned_lsp::lsp_types::request::{Completion, DocumentSymbolRequest};
use ned_lsp::lsp_types::{
    CompletionParams, DocumentSymbolParams, DocumentSymbolResponse, TextDocumentIdentifier,
    TextDocumentPositionParams,
};
use ned_lsp::registry::find_executable;
use ned_lsp::{
    LspConfig, LspService, PositionEncoding, ServerHandle, ServerPhase, ServerSpec, Timeouts, Uri,
};
use ned_proc::{EnvPolicy, Jobs};
use ned_text::{ChangeSet, Text};

const PATIENCE: Duration = Duration::from_secs(90);

struct Live {
    program: &'static str,
    args: &'static [&'static str],
    language: &'static str,
    project: &'static [(&'static str, &'static str)],
    file: &'static str,
    source: &'static str,
    added: &'static str,
    added_symbol: &'static str,
    symbol: &'static str,
}

#[test]
#[ignore = "live: cargo xtask live lsp"]
fn clangd() {
    live(&Live {
        program: "clangd",
        args: &["--header-insertion=never", "--log=error"],
        language: "cpp",
        project: &[("compile_flags.txt", "-std=c++17\n")],
        file: "main.cpp",
        source: "int first() { return 1; }\nint main() { return first(); }\n",
        added: "int second_function() { return 2; }\n",
        added_symbol: "second_function",
        symbol: "first",
    });
}

#[test]
#[ignore = "live: cargo xtask live lsp"]
fn rust_analyzer() {
    live(&Live {
        program: "rust-analyzer",
        args: &[],
        language: "rust",
        project: &[(
            "Cargo.toml",
            "[package]\nname = \"live\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
        )],
        file: "src/main.rs",
        source: "fn first() -> u32 {\n    1\n}\n\nfn main() {\n    first();\n}\n",
        added: "\nfn second_function() -> u32 {\n    2\n}\n",
        added_symbol: "second_function",
        symbol: "first",
    });
}

#[test]
#[ignore = "live: cargo xtask live lsp"]
fn zls() {
    live(&Live {
        program: "zls",
        args: &[],
        language: "zig",
        project: &[],
        file: "main.zig",
        source: "fn first() u32 {\n    return 1;\n}\n\npub fn main() void {\n    _ = first();\n}\n",
        added: "\nfn second_function() u32 {\n    return 2;\n}\n",
        added_symbol: "second_function",
        symbol: "first",
    });
}

fn live(server: &Live) {
    let path = std::env::var_os("PATH");
    let cwd = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let Some(program) = find_executable(server.program.as_ref(), path.as_deref(), cwd) else {
        println!("live lsp: {} is not installed; skipped", server.program);
        return;
    };
    let root = project(server);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime");
    let jobs = Jobs::start(rt.handle().clone(), Arc::new(EnvPolicy::from_process())).expect("jobs");
    let timeouts = Timeouts {
        connect: PATIENCE,
        ..Timeouts::default()
    };
    let config =
        LspConfig::new(rt.handle().clone(), jobs, CpuPool::new(PoolConfig::small())).with_timeouts(timeouts);
    let lsp = LspService::new(config);
    lsp.set_request_timeout_ms(u64::try_from(PATIENCE.as_millis()).expect("timeout fits in u64 ms"));
    let spec = Arc::new(ServerSpec::new(program.into_os_string()).with_args(server.args.iter().copied()));
    let started = Instant::now();
    let handle = lsp.ensure(spec, root.clone());
    let status = within(&rt, handle.ready(&CancelToken::never())).expect("the server runs");
    let ready = started.elapsed();
    let info = handle
        .server_info()
        .map(|info| format!("{} {}", info.name, info.version.unwrap_or_default()));
    assert_eq!(
        status.encoding,
        Some(PositionEncoding::Utf8),
        "{} negotiates UTF-8",
        server.program
    );

    let uri = Uri::from_file_path(&root.join(server.file)).expect("an absolute path");
    let mut text = Text::from(server.source);
    handle.did_open(uri.clone(), server.language, 1, text.clone());
    let before = Instant::now();
    let names = symbols_until(&rt, &handle, &uri, server.symbol);
    let first_symbols = before.elapsed();
    assert!(
        names.iter().any(|name| name == server.symbol),
        "{}: {names:?}",
        server.program
    );

    let mut sync = handle.doc_sync();
    let mut builder = ChangeSet::builder(text.len());
    builder.insert(text.len(), server.added);
    let changes = builder.build();
    let previous = text.clone();
    changes.apply(&mut text);
    sync.record(&previous, &changes, PositionEncoding::Utf8);
    handle.did_change(&uri, 2, sync.take(&text).expect("a batch"));
    let names = symbols_until(&rt, &handle, &uri, server.added_symbol);
    assert!(
        names.iter().any(|name| name == server.added_symbol),
        "{}: {names:?}",
        server.program
    );

    let completion = CompletionParams {
        text_document_position: TextDocumentPositionParams::new(
            TextDocumentIdentifier::new(uri.to_lsp()),
            PositionEncoding::Utf8.position(&text, server.source.len() - 1),
        ),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: None,
    };
    within(
        &rt,
        handle.request::<Completion>(completion, &CancelToken::never()),
    )
    .expect("a completion answer");

    handle.shutdown();
    let stopped = within(&rt, handle.stopped());
    assert_eq!(
        stopped.phase,
        ServerPhase::Stopped,
        "{}: {:?}",
        server.program,
        stopped.error
    );
    println!(
        "live lsp: {}: running after {:.0} ms, symbols after {:.0} ms, {}",
        server.program,
        ready.as_secs_f64() * 1e3,
        first_symbols.as_secs_f64() * 1e3,
        info.unwrap_or_default().trim_end()
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn within<F: Future>(rt: &tokio::runtime::Runtime, f: F) -> F::Output {
    rt.block_on(async { tokio::time::timeout(PATIENCE, f).await.expect("in time") })
}

/// A server can answer before the new symbol appears. All polls share one deadline.
fn symbols_until(
    rt: &tokio::runtime::Runtime,
    handle: &ServerHandle,
    uri: &Uri,
    wanted: &str,
) -> Vec<String> {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let params = DocumentSymbolParams {
            text_document: TextDocumentIdentifier::new(uri.to_lsp()),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        let answer = rt
            .block_on(handle.request_until::<DocumentSymbolRequest>(
                params,
                &CancelToken::never(),
                deadline.into(),
            ))
            .expect("a symbols answer");
        let names: Vec<String> = match answer {
            Some(DocumentSymbolResponse::Flat(symbols)) => symbols.into_iter().map(|s| s.name).collect(),
            Some(DocumentSymbolResponse::Nested(symbols)) => symbols.into_iter().map(|s| s.name).collect(),
            None => Vec::new(),
        };
        if names.iter().any(|name| name == wanted) || Instant::now() > deadline {
            return names;
        }
        std::thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
        if Instant::now() >= deadline {
            return names;
        }
    }
}

fn project(server: &Live) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "live-{}-{}",
        server.program,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    for (name, content) in server.project.iter().chain([&(server.file, server.source)]) {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        std::fs::write(&path, content).expect("a file");
    }
    root
}
