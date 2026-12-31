// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Extract the last reply using the manifest's `[reply]` patterns.
//! A reply needs a visible end. An indented `over` marker ends the reply. Later blocks
//! before the next prompt are notices.

use ned_core::registry::{RegisterError, Registrar};
use regex::Regex;
use serde::Deserialize;
use unicode_width::UnicodeWidthStr;

use super::gates::{Budget, GateSpec, count_matchers, patterns};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReplySpec {
    start: String,
    /// Some agents draw text below a reply at the same indentation.
    #[serde(default)]
    end: Vec<String>,
    /// Tool calls can share the reply marker.
    #[serde(default)]
    skip: Vec<String>,
    /// First lines of notices in turns with no visible `over` line.
    #[serde(default)]
    notices: Vec<String>,
    prompt: Option<String>,
    /// An unindented `over` can precede the reply when tool calls are folded away.
    #[serde(default)]
    over: Vec<String>,
    #[serde(default)]
    working: Vec<String>,
    #[serde(default)]
    covered: Vec<String>,
    /// Whether the agent's full-screen view shows one of the `covered` signs whenever it is scrolled back.
    #[serde(default)]
    full_screen: bool,
}

#[derive(Clone, Debug)]
pub struct ReplyCut {
    start: Regex,
    end: Vec<Regex>,
    skip: Vec<Regex>,
    notices: Vec<Regex>,
    prompt: Option<Regex>,
    over: Vec<Regex>,
    working: Vec<Regex>,
    covered: Vec<Regex>,
    full_screen: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LastReply {
    Whole {
        reply: String,
        /// Text below the reply and the headings of possible replies. A heading can be a status
        /// line, so check it without its marker unless the turn has ended.
        rest: String,
    },
    /// The start is visible but the end is missing. Reading older rows won't help.
    Partial,
    /// No reply starts in the text: it may start above.
    Missing,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// The turn's tool calls are folded away above the block: it is the turn's reply.
    Folded,
    /// The turn ended below this block.
    Ended,
    /// The turn was already over when this block appeared.
    Over,
    Unknown,
}

impl ReplyCut {
    pub(super) fn compile(spec: ReplySpec, budget: &mut Budget) -> Result<ReplyCut, String> {
        let ReplySpec {
            start,
            end,
            skip,
            notices,
            prompt,
            over,
            working,
            covered,
            full_screen,
        } = spec;
        for sources in [
            std::slice::from_ref(&start),
            &end,
            &skip,
            &notices,
            prompt.as_slice(),
            &over,
            &working,
            &covered,
        ] {
            let counted = GateSpec {
                regex: sources.to_vec(),
                ..GateSpec::default()
            };
            count_matchers(&counted, budget)?;
        }
        let start = Regex::new(&start).map_err(|err| format!("pattern {start:?}: {err}"))?;
        if start.is_match("") {
            return Err("start matches an empty line".to_owned());
        }
        Ok(ReplyCut {
            start,
            end: patterns(&end)?,
            skip: patterns(&skip)?,
            notices: patterns(&notices)?,
            prompt: patterns(prompt.as_slice())?.pop(),
            over: patterns(&over)?,
            working: patterns(&working)?,
            covered: patterns(&covered)?,
            full_screen,
        })
    }

    /// Full-screen agents track their own scroll position. Only some show it in the text.
    pub fn shows_all(&self, screen: &str, full_screen: bool) -> bool {
        (self.full_screen || !full_screen) && !screen.lines().any(|line| matches(&self.covered, line))
    }

    pub fn is_working(&self, screen: &str) -> bool {
        screen.lines().any(|line| matches(&self.working, line.trim_end()))
    }

