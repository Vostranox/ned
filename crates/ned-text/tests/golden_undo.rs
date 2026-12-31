// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Replay the Emacs undo oracle. Take point and mark from each step because plain undo
//! restores recorded selections in ned. Only region undo compares cursor positions.

#![allow(clippy::expect_used, reason = "a test stops at its first broken expectation")]

use std::fs;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::{CommandId, Pos, Version};
use ned_text::{
    ChangeSet, Committed, HistoryPolicy, MergeKey, Plan, RegionUndoError, SelectionSet, Text, UndoLimits,
    UndoTree,
};

fn oracle() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/oracles/undo/replays.txt");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            ' ' => {
                chars.next();
            }
            '"' => {
                chars.next();
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => s.push('\n'),
                            Some(other) => s.push(other),
                            None => break,
                        },
                        other => s.push(other),
                    }
                }
                out.push(s);
            }
            _ => {
                let mut s = String::new();
                while let Some(&c) = chars.peek().filter(|&&c| c != ' ') {
                    s.push(c);
                    chars.next();
                }
                out.push(s);
            }
        }
    }
    out
}

#[derive(Debug)]
struct Line {
    command: String,
    prefix: Prefix,
    keys: String,
    text: String,
    point: Pos,
    mark: Option<Pos>,
    active: bool,
    message: Option<String>,
    failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prefix {
    None,
    /// A universal argument without a numeric count forces `undo` to act on the region.
    Raw,
    Count(usize),
}

fn prefix(s: &str) -> Prefix {
    match s {
        "nil" => Prefix::None,
        raw if raw.starts_with('(') => Prefix::Raw,
        n => Prefix::Count(n.parse().unwrap_or(1)),
    }
}

fn pos(s: &str) -> Option<Pos> {
    s.parse().ok()
}

fn parse(fields: &[String], failed: bool) -> Line {
    let [command, arg, keys, rest @ ..] = fields else {
        panic!("a short line: {fields:?}");
    };
    // A step ends with its echo; an error carries its message before the state.
    let (message, state) = if failed {
        (Some(rest[0].clone()), &rest[1..])
    } else {
        let echo = rest[4].clone();
        ((echo != "nil").then_some(echo), &rest[..4])
    };
    Line {
        command: command.clone(),
        prefix: prefix(arg),
        keys: keys.clone(),
        text: state[0].clone(),
        point: pos(&state[1]).unwrap_or(0),
        mark: pos(&state[2]),
        active: state[3] == "t",
        message,
        failed,
    }
}

struct Case {
    name: String,
    init: (String, Pos),
    groups: Vec<Group>,
}

/// A leading `+` preserves `last-command` across a failed group.
struct Group {
    continues: bool,
    lines: Vec<Line>,
}

fn cases(oracle: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut case: Option<Case> = None;
    for line in oracle.lines() {
        let fields = tokens(line);
        let Some((kind, rest)) = fields.split_first() else {
            continue;
        };
        match kind.as_str() {
            "case" => {
                case = Some(Case {
                    name: rest[0].clone(),
                    init: (String::new(), 0),
                    groups: Vec::new(),
                });
            }
            "init" => {
                if let Some(case) = case.as_mut() {
                    case.init = (rest[0].clone(), pos(&rest[1]).unwrap_or(0));
                }
            }
            "keys" => {
                if let Some(case) = case.as_mut() {
                    case.groups.push(Group {
                        continues: rest[0].starts_with('+'),
                        lines: Vec::new(),
                    });
                }
            }
            "step" | "error" => {
                if let Some(group) = case.as_mut().and_then(|c| c.groups.last_mut()) {
                    group.lines.push(parse(rest, kind == "error"));
                }
            }
            "end" => cases.extend(case.take()),
            _ => {}
        }
    }
    cases
}

fn amalgamating(command: &str) -> Option<CommandId> {
    match command {
        "self-insert-command" => Some(CommandId(1)),
        "delete-backward-char" => Some(CommandId(2)),
        _ => None,
    }
}

struct Editor {
    text: Text,
    version: Version,
    tree: UndoTree,
    point: Pos,
    mark: Option<Pos>,
    active: bool,
    /// Emacs leaves `last-command` as `undo-redo` on failure, which breaks the undo chain.
    last: Option<String>,
}

impl Editor {
    fn new(text: &str, point: Pos) -> Self {
        Self {
            text: Text::from(text),
            version: Version::ZERO,
            tree: UndoTree::new(HistoryPolicy::Record, UndoLimits::default()),
            point,
            mark: None,
            active: false,
            last: None,
        }
    }

