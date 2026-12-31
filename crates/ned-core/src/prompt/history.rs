// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Read history only on the first step that needs it so unused histories cost no copy.
//! Skip the newest entry in both directions when it matches the initial input.

use std::collections::HashSet;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::PromptId;
use ned_store::{HistoryValue, StoreService};

use crate::command::args::Args;
use crate::command::def::{CmdError, CmdResult};
use crate::command::invocation::Invocation;
use crate::cx::{AsyncCx, Cx};
use crate::redisplay::modeline::RunningActivity;
use crate::runtime::PendingMenuInput;

pub const FILES: &str = "file";
pub const BUFFERS: &str = "buffer";
pub const COMMANDS: &str = "command";
/// The history of text prompts whose spec names none.
pub const MINIBUFFER: &str = "minibuffer";
/// A text prompt whose spec names this history keeps none (passwords).
pub const NONE: &str = "";

/// The store skips a repeat of the newest entry but keeps older duplicates.
pub fn add(cx: &mut Cx<'_>, name: &str, value: &str) {
    cx.services()
        .store
        .history_add(name, ned_store::HistoryValue::now(value));
}

/// Move an existing entry to the front instead of keeping duplicates.
pub fn add_once(cx: &mut Cx<'_>, name: &str, value: &str) {
    add_once_to(&cx.services().store, name, value);
}

fn add_once_to(store: &StoreService, name: &str, value: &str) {
    if store
        .history(name)
        .iter()
        .skip(1)
        .any(|entry| *entry.value == *value)
    {
        store.history_remove(name, value);
    }
    store.history_add(name, HistoryValue::now(value));
}

pub fn entries(cx: &Cx<'_>, name: &str) -> Vec<Arc<str>> {
    cx.services()
        .store
        .history(name)
        .into_iter()
        .map(|entry| entry.value)
        .collect()
}

const BEGINNING: &str = "Beginning of history; no preceding item";
const END: &str = "End of history; no default available";

type Loaded = (HistoryView, Rc<[Arc<str>]>);
pub type HistoryLoader = Rc<dyn Fn(AsyncCx) -> LocalBoxFuture<'static, Result<Loaded, CmdError>>>;

pub type ViewFn = dyn Fn(&[HistoryValue]) -> Vec<Arc<str>>;

/// Maps the stored entries to the entries a prompt offers. Both lists are newest first.
#[derive(Clone)]
pub struct HistoryView(pub Rc<ViewFn>);

impl fmt::Debug for HistoryView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HistoryView")
    }
}

