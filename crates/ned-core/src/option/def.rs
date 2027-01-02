// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{OptionId, UnitId};

use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar, too_many};
use crate::value::{Callback, Value};

#[derive(Clone, Debug, PartialEq)]
pub enum OptType {
    Bool,
    Int {
        min: i64,
        max: i64,
    },
    Number {
        min: f64,
        max: f64,
    },
    Str,
    /// An empty string or positive window dimensions in logical pixels.
    FrameSize,
    Enum(Arc<[Arc<str>]>),
    Either(Box<OptType>, Box<OptType>),
    List(Box<OptType>),
    Map(Box<OptType>),
    Record(Arc<[(Arc<str>, OptType)]>),
    Optional(Box<OptType>),
    Auto(Box<OptType>),
    /// Lua tables cannot store `nil`, so `{ PAGER = false }` removes `PAGER` from `env.vars`.
    OrFalse(Box<OptType>),
    Regex,
    Path,
    Color,
    FontFamily,
    Key,
    Command,
    Mode,
    Face,
}

impl OptType {
    /// The element type of a list accepted by the Lua append and remove helpers.
    pub fn list_item(&self) -> Option<&Self> {
        match self {
            Self::List(item) => Some(item),
            Self::Optional(inner) => inner.list_item(),
            _ => None,
        }
    }

