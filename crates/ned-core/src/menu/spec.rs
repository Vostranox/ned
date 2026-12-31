// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Menu definitions use stable entry ids across key and action edits. Detail zero hides an item.
//! Only suffixes may share keys, with at most one unconditional suffix per key.
//! The first visible suffix wins. The shared menu map handles unused letters.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ned_display::parse_keys;

use crate::face::{FaceSpec, ensure_face, palette_face};
use crate::registry::{RegisterError, Registrar};
use crate::value::Callback;

pub const DEFAULT_DETAIL: u8 = 4;
pub const MAX_DETAIL: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sharing {
    Never,
    Plain,
    Conditional,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Switch {
    pub id: Arc<str>,
    pub key: Arc<str>,
    pub arg: Arc<str>,
    /// Its spelling in saved values and history, when different from the argument given to commands.
    pub stored_as: Option<Arc<str>>,
    /// Only the last argument in a named group stays active.
    pub exclusive: Option<Arc<str>>,
    pub desc: Arc<str>,
    pub detail: u8,
}

impl Switch {
    pub fn visible(&self, detail: u8, args: &[Arc<str>]) -> bool {
        self.detail != 0 && (self.detail <= detail || self.is_on(args))
    }

    pub fn is_on(&self, args: &[Arc<str>]) -> bool {
        split_files(args).0.contains(&self.arg)
    }
}

pub const FILES: &str = "--";

pub fn split_files<T: AsRef<str>>(args: &[T]) -> (&[T], &[T]) {
    match args.iter().position(|a| a.as_ref() == FILES) {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &[]),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum OptionKind {
    /// The flag includes the trailing `=`.
    #[default]
    Equals,
    /// Append the value directly, as in `-Gfoo`.
    Attached,
    /// Files, each its own argument after `--`, as in `-- a.rs b.rs`.
    Files,
    /// Each choice is a complete flag. The option itself has no argument.
    Switches,
}

impl OptionKind {
    pub fn of(
        attached: bool,
        files: bool,
        switches: &[Arc<str>],
        choices: &[Arc<str>],
    ) -> Result<OptionKind, &'static str> {
        let kind = match (attached, files, switches.is_empty()) {
            (false, false, true) => OptionKind::Equals,
            (true, false, true) => OptionKind::Attached,
            (false, true, true) => OptionKind::Files,
            (false, false, false) => OptionKind::Switches,
            _ => return Err("an option takes one of `attached`, `files` and `switches`"),
        };
        if kind == OptionKind::Switches && !choices.is_empty() {
            return Err("an option of switches cycles them: it takes no `choices`");
        }
        Ok(kind)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MenuOption {
    pub id: Arc<str>,
    pub key: Arc<str>,
    /// Its argument, up to the value (`--author=`, `-G`, `--`); empty for an option of switches.
    pub arg: Arc<str>,
    pub desc: Arc<str>,
    /// Empty choices prompt for input.
    pub choices: Vec<Arc<str>>,
    /// Multi-value pickers need all candidates up front to complete one value at a time.
    pub source: Option<Arc<str>>,
    pub multi: bool,
    pub exclusive: Option<Arc<str>>,
    pub kind: OptionKind,
    pub detail: u8,
}

impl MenuOption {
    pub fn visible(&self, detail: u8, args: &[Arc<str>]) -> bool {
        self.detail != 0 && (self.detail <= detail || !self.values(args).is_empty())
    }

    pub fn several(&self) -> bool {
        self.multi || self.kind == OptionKind::Files
    }

    pub fn values<'a>(&self, args: &'a [Arc<str>]) -> Vec<&'a str> {
        let (flags, files) = split_files(args);
        match self.kind {
            OptionKind::Files => files.iter().map(|f| &**f).collect(),
            _ => flags
                .iter()
                .filter(|a| self.gives(a))
                .map(|a| self.value_of(a))
                .collect(),
        }
    }

    pub fn gives(&self, flag: &str) -> bool {
        match self.kind {
            OptionKind::Equals | OptionKind::Attached => flag.starts_with(&*self.arg),
            OptionKind::Switches => self.choices.iter().any(|c| **c == *flag),
            OptionKind::Files => false,
        }
    }

    fn value_of<'a>(&self, flag: &'a str) -> &'a str {
        match self.kind {
            OptionKind::Equals | OptionKind::Attached => &flag[self.arg.len()..],
            OptionKind::Switches | OptionKind::Files => flag,
        }
    }

    pub fn arguments(&self, values: &[impl AsRef<str>]) -> Vec<Arc<str>> {
        let each = values.iter().map(AsRef::as_ref);
        match self.kind {
            OptionKind::Equals | OptionKind::Attached => each
                .map(|value| Arc::from(format!("{}{value}", self.arg)))
                .collect(),
            OptionKind::Switches => each.map(Arc::from).collect(),
            OptionKind::Files if values.is_empty() => Vec::new(),
            OptionKind::Files => std::iter::once(Arc::clone(&self.arg))
                .chain(each.map(Arc::from))
                .collect(),
        }
    }

    fn malformed(&self) -> Option<String> {
        let (key, arg) = (&self.key, &self.arg);
        let cycles = !self.choices.is_empty();
        match self.kind {
            OptionKind::Equals if !arg.ends_with('=') => Some(format!("option `{arg}` must end with `=`")),
            OptionKind::Attached if arg.is_empty() || arg.ends_with('=') => Some(format!(
                "option `{key}` takes its value attached: its argument must be a flag without `=` (`{arg}`)"
            )),
            OptionKind::Files if **arg != *FILES => Some(format!(
                "option `{key}` of files must have the argument `{FILES}`"
            )),
            OptionKind::Files if cycles => Some(format!("option `{key}` of files cannot cycle choices")),
            OptionKind::Switches if !arg.is_empty() => {
                Some(format!("option `{key}` of switches has no argument of its own"))
            }
            OptionKind::Switches if self.choices.len() < 2 => {
                Some(format!("option `{key}` of switches needs two switches at least"))
            }
            _ if cycles && (self.source.is_some() || self.multi) => Some(format!(
                "option `{}` cycles its choices: it cannot also read from a source or take several values",
                if arg.is_empty() { key } else { arg }
            )),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum SuffixAction {
    Command(Arc<str>),
    Call(Callback),
    Menu(Arc<str>),
}

#[derive(Clone, Debug)]
pub struct Suffix {
    pub id: Arc<str>,
    pub key: Arc<str>,
    pub desc: Arc<str>,
    pub action: SuffixAction,
    pub detail: u8,
    pub stay: bool,
    /// The suffix is hidden while this predicate is false.
    pub when: Option<Arc<str>>,
    /// The predicate that makes it inapt (dimmed and inert) while it holds.
    pub inapt: Option<Arc<str>>,
}

/// Byte ranges in the suffix description. Inapt suffixes ignore these faces.
pub type Spans = Arc<[(Range<u32>, Arc<str>)]>;

impl Suffix {
    pub fn conditional(&self, group: &Group) -> bool {
        self.when.is_some() || group.when.is_some()
    }
}

#[derive(Clone, Debug)]
pub struct Group {
    pub title: Arc<str>,
    pub suffixes: Vec<Suffix>,
    pub when: Option<Arc<str>>,
    pub inapt: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct MenuSpec {
    /// Also the history key in `menus.json`.
    pub name: Arc<str>,
    /// The command described by menu help. Several generated pages can share one opener.
    pub help_command: Arc<str>,
    /// The source of its unedited keys, as shown in help.
    pub source: Arc<str>,
    /// Keys assigned by a generator that can yield their letter to an explicit edit.
    pub computed_keys: Vec<Arc<str>>,
    pub title: Arc<str>,
    pub switches: Vec<Switch>,
    pub options: Vec<MenuOption>,
    pub groups: Vec<Group>,
    pub detail: u8,
    pub value: Vec<Arc<str>>,
    /// Turning either switch on turns off its visible counterpart. Saved values are left intact.
    pub exclusive_switches: &'static [(&'static str, &'static str)],
    /// A switch omitted from some versions of this menu inherits its value from the current
    /// definition. The second spelling records an explicit off choice in saved settings.
    pub inherited_switches: &'static [(&'static str, &'static str)],
    /// Multi-value arguments whose fields include spaces next to a comma.
    pub literal_values: &'static [&'static str],
    /// A switch and an argument it overrides. An explicit edit wins in either direction.
    pub overrides: &'static [(&'static str, &'static str)],
    /// Override saved and session values at opening. Each pair is `(argument, on)`.
    pub init: Vec<(Arc<str>, bool)>,
    /// Arguments supplied by the parent that have no editable control in this menu.
    pub inherited: Vec<Arc<str>>,
    pub subject: Option<Arc<str>>,
    /// Indexed by group and suffix.
    pub spans: Vec<((usize, usize), Spans)>,
    /// Keep all arguments before edits and repository filtering so temporarily hidden
    /// ones survive saved-value cleanup.
    pub unedited: Option<Rc<MenuSpec>>,
    /// Mutually exclusive entry ids may share keys in editing templates.
    pub apart: Vec<(Arc<str>, Arc<str>)>,
    /// Generators that omit detail-zero entries can reuse their keys.
    pub omits_hidden: bool,
    /// Whether re-adding a removed entry restores the generator's conditions.
    pub keeps_conditions: bool,
}

impl MenuSpec {
    pub fn new(name: &str, title: &str) -> Self {
        let name = Arc::from(name);
        MenuSpec {
            help_command: Arc::clone(&name),
            name,
            source: Arc::from("built-in menu"),
            computed_keys: Vec::new(),
            title: Arc::from(title),
            switches: Vec::new(),
            options: Vec::new(),
            groups: Vec::new(),
            detail: DEFAULT_DETAIL,
            value: Vec::new(),
            exclusive_switches: &[],
            inherited_switches: &[],
            literal_values: &[],
            overrides: &[],
            init: Vec::new(),
            inherited: Vec::new(),
            subject: None,
            spans: Vec::new(),
            unedited: None,
            apart: Vec::new(),
            omits_hidden: false,
            keeps_conditions: false,
        }
    }

    pub fn spans_of(&self, group: usize, suffix: usize) -> &[(Range<u32>, Arc<str>)] {
        self.spans
            .iter()
            .find(|(at, _)| *at == (group, suffix))
            .map_or(&[], |(_, spans)| spans)
    }

    pub fn keys(&self) -> impl Iterator<Item = (&Arc<str>, u8)> + '_ {
        self.switches
            .iter()
            .map(|s| (&s.key, s.detail))
            .chain(self.options.iter().map(|o| (&o.key, o.detail)))
            .chain(
                self.groups
                    .iter()
                    .flat_map(|g| g.suffixes.iter().map(|s| (&s.key, s.detail))),
            )
    }

    pub fn conditions(&self) -> impl Iterator<Item = &Arc<str>> + '_ {
        self.groups.iter().flat_map(|g| {
            [&g.when, &g.inapt]
                .into_iter()
                .chain(g.suffixes.iter().flat_map(|s| [&s.when, &s.inapt]))
                .flatten()
        })
    }

    fn bindings(&self) -> impl Iterator<Item = (&Arc<str>, u8, Sharing)> + '_ {
        self.switches
            .iter()
            .map(|s| (&s.key, s.detail, Sharing::Never))
            .chain(self.options.iter().map(|o| (&o.key, o.detail, Sharing::Never)))
            .chain(self.groups.iter().flat_map(|g| {
                g.suffixes.iter().map(move |s| {
                    let sharing = if s.conditional(g) {
                        Sharing::Conditional
                    } else {
                        Sharing::Plain
                    };
                    (&s.key, s.detail, sharing)
                })
            }))
    }

    pub fn validate(&self) -> Result<(), RegisterError> {
        let invalid = |what: String| {
            Err(RegisterError::Invalid(Arc::from(format!(
                "menu `{}`: {what}",
                self.name
            ))))
        };
        if self.name.is_empty() {
            return invalid("a menu needs a name".to_owned());
        }
        if let Some(problem) = self.options.iter().find_map(MenuOption::malformed) {
            return invalid(problem);
        }
        self.validate_ids()?;
        let mut seen: Vec<(String, Sharing)> = Vec::new();
        for (key, detail, sharing) in self.bindings() {
            let Ok(parsed) = parse_keys(key) else {
                return invalid(format!("`{key}` is not a key"));
            };
            let parsed = parsed.to_string();
            match seen.iter_mut().find(|(k, _)| *k == parsed) {
                Some((_, before)) => match (*before, sharing) {
                    (Sharing::Conditional, Sharing::Conditional) => {}
                    (Sharing::Conditional, Sharing::Plain) | (Sharing::Plain, Sharing::Conditional) => {
                        *before = Sharing::Plain;
                    }
                    _ => return invalid(format!("`{key}` is bound twice")),
                },
                None => seen.push((parsed, sharing)),
            }
            if detail > MAX_DETAIL {
                return invalid(format!("`{key}` has detail {detail}, above {MAX_DETAIL}"));
            }
        }
        if self
            .options
            .iter()
            .filter(|o| o.kind == OptionKind::Files)
            .count()
            > 1
        {
            return invalid("one option of files at most".to_owned());
        }
        // An attached value makes `-Gx` ambiguous if `-G` is also a flag.
        for (index, attached) in self
            .options
            .iter()
            .enumerate()
            .filter(|(_, o)| o.kind == OptionKind::Attached)
        {
            let mut others = self
                .switches
                .iter()
                .map(|s| &s.arg)
                .chain(
                    self.options
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| *i != index)
                        .map(|(_, o)| &o.arg),
                )
                .chain(self.options.iter().flat_map(|o| &o.choices));
            if let Some(other) = others.find(|arg| arg.starts_with(&*attached.arg)) {
                return invalid(format!(
                    "option `{}`'s flag begins the argument `{other}`",
                    attached.key
                ));
            }
        }
        if !(1..=MAX_DETAIL).contains(&self.detail) {
            return invalid(format!("detail {} must be 1–{MAX_DETAIL}", self.detail));
        }
        Ok(())
    }

    pub fn shows(detail: u8, menu_detail: u8) -> bool {
        detail != 0 && detail <= menu_detail
    }
}

