// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_core::registry::{RegisterError, Registrar};
use ned_match::FrecencyRanks;
use ned_store::schema::frecency::{FrecencyRecord, FrecencySnapshot};
use ned_store::{JournalState, StoreService};

use crate::source::{Category, Source};

// Each ranked picker clones the keys, including those restored from older journals.
fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 1024 && !key.contains(['\r', '\n'])
}

/// Restore recent picks and decaying frequencies as in `prescient.el`.
/// The journal starts with an optional snapshot followed by one record per pick.
#[derive(Clone, Debug, Default)]
pub struct Frecency(pub FrecencyRanks);

impl JournalState for Frecency {
    type Record = FrecencyRecord;
    const FILE: &'static str = "frecency.jsonl";

    fn apply(&mut self, record: FrecencyRecord) -> bool {
        if let Some(snapshot) = record.snapshot {
            self.0 = FrecencyRanks::restore(
                snapshot.history.into_iter().filter(|key| valid_key(key)),
                snapshot.freq.into_iter().filter(|(key, _)| valid_key(key)),
            );
        }
        if let Some(key) = record.pick.filter(|key| valid_key(key)) {
            self.0.remember(&key);
        }
        true
    }

    fn snapshot(&self) -> Vec<FrecencyRecord> {
        vec![FrecencyRecord {
            pick: None,
            snapshot: Some(FrecencySnapshot {
                history: self.0.history().to_vec(),
                freq: self
                    .0
                    .frequencies()
                    .map(|(key, frequency)| (key.to_owned(), frequency))
                    .collect(),
            }),
            t: 0,
        }]
    }

    fn live_records(&self) -> usize {
        1
    }
}

/// Prompts share one namespace. A pick boosts the same string in other prompts.
pub(crate) fn frecency_ranks(store: &StoreService) -> FrecencyRanks {
    store.journal::<Frecency>().read(|state| state.0.clone())
}

pub(crate) fn remember(store: &StoreService, source: &dyn Source, text: &str, file: bool) {
    // These rows carry clipboard contents, source lines or process arguments.
    if matches!(source.category(), Category::KillRing | Category::Location)
        || source.name() == crate::pickers::process::PROCESSES
    {
        return;
    }
    let key = key_of(text, file);
    if valid_key(key) {
        store.journal::<Frecency>().append(FrecencyRecord::pick(key));
    }
}

/// The history key for `text` is a file's last component (with its trailing `/`), otherwise `text`.
fn key_of(text: &str, file: bool) -> &str {
    if !file {
        return text;
    }
    let trimmed = text.strip_suffix('/').unwrap_or(text);
    match trimmed.rfind('/') {
        Some(at) => &text[at + 1..],
        None => text,
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_match::frecency::FREQUENCY_DECAY;

    use super::*;

    fn sorted<'a>(state: &FrecencyRanks, candidates: &[&'a str]) -> Vec<&'a str> {
        state
            .presort(candidates)
            .into_iter()
            .map(|k| candidates[k as usize])
            .collect()
    }

    #[test]
    fn only_short_single_line_names_from_rankable_sources_reach_the_journal() {
        use crate::source::fixed::StaticSource;

        let store = StoreService::in_memory();
        for (name, category) in [
            ("kill-ring", Category::KillRing),
            ("grep", Category::Location),
            ("processes", Category::Text),
        ] {
            remember(&store, &StaticSource::new(name, category, vec![]), name, false);
        }
        let files = StaticSource::new("files", Category::File, vec![]);
        for text in ["two\nlines", "a\rb", &"x".repeat(1025), "src/main.rs"] {
            remember(&store, &files, text, true);
        }
        assert_eq!(frecency_ranks(&store).history(), ["main.rs"]);
    }

    #[test]
    fn replayed_picks_sort_as_the_session_does_and_survive_a_snapshot() {
        let mut journal = Frecency::default();
        let mut session = FrecencyRanks::new();
        for key in ["init.el", "README.md", "init.el", "x"] {
            journal.apply(FrecencyRecord::pick(key));
            session.remember(key);
        }
        assert_eq!(journal.0.position("x"), 0);
        assert_eq!(journal.0.position("README.md"), 2);
        let init = FREQUENCY_DECAY.powi(4) + FREQUENCY_DECAY.powi(2);
        assert!((journal.0.frequency("init.el") - init).abs() < 1e-12);
        let keys = ["README.md", "zz", "init.el", "x"];
        assert_eq!(sorted(&journal.0, &keys), ["x", "init.el", "README.md", "zz"]);
        assert_eq!(sorted(&journal.0, &keys), sorted(&session, &keys));

        let mut rebuilt = Frecency::default();
        for record in journal.snapshot() {
            rebuilt.apply(record);
        }
        assert_eq!(sorted(&rebuilt.0, &keys), sorted(&journal.0, &keys));
    }
}
