// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Batch owner and group lookups per host. Local name services can block, so use the I/O pool.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use ned_base::{CancelToken, CpuPool, Prio};
use ned_platform::fs::ssh::RemoteName;
use ned_platform::fs::{Owner, Stat, Vfs};
use ned_platform::users;
use rustc_hash::{FxHashMap, FxHashSet};

/// Names by id; `None` for an id the database does not know.
type Names = FxHashMap<u32, Option<Arc<str>>>;

/// The empty key denotes the local machine.
static KNOWN: LazyLock<Mutex<FxHashMap<String, Arc<Owners>>>> = LazyLock::new(Mutex::default);

/// A panic leaves the map intact, so a poisoned lock is usable.
fn known() -> MutexGuard<'static, FxHashMap<String, Arc<Owners>>> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Owners {
    users: Names,
    groups: Names,
    /// Windows account and group names by security identifier.
    accounts: FxHashMap<Arc<str>, Option<Arc<str>>>,
}

impl Owners {
    pub fn user(&self, uid: u32) -> Option<&str> {
        self.users.get(&uid)?.as_deref()
    }

    pub fn group(&self, gid: u32) -> Option<&str> {
        self.groups.get(&gid)?.as_deref()
    }

    pub fn owner_of(&self, owner: &Owner) -> Option<String> {
        match owner {
            Owner::Unix { uid, .. } => self.user(*uid).map(str::to_owned),
            Owner::Sid { user, .. } => Some(self.account(user)),
            Owner::Unknown => None,
        }
    }

    pub fn group_of(&self, owner: &Owner) -> Option<String> {
        match owner {
            Owner::Unix { gid, .. } => self.group(*gid).map(str::to_owned),
            Owner::Sid { group, .. } => group.as_deref().map(|g| self.account(g)),
            Owner::Unknown => None,
        }
    }