    /// The mode names in a value of this type.
    pub fn mode_names<'v>(&self, v: &'v Value, into: &mut Vec<&'v str>) {
        match (self, v) {
            (OptType::Mode, Value::Str(name)) => into.push(name),
            (OptType::List(item), Value::List(values)) => {
                values.iter().for_each(|v| item.mode_names(v, into));
            }
            (OptType::Map(item), Value::Map(values)) => {
                values.values().for_each(|v| item.mode_names(v, into));
            }
            (OptType::Optional(item) | OptType::Auto(item) | OptType::OrFalse(item), v) => {
                item.mode_names(v, into);
            }
            _ => {}
        }
    }

    /// [`OptType::check`] also checks key, colour and frame-size syntax.
    /// Names and regular expressions are checked at use.
    pub fn accepts(&self, v: &Value) -> bool {
        match (self, v) {
            (OptType::Bool, Value::Bool(_))
            | (
                OptType::Str
                | OptType::FrameSize
                | OptType::Regex
                | OptType::Path
                | OptType::Color
                | OptType::FontFamily
                | OptType::Key
                | OptType::Command
                | OptType::Mode
                | OptType::Face,
                Value::Str(_),
            )
            | (OptType::Optional(_), Value::Nil) => true,
            (OptType::Auto(_), Value::Str(s)) if &**s == AUTO => true,
            (OptType::OrFalse(_), Value::Bool(false)) => true,
            (OptType::Int { min, max }, Value::Int(i)) => (min..=max).contains(&i),
            (OptType::Number { min, max }, Value::Num(n)) => (min..=max).contains(&n),
            // Lua writes a whole number as an integer: `ned.opt.font.size = 11`.
            (OptType::Number { min, max }, Value::Int(i)) => (*min..=*max).contains(&(*i as f64)),
            (OptType::Enum(names), Value::Str(s)) => names.contains(s),
            (OptType::Either(a, b), v) => a.accepts(v) || b.accepts(v),
            (OptType::List(item), Value::List(items)) => items.iter().all(|v| item.accepts(v)),
            // An empty Lua table arrives as an empty list.
            (OptType::Map(_) | OptType::Record(_), Value::List(items)) => items.is_empty(),
            (OptType::Map(item), Value::Map(map)) => map.values().all(|v| item.accepts(v)),
            (OptType::Record(fields), Value::Map(map)) => map
                .iter()
                .all(|(key, v)| fields.iter().any(|(name, ty)| name == key && ty.accepts(v))),
            (OptType::Optional(inner) | OptType::Auto(inner) | OptType::OrFalse(inner), v) => {
                inner.accepts(v)
            }
            _ => false,
        }
    }

    pub fn check(&self, v: &Value) -> Result<(), String> {
        match (self, v) {
            (OptType::Either(a, _), v) if a.accepts(v) => a.check(v),
            (OptType::Either(_, b), v) if b.accepts(v) => b.check(v),
            (OptType::Key, Value::Str(keys)) => {
                ned_display::parse_keys(keys).map(drop).map_err(|e| e.to_string())
            }
            (OptType::Color, Value::Str(color)) => crate::face::spec::parse_color(color)
                .map(drop)
                .ok_or_else(|| format!("bad colour {color:?}")),
            (OptType::FrameSize, Value::Str(size))
                if !size.is_empty() && crate::view::frame::logical_size(size).is_none() =>
            {
                Err(format!(
                    "expected an empty string or a size such as 1200x800, got {size:?}"
                ))
            }
            (OptType::Optional(_), Value::Nil) | (OptType::OrFalse(_), Value::Bool(false)) => Ok(()),
            (OptType::Auto(_), Value::Str(s)) if &**s == AUTO => Ok(()),
            (OptType::Optional(inner), v) => inner.check(v),
            (OptType::OrFalse(inner), v) if !inner.accepts(v) => {
                Err(format!("expected {}, got {v:?}", self.describe()))
            }
            (OptType::OrFalse(inner), v) => inner.check(v),
            (OptType::Auto(inner), Value::Str(_)) if !inner.accepts(v) => {
                Err(format!("expected {}, got {v:?}", self.describe()))
            }
            (OptType::Auto(inner), v) => inner.check(v),
            (OptType::List(item), Value::List(items)) => items
                .iter()
                .enumerate()
                .try_for_each(|(i, v)| item.check(v).map_err(|e| format!("item {}: {e}", i + 1))),
            (OptType::Map(item), Value::Map(map)) => map
                .iter()
                .try_for_each(|(key, v)| item.check(v).map_err(|e| format!("{key}: {e}"))),
            (OptType::Record(fields), Value::Map(map)) => map.iter().try_for_each(|(key, v)| {
                let (_, ty) = fields
                    .iter()
                    .find(|(name, _)| name == key)
                    .ok_or_else(|| format!("unknown field `{key}` ({})", self.describe()))?;
                ty.check(v).map_err(|e| format!("{key}: {e}"))
            }),
            _ if self.accepts(v) => Ok(()),
            _ => Err(format!("expected {}, got {v:?}", self.describe())),
        }
    }

    /// Full validation is separate ([`Self::check`]).
    pub fn read_text(&self, text: &str) -> Option<Value> {
        let text = text.trim();
        Some(match self {
            OptType::Either(a, b) => {
                return [a, b]
                    .into_iter()
                    .find_map(|ty| ty.read_text(text).filter(|v| ty.accepts(v)));
            }
            OptType::Int { .. } => Value::Int(text.parse().ok()?),
            OptType::Number { .. } => Value::Num(text.parse().ok()?),
            OptType::Bool => Value::Bool(match text {
                "on" | "true" | "t" => true,
                "off" | "false" | "nil" => false,
                _ => return None,
            }),
            OptType::Optional(_) if text.is_empty() || text == "nil" => Value::Nil,
            OptType::Auto(_) if text == AUTO => Value::from(AUTO),
            OptType::OrFalse(_) if text == "false" => Value::Bool(false),
            OptType::Optional(inner) | OptType::Auto(inner) | OptType::OrFalse(inner) => {
                return inner.read_text(text);
            }
            OptType::Record(_) => super::literal::parse_toml(text)?,
            OptType::List(_) | OptType::Map(_) => return None,
            _ => Value::from(text),
        })
    }

    pub fn normalize(&self, v: Value) -> Value {
        match (self, v) {
            (OptType::Either(a, b), v) => {
                if a.accepts(&v) {
                    a.normalize(v)
                } else {
                    b.normalize(v)
                }
            }
            (OptType::Number { .. }, Value::Int(i)) => Value::Num(i as f64),
            (OptType::Int { .. }, Value::Num(n)) => Value::Num(n).as_int().map_or(Value::Num(n), Value::Int),
            (OptType::Auto(_), Value::Str(s)) if &*s == AUTO => Value::Str(s),
            (OptType::OrFalse(_), Value::Bool(false)) => Value::Bool(false),
            (OptType::Optional(inner) | OptType::Auto(inner) | OptType::OrFalse(inner), v) => {
                inner.normalize(v)
            }
            (OptType::Map(_) | OptType::Record(_), Value::List(items)) if items.is_empty() => {
                Value::Map(Rc::default())
            }
            (OptType::List(item), Value::List(items)) => {
                Value::List(items.iter().map(|v| item.normalize(v.clone())).collect())
            }
            (OptType::Map(item), Value::Map(map)) => Value::Map(Rc::new(
                map.iter()
                    .map(|(key, v)| (Arc::clone(key), item.normalize(v.clone())))
                    .collect(),
            )),
            (OptType::Record(fields), Value::Map(map)) => Value::Map(Rc::new(
                map.iter()
                    .map(|(key, v)| {
                        let field = fields.iter().find(|(name, _)| name == key);
                        let v = field.map_or_else(|| v.clone(), |(_, ty)| ty.normalize(v.clone()));
                        (Arc::clone(key), v)
                    })
                    .collect(),
            )),
            (_, v) => v,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            OptType::Either(a, b) => format!("{} or {}", a.describe(), b.describe()),
            OptType::Bool => "a boolean".to_owned(),
            OptType::Int { min, max } => match (*min, *max) {
                (i64::MIN, i64::MAX) => "an integer".to_owned(),
                (min, i64::MAX) => format!("an integer of at least {min}"),
                (i64::MIN, max) => format!("an integer of at most {max}"),
                (min, max) => format!("an integer from {min} to {max}"),
            },
            OptType::Number { min, max } => match (*min <= f64::MIN, *max >= f64::MAX) {
                (true, true) => "a number".to_owned(),
                (false, true) => format!("a number of at least {min}"),
                (true, false) => format!("a number of at most {max}"),
                (false, false) => format!("a number from {min} to {max}"),
            },
            OptType::Str | OptType::FrameSize => "a string".to_owned(),
            OptType::Enum(names) => format!("one of {}", names.join(", ")),
            OptType::List(item) => format!("a list of items that are each {}", item.describe()),
            OptType::Map(item) => format!("a table of values that are each {}", item.describe()),
            OptType::Record(fields) => {
                let names: Vec<&str> = fields.iter().map(|(name, _)| &**name).collect();
                format!("a table with the fields {}", names.join(", "))
            }
            OptType::Optional(inner) => format!("{} or nil", inner.describe()),
            OptType::Auto(inner) => format!("`{AUTO}` or {}", inner.describe()),
            OptType::OrFalse(inner) => format!("{} or false", inner.describe()),
            OptType::Regex => "a regular expression".to_owned(),
            OptType::Path => "a path".to_owned(),
            OptType::Color => "a colour (#rrggbb or a palette key)".to_owned(),
            OptType::FontFamily => "a font family".to_owned(),
            OptType::Key => "a key description".to_owned(),
            OptType::Command => "a command name".to_owned(),
            OptType::Mode => "a mode name".to_owned(),
            OptType::Face => "a face name".to_owned(),
        }
    }
}