impl HistoryView {
    /// The view that offers each entry once, at its newest place. Compile uses [`add_once`] but
    /// its saved history may still contain older copies.
    pub fn each_once() -> HistoryView {
        let view: Rc<ViewFn> = Rc::new(|stored| {
            let mut seen: HashSet<Arc<str>> = HashSet::new();
            stored
                .iter()
                .map(|entry| Arc::clone(&entry.value))
                .filter(|value| seen.insert(Arc::clone(value)))
                .collect()
        });
        HistoryView(view)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct History {
    name: Arc<str>,
    view: Option<HistoryView>,
    entries: Option<Vec<Arc<str>>>,
    /// The entry shown: `None` for the prompt's own input.
    at: Option<usize>,
    own: Option<String>,
    /// Start at 1 when entry 0 repeats the prompt's own input, so the return trip skips it too.
    first: usize,
    /// The future history, in the order `prompt.history_next` offers it past the prompt's own input.
    future: Rc<[Arc<str>]>,
    ahead: Option<usize>,
}

impl History {
    pub(crate) fn new(name: Arc<str>) -> History {
        History {
            name,
            view: None,
            entries: None,
            at: None,
            own: None,
            first: 0,
            future: Rc::from([]),
            ahead: None,
        }
    }

    pub(crate) fn set_view(&mut self, view: Option<HistoryView>, future: Rc<[Arc<str>]>) {
        self.view = view;
        self.future = future;
        self.entries = None;
        self.at = None;
        self.ahead = None;
    }

    pub(crate) fn name(&self) -> Arc<str> {
        Arc::clone(&self.name)
    }

    pub(crate) fn read(&self, store: &StoreService) -> Vec<Arc<str>> {
        let all = store.history(&self.name);
        match &self.view {
            Some(view) => (view.0)(&all),
            None => all.into_iter().map(|entry| entry.value).collect(),
        }
    }

    pub(crate) fn step(
        &mut self,
        store: &StoreService,
        input: &str,
        older: bool,
    ) -> Result<String, &'static str> {
        if let Some(shown) = self.step_ahead(input, older) {
            return shown;
        }
        if self.entries.is_none() {
            self.entries = Some(self.read(store));
        }
        let entries = self.entries.as_deref().unwrap_or_default();
        let next = match (self.at, older) {
            (None, true) => Some(usize::from(
                entries.first().is_some_and(|newest| **newest == *input),
            )),
            (Some(at), true) => Some(at + 1),
            (Some(at), false) if at > self.first => Some(at - 1),
            (_, false) => None,
        };
        match next {
            Some(at) if at < entries.len() => {
                if self.at.is_none() {
                    self.own = Some(input.to_owned());
                    self.first = at;
                }
                self.at = Some(at);
                Ok(entries[at].to_string())
            }
            Some(_) => Err(BEGINNING),
            None if self.at.is_some() => {
                self.at = None;
                Ok(self.own.take().unwrap_or_default())
            }
            None => Err(END),
        }
    }

    /// Stop at the prompt's own input so `prompt.history_next_or_clear` can clear it.
    /// A walk already in the future history continues through it.
    pub(crate) fn step_newer_or_end(
        &mut self,
        store: &StoreService,
        input: &str,
    ) -> Result<String, &'static str> {
        if self.at.is_none() && self.ahead.is_none() {
            return Err(END);
        }
        let result = self.step(store, input, false);
        if result.is_err() {
            self.ahead = None;
            self.own = None;
        }
        result
    }

    fn step_ahead(&mut self, input: &str, older: bool) -> Option<Result<String, &'static str>> {
        let next = match (self.ahead, older) {
            (None, false) if self.at.is_none() && !self.future.is_empty() => {
                self.own = Some(input.to_owned());
                Some(0)
            }
            (None, _) => return None,
            (Some(0), true) => {
                self.ahead = None;
                return Some(Ok(self.own.take().unwrap_or_default()));
            }
            (Some(k), true) => Some(k - 1),
            (Some(k), false) if k + 1 < self.future.len() => Some(k + 1),
            (Some(_), false) => return Some(Err(END)),
        };
        self.ahead = next;
        next.map(|k| Ok(self.future[k].to_string()))
    }
}

/// Keep the first navigation and its dependent keys in order. In particular an
/// accept typed behind a failed lookup must not submit the unchanged input.
/// Release the returned keys only once the history entry or picker is in place.
pub async fn ready(
    core: &AsyncCx,
    inv: &Invocation,
    id: PromptId,
) -> Result<Option<Rc<PendingMenuInput>>, CmdError> {
    let Some(load) = core.read(|r| super::buffer::history_loader(r.editor(), id))? else {
        return Ok(None);
    };
    let keys = core.update(|cx| PendingMenuInput::begin(cx, inv))?;
    let notice = RunningActivity::begin(core, "prompt.history", "Waiting for command history".into())?;
    let loaded = notice
        .wait(inv, load(core.clone()))
        .await
        .and_then(|result| result);
    core.update(|cx| {
        if super::buffer::innermost(cx.editor(), inv.frame) != Some(id) {
            return Err(CmdError::Cancelled);
        }
        match loaded {
            Ok((view, future)) => {
                if !super::buffer::set_history_view(cx.editor(), id, Some(view), future) {
                    return Err(CmdError::Cancelled);
                }
                Ok(Some(keys))
            }
            Err(err) => {
                crate::command::kbd_macro::stop_replay(cx);
                keys.resume_text();
                Err(err)
            }
        }
    })?
}