    fn account(&self, sid: &str) -> String {
        self.accounts
            .get(sid)
            .and_then(Option::as_deref)
            .unwrap_or(sid)
            .to_owned()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Ids {
    uids: FxHashSet<u32>,
    gids: FxHashSet<u32>,
    sids: FxHashSet<Arc<str>>,
}

impl Ids {
    pub fn add(&mut self, stat: &Stat) {
        match &stat.owner {
            Owner::Unix { uid, gid } => {
                self.uids.insert(*uid);
                self.gids.insert(*gid);
            }
            Owner::Sid { user, group } => {
                self.sids.insert(Arc::clone(user));
                self.sids.extend(group.iter().cloned());
            }
            Owner::Unknown => {}
        }
    }
}

fn host(path: &Path) -> String {
    RemoteName::parse(path).map(|n| n.prefix()).unwrap_or_default()
}

/// An export can span hosts whose numeric ids have unrelated meanings.
#[derive(Default)]
pub(crate) struct HostIds(FxHashMap<String, (PathBuf, Ids)>);

pub(crate) struct HostOwners(FxHashMap<String, Arc<Owners>>);

impl HostIds {
    pub fn at(&mut self, path: &Path) -> &mut Ids {
        &mut self
            .0
            .entry(host(path))
            .or_insert_with(|| (path.to_owned(), Ids::default()))
            .1
    }

    pub async fn resolve(self, cpu: &CpuPool, vfs: &dyn Vfs) -> HostOwners {
        let mut names = FxHashMap::default();
        for (key, (path, ids)) in self.0 {
            names.insert(key, owners(cpu, vfs, &path, ids).await);
        }
        HostOwners(names)
    }
}

impl HostOwners {
    pub fn at(&self, path: &Path) -> &Owners {
        static UNKNOWN: LazyLock<Owners> = LazyLock::new(Owners::default);
        match self.0.get(&host(path)) {
            Some(names) => names,
            None => &UNKNOWN,
        }
    }
}

/// Cache even unknown ids to avoid repeating lookups on every refresh.
pub(crate) async fn owners(cpu: &CpuPool, vfs: &dyn Vfs, dir: &Path, ids: Ids) -> Arc<Owners> {
    let host = host(dir);
    let asked = known().get(&host).cloned().unwrap_or_default();
    let uids: Vec<u32> = ids
        .uids
        .into_iter()
        .filter(|u| !asked.users.contains_key(u))
        .collect();
    let gids: Vec<u32> = ids
        .gids
        .into_iter()
        .filter(|g| !asked.groups.contains_key(g))
        .collect();
    let sids: Vec<Arc<str>> = ids
        .sids
        .into_iter()
        .filter(|s| !asked.accounts.contains_key(s))
        .collect();
    if uids.is_empty() && gids.is_empty() && sids.is_empty() {
        return asked;
    }
    if !host.is_empty() {
        let named = vfs.owner_names(dir, uids, gids).await;
        let (users, groups) = match named {
            Some(named) => (named.users, named.groups),
            // The host did not answer: the ids show as numbers, and are asked again next time.
            None => return asked,
        };
        let named = |(id, name): (u32, Option<String>)| (id, name.map(Arc::from));
        return remember(
            &host,
            users.into_iter().map(named),
            groups.into_iter().map(named),
            [],
        );
    }
    let found = cpu
        .run(Prio::Io, CancelToken::detached(), move |_| {
            let named = |name: Option<String>| name.map(Arc::from);
            let users: Vec<_> = uids
                .into_iter()
                .map(|u| (u, named(users::user_name(u))))
                .collect();
            let groups: Vec<_> = gids
                .into_iter()
                .map(|g| (g, named(users::group_name(g))))
                .collect();
            let accounts: Vec<_> = sids
                .into_iter()
                .map(|s| {
                    let name = named(users::account_name(&s));
                    (s, name)
                })
                .collect();
            (users, groups, accounts)
        })
        .await;
    let Ok((users, groups, accounts)) = found else {
        return asked;
    };
    remember(&host, users, groups, accounts)
}

fn remember(
    host: &str,
    users: impl IntoIterator<Item = (u32, Option<Arc<str>>)>,
    groups: impl IntoIterator<Item = (u32, Option<Arc<str>>)>,
    accounts: impl IntoIterator<Item = (Arc<str>, Option<Arc<str>>)>,
) -> Arc<Owners> {
    let mut known = known();
    let slot = known.entry(host.to_owned()).or_default();
    let mut next = Owners::clone(slot);
    next.users.extend(users);
    next.groups.extend(groups);
    next.accounts.extend(accounts);
    *slot = Arc::new(next);
    Arc::clone(slot)
}

#[cfg(test)]
mod tests {
    use futures_util::future::BoxFuture;
    use ned_base::PoolConfig;
    use ned_platform::fs::{Bytes, DirEntry, OwnerNames, SaveRequest, SavedFile};

    use super::*;

    struct Host(std::sync::atomic::AtomicUsize);

    impl Vfs for Host {
        fn read(&self, _: &Path) -> BoxFuture<'_, std::io::Result<Bytes>> {
            unreachable!()
        }
        fn stat(&self, _: &Path) -> BoxFuture<'_, std::io::Result<Stat>> {
            unreachable!()
        }
        fn list_dir(&self, _: &Path) -> BoxFuture<'_, std::io::Result<Vec<DirEntry>>> {
            unreachable!()
        }
        fn save(&self, _: &Path, _: Bytes, _: &SaveRequest) -> BoxFuture<'_, std::io::Result<SavedFile>> {
            unreachable!()
        }
        fn owner_names(
            &self,
            path: &Path,
            uids: Vec<u32>,
            gids: Vec<u32>,
        ) -> BoxFuture<'_, Option<OwnerNames>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let user = if path.starts_with("/ssh:second:/") {
                "other"
            } else {
                "hostuser"
            };
            let name = |id: u32| (id, (id == 1000).then(|| user.to_owned()));
            Box::pin(std::future::ready(Some(OwnerNames {
                users: uids.into_iter().map(name).collect(),
                groups: gids.into_iter().map(name).collect(),
            })))
        }
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "the test thread waits for the pool")]
    fn equal_ids_in_a_mixed_listing_are_resolved_per_host() {
        let cpu = CpuPool::new(PoolConfig {
            cpu_permits: 1,
            io_workers: 1,
        });
        let host = Host(std::sync::atomic::AtomicUsize::new(0));
        let mut ids = HostIds::default();
        let first = Path::new("/ssh:first:/a");
        let second = Path::new("/ssh:second:/b");
        for path in [first, second] {
            ids.at(path).add(&Stat {
                owner: Owner::Unix { uid: 1000, gid: 1000 },
                ..Stat::default()
            });
        }
        let names = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(ids.resolve(&cpu, &host));
        assert_eq!(names.at(first).user(1000), Some("hostuser"));
        assert_eq!(names.at(second).group(1000), Some("other"));
        let unknown = names.at(Path::new("/ssh:unlisted:/c"));
        assert_eq!(unknown.user(1000), None);
        assert_eq!(unknown.group(1000), None);
    }
}
