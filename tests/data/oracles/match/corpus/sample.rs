//! Crate-level doc comment for the probe.
//! Second line of the crate doc.

use std::collections::HashMap;
use std::fmt::{self, Display};

/// A pane in the workspace.
///
/// Doc comments contain `code` and *markdown*.
#[derive(Debug, Clone, PartialEq)]
pub struct Pane<'a, T: Display> {
    pub id: u32,
    name: &'a str,
    payload: Option<T>,
}

pub enum Kind {
    Editor,
    Terminal { rows: u16, cols: u16 },
    Agent(String),
}

impl<'a, T: Display> Pane<'a, T> {
    pub fn new(id: u32, name: &'a str) -> Self {
        Self { id, name, payload: None }
    }

    /// Returns the label (café, 中文).
    pub fn label(&self) -> String {
        match &self.payload {
            Some(p) => format!("{}: {}", self.name, p),
            None => self.name.to_string(),
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Kind::Editor => "editor",
            Kind::Terminal { rows, .. } if *rows > 10 => "big-term",
            Kind::Terminal { .. } => "term",
            Kind::Agent(name) => name.as_str(),
        };
        write!(f, "{}", s)
    }
}

trait Shape {
    fn area(&self) -> f64;
    fn scaled(&self, k: f64) -> f64 {
        self.area() * k
    }
}

fn count_words(text: &str) -> HashMap<&str, usize> {
    let mut counts = HashMap::new();
    for word in text
        .split_whitespace()
        .filter(|w| !w.is_empty())
    {
        *counts.entry(word).or_insert(0) += 1;
    }
    counts
}

macro_rules! square {
    ($x:expr) => {
        $x * $x
    };
}

fn main() {
    let c = 'x';
    let q = '\'';
    let raw = r#"raw "string" (with parens)"#;
    let v: Vec<u8> = vec![1, 2, 3];
    let total = v.iter().map(|x| *x as u32).sum::<u32>()
        + square!(2);
    let closure = |a: i32, b: i32| -> i32 {
        a + b
    };
    if total > 3 && c != q {
        println!("{} {} {}", raw, total, closure(1, 2));
    } else {
        eprintln!("small");
    }
    let _unused = (1, "two", 3.0_f64);
    let lifetime_str: &'static str = "naïve";
}
