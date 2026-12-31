// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::document::DocSchema;

pub const MENU_HISTORY_LIMIT: usize = 10;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuArgs {
    /// The argument sets used, newest first.
    #[serde(default)]
    pub history: Vec<Vec<String>>,
    /// The set saved as the menu's default.
    #[serde(default)]
    pub saved: Option<Vec<String>>,
    /// The last explicit save or reset. An untouched default has no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<SystemTime>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Menus {
    #[serde(default)]
    pub menus: BTreeMap<String, MenuArgs>,
    /// Settings menu changes per option, used to order rows.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub uses: BTreeMap<String, u64>,
}

impl Menus {
    pub fn remember(&mut self, menu: &str, args: Vec<String>) {
        let history = &mut self.menus.entry(menu.to_owned()).or_default().history;
        history.retain(|set| *set != args);
        history.insert(0, args);
        history.truncate(MENU_HISTORY_LIMIT);
    }

    pub fn save(&mut self, menu: &str, args: Option<Vec<String>>) {
        let menu = self.menus.entry(menu.to_owned()).or_default();
        let now = SystemTime::now();
        menu.saved_at = Some(match menu.saved_at {
            Some(last) if last >= now => last.checked_add(Duration::from_micros(1)).unwrap_or(last),
            _ => now,
        });
        menu.saved = args;
    }

    /// Keep the timestamp so cleanup cannot override another editor's explicit save or reset.
    pub fn clean_saved(&mut self, menu: &str, seen: &[String], args: Vec<String>) {
        if let Some(menu) = self.menus.get_mut(menu)
            && menu.saved.as_deref() == Some(seen)
        {
            menu.saved = Some(args);
        }
    }

    pub fn count_use(&mut self, option: &str) {
        let uses = self.uses.entry(option.to_owned()).or_default();
        *uses = uses.saturating_add(1);
    }
}

impl DocSchema for Menus {
    const FORMAT: &'static str = "ned.menus";
    const VERSION: u32 = 1;
    const SAVE_DELAY: Duration = Duration::from_secs(2);

    fn merge(mut mine: Self, theirs: Self) -> Self {
        for (option, uses) in theirs.uses {
            let mine = mine.uses.entry(option).or_default();
            *mine = (*mine).max(uses);
        }
        for (name, other) in theirs.menus {
            let menu = mine.menus.entry(name).or_default();
            for set in other.history {
                if !menu.history.contains(&set) {
                    menu.history.push(set);
                }
            }
            menu.history.truncate(MENU_HISTORY_LIMIT);
            let change = match (menu.saved_at, other.saved_at) {
                (None, None) => menu.saved.is_none(),
                (mine, theirs) => theirs > mine || (theirs == mine && other.saved.is_none()),
            };
            if change {
                menu.saved = other.saved;
                menu.saved_at = other.saved_at;
            }
        }
        mine
    }

    fn migrate(v: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        crate::migrate::from_value(v, from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn an_explicit_reset_only_yields_to_a_later_save() {
        let mut saved = Menus::default();
        saved.save("m", Some(args(&["--all"])));
        let mut reset = saved.clone();
        reset.save("m", None);
        for merged in [
            Menus::merge(reset.clone(), saved.clone()),
            Menus::merge(saved, reset.clone()),
        ] {
            assert!(merged.menus["m"].saved.is_none());
        }
        let mut later = reset.clone();
        later.save("m", Some(args(&["--verbose"])));
        assert_eq!(
            Menus::merge(reset, later).menus["m"].saved,
            Some(args(&["--verbose"]))
        );
    }
}