    fn string(&self) -> String {
        self.text.rope().to_string()
    }

    fn commit(&mut self, edits: &[(Range<Pos>, &str)], command: Option<CommandId>, key: Option<MergeKey>) {
        let mut b = ChangeSet::builder(self.text.len());
        for (at, text) in edits {
            b.replace(at.clone(), text);
        }
        let cs = b.build();
        let inverse = cs.apply(&mut self.text);
        self.version = self.version.next();
        let sels = SelectionSet::new(self.point).snapshot();
        self.tree
            .record(
                Committed {
                    changes: Arc::new(cs),
                    inverse: Arc::new(inverse),
                    spans: Vec::new(),
                    version: self.version,
                    command,
                    time: SystemTime::UNIX_EPOCH,
                },
                key,
                sels.clone(),
                sels,
            )
            .expect("recorded");
    }

    fn run(&mut self, plan: &Plan) {
        plan.changes.apply(&mut self.text);
        self.version = self.version.next();
        self.tree.finish(plan, self.version);
    }

    fn command(&mut self, line: &Line) -> Result<Option<Undone>, String> {
        let chained = self.last.as_deref() == Some("undo");
        let command = amalgamating(&line.command);
        let key = command
            .filter(|_| self.last.as_deref() == Some(line.command.as_str()))
            .map(MergeKey::Amalgamate);
        let text = self.string();
        let echo = match line.command.as_str() {
            "self-insert-command" => {
                self.commit(&[(self.point..self.point, line.keys.as_str())], command, key);
                None
            }
            "delete-backward-char" => {
                self.commit(&[(self.point - 1..self.point, "")], command, key);
                None
            }
            "kill-word" => {
                let gone = text.len() - line.text.len();
                self.commit(&[(self.point..self.point + gone, "")], None, None);
                None
            }
            "replay-every-e-starred" => {
                let edits: Vec<(Range<Pos>, &str)> =
                    text.match_indices('e').map(|(i, _)| (i..i, "*")).collect();
                self.commit(&edits, None, None);
                None
            }
            "replay-replace-four" => {
                self.commit(&[(self.point..self.point + 4, "WXYZ!!")], None, None);
                None
            }
            "replay-every-x-deleted" => {
                let edits: Vec<(Range<Pos>, &str)> =
                    text.match_indices('x').map(|(i, _)| (i..i + 1, "")).collect();
                self.commit(&edits, None, None);
                None
            }
            "undo" => Some(self.undo(line.prefix, chained)?),
            "undo-redo" => Some(self.redo(line.prefix)?),
            _ => None,
        };
        Ok(echo)
    }

    fn undo(&mut self, prefix: Prefix, chained: bool) -> Result<Undone, String> {
        let n = match prefix {
            Prefix::Count(n) => n,
            Prefix::None | Prefix::Raw => 1,
        };
        let plan = if self.active || prefix == Prefix::Raw {
            let r = self.mark.map_or(self.point..self.point, |mark| {
                mark.min(self.point)..mark.max(self.point)
            });
            self.tree.plan_region(r, n, chained)
        } else {
            self.tree
                .plan_undo(n, chained)
                .ok_or(RegionUndoError::NoFurtherForRegion)
        };
        let plan = plan.map_err(|e| match e {
            RegionUndoError::NoFurtherForRegion if self.tree.in_region() => {
                "No further undo information for region".to_owned()
            }
            RegionUndoError::NoFurtherForRegion => "No further undo information".to_owned(),
            RegionUndoError::Stale => "Undo information is stale".to_owned(),
            RegionUndoError::Full => "The undo history is full".to_owned(),
        })?;
        let nodes = self.tree.node_count();
        self.run(&plan);
        let cursor = (self.tree.node_count() > nodes)
            .then(|| plan.selections.sels.get(plan.selections.primary).map(|s| s.head))
            .flatten();
        Ok(Undone {
            echo: echo(&plan),
            cursor,
        })
    }