    pub fn last(&self, text: &str) -> LastReply {
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        let mut rest = String::new();
        for (at, first) in lines.iter().enumerate().rev() {
            let Some(marker) = self.start.find(first) else {
                continue;
            };
            let indent = first[..marker.end()].width();
            let ends = |line: &&str| {
                blanks(line) < indent && !line.is_empty()
                    || matches(&self.end, line)
                    || matches(&self.over, line)
            };
            let Some(len) = lines[at + 1..].iter().position(ends) else {
                return LastReply::Partial;
            };
            let (block, below) = lines[at..].split_at(len + 1);
            let turn = self.turn(&lines[..at], below, indent);
            let shown = match turn {
                Turn::Folded | Turn::Ended => 0,
                Turn::Over | Turn::Unknown => marker.end(),
            };
            rest.push_str(&first[shown..]);
            rest.push('\n');
            if turn == Turn::Over || (turn == Turn::Unknown && matches(&self.notices, first)) {
                continue;
            }
            if turn != Turn::Folded && !self.skip.is_empty() && matches(&self.skip, &block.join("\n")) {
                continue;
            }
            let mut reply = first[marker.end()..].to_owned();
            for line in &block[1..] {
                reply.push('\n');
                reply.push_str(line.get(indent..).unwrap_or_default());
            }
            let reply = reply.trim_end().trim_start_matches('\n');
            if !reply.trim().is_empty() {
                rest.extend(text.split_inclusive('\n').skip(at + block.len()));
                return LastReply::Whole {
                    reply: reply.to_owned(),
                    rest,
                };
            }
        }
        LastReply::Missing
    }

    fn turn(&self, above: &[&str], below: &[&str], indent: usize) -> Turn {
        let indented = |line: &&&str| line.is_empty() || blanks(line) >= indent;
        if below
            .iter()
            .take_while(indented)
            .any(|line| matches(&self.over, line))
        {
            return Turn::Ended;
        }
        let mut replied = false;
        for line in above.iter().rev() {
            if self.prompt.as_ref().is_some_and(|r| r.is_match(line)) {
                break;
            }
            if matches(&self.over, line) {
                return if replied || blanks(line) >= indent {
                    Turn::Over
                } else {
                    Turn::Folded
                };
            }
            replied |= self.start.is_match(line);
        }
        Turn::Unknown
    }
}

fn matches(patterns: &[Regex], text: &str) -> bool {
    patterns.iter().any(|r| r.is_match(text))
}

fn blanks(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(spec: &str) -> Result<ReplyCut, String> {
        let spec: ReplySpec = toml::from_str(spec).map_err(|e| e.to_string())?;
        ReplyCut::compile(spec, &mut Budget::default())
    }

    fn reply(cut: &ReplyCut, text: &str) -> Option<String> {
        match cut.last(text) {
            LastReply::Whole { reply, .. } => Some(reply),
            _ => None,
        }
    }

    fn whole(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    #[test]
    fn the_line_of_a_turn_that_is_over_outweighs_the_wording_of_a_notice() {
        let cut = cut(
            "start = '^• '\nprompt = '^› '\nover = ['^(?:  |▸ )Worked for \\d+s$']\n\
             skip = ['\\A• Ran ']\nnotices = ['\\A• Moved to ']",
        )
        .unwrap();
        let older = "› ask\n• Older.\n\n  Worked for 1s\n› more\n";
        for answer in [
            "▸ Worked for 2s\n\n• Moved to b.\n\n› \n",
            "• Moved to b.\n\n  Worked for 2s\n\n› \n",
        ] {
            assert_eq!(reply(&cut, &format!("{older}{answer}")), whole("Moved to b."));
        }
        assert_eq!(
            reply(
                &cut,
                &format!("{older}▸ Worked for 2s\n\n• Ran out of space.\n› \n")
            ),
            whole("Ran out of space."),
            "tool calls are folded away above it"
        );
        assert_eq!(
            reply(
                &cut,
                &format!("{older}• Reading.\n\n• Ran ls\n\n  Worked for 2s\n› \n")
            ),
            whole("Reading."),
            "a turn that ends with a tool call"
        );
        assert_eq!(
            reply(
                &cut,
                &format!("{older}• Stopped.\n■ Interrupted\n• Moved to b.\n› \n")
            ),
            whole("Stopped."),
            "a notice in a turn without the line"
        );
    }

    #[test]
    fn a_wide_marker_counts_the_columns_it_takes() {
        let cut = cut("start = '^  ◆\\x{FE0E}? '").unwrap();
        assert_eq!(
            reply(&cut, "  ◆\u{fe0e} One\n\n    two\n  > ask\n"),
            whole("One\n\ntwo")
        );
    }
}
