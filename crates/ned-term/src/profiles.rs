// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Foreground programs can take over key handling or receive selected chords in char state.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, ViewId};
use ned_core::event::kinds::EventKind;
use ned_core::keymap::map::{self, Predicate};
use ned_core::keymap::resolve::KeyCtx;
use ned_core::option::{OptValue, opt};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{TaskHandle, TaskScope};
use ned_core::value::{Handle, Value};
use ned_core::{CmdError, CmdResult, Cx, Editor};
use ned_display::{Key, TermState, parse_keys};
use ned_vt::PromptKind;

use crate::manager::{self, Foreground};
use crate::record::TermEvent;
use crate::state;
use crate::text::on_terminals;

ned_core::declare_options! {
    /// Choose which programs receive unbound keys directly while they run in the foreground.
    /// List each program by file name. The terminal returns to char state when the program leaves
    /// the foreground. Use `\[terminal.passthrough_toggle]` to switch manually.
    pub PASSTHROUGH_PROGRAMS: Vec<Arc<str>> = "terminal.passthrough_programs",
        default ["vim", "nvim", "hx", "kak", "emacs", "nano", "htop", "btop"].map(Arc::from).to_vec(),
        scopes GLOBAL | PROJECT;
    /// Give a foreground program keys that ned normally handles in char state.
    /// Use one `PROGRAM KEY…` entry per program, naming it by file name. For example, with
    /// `ned-adv360`, `claude C-d C-s C-a C-e` passes four shortcuts through to Claude.
    /// With `emacs` these keys already reach the program. An empty list keeps the scheme's bindings.
    /// Entries with no keys or an invalid chord are refused.
    pub PROGRAM_KEYS: Vec<Arc<str>> = "terminal.program_keys", default Vec::new(), scopes GLOBAL | PROJECT,
        example example_keys(), apply apply_program_keys;
}

fn example_keys() -> Vec<Arc<str>> {
    vec![Arc::from("claude C-d C-s C-a C-e")]
}

/// Limit output-triggered foreground checks while forwarding chords.
/// A screen switch bypasses this interval.
const RECHECK: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Profile {
    pub(crate) passthrough: bool,
    pub(crate) forward: Vec<Key>,
}

pub(crate) fn profile_in(passthrough: &[Arc<str>], keys: &[Arc<str>], program: &str) -> Profile {
    let mut profile = Profile {
        passthrough: passthrough.iter().any(|p| **p == *program),
        forward: Vec::new(),
    };
    for entry in keys {
        let mut words = entry.split_whitespace();
        if words.next() == Some(program) {
            let chords = words.filter_map(|word| parse_keys(word).ok()?.keys().first().copied());
            profile.forward.extend(chords);
        }
    }
    profile
}

fn entry_error(entry: &str) -> Option<String> {
    let mut words = entry.split_whitespace();
    let Some(program) = words.next() else {
        return Some("an entry names no program".to_owned());
    };
    let mut chords = 0;
    for word in words {
        match parse_keys(word) {
            Ok(keys) if keys.keys().len() == 1 => chords += 1,
            _ => return Some(format!("`{word}` of `{entry}` is not one chord")),
        }
    }
    (chords == 0).then(|| format!("`{program}` names no chord"))
}

fn apply_program_keys(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let entries = args
        .first()
        .and_then(Vec::<Arc<str>>::from_value)
        .unwrap_or_default();
    if let Some(error) = entries.iter().find_map(|entry| entry_error(entry)) {
        return Err(CmdError::user(format!("terminal.program_keys: {error}")));
    }
    refresh_profiles(cx.editor());
    Ok(Value::Nil)
}

fn profile_of(ed: &Editor, b: BufferId, program: &str) -> Profile {
    let passthrough = opt(ed, PASSTHROUGH_PROGRAMS, b, ViewId::default());
    let keys = opt(ed, PROGRAM_KEYS, b, ViewId::default());
    profile_in(&passthrough, &keys, program)
}

fn refresh_profiles(ed: &mut Editor) {
    let Some(watches) = ed.ext.get::<Watches>() else {
        return;
    };
    let programs: Vec<_> = watches
        .0
        .iter()
        .filter_map(|(&b, watch)| {
            let (_, program) = watch.program.as_ref()?;
            Some((b, Arc::clone(program)))
        })
        .collect();
    for (b, program) in programs {
        let profile = profile_of(ed, b, &program);
        if let Some(watch) = watches_mut(ed).get_mut(&b) {
            watch.profile = profile;
        }
    }
}

