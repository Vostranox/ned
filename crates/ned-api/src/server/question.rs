// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Render permission questions from decoded parameters. Caller-supplied whitespace,
//! invisible characters and direction changes could otherwise hide part of a call.

use std::fmt::Write as _;

use ned_core::registry::{RegisterError, Registrar};
use ned_rpc::RawJson;
use ned_text::Text;
use serde_json::{Map, Value as Json};

/// Above this character count, show the call in a buffer before offering approval.
const SHOWN: usize = 320;

const TITLE: usize = 80;

/// What an agent's call asks the user about, and what an `always` answer covers.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Subject {
    pub name: String,
    /// Part of the `always` decision but omitted from the audit log because it may contain secrets.
    pub detail: Option<String>,
}

impl Subject {
    pub fn new(name: &str) -> Subject {
        Subject {
            name: visible(name),
            detail: None,
        }
    }

    #[must_use]
    pub fn with_detail(self, detail: &str) -> Subject {
        Subject {
            detail: Some(visible(detail)),
            ..self
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Question {
    /// What `Messages` keeps. The subject and parameters may hold a secret.
    pub(crate) logged: String,
    pub(crate) title: String,
    pub(crate) brief: Option<String>,
    pub(crate) whole: Text,
}

impl Question {
    pub(crate) fn of(who: &str, method: &str, subject: &Subject, params: Option<&RawJson>) -> Question {
        let params = params.filter(|p| !p.is_null()).map(|raw| {
            // What does not decode shows as it came: the call will fail.
            raw.decode::<Json>()
                .map_err(|_| String::from_utf8_lossy(raw.as_bytes()).into_owned())
        });
        let mut call = subject.name.clone();
        if subject.name == method
            && let Some(Ok(json)) = &params
            && let Some(named) = named(json)
        {
            call.push(' ');
            call.push_str(&visible(&named));
        }
        let mut title: String = call.chars().take(TITLE).collect();
        if call.chars().nth(TITLE).is_some() {
            title.push('…');
        }
        let mut head = format!("{who} wants {call}");
        if let Some(detail) = &subject.detail {
            head.push('\n');
            head.push_str(detail);
        }
        let one_line = params.as_ref().map(|params| match params {
            Ok(json) => visible(&json.to_string()),
            Err(text) => visible(text),
        });
        let brief = match &one_line {
            Some(line) => format!("{head}\n{line}"),
            None => head.clone(),
        };
        // Its size tells the user whether the window shows the end of it.
        let size = one_line.as_ref().map_or(0, |line| line.chars().count());
        let whole = match (&params, &one_line) {
            (Some(Ok(Json::Object(fields))), _) => {
                format!("{head}\nThe call has {size} characters:\n{}", paragraphs(fields))
            }
            (_, Some(line)) => format!("{head}\nThe call has {size} characters:\n\n{line}\n"),
            (_, None) => format!("{head}\n"),
        };
        Question {
            logged: format!("{who} wants {method}"),
            title: format!("{who} wants {title}"),
            brief: brief.chars().nth(SHOWN).is_none().then_some(brief),
            whole: Text::from(whole.as_str()),
        }
    }
}

/// Indent multiline values so no line can pass for a separate parameter.
fn paragraphs(fields: &Map<String, Json>) -> String {
    let mut out = String::new();
    for (name, value) in fields {
        let _ = write!(out, "\n{}:", visible(name));
        match value {
            Json::String(text) if text.contains('\n') => {
                out.push('\n');
                for line in text.split('\n') {
                    let _ = writeln!(out, "    {}", visible(line));
                }
            }
            value => {
                let _ = writeln!(out, " {}", visible(&value.to_string()));
            }
        }
    }
    out
}

fn named(params: &Json) -> Option<String> {
    if let Some(path) = params.get("path").and_then(Json::as_str) {
        let name = std::path::Path::new(path).file_name()?;
        return Some(name.to_string_lossy().into_owned());
    }
    params.get("name").and_then(Json::as_str).map(str::to_owned)
}

pub(crate) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c != '\t' && unseen(c) {
            let _ = write!(out, "{}", c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Escape controls and invisible formatting characters, preserving emoji presentation selectors.
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}'
            | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}'
            | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(params: &Json) -> RawJson {
        RawJson::encode(params).unwrap()
    }

    fn question(method: &str, params: &Json) -> Question {
        Question::of("agent", method, &Subject::new(method), Some(&raw(params)))
    }

    fn whole(question: &Question) -> String {
        question.whole.slice(0..question.whole.len()).to_string()
    }

    #[test]
    fn the_callers_blanks_and_hidden_characters_are_not_the_questions() {
        let spaced = format!("{{\"argv\":{}[\"ls\"]}}", " ".repeat(1000));
        let spaced = RawJson::parse(spaced.into_bytes().into()).unwrap();
        let asked = Question::of("agent", "x.y", &Subject::new("x.y"), Some(&spaced));
        assert_eq!(
            asked.brief.as_deref(),
            Some("agent wants x.y\n{\"argv\":[\"ls\"]}")
        );
        let turned = question("x.y", &json!({ "name": "a\u{202e}b\u{200b}c" }));
        assert_eq!(
            turned.brief.as_deref(),
            Some("agent wants x.y a\\u{202e}b\\u{200b}c\n{\"name\":\"a\\u{202e}b\\u{200b}c\"}")
        );
        assert_eq!(visible("é✔\u{fe0f}\tz\n"), "é✔\u{fe0f}\tz\\u{a}");
    }

    #[test]
    fn a_text_of_several_lines_cannot_pass_for_a_parameter() {
        let prompt = question("x.y", &json!({ "session": 3, "text": "first\nwait: true\n" }));
        assert_eq!(
            whole(&prompt),
            "agent wants x.y\nThe call has 42 characters:\n\nsession: 3\n\ntext:\n    first\n    wait: true\n    \n"
        );
    }
}