    fn redo(&mut self, prefix: Prefix) -> Result<Undone, String> {
        let n = match prefix {
            Prefix::None => 1,
            Prefix::Raw => 4,
            Prefix::Count(n) => n,
        };
        let plan = self
            .tree
            .plan_redo(n)
            .map_err(|_| "No undone changes to redo".to_owned())?;
        self.run(&plan);
        Ok(Undone {
            echo: echo(&plan),
            cursor: None,
        })
    }
}

struct Undone {
    echo: String,
    cursor: Option<Pos>,
}

fn echo(plan: &Plan) -> String {
    let what = if plan.redo { "Redo" } else { "Undo" };
    if plan.region {
        format!("{what} in region")
    } else {
        what.to_owned()
    }
}

fn replay(case: &Case, problems: &mut Vec<String>, cursors: &mut Vec<String>) {
    let mut ed = Editor::new(&case.init.0, case.init.1);
    for (g, group) in case.groups.iter().enumerate() {
        if !group.continues {
            ed.last = None;
        }
        for (i, line) in group.lines.iter().enumerate() {
            let at = format!(
                "{} group {g} command {i} ({} {:?})",
                case.name, line.command, line.keys
            );
            let undoing = matches!(line.command.as_str(), "undo" | "undo-redo");
            let result = ed.command(line);
            let succeeded = result.is_ok();
            match (result, line.failed) {
                (Ok(undone), false) => {
                    let echo = undone.as_ref().map(|u| u.echo.clone());
                    if undoing && echo != line.message {
                        problems.push(format!("{at}: echoed {echo:?}, Emacs {:?}", line.message));
                    }
                    if let Some(cursor) = undone.and_then(|u| u.cursor)
                        && cursor != line.point
                    {
                        cursors.push(format!(
                            "{at}: the cursor is at {cursor}, Emacs' point at {}",
                            line.point
                        ));
                    }
                }
                (Err(message), true) if undoing => {
                    if Some(&message) != line.message.as_ref() {
                        problems.push(format!("{at}: failed with {message:?}, Emacs {:?}", line.message));
                    }
                }
                (Ok(_), true) if !undoing => {}
                (Ok(undone), true) => problems.push(format!(
                    "{at}: echoed {:?}, Emacs failed with {:?}",
                    undone.map(|u| u.echo),
                    line.message
                )),
                (Err(message), _) => problems.push(format!("{at}: failed with {message:?}, Emacs did not")),
            }
            if ed.string() != line.text {
                problems.push(format!(
                    "{at}: the text is {:?}, Emacs {:?}",
                    ed.string(),
                    line.text
                ));
                return;
            }
            ed.point = line.point;
            ed.mark = line.mark;
            ed.active = line.active;
            if !matches!(line.command.as_str(), "universal-argument" | "digit-argument") {
                // `undo-redo` makes `this-command` `undo` once it redid something.
                let command = if line.command == "undo-redo" && succeeded {
                    "undo"
                } else {
                    line.command.as_str()
                };
                ed.last = Some(command.to_owned());
            }
        }
    }
}

#[test]
fn every_replay_of_the_oracle_runs_as_in_emacs() {
    let oracle = oracle();
    let cases = cases(&oracle);
    assert_eq!(cases.len(), 35, "the cases of scripts/cases.el");
    let mut problems = Vec::new();
    let mut cursors = Vec::new();
    for case in &cases {
        replay(case, &mut problems, &mut cursors);
    }
    assert!(
        problems.is_empty(),
        "{} differences:\n{}",
        problems.len(),
        problems.join("\n")
    );

    // A negative position in Emacs' undo log means point was at the end of the deleted text.
    // Emacs records point per deletion. ned only knows the cursor before the whole command,
    // so it can land at the start of restored text even when point was at the end.
    assert_eq!(
        cursors,
        [
            "region-restores-part-of-a-deletion group 0 command 4 (undo \"b\"): the cursor is at 2, Emacs' point at 3"
        ],
        "the cursors that differ from Emacs' point"
    );
}