/// Units affect display only. The stored value stays an integer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IntUnit {
    #[default]
    Plain,
    Bytes,
}

impl IntUnit {
    pub fn show(self, n: i64) -> String {
        let sign = if n < 0 { "-" } else { "" };
        let n = n.unsigned_abs();
        match self {
            IntUnit::Plain if n < 10_000 => format!("{sign}{n}"),
            IntUnit::Plain => format!("{sign}{}", thousands(n)),
            IntUnit::Bytes => format!("{sign}{}", size(n)),
        }
    }
}

fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let tenths = |unit: usize| {
        let base = 1_u128 << (10 * unit);
        (u128::from(bytes) * 10 + base / 2) / base
    };
    let mut unit = (bytes.max(1).ilog2() / 10) as usize;
    // Rounding can promote the result to the next unit.
    if tenths(unit) >= 10_240 && unit + 1 < UNITS.len() {
        unit += 1;
    }
    let shown = tenths(unit);
    match shown % 10 {
        0 => format!("{} {}", shown / 10, UNITS[unit]),
        tenth => format!("{}.{tenth} {}", shown / 10, UNITS[unit]),
    }
}

#[derive(Clone, Debug)]
pub enum DefaultValue {
    Value(Value),
    /// A platform default computed when [`default_of`] reads it.
    Computed(fn() -> Value),
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct ScopeMask: u8 {
        const GLOBAL = 1;
        const MODE = 1 << 1;
        const PROJECT = 1 << 2;
        const BUFFER = 1 << 3;
        const VIEW = 1 << 4;
        const FRAME = 1 << 5;
    }
}

