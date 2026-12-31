// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Jobs use `EnvPolicy`'s startup snapshot. Apply the same child rules to inherited environments.
//! Change ned's environment only before a second thread starts. Restore the original
//! values for children unless the user has since overridden them.

pub mod login;
pub mod shell;

use std::ffi::{OsStr, OsString};
use std::process::Command;

use ned_base::{ErrorKind, Kinded};
use parking_lot::Mutex;

/// The last setting wins. On Windows, `Path` and `PATH` name the same variable.
pub fn var<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
    env.iter()
        .rev()
        .find(|(n, _)| same_name(n, OsStr::new(name)))
        .map(|(_, value)| value.as_os_str())
}

pub fn same_name(a: &OsStr, b: &OsStr) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// A map key for a variable name, with the same equality as [`same_name`].
/// Keep the original name for the child's environment.
pub fn name_key(name: &OsStr) -> OsString {
    if cfg!(windows) {
        name.to_ascii_uppercase()
    } else {
        name.to_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("the process runs other threads, so its environment cannot change safely")]
pub struct NotAlone;

impl Kinded for NotAlone {
    fn kind(&self) -> ErrorKind {
        ErrorKind::Conflict
    }
}

/// Fails without changing the environment if the thread count cannot be checked.
/// Only Linux checks it, via `/proc/self/task`.
pub fn set_before_threads(name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Result<(), NotAlone> {
    imp::set_before_threads(name.as_ref(), value.as_ref())
}

#[derive(Clone, Debug)]
struct ForItself {
    name: OsString,
    value: OsString,
    before: Option<OsString>,
}

static FOR_ITSELF: Mutex<Vec<ForItself>> = Mutex::new(Vec::new());

pub fn set_for_itself(name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Result<(), NotAlone> {
    let (name, value) = (name.as_ref(), value.as_ref());
    let before = std::env::var_os(name);
    set_before_threads(name, value)?;
    note_for_itself(name, value, before);
    Ok(())
}

/// Mark an inherited variable as private to this instance, so children never see it.
pub fn started_for_itself(name: impl AsRef<OsStr>) {
    let name = name.as_ref();
    if let Some(value) = std::env::var_os(name) {
        note_for_itself(name, &value, None);
    }
}

pub(crate) fn note_for_itself(name: &OsStr, value: &OsStr, before: Option<OsString>) {
    FOR_ITSELF.lock().push(ForItself {
        name: name.to_owned(),
        value: value.to_owned(),
        before,
    });
}

/// `None` means the child's environment needs no changes.
pub fn for_child(env: &[(OsString, OsString)]) -> Option<Vec<(OsString, OsString)>> {
    let own = FOR_ITSELF.lock();
    let ned_set = |(name, value): &(OsString, OsString)| {
        own.iter()
            .rev()
            .find(|o| same_name(&o.name, name))
            .filter(|o| o.value == *value)
    };
    if !env.iter().any(|pair| ned_set(pair).is_some()) {
        return None;
    }
    Some(
        env.iter()
            .filter_map(|pair| match ned_set(pair) {
                Some(o) => o.before.clone().map(|before| (pair.0.clone(), before)),
                None => Some(pair.clone()),
            })
            .collect(),
    )
}

/// Preserve variables explicitly set or removed on `command`.
pub fn for_child_command(command: &mut Command) {
    let own: Vec<ForItself> = FOR_ITSELF.lock().clone();
    for o in own.iter().rev() {
        let set_here = command.get_envs().any(|(name, _)| same_name(name, &o.name));
        if set_here || std::env::var_os(&o.name).as_ref() != Some(&o.value) {
            continue;
        }
        match &o.before {
            Some(before) => command.env(&o.name, before),
            None => command.env_remove(&o.name),
        };
    }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "std::env::set_var on a single thread")]
mod imp {
    use std::ffi::OsStr;

    use super::NotAlone;

    pub(super) fn set_before_threads(name: &OsStr, value: &OsStr) -> Result<(), NotAlone> {
        if !single_threaded() {
            return Err(NotAlone);
        }
        // SAFETY: the process has one thread, checked above, and only this thread could start another, so
        // nothing reads or writes the environment meanwhile (`set_var`'s precondition).
        unsafe { std::env::set_var(name, value) };
        Ok(())
    }

    fn single_threaded() -> bool {
        std::fs::read_dir("/proc/self/task").is_ok_and(one_task)
    }

    fn one_task<T>(mut tasks: impl Iterator<Item = std::io::Result<T>>) -> bool {
        matches!(tasks.next(), Some(Ok(_))) && tasks.next().is_none()
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::ffi::OsStr;

    use super::NotAlone;

    pub(super) fn set_before_threads(_name: &OsStr, _value: &OsStr) -> Result<(), NotAlone> {
        Err(NotAlone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_gets_what_ned_set_for_itself_as_it_was_and_the_users_value_as_it_is() {
        note_for_itself(OsStr::new("NED_TEST_FOR_ITSELF_UNSET"), OsStr::new("ned"), None);
        note_for_itself(
            OsStr::new("NED_TEST_FOR_ITSELF_BEFORE"),
            OsStr::new("ned"),
            Some(OsString::from("users")),
        );
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            pairs
                .iter()
                .map(|(n, v)| (OsString::from(n), OsString::from(v)))
                .collect()
        };
        let env = pairs(&[
            ("PATH", "/bin"),
            ("NED_TEST_FOR_ITSELF_UNSET", "ned"),
            ("NED_TEST_FOR_ITSELF_BEFORE", "ned"),
        ]);
        assert_eq!(
            for_child(&env),
            Some(pairs(&[
                ("PATH", "/bin"),
                ("NED_TEST_FOR_ITSELF_BEFORE", "users")
            ]))
        );
        let users = pairs(&[("NED_TEST_FOR_ITSELF_UNSET", "mine")]);
        assert_eq!(for_child(&users), None);
    }
}