pub const VALUE_FACE: &str = "menu-value";
pub const VALUE_INACTIVE_FACE: &str = "menu-value-inactive";

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.face(VALUE_FACE, palette_face(Some("green"), None));
    let inactive = ensure_face(reg.editor(), "menu-inactive");
    reg.face(
        VALUE_INACTIVE_FACE,
        FaceSpec {
            inherit: smallvec::smallvec![inactive],
            ..FaceSpec::default()
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit() -> MenuSpec {
        let mut spec = MenuSpec::new("git.commit", "Commit");
        spec.switches.push(Switch {
            id: Arc::from("--all"),
            key: Arc::from("-a"),
            arg: Arc::from("--all"),
            stored_as: None,
            exclusive: None,
            desc: Arc::from("Stage all modified and deleted files"),
            detail: DEFAULT_DETAIL,
        });
        spec.options.push(MenuOption {
            id: Arc::from("--author="),
            key: Arc::from("-A"),
            arg: Arc::from("--author="),
            desc: Arc::from("Override the author"),
            choices: Vec::new(),
            source: Some(Arc::from("git-people")),
            multi: false,
            exclusive: None,
            kind: OptionKind::Equals,
            detail: DEFAULT_DETAIL,
        });
        spec.groups.push(Group {
            title: Arc::from("Create"),
            suffixes: vec![Suffix {
                id: Arc::from("git.commit"),
                key: Arc::from("c"),
                desc: Arc::from("Commit"),
                action: SuffixAction::Command(Arc::from("git.commit")),
                detail: DEFAULT_DETAIL,
                stay: false,
                when: None,
                inapt: None,
            }],
            when: None,
            inapt: None,
        });
        spec
    }

    #[test]
    fn a_pending_read_keeps_the_parent_keys_and_rejects_a_stale_answer() {
        use crate::keymap::transient::transients_active;
        use crate::menu::engine;
        use crate::registry::{OwnerClass, Registrar};
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let unit = cx.editor().units.open("nested menus");
            let mut reg = Registrar::new(cx.editor(), unit, OwnerClass::User);
            engine::define(&mut reg, commit()).unwrap();
            let mut other = commit();
            other.name = Arc::from("other");
            engine::define(&mut reg, other).unwrap();
            engine::start(cx, "git.commit").unwrap();
            let reading = engine::begin_read(cx).unwrap();
            assert!(transients_active(cx.editor()));
            engine::start(cx, "other").unwrap();
            assert!(engine::finish_read(cx, &reading).is_err());
            engine::close(cx);
            assert!(transients_active(cx.editor()));
            engine::close(cx);
            assert!(!transients_active(cx.editor()));
        });
    }

    #[test]
    fn a_menu_opened_again_at_the_same_depth_takes_no_earlier_answer() {
        use crate::keymap::transient::transients_active;
        use crate::menu::engine;
        use crate::registry::{OwnerClass, Registrar};
        let t = crate::server::tests::TestCore::new();
        t.update(|cx| {
            let unit = cx.editor().units.open("reopened menu");
            engine::define(&mut Registrar::new(cx.editor(), unit, OwnerClass::User), commit()).unwrap();
            engine::start(cx, "git.commit").unwrap();
            let reading = engine::begin_read(cx).unwrap();
            engine::close(cx);
            engine::start(cx, "git.commit").unwrap();
            assert!(engine::finish_read(cx, &reading).is_err());
            assert!(transients_active(cx.editor()), "the new opening keeps its keys");
            engine::close(cx);
        });
    }

    fn option(key: &str, arg: &str, kind: OptionKind, choices: &[&str]) -> MenuOption {
        MenuOption {
            id: if arg.is_empty() {
                Arc::from(key)
            } else {
                Arc::from(arg)
            },
            key: Arc::from(key),
            arg: Arc::from(arg),
            desc: Arc::from("An option"),
            choices: choices.iter().map(|c| Arc::from(*c)).collect(),
            source: None,
            multi: false,
            exclusive: None,
            kind,
            detail: DEFAULT_DETAIL,
        }
    }

    #[test]
    fn each_kind_reads_and_gives_its_values_as_git_takes_them() {
        let args = |list: &[&str]| -> Vec<Arc<str>> { list.iter().map(|a| Arc::from(*a)).collect() };
        let order = option("-o", "", OptionKind::Switches, &["--topo-order", "--date-order"]);
        let attached = option("-G", "-G", OptionKind::Attached, &[]);
        let files = option("--", "--", OptionKind::Files, &[]);
        let author = option("-A", "--author=", OptionKind::Equals, &[]);
        let given = args(&["--date-order", "-Gfoo", "--author=Jane", "--", "a.rs", "-Gbar"]);
        assert_eq!(order.values(&given), ["--date-order"]);
        assert_eq!(attached.values(&given), ["foo"], "a file after `--` is no flag");
        assert_eq!(author.values(&given), ["Jane"]);
        assert_eq!(files.values(&given), ["a.rs", "-Gbar"]);
        assert_eq!(order.arguments(&["--topo-order"]), args(&["--topo-order"]));
        assert_eq!(attached.arguments(&["foo"]), args(&["-Gfoo"]));
        assert_eq!(author.arguments(&["Jane"]), args(&["--author=Jane"]));
        assert_eq!(
            files.arguments(&["a.rs", "b c.rs"]),
            args(&["--", "a.rs", "b c.rs"])
        );
        assert!(files.arguments(&[] as &[&str]).is_empty(), "no files, no `--`");
        let switch = &commit().switches[0];
        assert!(switch.is_on(&args(&["--all"])));
        assert!(!switch.is_on(&args(&["--", "--all"])), "a file named `--all`");
    }
}
