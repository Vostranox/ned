// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lay out agent rows in cells. The `TableRow` title spans the whole line so the shared
//! table draws only the group headers.

use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use ned_base::{BufferId, SessionId};
use ned_core::decor::icon::Icon;
use ned_core::list::table::{GroupHeader, TableRow};
use unicode_width::UnicodeWidthStr;

use crate::session::AgentState;

pub const BLOCKED: Icon = Icon::new("agent-blocked", "\u{f06a}", "●");
pub const WORKING: Icon = Icon::new("agent-working", "\u{f110}", "◐");
pub const DONE: Icon = Icon::new("agent-done", "\u{f058}", "✓");
pub const IDLE: Icon = Icon::new("agent-idle", "\u{f10c}", "○");
pub const UNKNOWN: Icon = Icon::new("agent-unknown", "\u{f29c}", "⋯");

/// Keep fallbacks in sync with the mode line and toasts.
pub fn icon(state: AgentState) -> Icon {
    match state {
        AgentState::Blocked => BLOCKED,
        AgentState::Working => WORKING,
        AgentState::Done => DONE,
        AgentState::Error => Icon::new("agent-error", "\u{f057}", "×"),
        AgentState::Idle => IDLE,
        AgentState::Unknown => UNKNOWN,
    }
}

/// Variant order sets the group order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    NeedsYou,
    Working,
    Done,
    Idle,
}

