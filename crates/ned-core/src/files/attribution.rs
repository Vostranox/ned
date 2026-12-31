// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Attribute a disk change to the nearest claim within `CLAIM_WINDOW`, before or after the change.
//! Without a matching claim the change is external.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ned_base::{CallerId, SessionId};
use rustc_hash::FxHashMap;

use crate::editor::Editor;
use crate::registry::{RegisterError, Registrar};

pub const CLAIM_WINDOW: Duration = Duration::from_secs(2);

/// Keep twice the window so late watcher reports still find their claims.
const KEEP: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimant {
    Ned,
    Api(CallerId),
    Agent(SessionId),
    Git,
}

impl Claimant {
    pub fn label(self) -> &'static str {
        match self {
            Claimant::Ned => "ned",
            Claimant::Api(_) => "api",
            Claimant::Agent(_) => "agent",
            Claimant::Git => "git",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attribution {
    Claimed { by: Claimant, at: SystemTime },
    External,
}

impl Attribution {
    pub fn label(self) -> &'static str {
        match self {
            Attribution::Claimed { by, .. } => by.label(),
            Attribution::External => "external",
        }
    }
}

/// Prune in arrival order to avoid scanning every path on each claim during a git checkout.
#[derive(Debug, Default)]
struct Claims {
    by_path: FxHashMap<PathBuf, VecDeque<(Claimant, SystemTime)>>,
    order: VecDeque<(SystemTime, PathBuf)>,
}

impl Claims {
    /// Both queues use arrival order, so their oldest entries for a path correspond.
    fn prune(&mut self, now: SystemTime) {
        while let Some((at, _)) = self.order.front()
            && older_than(*at, now, KEEP)
        {
            let Some((_, path)) = self.order.pop_front() else {
                break;
            };
            if let Some(list) = self.by_path.get_mut(&path) {
                list.pop_front();
                if list.is_empty() {
                    self.by_path.remove(&path);
                }
            }
        }
    }
}

/// Paths are compared as given. Use the same absolute path as the buffer's `FileBinding`.
pub fn claim(ed: &mut Editor, path: &Path, by: Claimant, at: SystemTime) {
    let claims = ed.ext.get_or_default::<Claims>();
    claims.prune(at);
    claims
        .by_path
        .entry(path.to_path_buf())
        .or_default()
        .push_back((by, at));
    claims.order.push_back((at, path.to_path_buf()));
}

pub fn resolve(ed: &Editor, path: &Path, changed_at: SystemTime) -> Attribution {
    resolve_skipping(ed, path, changed_at, &[])
}

/// Exclude the buffer's own saves, which cannot account for the observed change.
pub(crate) fn resolve_skipping(
    ed: &Editor,
    path: &Path,
    changed_at: SystemTime,
    own: &[SystemTime],
) -> Attribution {
    let nearest = ed
        .ext
        .get::<Claims>()
        .and_then(|claims| claims.by_path.get(path))
        .into_iter()
        .flatten()
        .filter(|&&(by, at)| !(by == Claimant::Ned && own.contains(&at)))
        .map(|&(by, at)| (distance(at, changed_at), by, at))
        .filter(|&(gap, ..)| gap <= CLAIM_WINDOW)
        .min_by_key(|&(gap, ..)| gap);
    match nearest {
        Some((_, by, at)) => Attribution::Claimed { by, at },
        None => Attribution::External,
    }
}

fn distance(a: SystemTime, b: SystemTime) -> Duration {
    a.duration_since(b)
        .or_else(|_| b.duration_since(a))
        .unwrap_or_default()
}

fn older_than(t: SystemTime, now: SystemTime, keep: Duration) -> bool {
    now.duration_since(t).is_ok_and(|age| age > keep)
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use ned_display::RouteEpoch;

    use super::*;

    fn tenths(n: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000) + Duration::from_millis(n * 100)
    }

    #[test]
    fn a_buffer_s_own_saves_never_name_a_later_change() {
        let mut ed = Editor::new(RouteEpoch::new());
        let path = Path::new("/w/notes.txt");
        claim(&mut ed, path, Claimant::Ned, tenths(8));
        claim(&mut ed, path, Claimant::Ned, tenths(10));
        assert_eq!(
            resolve_skipping(&ed, path, tenths(15), &[tenths(8), tenths(10)]),
            Attribution::External
        );
        assert!(
            matches!(
                resolve_skipping(&ed, path, tenths(15), &[tenths(10)]),
                Attribution::Claimed {
                    by: Claimant::Ned,
                    ..
                }
            ),
            "another buffer's save of the file (or another ned writer) is named"
        );
    }
}