impl ScopeMask {
    /// Scope names accepted by Lua and listed by the settings catalogue, in display order.
    pub const NAMES: [(&'static str, Self); 6] = [
        ("global", Self::GLOBAL),
        ("mode", Self::MODE),
        ("project", Self::PROJECT),
        ("buffer", Self::BUFFER),
        ("view", Self::VIEW),
        ("frame", Self::FRAME),
    ];
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct OptFlags: u8 {
        /// Read from `settings.toml` before creating the first window.
        const EARLY = 1;
        /// Applies even under `project.settings = "safe_only"` once trusted. Edits preserve trust.
        const SAFE = 1 << 1;
        /// Written back to `settings.toml` when changed in the settings menu.
        const PERSIST = 1 << 2;
        const RESTART = 1 << 3;
        /// Survives a major-mode change.
        const PERMANENT = 1 << 4;
        /// Store the minimum for smaller integers so the saved value matches the effective one.
        const CLAMP_MIN = 1 << 5;
    }
}

#[derive(Clone, Debug)]
pub struct OptionDef {
    pub id: OptionId,
    pub name: Arc<str>,
    pub ty: OptType,
    pub unit: IntUnit,
    pub default: DefaultValue,
    pub doc: Arc<str>,
    pub group: Arc<str>,
    pub scopes: ScopeMask,
    /// Applies a change; an error restores the old value.
    pub apply: Option<Callback>,
    pub flags: OptFlags,
    pub owner: UnitId,
}

impl OptionDef {
    /// Keep all known names in the registry for portable configurations,
    /// but offer only choices this build can apply.
    pub fn selectable_type(&self) -> OptType {
        if &*self.name == crate::view::frame::RENDER_BACKEND.name {
            let names = std::iter::once(AUTO)
                .chain(ned_platform::gpu::BACKENDS.iter().copied())
                .map(Arc::from)
                .collect();
            OptType::Enum(names)
        } else {
            self.ty.clone()
        }
    }

    pub fn normalize(&self, value: Value) -> Value {
        let mut value = self.ty.normalize(value);
        if self.flags.contains(OptFlags::CLAMP_MIN)
            && let (OptType::Int { min, .. }, Value::Int(n)) = (&self.ty, &mut value)
        {
            *n = (*n).max(*min);
        }
        value
    }
}

/// Prefer types that convert without allocating for frequently read options.
pub trait OptValue: Sized + 'static {
    /// `None` makes the reader fall back to the key's default.
    fn from_value(v: &Value) -> Option<Self>;

    fn to_value(&self) -> Value;

    /// A declaration may narrow this type.
    fn opt_type() -> OptType;
}

impl OptValue for ned_display::Key {
    fn from_value(v: &Value) -> Option<Self> {
        crate::keymap::resolve::chord(v.as_str()?)
    }

    fn to_value(&self) -> Value {
        Value::Str(self.to_string().into())
    }

    fn opt_type() -> OptType {
        OptType::Key
    }
}

impl OptValue for bool {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::Bool(*self)
    }

    fn opt_type() -> OptType {
        OptType::Bool
    }
}

impl OptValue for i64 {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::Int(*self)
    }

    fn opt_type() -> OptType {
        OptType::Int {
            min: i64::MIN,
            max: i64::MAX,
        }
    }
}

macro_rules! narrow_int_values {
    ($($t:ty),+) => {$(
        impl OptValue for $t {
            fn from_value(v: &Value) -> Option<Self> {
                match v {
                    Value::Int(i) => Self::try_from(*i).ok(),
                    _ => None,
                }
            }

            fn to_value(&self) -> Value {
                Value::Int(i64::from(*self))
            }

            fn opt_type() -> OptType {
                OptType::Int {
                    min: i64::from(Self::MIN),
                    max: i64::from(Self::MAX),
                }
            }
        }
    )+};
}

narrow_int_values!(u8, u16, u32, i32);

