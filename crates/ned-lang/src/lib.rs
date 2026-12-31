// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Language detection and syntax analysis for the editor.
//! Parsing and query compilation run on the CPU pool. Grammar libraries stay loaded for life.

pub mod def;
pub mod detect;
pub mod electric;
pub mod grammar;
pub mod highlight;
pub mod indent;
pub mod inject;
pub mod pack;
pub mod parse;
pub mod preproc;
pub mod query;
pub mod registry;
pub mod syntax;
pub mod thing;

pub use def::{DefineError, ErrorFaces, GrammarSource, GrammarSpec, LanguageDef, Link, PatternRef};
pub use grammar::{Grammar, GrammarConfig, GrammarError, Grammars};
pub use highlight::{HighlightSpan, Highlighter};
pub use inject::{InjectionLayer, InjectionResolver, Injections, LoadedLanguages};
pub use pack::{Pack, PackError, PackFiles, PackGrammar};
pub use parse::{ParseError, ParseJob, ParseMode, ParseOutput, Parsed, SyntaxTree, run_parse};
pub use query::{Face, Queries, QueryError, QueryKind, QuerySet};
pub use registry::Languages;