pub(crate) fn previous(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    walk(core, inv, true)
}

pub(crate) fn next(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    walk(core, inv, false)
}

pub(crate) fn next_or_clear(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let id = super::buffer::prompt_of(cx.editor(), inv).ok_or_else(super::buffer::not_in_prompt)?;
    let input = super::buffer::walk_history(cx, id, History::step_newer_or_end).unwrap_or_default();
    set_input(cx, id, &input)
}

fn walk(core: AsyncCx, inv: Invocation, older: bool) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let id = core
            .read(|r| super::buffer::prompt_of(r.editor(), &inv))?
            .ok_or_else(super::buffer::not_in_prompt)?;
        let keys = ready(&core, &inv, id).await?;
        core.update(|cx| {
            let step = |walk: &mut History, store: &StoreService, input: &str| walk.step(store, input, older);
            match super::buffer::walk_history(cx, id, step) {
                Ok(input) => {
                    set_input(cx, id, &input)?;
                    if let Some(keys) = keys {
                        keys.opened();
                    }
                }
                Err(why) => {
                    super::buffer::tell(cx, id, why);
                    if let Some(keys) = keys {
                        keys.resume_text();
                    }
                }
            }
            Ok(())
        })?
    })
}

fn set_input(cx: &mut Cx<'_>, id: ned_base::PromptId, input: &str) -> CmdResult {
    let completer = cx.editor().reg.hooks.prompt_completer.clone();
    if completer.is_some_and(|c| c.set_whole_input(cx, id, input)) {
        return Ok(());
    }
    super::buffer::set_input(cx, id, input).map_err(|err| CmdError::user(err.to_string()))
}

#[cfg(test)]
mod tests {
    use ned_store::HistoryValue;

    use super::*;

    fn store_of(values: &[&str]) -> StoreService {
        let store = StoreService::in_memory();
        for value in values {
            store.history_add("t", HistoryValue::now(value));
        }
        store
    }

    #[test]
    fn a_view_reads_the_entries_and_the_future_comes_after_the_own_input() {
        let store = store_of(&["/p/src/a.rs", "/elsewhere/b.rs", "/p/c.rs"]);
        let mut walk = History::new(Arc::from("t"));
        let below = |all: &[HistoryValue]| {
            all.iter()
                .filter_map(|e| e.value.strip_prefix("/p/").map(Arc::from))
                .collect::<Vec<Arc<str>>>()
        };
        walk.set_view(
            Some(HistoryView(Rc::new(below))),
            Rc::from([Arc::from("at_point.rs")]),
        );
        assert_eq!(
            walk.read(&store),
            [Arc::<str>::from("c.rs"), Arc::from("src/a.rs")],
            "what the history picker lists"
        );
        assert_eq!(
            walk.step(&store, "x", true).as_deref(),
            Ok("c.rs"),
            "relative, newest first"
        );
        assert_eq!(
            walk.step(&store, "c.rs", true).as_deref(),
            Ok("src/a.rs"),
            "others left out"
        );
        assert_eq!(walk.step(&store, "src/a.rs", true), Err(BEGINNING));
        assert_eq!(walk.step(&store, "src/a.rs", false).as_deref(), Ok("c.rs"));
        assert_eq!(
            walk.step(&store, "c.rs", false).as_deref(),
            Ok("x"),
            "the own input"
        );
        assert_eq!(
            walk.step(&store, "x", false).as_deref(),
            Ok("at_point.rs"),
            "M-n past the own input: the future history"
        );
        assert_eq!(walk.step(&store, "at_point.rs", false), Err(END));
        assert_eq!(
            walk.step(&store, "at_point.rs", true).as_deref(),
            Ok("x"),
            "and back"
        );
        assert_eq!(walk.step(&store, "x", true).as_deref(), Ok("c.rs"));
    }
}