#[derive(Debug, Default)]
struct Watch {
    program: Option<(u32, Arc<str>)>,
    /// Keep option parsing out of key lookup.
    profile: Profile,
    /// Keep the PID after a manual toggle to prevent re-entry during the same run.
    entered_for: Option<u32>,
    alt: bool,
    reading: Option<TaskHandle>,
    /// A screen or prompt change overtook the read.
    again: bool,
    read_at: Option<Instant>,
    /// Compare Live's sample with our own query on the same real clock.
    queried_at: Option<Instant>,
    later: Option<TaskHandle>,
}

impl Watch {
    fn request(&mut self) -> bool {
        if let Some(timer) = self.later.take() {
            timer.cancel();
        }
        if self.reading.is_some() {
            self.again = true;
            return false;
        }
        true
    }

    fn finish(&mut self) -> bool {
        self.reading = None;
        std::mem::take(&mut self.again)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        for task in self.reading.iter().chain(&self.later) {
            task.cancel();
        }
    }
}

#[derive(Default)]
struct Watches(HashMap<BufferId, Watch>);

pub(crate) fn began(cx: &mut Cx<'_>, b: BufferId, first: bool) -> CmdResult {
    watches_mut(cx.editor()).insert(b, Watch::default());
    if first {
        manager::subscribe(cx, b, Rc::new(heard))?;
    }
    Ok(())
}

fn killed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    if let Some(Value::Handle(Handle::Buffer(b))) = args.first()
        && let Some(watches) = cx.editor().ext.get_mut::<Watches>()
    {
        watches.0.remove(b);
    }
    Ok(Value::Nil)
}

fn heard(cx: &mut Cx<'_>, b: BufferId, event: &TermEvent) {
    let read = match event {
        TermEvent::Output { .. } => screen_switched(cx, b) || recheck_due(cx, b),
        TermEvent::Prompt(mark) => matches!(mark.kind, PromptKind::OutputStart | PromptKind::PromptStart),
        TermEvent::Exited(_) => {
            if let Some(watch) = watches_mut(cx.editor()).get_mut(&b) {
                *watch = Watch::default();
            }
            name_program(cx.editor(), b, None);
            false
        }
        _ => false,
    };
    if read {
        read_foreground(cx, b);
    }
}

fn watches_mut(ed: &mut Editor) -> &mut HashMap<BufferId, Watch> {
    &mut ed.ext.get_or_default::<Watches>().0
}

/// A short screen switch can fall between two output events. Only the
/// state announced to the core can safely start or stop a display clock.
pub(crate) fn alternate_screen(ed: &Editor, b: BufferId) -> bool {
    ed.ext
        .get::<Watches>()
        .and_then(|w| w.0.get(&b))
        .is_some_and(|watch| watch.alt)
}

fn screen_switched(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let Some(alt) = manager::terminal(cx.editor(), b).map(|t| t.modes().load().alt_screen) else {
        return false;
    };
    let Some(watch) = watches_mut(cx.editor()).get_mut(&b) else {
        return false;
    };
    let switched = watch.alt != alt;
    watch.alt = alt;
    if switched {
        ned_core::buffer::state::state_changed(cx);
    }
    switched
}

fn watches_programs(ed: &Editor, b: BufferId) -> bool {
    !opt(ed, PROGRAM_KEYS, b, ViewId::default()).is_empty()
        || !opt(ed, PASSTHROUGH_PROGRAMS, b, ViewId::default()).is_empty()
}

/// Schedule a foreground check even if no more output arrives.
fn recheck_due(cx: &mut Cx<'_>, b: BufferId) -> bool {
    let now = cx.services().clock.now();
    let ed = cx.editor();
    if !watches_programs(ed, b) {
        return false;
    }
    let Some(watch) = watches_mut(ed).get_mut(&b) else {
        return false;
    };
    let left = match watch.read_at {
        _ if watch.reading.is_some() => RECHECK,
        Some(at) => RECHECK.saturating_sub(now.saturating_duration_since(at)),
        None => Duration::ZERO,
    };
    if left.is_zero() {
        return true;
    }
    if watch.later.is_some() {
        return false;
    }
    let timer = cx.spawn(TaskScope::Detached, "terminal.foreground_later", move |core| {
        Box::pin(async move {
            core.sleep_until(now + left).await;
            let _ = core.update(|cx| {
                if let Some(watch) = watches_mut(cx.editor()).get_mut(&b) {
                    watch.later = None;
                }
                if watches_programs(cx.editor(), b) {
                    read_foreground(cx, b);
                }
            });
        })
    });
    if let Some(watch) = watches_mut(cx.editor()).get_mut(&b) {
        watch.later = Some(timer);
    }
    false
}

