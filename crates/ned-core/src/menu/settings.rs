// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Settings menus are rebuilt from row definitions when values change. Omit rows
//! for undefined options and keep page keys independent of the card's size.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rustc_hash::FxHashSet;

use ned_base::UnitId;
use ned_display::parse_keys;

use super::{DEFAULT_DETAIL, MAX_DETAIL};
use crate::editor::Editor;
pub use crate::option::def::group_of as namespace;
use crate::option::def::option_label;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Option {
        id: Arc<str>,
        detail: u8,
        key: Arc<str>,
        option: Arc<str>,
        label: Arc<str>,
    },
    Choice {
        id: Arc<str>,
        detail: u8,
        key: Arc<str>,
        option: Arc<str>,
        value: Arc<str>,
        label: Arc<str>,
        value_label: Arc<str>,
    },
    Menu {
        id: Arc<str>,
        detail: u8,
        key: Arc<str>,
        menu: Arc<str>,
        label: Arc<str>,
    },
    Command {
        id: Arc<str>,
        detail: u8,
        key: Arc<str>,
        command: Arc<str>,
        label: Arc<str>,
        stay: bool,
    },
}

impl Row {
    pub fn option(key: &str, option: &str, label: &str) -> Row {
        Row::Option {
            id: Arc::from(option),
            detail: DEFAULT_DETAIL,
            key: Arc::from(key),
            option: Arc::from(option),
            label: Arc::from(label),
        }
    }

    pub fn choice(key: &str, option: &str, value: &str, value_label: &str) -> Row {
        Row::Choice {
            id: Arc::from(format!("{option}={value}")),
            detail: DEFAULT_DETAIL,
            key: Arc::from(key),
            option: Arc::from(option),
            value: Arc::from(value),
            label: Arc::from(option_label(option)),
            value_label: Arc::from(value_label),
        }
    }

    pub fn menu(key: &str, menu: &str, label: &str) -> Row {
        Row::Menu {
            id: Arc::from(menu),
            detail: DEFAULT_DETAIL,
            key: Arc::from(key),
            menu: Arc::from(menu),
            label: Arc::from(label),
        }
    }

    pub fn command(key: &str, command: &str, label: &str) -> Row {
        Row::Command {
            id: Arc::from(command),
            detail: DEFAULT_DETAIL,
            key: Arc::from(key),
            command: Arc::from(command),
            label: Arc::from(label),
            stay: true,
        }
    }

    pub fn closing(key: &str, command: &str, label: &str) -> Row {
        Row::Command {
            id: Arc::from(command),
            detail: DEFAULT_DETAIL,
            key: Arc::from(key),
            command: Arc::from(command),
            label: Arc::from(label),
            stay: false,
        }
    }

    /// Stable identity and visibility are independent of the row's computed letter.
    pub fn identity(&self) -> (&Arc<str>, u8) {
        match self {
            Row::Option { id, detail, .. }
            | Row::Choice { id, detail, .. }
            | Row::Menu { id, detail, .. }
            | Row::Command { id, detail, .. } => (id, *detail),
        }
    }

    pub fn identify(mut self, name: Option<Arc<str>>, threshold: u8) -> Self {
        match &mut self {
            Row::Option { id, detail, .. }
            | Row::Choice { id, detail, .. }
            | Row::Menu { id, detail, .. }
            | Row::Command { id, detail, .. } => {
                if let Some(name) = name {
                    *id = name;
                }
                *detail = threshold;
            }
        }
        self
    }

    /// The editable label, without the current value.
    pub fn text(&self) -> &Arc<str> {
        match self {
            Row::Option { label, .. }
            | Row::Choice {
                value_label: label, ..
            }
            | Row::Menu { label, .. }
            | Row::Command { label, .. } => label,
        }
    }

    pub fn key(&self) -> &str {
        match self {
            Row::Option { key, .. }
            | Row::Choice { key, .. }
            | Row::Menu { key, .. }
            | Row::Command { key, .. } => key,
        }
    }

    fn key_mut(&mut self) -> &mut Arc<str> {
        match self {
            Row::Option { key, .. }
            | Row::Choice { key, .. }
            | Row::Menu { key, .. }
            | Row::Command { key, .. } => key,
        }
    }

