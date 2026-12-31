// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::sync::Arc;

use ned_store::schema::menus::Menus;
use ned_store::{DocHandle, StoreService};

use crate::registry::{RegisterError, Registrar};

pub const DOCUMENT: &str = "menus";

fn document(store: &StoreService) -> DocHandle<Menus> {
    store.document::<Menus>(DOCUMENT)
}

fn strings(args: &[Arc<str>]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

fn shared(args: &[String]) -> Vec<Arc<str>> {
    args.iter().map(|a| Arc::from(a.as_str())).collect()
}

/// Request before the store loads or the first menu can see empty history.
pub fn preload(store: &StoreService) {
    document(store).get();
}

pub fn remember(store: &StoreService, menu: &str, args: &[Arc<str>]) {
    let args = strings(args);
    document(store).update(|m| m.remember(menu, args));
}

/// Newest first.
pub fn history(store: &StoreService, menu: &str) -> Vec<Vec<Arc<str>>> {
    document(store)
        .get()
        .menus
        .get(menu)
        .map(|m| m.history.iter().map(|set| shared(set)).collect())
        .unwrap_or_default()
}

pub fn saved(store: &StoreService, menu: &str) -> Option<Vec<Arc<str>>> {
    document(store)
        .get()
        .menus
        .get(menu)
        .and_then(|m| m.saved.as_deref().map(shared))
}

pub fn count_use(store: &StoreService, option: &str) {
    document(store).update(|m| m.count_use(option));
}

pub fn uses(store: &StoreService) -> std::collections::BTreeMap<String, u64> {
    document(store).get().uses.clone()
}

pub fn save(store: &StoreService, menu: &str, args: Option<&[Arc<str>]>) {
    let args = args.map(strings);
    document(store).update(|m| m.save(menu, args));
}

/// Keep the save timestamp so cleanup can't override a reset in another editor.
pub fn clean_saved(store: &StoreService, menu: &str, seen: &[Arc<str>], args: &[Arc<str>]) {
    let (seen, args) = (strings(seen), strings(args));
    document(store).update(|m| m.clean_saved(menu, &seen, args));
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<Arc<str>> {
        list.iter().map(|a| Arc::from(*a)).collect()
    }

    #[test]
    fn a_cleanup_on_open_never_wins_over_a_reset_made_elsewhere() {
        use ned_store::DocSchema;
        let store = StoreService::in_memory();
        save(&store, "git.commit", Some(&args(&["--all", "--gone"])));
        let mut reset_elsewhere = (*document(&store).get()).clone();
        reset_elsewhere.save("git.commit", None);
        clean_saved(
            &store,
            "git.commit",
            &args(&["--all", "--gone"]),
            &args(&["--all"]),
        );
        assert_eq!(saved(&store, "git.commit"), Some(args(&["--all"])));
        let mine = (*document(&store).get()).clone();
        for merged in [
            Menus::merge(mine.clone(), reset_elsewhere.clone()),
            Menus::merge(reset_elsewhere, mine),
        ] {
            assert_eq!(merged.menus["git.commit"].saved, None);
        }
    }
}