/// The PTY can echo a command before the shell starts it. A quiet program
/// may only show up in Live's next foreground sample.
pub(crate) fn observe_program(cx: &mut Cx<'_>, b: BufferId, job: &Foreground, sampled: Instant) {
    // On Windows Live identifies a launcher, while key handling follows its newest descendant.
    if ned_platform::RUNNING_ON_WINDOWS && !job.argv.is_empty() {
        return;
    }
    let Some(reader) = job.program_argv().first() else {
        return;
    };
    let ed = cx.editor();
    let Some(watch) = ed.ext.get::<Watches>().and_then(|w| w.0.get(&b)) else {
        return;
    };
    let name = manager::program_name(reader);
    let current = watch.program.as_ref().map(|(pid, name)| (*pid, name.as_ref()));
    if watch.reading.is_some()
        || watch.queried_at.is_some_and(|at| at > sampled)
        || current == Some((job.pid, name.as_str()))
    {
        return;
    }
    if job.argv.is_empty() {
        // A pipeline reader can outlive its producer. Verify it before entering passthrough.
        if profile_of(ed, b, &name).passthrough {
            read_foreground(cx, b);
        }
    } else {
        set_program(cx, b, Some((job.pid, name.into())));
    }
}

pub(crate) fn read_foreground(cx: &mut Cx<'_>, b: BufferId) {
    let Ok(shared) = manager::live(cx.editor(), b) else {
        return;
    };
    let Some(watch) = watches_mut(cx.editor()).get_mut(&b) else {
        return;
    };
    if !watch.request() {
        return;
    }
    watch.queried_at = Some(Instant::now());
    let task = cx.spawn(TaskScope::Detached, "terminal.foreground", move |core| {
        Box::pin(async move {
            let found = manager::foreground(&core, b).await.unwrap_or_default();
            // An outstanding editor borrow can prevent the update.
            let _ = core.update(|cx| {
                // A late read must not consume a pending check for a restarted program.
                if manager::buffer_of(cx.editor(), &shared) != Some(b) || shared.exited() {
                    return;
                }
                let Some(watch) = watches_mut(cx.editor()).get_mut(&b) else {
                    return;
                };
                if watch.finish() {
                    read_foreground(cx, b);
                } else {
                    foreground_read(cx, b, found);
                }
            });
        })
    });
    if let Some(watch) = watches_mut(cx.editor()).get_mut(&b) {
        watch.reading = Some(task);
    }
}

fn foreground_read(cx: &mut Cx<'_>, b: BufferId, found: Option<Foreground>) {
    let program = found.map(|fg| {
        let name = fg
            .program_argv()
            .first()
            .map(|p| manager::program_name(p))
            .filter(|name| !fg.argv.is_empty() || profile_of(cx.editor(), b, name).passthrough)
            .unwrap_or_default();
        (fg.pid, Arc::<str>::from(name))
    });
    let now = cx.services().clock.now();
    if let Some(watch) = watches_mut(cx.editor()).get_mut(&b) {
        watch.read_at = Some(now);
    }
    set_program(cx, b, program);
}

fn set_program(cx: &mut Cx<'_>, b: BufferId, program: Option<(u32, Arc<str>)>) {
    let ed = cx.editor();
    let profile = program
        .as_ref()
        .map(|(_, name)| profile_of(ed, b, name))
        .unwrap_or_default();
    let Some(watch) = watches_mut(ed).get_mut(&b) else {
        return;
    };
    watch.program = program;
    watch.profile = profile;
    apply_profile(cx, b);
}

