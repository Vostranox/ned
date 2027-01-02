// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Each ACP conversation has a thread buffer. The buffer can outlive the connection in `ned-acp`.

pub(crate) mod auth;
pub(crate) mod buffer;
mod checkpoint;
mod commands;
pub(crate) mod confirm;
pub(crate) mod draft;
pub(crate) mod elicitation;
mod form;
pub(crate) mod fs;
pub(crate) mod images;
mod input;
pub(crate) mod installer;
pub(crate) mod launch;
pub(crate) mod log_buffer;
pub(crate) mod markdown;
mod options;
pub(crate) mod permission;
pub(crate) mod preferences;
pub(crate) mod prompt;
mod render;
pub(crate) mod reply;
pub(crate) mod session;
pub(crate) mod sessions;
pub(crate) mod status;
pub(crate) mod trust;
mod visit;

use std::sync::Arc;

use ned_core::command::def::{CommandDef, Handler};
use ned_core::registry::{RegisterError, Registrar};
use rustc_hash::{FxHashMap, FxHashSet};

/// Disambiguate labels after escaping, since distinct names can look identical.
fn choice_labels<'a>(choices: impl Iterator<Item = (&'a str, &'a str, &'a str)>) -> Vec<Arc<str>> {
    let mut counts = FxHashMap::default();
    let choices: Vec<_> = choices
        .map(|(name, kind, id)| {
            let name = if name.trim().is_empty() { id } else { name };
            let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
            let name: Arc<str> = buffer::shown(&name).into();
            *counts.entry(Arc::clone(&name)).or_insert(0) += 1;
            (name, kind, id)
        })
        .collect();
    let mut labels: Vec<Arc<str>> = choices
        .into_iter()
        .map(|(name, kind, id)| {
            if counts[&name] == 1 {
                return name;
            }
            let detail = if kind.is_empty() {
                id.to_owned()
            } else {
                format!("{kind}, {id}")
            };
            format!("{name} ({})", buffer::first_line(&detail)).into()
        })
        .collect();
    // A supplied name can match a label even after adding the kind and id.
    let mut seen = FxHashSet::default();
    if labels.iter().any(|name| name.is_empty() || !seen.insert(name)) {
        for (index, name) in labels.iter_mut().enumerate() {
            *name = format!("{}. {name}", index + 1).into();
        }
    }
    labels
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(ned_core::redisplay::TrackVisibility(
        permission::visibility::observe,
    ));
    reg.background("agents.resize_commands", input::resize);
    launch::install(reg)?;
    input::install(reg)?;
    installer::register(reg)?;
    commands::install(reg)?;
    options::install(reg)?;
    confirm::install(reg);
    draft::install(reg);
    visit::install(reg)?;
    let commands: [(&str, &str, Handler); 4] = [
        (
            "agents.new_conversation",
            "Start a fresh conversation with this ACP agent in the same buffer. Keep the draft and attachments, folder, model, effort and mode. Use \\[agents.resume] to return to the old conversation if the agent lists saved sessions.",
            Handler::Async(|core, inv, _| {
                Box::pin(async move { sessions::new_conversation(&core, &inv).await })
            }),
        ),
        (
            "agents.acp_retry",
            "Reconnect in an ended ACP conversation buffer. Start a new conversation only when there is no saved session ID.",
            Handler::Async(|core, inv, _| {
                Box::pin(async move { sessions::retry(&core, &inv, inv.buffer).await })
            }),
        ),
        (
            "agents.acp_log",
            "Show the timing and names of messages exchanged with the current ACP agent. Run it again for what came since.",
            Handler::Async(|core, inv, _| Box::pin(log_buffer::command(core, inv))),
        ),
        (
            "agents.acp_forget_trust",
            "Forget that you let ACP agents work in this buffer's project or folder. The next start asks again.",
            Handler::Async(|core, inv, _| Box::pin(trust::forget_command(core, inv))),
        ),
    ];
    for (name, doc, handler) in commands {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn choice_labels_keep_the_scope_on_later_lines() {
        let labels = super::choice_labels(
            [
                ("Apply changes\n  This file", "allow_once", "one"),
                ("Apply changes\r\n\tEntire project", "allow_always", "all"),
            ]
            .into_iter(),
        );
        assert_eq!(&*labels[0], "Apply changes This file");
        assert_eq!(&*labels[1], "Apply changes Entire project");
    }
}