/// Unsigned values above `i64::MAX` saturate at that limit.
macro_rules! wide_uint_values {
    ($($t:ty),+) => {$(
        impl OptValue for $t {
            fn from_value(v: &Value) -> Option<Self> {
                match v {
                    Value::Int(i) => Self::try_from(*i).ok(),
                    _ => None,
                }
            }

            fn to_value(&self) -> Value {
                Value::Int(i64::try_from(*self).unwrap_or(i64::MAX))
            }

            fn opt_type() -> OptType {
                OptType::Int { min: 0, max: i64::MAX }
            }
        }
    )+};
}

wide_uint_values!(u64, usize);

impl OptValue for f64 {
    /// Before normalization, Lua may supply an integer for a floating-point option.
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Num(n) => Some(*n),
            Value::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::Num(*self)
    }

    fn opt_type() -> OptType {
        OptType::Number {
            min: f64::MIN,
            max: f64::MAX,
        }
    }
}

impl OptValue for Arc<str> {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Str(s) => Some(Arc::clone(s)),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::Str(Arc::clone(self))
    }

    fn opt_type() -> OptType {
        OptType::Str
    }
}

impl<T: OptValue> OptValue for Option<T> {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Nil => Some(None),
            v => T::from_value(v).map(Some),
        }
    }

    fn to_value(&self) -> Value {
        self.as_ref().map_or(Value::Nil, T::to_value)
    }

    fn opt_type() -> OptType {
        OptType::Optional(Box::new(T::opt_type()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrFalse<T> {
    False,
    Value(T),
}

impl<T> OrFalse<T> {
    pub fn value(&self) -> Option<&T> {
        match self {
            OrFalse::False => None,
            OrFalse::Value(v) => Some(v),
        }
    }
}

impl<T: OptValue> OptValue for OrFalse<T> {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Bool(false) => Some(OrFalse::False),
            v => T::from_value(v).map(OrFalse::Value),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            OrFalse::False => Value::Bool(false),
            OrFalse::Value(v) => v.to_value(),
        }
    }

    fn opt_type() -> OptType {
        OptType::OrFalse(Box::new(T::opt_type()))
    }
}

pub const AUTO: &str = "auto";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auto<T> {
    Auto,
    Value(T),
}

impl<T: OptValue> OptValue for Auto<T> {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Str(s) if &**s == AUTO => Some(Auto::Auto),
            v => T::from_value(v).map(Auto::Value),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Auto::Auto => Value::Str(Arc::from(AUTO)),
            Auto::Value(v) => v.to_value(),
        }
    }

    fn opt_type() -> OptType {
        OptType::Auto(Box::new(T::opt_type()))
    }
}

impl<T: OptValue> OptValue for Vec<T> {
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::List(items) => items.iter().map(T::from_value).collect(),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::List(self.iter().map(T::to_value).collect::<Rc<[Value]>>())
    }

    fn opt_type() -> OptType {
        OptType::List(Box::new(T::opt_type()))
    }
}

impl<T: OptValue> OptValue for BTreeMap<Arc<str>, T> {
    /// An empty Lua table arrives as an empty list before normalization.
    fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::Map(map) => map
                .iter()
                .map(|(key, v)| Some((Arc::clone(key), T::from_value(v)?)))
                .collect(),
            Value::List(items) if items.is_empty() => Some(BTreeMap::new()),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        Value::Map(Rc::new(
            self.iter()
                .map(|(key, v)| (Arc::clone(key), v.to_value()))
                .collect(),
        ))
    }

    fn opt_type() -> OptType {
        OptType::Map(Box::new(T::opt_type()))
    }
}

/// An unregistered key reads its default.
pub struct Opt<T: OptValue> {
    pub name: &'static str,
    pub default: fn() -> T,
}

impl<T: OptValue> Clone for Opt<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: OptValue> Copy for Opt<T> {}