/// Copy mode can outlast the foreground read. A remembered PID still honours a manual override.
pub(crate) fn apply_profile(cx: &mut Cx<'_>, b: BufferId) {
    let ed = cx.editor();
    let Some(watch) = ed.ext.get::<Watches>().and_then(|w| w.0.get(&b)) else {
        return;
    };
    let entered_for = watch.entered_for;
    let passthrough = watch.profile.passthrough;
    let program = watch.program.clone();
    let pid = program.as_ref().map(|(pid, _)| *pid);
    match state::of(ed, b) {
        Some(TermState::Char) if passthrough && entered_for != pid => {
            if state::set(cx, b, TermState::Passthrough).is_ok() {
                set_entered(cx.editor(), b, pid, program.map(|(_, name)| name));
            }
        }
        Some(TermState::Passthrough) if passthrough && entered_for.is_some() => {
            // exec can change the displayed name without changing the PID.
            // A manual toggle leaves the PID remembered but clears the name.
            if entered_for != pid || automatic_owner(ed, b).is_some() {
                set_entered(ed, b, pid, program.map(|(_, name)| name));
            }
        }
        Some(TermState::Passthrough) if !passthrough && entered_for.is_some() => {
            set_entered(cx.editor(), b, None, None);
            let _back = state::set(cx, b, TermState::Char);
        }
        _ if !passthrough => set_entered(cx.editor(), b, None, None),
        _ => {}
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeldBy(pub(crate) Arc<str>);

/// A manual toggle can leave a remembered PID without owning passthrough.
pub(crate) fn automatic_owner(ed: &Editor, b: BufferId) -> Option<u32> {
    ed.buffers.get(b)?.ext.get::<HeldBy>()?;
    ed.ext.get::<Watches>()?.0.get(&b)?.entered_for
}

/// The foreground may have changed while copy mode owned the keys.
pub(crate) fn resume_automatic(ed: &mut Editor, b: BufferId, owner: u32) -> TermState {
    let watch = ed.ext.get::<Watches>().and_then(|w| w.0.get(&b));
    if let Some(watch) = watch
        && watch.entered_for == Some(owner)
        && let Some((pid, program)) = &watch.program
        && *pid == owner
        && profile_of(ed, b, program).passthrough
    {
        name_program(ed, b, Some(Arc::clone(program)));
        TermState::Passthrough
    } else {
        TermState::Char
    }
}

fn set_entered(ed: &mut Editor, b: BufferId, pid: Option<u32>, program: Option<Arc<str>>) {
    if let Some(watch) = watches_mut(ed).get_mut(&b) {
        watch.entered_for = pid;
    }
    name_program(ed, b, program);
}

fn name_program(ed: &mut Editor, b: BufferId, program: Option<Arc<str>>) {
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    match program {
        Some(program) => drop(buffer.ext.insert(HeldBy(program))),
        None => drop(buffer.ext.remove::<HeldBy>()),
    }
}

fn command_post(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(Value::Handle(Handle::Buffer(b))) = args.first() else {
        return Ok(Value::Nil);
    };
    let b = *b;
    if state::of(ed, b) != Some(TermState::Passthrough) {
        name_program(ed, b, None);
    }
    Ok(Value::Nil)
}

fn program_keeps(k: &KeyCtx<'_>) -> bool {
    let Some(watch) = k.editor().ext.get::<Watches>().and_then(|w| w.0.get(&k.buffer())) else {
        return true;
    };
    k.keys()
        .last()
        .is_none_or(|chord| !watch.profile.forward.contains(chord))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    map::define_predicate(reg, "terminal.program_keeps", Predicate::Key(program_keeps))?;
    let takes = Predicate::Key(|k| !program_keeps(k));
    map::define_predicate(reg, "terminal.program_takes", takes)?;
    on_terminals(reg, EventKind::BufferKilled, true, killed);
    on_terminals(reg, EventKind::CommandPost, true, command_post);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_read_cannot_consume_a_restarted_programs_pending_screen_change() {
        let task = || TaskHandle::new(ned_base::TaskId::default(), ned_base::CancelToken::detached());
        let mut watch = Watch::default();
        let old = task();
        let timer = task();
        assert!(watch.request());
        watch.reading = Some(old.clone());
        watch.later = Some(timer.clone());
        watch = Watch::default();
        assert!(old.token().is_cancelled());
        assert!(timer.token().is_cancelled());
        assert!(watch.request());
        watch.reading = Some(task());
        assert!(!watch.request());
        assert!(!watch.request());
        assert!(watch.finish(), "the fresh run gets one more read");
        assert!(watch.request());
        watch.reading = Some(task());
        assert!(!watch.finish());
    }
}
