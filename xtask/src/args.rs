// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use anyhow::Result;

use crate::report::usage;

#[derive(Debug)]
pub struct Args {
    /// Keep original positions so consuming an argument never joins an option to a new value.
    items: Vec<(usize, String)>,
    tail: Option<Vec<String>>,
}

impl Args {
    pub fn new(mut items: Vec<String>) -> Self {
        let tail = items.iter().position(|a| a == "--").map(|at| {
            let mut tail = items.split_off(at);
            tail.remove(0);
            tail
        });
        Self {
            items: items.into_iter().enumerate().collect(),
            tail,
        }
    }

    pub fn subcommand(&mut self) -> Option<String> {
        if self.items.first().is_some_and(|(_, a)| !a.starts_with('-')) {
            Some(self.items.remove(0).1)
        } else {
            None
        }
    }

    pub fn flag(&mut self, name: &str) -> bool {
        let flag = format!("--{name}");
        match self.items.iter().position(|(_, a)| *a == flag) {
            Some(at) => {
                self.items.remove(at);
                true
            }
            None => false,
        }
    }

    /// Removes `--name VALUE` or `--name=VALUE` and returns the value.
    pub fn value(&mut self, name: &str) -> Result<Option<String>> {
        let flag = format!("--{name}");
        let prefix = format!("--{name}=");
        if let Some(at) = self.items.iter().position(|(_, a)| a.starts_with(&prefix)) {
            let (_, item) = self.items.remove(at);
            return Ok(Some(item[prefix.len()..].to_owned()));
        }
        let Some(at) = self.items.iter().position(|(_, a)| *a == flag) else {
            return Ok(None);
        };
        let adjacent = self
            .items
            .get(at + 1)
            .is_some_and(|(next, a)| *next == self.items[at].0 + 1 && !a.starts_with("--"));
        if !adjacent {
            return Err(usage(format!("{flag} needs a value")));
        }
        let (_, value) = self.items.remove(at + 1);
        self.items.remove(at);
        Ok(Some(value))
    }

    /// The arguments after `--` (empty when there was no `--`).
    pub fn tail(&mut self) -> Vec<String> {
        self.tail.take().unwrap_or_default()
    }

    /// Rejects unconsumed options and an unexpected `--` tail.
    pub fn positionals(self) -> Result<Vec<String>> {
        if let Some((_, option)) = self.items.iter().find(|(_, a)| a.starts_with('-')) {
            return Err(usage(format!("unknown option `{option}`")));
        }
        if self.tail.is_some() {
            return Err(usage("this command takes no arguments after `--`"));
        }
        Ok(self.items.into_iter().map(|(_, a)| a).collect())
    }

    pub fn finish(self) -> Result<()> {
        match self.positionals()?.first() {
            Some(extra) => Err(usage(format!("unexpected argument `{extra}`"))),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Args {
        Args::new(items.iter().map(|s| (*s).to_owned()).collect())
    }

    #[test]
    fn flags_values_positionals_and_tail() {
        let mut a = args(&[
            "golden",
            "--list",
            "--package=ned-layout",
            "layout",
            "--",
            "-x",
            "y",
        ]);
        assert_eq!(a.subcommand().as_deref(), Some("golden"));
        assert!(a.flag("list"));
        assert!(!a.flag("full"));
        assert_eq!(a.value("package").unwrap().as_deref(), Some("ned-layout"));
        assert_eq!(a.tail(), ["-x", "y"]);
        assert_eq!(a.positionals().unwrap(), ["layout"]);

        let mut a = args(&["--jobs", "1"]);
        assert_eq!(a.value("jobs").unwrap().as_deref(), Some("1"));
        a.finish().unwrap();
    }
}