    pub fn option_name(&self) -> Option<&str> {
        match self {
            Row::Option { option, .. } | Row::Choice { option, .. } => Some(option),
            Row::Menu { .. } | Row::Command { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub title: Arc<str>,
    pub rows: Vec<Row>,
}

impl Column {
    pub fn new(title: &str, rows: Vec<Row>) -> Column {
        Column {
            title: Arc::from(title),
            rows,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsMenu {
    pub source: Arc<str>,
    /// A column function computes the choices and their keys from the available schemes.
    pub computed: bool,
    pub detail: u8,
    pub name: Arc<str>,
    pub title: Arc<str>,
    pub columns: Vec<Column>,
}

impl SettingsMenu {
    pub fn new(name: &str, title: &str, columns: Vec<Column>) -> SettingsMenu {
        SettingsMenu {
            source: Arc::from("built-in"),
            computed: false,
            detail: DEFAULT_DETAIL,
            name: Arc::from(name),
            title: Arc::from(title),
            columns,
        }
    }

    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.columns.iter().flat_map(|c| c.rows.iter())
    }

    /// Canonicalize keys to match the spelling used in invocations.
    pub fn checked(mut self) -> Result<SettingsMenu, RegisterError> {
        let name = &self.name;
        let invalid = |what: String| {
            Err(RegisterError::Invalid(Arc::from(format!(
                "settings menu `{name}`: {what}"
            ))))
        };
        if name.is_empty() {
            return invalid("a menu needs a name".to_owned());
        }
        if !(1..=MAX_DETAIL).contains(&self.detail) {
            return invalid(format!("detail must be 1–{MAX_DETAIL}"));
        }
        let mut ids = rustc_hash::FxHashMap::default();
        for row in self.rows() {
            let (id, detail) = row.identity();
            if id.is_empty() || detail > MAX_DETAIL {
                return invalid(format!("{} needs an id and detail 0–{MAX_DETAIL}", row.text()));
            }
            if let Some(other) = ids.insert(id, row) {
                return invalid(format!(
                    "duplicate id {id} for {} ({}) and {} ({})",
                    other.text(),
                    other.key(),
                    row.text(),
                    row.key()
                ));
            }
        }
        let mut seen: Vec<Arc<str>> = Vec::new();
        let rows = self.columns.iter_mut().flat_map(|c| c.rows.iter_mut());
        for key in rows.map(Row::key_mut) {
            let Ok(parsed) = parse_keys(key) else {
                return invalid(format!("`{key}` is not a key"));
            };
            let canonical: Arc<str> = Arc::from(parsed.to_string());
            if seen.contains(&canonical) {
                return invalid(format!("`{key}` is bound twice"));
            }
            *key = Arc::clone(&canonical);
            seen.push(canonical);
        }
        Ok(self)
    }
}

/// Sort options by use within each column, keeping menu and command rows in place.
pub fn by_use(menu: &SettingsMenu, uses: &dyn Fn(&str) -> u64) -> SettingsMenu {
    let columns = menu
        .columns
        .iter()
        .map(|column| {
            let mut options: Vec<&Row> = column.rows.iter().filter(|r| r.option_name().is_some()).collect();
            // Ties preserve the order in the menu definition.
            options.sort_by_key(|row| std::cmp::Reverse(row.option_name().map_or(0, uses)));
            let mut options = options.into_iter();
            let rows = column
                .rows
                .iter()
                .map(|row| match row.option_name() {
                    Some(_) => options.next().unwrap_or(row).clone(),
                    None => row.clone(),
                })
                .collect();
            Column {
                title: Arc::clone(&column.title),
                rows,
            }
        })
        .collect();
    SettingsMenu {
        source: Arc::clone(&menu.source),
        computed: menu.computed,
        detail: menu.detail,
        name: Arc::clone(&menu.name),
        title: Arc::clone(&menu.title),
        columns,
    }
}

pub const MORE: &str = "More";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Gathers {
    /// Group a namespace's rows only within the same use count.
    Namespace(Arc<str>, u64),
    Choices(Arc<str>),
    Rest,
}

type Parts = (Arc<str>, Vec<(Gathers, Vec<Row>)>);

impl Gathers {
    fn namespace(&self) -> Option<&Arc<str>> {
        match self {
            Gathers::Namespace(ns, _) => Some(ns),
            Gathers::Choices(_) | Gathers::Rest => None,
        }
    }
}

/// A group's first row determines its column, even across column boundaries.
fn gathered(menu: &SettingsMenu, uses: &dyn Fn(&str) -> u64) -> Vec<Parts> {
    let mut columns: Vec<Parts> = Vec::new();
    for column in &menu.columns {
        let mut parts: Vec<(Gathers, Vec<Row>)> = Vec::new();
        for row in &column.rows {
            let gathers = match row {
                Row::Option { option, .. } => Gathers::Namespace(Arc::from(namespace(option)), uses(option)),
                Row::Choice { option, .. } => Gathers::Choices(Arc::clone(option)),
                Row::Menu { .. } | Row::Command { .. } => Gathers::Rest,
            };
            let earlier = columns
                .iter_mut()
                .flat_map(|(_, parts)| parts.iter_mut())
                .find(|(g, _)| *g == gathers && gathers != Gathers::Rest);
            match earlier.or_else(|| parts.iter_mut().find(|(g, _)| *g == gathers)) {
                Some((_, rows)) => rows.push(row.clone()),
                None => parts.push((gathers, vec![row.clone()])),
            }
        }
        columns.push((Arc::clone(&column.title), parts));
    }
    columns
}

#[derive(Clone, Debug)]
struct Piece {
    title: Arc<str>,
    runs: Vec<Vec<Row>>,
}

impl Piece {
    fn rows(&self) -> usize {
        self.runs.iter().map(Vec::len).sum()
    }
}

fn pieces(parts: &[Parts], more: &[Row]) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = parts
        .iter()
        .map(|(title, parts)| Piece {
            title: Arc::clone(title),
            runs: parts
                .iter()
                .filter(|(_, rows)| !rows.is_empty())
                .map(|(_, rows)| rows.clone())
                .collect(),
        })
        .filter(|p| p.rows() > 0)
        .collect();
    if !more.is_empty() {
        pieces.push(Piece {
            title: Arc::from(MORE),
            runs: vec![more.to_vec()],
        });
    }
    pieces
}

fn columns_of(pieces: &[Piece]) -> Vec<Column> {
    pieces
        .iter()
        .map(|p| Column {
            title: Arc::clone(&p.title),
            rows: p.runs.iter().flatten().cloned().collect(),
        })
        .collect()
}

/// Split near the middle to keep groups together without making the columns too uneven.
fn halves(piece: &Piece) -> (Piece, Piece) {
    let total = piece.rows();
    let middle = total.div_ceil(2);
    let boundaries = piece.runs.iter().scan(0, |at, run| {
        *at += run.len();
        Some(*at)
    });
    let cut = boundaries
        .filter(|&at| at > 0 && at < total)
        .min_by_key(|at| at.abs_diff(middle))
        .filter(|at| at.abs_diff(middle) * 4 <= total)
        .unwrap_or(middle);
    let (mut first, mut second) = (Vec::new(), Vec::new());
    let mut at = 0;
    for run in &piece.runs {
        let (before, after) = run.split_at(cut.saturating_sub(at).min(run.len()));
        if !before.is_empty() {
            first.push(before.to_vec());
        }
        if !after.is_empty() {
            second.push(after.to_vec());
        }
        at += run.len();
    }
    let title = Arc::clone(&piece.title);
    (
        Piece {
            title: Arc::clone(&title),
            runs: first,
        },
        Piece { title, runs: second },
    )
}

/// Maximum column splits to try before falling back to the shortest layout.
const SPLITS: usize = 16;

fn balanced(pieces: Vec<Piece>, rows: usize, rows_of: &dyn Fn(&[Column]) -> usize) -> (Vec<Column>, bool) {
    let mut current = pieces;
    let mut best = columns_of(&current);
    let mut best_rows = rows_of(&best);
    for _ in 0..SPLITS {
        if best_rows <= rows {
            return (best, true);
        }
        let Some((i, tallest)) = current
            .iter()
            .enumerate()
            .max_by_key(|(i, p)| (p.rows(), usize::MAX - i))
        else {
            break;
        };
        if tallest.rows() < 2 {
            break;
        }
        let (first, second) = halves(tallest);
        current.splice(i..=i, [first, second]);
        let columns = columns_of(&current);
        let took = rows_of(&columns);
        if took < best_rows {
            (best, best_rows) = (columns, took);
        }
    }
    let fits = best_rows <= rows;
    (best, fits)
}

/// Assign keys before fitting the card. A page can reuse keys of rows it replaces
/// because they never appear together.
fn page_rows(parts: &[Parts], page_of: &dyn Fn(&str) -> Option<Row>) -> Vec<(Arc<str>, Row)> {
    let all = || parts.iter().flat_map(|(_, parts)| parts.iter());
    let mut pages: Vec<(Arc<str>, Row)> = Vec::new();
    for (gathers, _) in all() {
        let Some(ns) = gathers.namespace() else {
            continue;
        };
        let Some(page) = page_of(ns).filter(|_| pages.iter().all(|(n, _)| n != ns)) else {
            continue;
        };
        let taken: FxHashSet<&str> = all()
            .filter(|(g, _)| g.namespace() != Some(ns))
            .flat_map(|(_, rows)| rows.iter().map(Row::key))
            .chain(pages.iter().map(|(_, row)| row.key()))
            .collect();
        let Some(page) = with_free_key(page, &taken) else {
            continue;
        };
        pages.push((Arc::clone(ns), page));
    }
    pages
}

/// Include every overflow page even if the current card fits all the rows.
pub fn pages(menu: &SettingsMenu, page_of: &dyn Fn(&str) -> Option<Row>) -> Vec<(Arc<str>, Row)> {
    page_rows(&gathered(menu, &|_| 0), page_of)
}

pub fn arrange(
    menu: &SettingsMenu,
    uses: &dyn Fn(&str) -> u64,
    page_of: &dyn Fn(&str) -> Option<Row>,
    rows: usize,
    rows_of: &dyn Fn(&[Column]) -> usize,
) -> Vec<Column> {
    let mut parts = gathered(&by_use(menu, uses), uses);
    let pages = page_rows(&parts, page_of);
    let mut more: Vec<Row> = Vec::new();
    loop {
        let (shown, fits) = balanced(pieces(&parts, &more), rows, rows_of);
        if fits {
            return shown;
        }
        // Collapse the largest namespace. On ties, preserve earlier, more frequently used rows.
        let shown_parts = || {
            parts
                .iter()
                .enumerate()
                .flat_map(|(c, (_, parts))| parts.iter().enumerate().map(move |(p, part)| ((c, p), part)))
        };
        let largest = pages
            .iter()
            .filter_map(|(ns, page)| {
                let mut of_ns = shown_parts()
                    .filter(|(_, (g, _))| g.namespace() == Some(ns))
                    .peekable();
                let first = of_ns.peek()?.0;
                Some((
                    of_ns.map(|(_, (_, rows))| rows.len()).sum::<usize>(),
                    first,
                    ns,
                    page,
                ))
            })
            .max_by_key(|(rows, first, _, _)| (*rows, *first));
        let Some((_, _, ns, page)) = largest else {
            return shown;
        };
        more.push(page.clone());
        for (_, parts) in &mut parts {
            parts.retain(|(g, _)| g.namespace() != Some(ns));
        }
    }
}

/// With no free letter the namespace stays expanded.
fn with_free_key(mut row: Row, taken: &FxHashSet<&str>) -> Option<Row> {
    if !taken.contains(row.key()) {
        return Some(row);
    }
    let label = match &row {
        Row::Option { label, .. }
        | Row::Choice { label, .. }
        | Row::Menu { label, .. }
        | Row::Command { label, .. } => label,
    };
    let letters = label.chars().filter(char::is_ascii_alphabetic);
    let free = letters
        .clone()
        .map(|c| c.to_ascii_lowercase())
        .chain(letters.map(|c| c.to_ascii_uppercase()))
        .map(String::from)
        .find(|key| key != "q" && !taken.contains(key.as_str()));
    *row.key_mut() = Arc::from(free?);
    Some(row)
}

pub type Build = Box<dyn Fn(&Editor) -> Result<SettingsMenu, RegisterError>>;

struct Entry {
    name: Arc<str>,
    /// `None` means unbuilt. `Some(None)` caches a failed build so it's reported only once.
    menu: RefCell<Option<Option<Rc<SettingsMenu>>>>,
    build: Option<Build>,
}

impl Entry {
    fn menu(&self, ed: &Editor) -> Option<Rc<SettingsMenu>> {
        if let Some(menu) = &*self.menu.borrow() {
            return menu.clone();
        }
        let build = self.build.as_ref()?;
        let menu = match build(ed).and_then(SettingsMenu::checked) {
            Ok(menu) => Some(Rc::new(menu)),
            Err(err) => {
                tracing::error!(target: "ned_core", "settings menu `{}`: {err}", self.name);
                None
            }
        };
        *self.menu.borrow_mut() = Some(menu.clone());
        menu
    }

    fn forget_built(&self) {
        if self.build.is_some() {
            *self.menu.borrow_mut() = None;
        }
    }
}

#[derive(Default)]
struct Menus(Vec<(Rc<Entry>, UnitId)>);

pub fn define(reg: &mut Registrar<'_>, menu: SettingsMenu) -> Result<(), RegisterError> {
    let menu = Rc::new(menu.checked()?);
    add(
        reg,
        Entry {
            name: Arc::clone(&menu.name),
            menu: RefCell::new(Some(Some(menu))),
            build: None,
        },
    );
    Ok(())
}

/// Defer conversion and validation of built-in Lua rows until first use.
pub fn define_lazy(reg: &mut Registrar<'_>, name: &str, build: Build) {
    add(
        reg,
        Entry {
            name: Arc::from(name),
            menu: RefCell::new(None),
            build: Some(build),
        },
    );
}

fn add(reg: &mut Registrar<'_>, entry: Entry) {
    let entry = Rc::new(entry);
    let unit = reg.unit();
    let menus = &mut reg.editor().ext.get_or_default::<Menus>().0;
    // A covered menu will need fresh rows when it becomes visible again.
    if let Some((previous, _)) = menus.iter().rfind(|(m, _)| m.name == entry.name) {
        previous.forget_built();
    }
    menus.push((Rc::clone(&entry), unit));
    reg.record(move |cx| {
        let menus = &mut cx.editor().ext.get_or_default::<Menus>().0;
        menus.retain(|(m, _)| !Rc::ptr_eq(m, &entry));
    });
}

/// Invalidate cached rows when their inputs change, such as the available key schemes.
pub fn rebuild_lazy(ed: &mut Editor) {
    for (entry, _) in ed.ext.get::<Menus>().into_iter().flat_map(|menus| &menus.0) {
        entry.forget_built();
    }
}

pub fn menus(ed: &Editor) -> impl Iterator<Item = Rc<SettingsMenu>> {
    ed.ext.get::<Menus>().into_iter().flat_map(|menus| {
        menus.0.iter().enumerate().filter_map(|(i, (entry, _))| {
            if menus.0[i + 1..].iter().any(|(later, _)| later.name == entry.name) {
                return None;
            }
            entry.menu(ed)
        })
    })
}

pub fn find(ed: &Editor, name: &str) -> Option<Rc<SettingsMenu>> {
    ed.ext
        .get::<Menus>()?
        .0
        .iter()
        .rfind(|(entry, _)| &*entry.name == name)
        .and_then(|(entry, _)| entry.menu(ed))
}

/// Keys belong to the unit defining the menu even when a different unit generates them.
pub fn owner(ed: &Editor, name: &str) -> Option<UnitId> {
    ed.ext
        .get::<Menus>()?
        .0
        .iter()
        .rfind(|(entry, _)| &*entry.name == name)
        .map(|(_, unit)| *unit)
}