impl Group {
    pub fn of(state: AgentState) -> Group {
        match state {
            AgentState::Blocked | AgentState::Error => Group::NeedsYou,
            AgentState::Working => Group::Working,
            AgentState::Done => Group::Done,
            AgentState::Idle | AgentState::Unknown => Group::Idle,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Group::NeedsYou => "Needs you",
            Group::Working => "Working",
            Group::Done => "Done",
            Group::Idle => "Idle",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subject {
    Session(SessionId),
    Saved(BufferId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub subject: Subject,
    pub state: AgentState,
    pub indicator: AgentState,
    pub outside: bool,
    pub name: Arc<str>,
    /// The agent kind when the name omits it.
    pub kind: Option<Arc<str>>,
    /// The space and project missing from the buffer name.
    pub project: Option<Arc<str>>,
    pub task: Option<Arc<str>>,
    /// The time since its state or request changed.
    pub age: Option<Duration>,
    /// It is the session the agents' commands act on from where the list was opened.
    pub current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Paint {
    /// The flag dims sessions outside ned.
    Icon(AgentState, bool),
    Chip(AgentState),
    Name,
    Current,
    Dir,
    Age,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub subject: Subject,
    pub text: String,
    /// The task as displayed, in bytes of `text`.
    pub task: Range<usize>,
    /// Ordered, non-overlapping byte ranges in `text`.
    pub paints: Vec<(Range<usize>, Paint)>,
    pub table: TableRow,
}

/// The icon, chip and spacing outside the variable-width columns.
const LEAD: usize = 1 + 1 + 1 + CHIP + 2;
/// The chip's width, its padding included (` working `).
const CHIP: usize = 9;
const GAP: usize = 2;
const MARGIN: usize = 1;
const TASK_MIN: usize = 16;
const PROJECT_MIN: usize = 8;

/// Rows arrive in attention order. Keep that order within each group.
pub fn lines(rows: &[Row], width: usize, icons: bool, grouped: bool) -> Vec<Line> {
    let mut order: Vec<&Row> = rows.iter().collect();
    if grouped {
        order.sort_by_key(|row| Group::of(row.state));
    }
    let widths = Widths::of(&order, width);
    order
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let group = Group::of(row.state);
            let first = grouped && (i == 0 || Group::of(order[i - 1].state) != group);
            let header = first.then(|| GroupHeader {
                title: Arc::from(group.title()),
                rows: order[i..]
                    .iter()
                    .take_while(|r| Group::of(r.state) == group)
                    .count(),
                after_another: i > 0,
            });
            line(row, &widths, icons, header)
        })
        .collect()
}

struct Widths {
    name: usize,
    project: usize,
    task: usize,
    age: usize,
    line: usize,
}

impl Widths {
    fn of(rows: &[&Row], width: usize) -> Widths {
        let widest = |cells: fn(&Row) -> usize| rows.iter().map(|r| cells(r)).max().unwrap_or(0);
        let age = widest(|r| r.age.map_or(0, |age| age_text(age).len()));
        let project = widest(|row| row.project.as_deref().map_or(0, |p| one_line(p).width()));
        let fixed = LEAD + GAP + GAP + GAP + age + MARGIN;
        let available = width.saturating_sub(fixed + project.min(PROJECT_MIN) + TASK_MIN);
        let name = widest(|r| {
            one_line(&r.name).width() + r.kind.as_deref().map_or(0, |k| GAP + one_line(k).width())
        })
        .clamp(4, available.max(4));
        let fixed = fixed + name;
        let room = width.saturating_sub(fixed);
        let project = project
            .min(room.saturating_sub(TASK_MIN))
            .max(project.min(PROJECT_MIN))
            .min(room);
        let task = room.saturating_sub(project);
        Widths {
            name,
            project,
            task,
            age,
            line: fixed - MARGIN + project + task,
        }
    }
}

fn line(row: &Row, widths: &Widths, icons: bool, header: Option<GroupHeader>) -> Line {
    let mut out = Out::default();
    out.push(" ");
    let icon = icon(row.indicator);
    out.paint(
        if icons { icon.glyph } else { icon.fallback },
        Paint::Icon(row.indicator, row.outside),
    );
    out.push(" ");
    let column = out.cells;
    let base = ned_core::buffer::name::without_suffix(&row.name);
    let suffix = &row.name[base.len()..];
    let kind = row.kind.as_deref().map(one_line);
    let kind = kind
        .as_deref()
        .filter(|kind| kind.width() + GAP + suffix.width() < widths.name);
    let cells = widths.name - kind.map_or(0, |k| k.width() + GAP);
    let mut name = if suffix.starts_with('<') && suffix.width() <= cells {
        elide(base, cells - suffix.width()) + suffix
    } else {
        elide(&row.name, cells)
    };
    if let Some(kind) = kind {
        name.push_str("  ");
        name.push_str(kind);
    }
    out.paint(&name, if row.current { Paint::Current } else { Paint::Name });
    out.pad_to(column + widths.name + GAP);
    let chip_start = out.cells;
    let label = if row.indicator == row.state {
        row.state.name()
    } else {
        "stopped"
    };
    out.paint(&format!(" {label} "), Paint::Chip(row.indicator));
    out.pad_to(chip_start + CHIP + GAP);
    let column = out.cells;
    let name = one_line(row.project.as_deref().unwrap_or_default());
    out.paint(&elide(&name, widths.project), Paint::Dir);
    out.pad_to(column + widths.project + GAP);
    let start = out.text.len();
    out.push(&elide(row.task.as_deref().unwrap_or_default(), widths.task));
    let task = start..out.text.len();
    if let Some(age) = row.age {
        out.pad_to(widths.line - widths.age);
        out.paint(&format!("{:>w$}", age_text(age), w = widths.age), Paint::Age);
    }
    Line {
        subject: row.subject,
        task,
        table: TableRow {
            title: 0..out.text.len(),
            group: header,
            ..TableRow::default()
        },
        text: out.text,
        paints: out.paints,
    }
}

#[derive(Default)]
struct Out {
    text: String,
    cells: usize,
    paints: Vec<(Range<usize>, Paint)>,
}

impl Out {
    fn push(&mut self, s: &str) {
        self.text.push_str(s);
        self.cells += s.width();
    }

    fn paint(&mut self, s: &str, paint: Paint) {
        let start = self.text.len();
        self.push(s);
        self.paints.push((start..self.text.len(), paint));
    }

    fn pad_to(&mut self, to: usize) {
        let n = to.saturating_sub(self.cells).max(1);
        self.push(&" ".repeat(n));
    }
}

pub fn one_line(text: &str) -> Cow<'_, str> {
    if !text.contains(char::is_control) {
        return Cow::Borrowed(text);
    }
    let words: Vec<&str> = text
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect();
    Cow::Owned(words.join(" "))
}

pub fn elide(text: &str, cells: usize) -> String {
    if cells == 0 {
        return String::new();
    }
    let text = one_line(text);
    if text.width() <= cells {
        return text.into_owned();
    }
    with_ellipsis(&text, cells)
}

pub(crate) fn with_ellipsis(text: &str, cells: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w + 1 > cells {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    out
}

pub fn age_text(age: Duration) -> String {
    let s = age.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86_400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

pub fn age_changes_in(age: Duration) -> Duration {
    let step: u64 = match age.as_secs() {
        0..60 => 1,
        60..3600 => 60,
        3600..86_400 => 3600,
        _ => 86_400,
    };
    let into = age.as_nanos() % u128::from(step * 1_000_000_000);
    Duration::from_secs(step).saturating_sub(Duration::from_nanos(u64::try_from(into).unwrap_or(0)))
}