impl<T: OptValue> fmt::Debug for Opt<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Opt")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl<T: OptValue> Opt<T> {
    /// The id and owner are placeholders until [`Registrar::option`] assigns them.
    pub fn definition(self, doc: &str, scopes: ScopeMask) -> OptionDef {
        OptionDef {
            id: OptionId(0),
            name: Arc::from(self.name),
            ty: T::opt_type(),
            unit: IntUnit::Plain,
            default: DefaultValue::Value((self.default)().to_value()),
            doc: doc_text(doc),
            group: Arc::from(group_of(self.name)),
            scopes,
            apply: None,
            flags: OptFlags::empty(),
            owner: UnitId::default(),
        }
    }
}

fn doc_text(doc: &str) -> Arc<str> {
    let lines: Vec<&str> = doc
        .lines()
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect();
    Arc::from(lines.join("\n").trim_end())
}

pub fn group_of(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(group, _)| group)
}

pub fn option_label(name: &str) -> String {
    name.rsplit_once('.')
        .map_or(name, |(_, leaf)| leaf)
        .replace('_', " ")
}

/// The describe page lists the names in declaration order.
///
/// ```
/// ned_core::option_enum! {
///     /// Where a preview goes.
///     pub enum Place {
///         /// Right of the list.
///         Right = "right",
///         /// Nowhere.
///         Off = "off",
///     }
/// }
/// # fn main() {
/// use ned_core::option::OptValue;
/// assert_eq!(Place::Off.name(), "off");
/// assert_eq!(Place::from_value(&ned_core::Value::from("right")), Some(Place::Right));
/// # }
/// ```
#[macro_export]
macro_rules! option_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident {
            $( $(#[$variant_meta:meta])* $variant:ident = $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis enum $name {
            $( $(#[$variant_meta])* $variant ),+
        }

        impl $name {
            pub fn name(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }
        }

        impl $crate::option::OptValue for $name {
            fn from_value(v: &$crate::value::Value) -> Option<Self> {
                match v.as_str()? {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }

            fn to_value(&self) -> $crate::value::Value {
                $crate::value::Value::from(self.name())
            }

            fn opt_type() -> $crate::option::OptType {
                $crate::option::OptType::Enum(::std::sync::Arc::from([
                    $(::std::sync::Arc::<str>::from($text)),+
                ]))
            }
        }
    };
}

/// Invoke once per module because each invocation defines `install_options`.
/// Each declaration's doc comments supply the option's help text.
/// `validate` checks the normalized value before any changes in the batch become visible.
/// `apply` receives the new effective value, the old one and the scope. Errors roll back the change.
/// Registration evaluates the default, as does every read of an unregistered key or invalid value.
///
/// ```
/// use ned_core::option::OptType;
/// use ned_core::{RegisterError, Registrar};
///
/// ned_core::declare_options! {
///     /// Columns between tab stops.
///     pub TAB_WIDTH: u32 = "editing.tab_width", default 4, scopes GLOBAL | MODE | BUFFER,
///         type OptType::Int { min: 1, max: 16 };
///     /// Whether key hints list a prefix's bindings.
///     pub KEY_HINTS: bool = "keys.key_hints", default false, scopes GLOBAL, flags PERSIST;
/// }
///
/// /// The module's install hook.
/// fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
///     install_options(reg)
/// }
/// # fn main() {
/// #     assert_eq!(TAB_WIDTH.name, "editing.tab_width");
/// #     assert!(!(KEY_HINTS.default)());
/// #     let _ = install;
/// # }
/// ```
#[macro_export]
macro_rules! declare_options {
    ($(
        $(#[doc = $doc:literal])*
        $vis:vis $key:ident: $t:ty = $name:literal, default $default:expr,
            scopes $($scope:ident)|+
            $(, flags $($flag:ident)|+)?
            $(, type $ty:expr)?
            $(, unit $unit:ident)?
            $(, example $example:expr)?
            $(, validate $validate:expr)?
            $(, apply $apply:expr)?;
    )+) => {
        $(
            $(#[doc = $doc])*
            $vis const $key: $crate::option::Opt<$t> = {
                fn declared_default() -> $t {
                    $default
                }
                $crate::option::Opt { name: $name, default: declared_default }
            };
        )+

        pub(crate) fn install_options(
            reg: &mut $crate::registry::Registrar<'_>,
        ) -> ::core::result::Result<(), $crate::registry::RegisterError> {
            $(
                let def = $key.definition(
                    ::core::concat!($($doc, "\n"),*),
                    $crate::option::ScopeMask::empty() $(| $crate::option::ScopeMask::$scope)+,
                );
                $(
                    let def = $crate::option::OptionDef {
                        flags: $crate::option::OptFlags::empty() $(| $crate::option::OptFlags::$flag)+,
                        ..def
                    };
                )?
                $(
                    let def = $crate::option::OptionDef { ty: $ty, ..def };
                )?
                $(
                    let def = $crate::option::OptionDef {
                        unit: $crate::option::IntUnit::$unit,
                        ..def
                    };
                )?
                $(
                    let def = $crate::option::OptionDef {
                        apply: ::core::option::Option::Some($crate::value::Callback::Rust(
                            ::std::rc::Rc::new($apply),
                        )),
                        ..def
                    };
                )?
                let _id = reg.option(def)?;
                $(
                    $crate::option::store::set_validator(reg.editor(), _id, $validate);
                )?
                $(
                    let example: $t = $example;
                    $crate::option::store::set_example(
                        reg.editor(),
                        _id,
                        $crate::option::OptValue::to_value(&example),
                    );
                )?
            )+
            ::core::result::Result::Ok(())
        }
    };
}

/// Registration and rollback invalidate cached names. Rollback frees the name but keeps the id reserved.
pub(crate) fn register(reg: &mut Registrar<'_>, mut d: OptionDef) -> Result<OptionId, RegisterError> {
    if let DefaultValue::Value(default) = &mut d.default {
        let normalized = d.ty.normalize(std::mem::take(default));
        d.ty.check(&normalized).map_err(|message| {
            RegisterError::Invalid(Arc::from(format!("option `{}`: the default: {message}", d.name)))
        })?;
        *default = normalized;
    }
    let unit = reg.unit();
    let options = &mut reg.editor().reg.options;
    let id = options.next_id().ok_or_else(|| too_many("options"))?;
    d.id = id;
    d.owner = unit;
    let name = Arc::clone(&d.name);
    options
        .insert(Arc::clone(&name), d)
        .ok_or_else(|| RegisterError::Duplicate {
            what: "option",
            name: Arc::clone(&name),
        })?;
    super::store::invalidate(reg.editor());
    reg.record(move |cx| {
        let ed = cx.editor();
        ed.reg.options.forget(&name, id);
        super::store::invalidate(ed);
    });
    Ok(id)
}

/// Rollback leaves the id in the registry but frees its name for reuse.
pub fn live(ed: &Editor, id: OptionId) -> Option<&OptionDef> {
    ed.reg
        .options
        .get(id)
        .filter(|d| ed.reg.options.id(&d.name) == Some(id))
}

pub fn default_of(d: &OptionDef) -> Value {
    match &d.default {
        DefaultValue::Value(v) => v.clone(),
        DefaultValue::Computed(f) => d.ty.normalize(f()),
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(entries: &[(&str, Value)]) -> Value {
        let map: BTreeMap<Arc<str>, Value> = entries
            .iter()
            .map(|(key, v)| (Arc::from(*key), v.clone()))
            .collect();
        Value::Map(Rc::new(map))
    }

    #[test]
    fn an_empty_lua_table_is_an_empty_map_or_record() {
        let empty = Value::List(Rc::from([]));
        let proxies = OptType::Map(Box::new(OptType::Str));
        let font = OptType::Record(Arc::from([(Arc::from("size"), OptType::Str)]));
        for ty in [&proxies, &font] {
            assert!(ty.accepts(&empty));
            assert_eq!(ty.check(&empty), Ok(()));
            assert_eq!(ty.normalize(empty.clone()), table(&[]), "{}", ty.describe());
        }
        let optional = OptType::Optional(Box::new(proxies.clone()));
        assert_eq!(optional.normalize(empty.clone()), table(&[]));
        let nested = OptType::List(Box::new(proxies.clone()));
        assert_eq!(
            nested.normalize(Value::List(Rc::from([empty.clone()]))),
            Value::List(Rc::from([table(&[])]))
        );
        assert!(!proxies.accepts(&Value::List(Rc::from([Value::from("a")]))));
        assert!(
            OptType::List(Box::new(OptType::Str)).accepts(&empty),
            "still a list too"
        );
    }
}
