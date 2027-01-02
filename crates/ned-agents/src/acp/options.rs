// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Apply startup settings one at a time before the first prompt. Each reply can replace
//! the available choices, including the efforts a model supports.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use agent_client_protocol_schema::v1::{
    SessionConfigId, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory as Category,
    SessionConfigOptionValue, SessionConfigSelectOption, SessionConfigSelectOptions, SessionModeId,
};
pub(super) use ned_acp::conn::option_category as category;
use ned_acp::conn::{Command, Ready};
use ned_base::SessionId;
use ned_complete::session::{pick_row, pick_row_with_default};
use ned_complete::source::Candidate;
use ned_core::command::args::cancellable;
use ned_core::command::def::{CmdResult, CommandDef, Handler};
use ned_core::command::invocation::Invocation;
use ned_core::keymap::describe::KeyNames;
use ned_core::lua_syntax::field_name;
use ned_core::option::literal::lua_value;
use ned_core::option::{OptType, OptValue};
use ned_core::prompt::Asker;
use ned_core::prompt::annotation::Field;
use ned_core::prompt::choice::trusts;
use ned_core::redisplay::modeline::WorkerActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use tokio::sync::oneshot;

use super::buffer::{self, first_line};
use super::preferences::{self, Preference};
use super::session::{self, Link, Phase};
use super::{prompt, sessions, status};
use crate::hub;
use crate::session::AgentState;

pub(super) type Defaults = BTreeMap<Arc<str>, SettingValue>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SettingValue {
    Id(Arc<str>),
    Bool(bool),
}

impl OptValue for SettingValue {
    fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Str(id) => Some(Self::Id(Arc::clone(id))),
            Value::Bool(on) => Some(Self::Bool(*on)),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Self::Id(id) => Value::Str(Arc::clone(id)),
            Self::Bool(on) => Value::Bool(*on),
        }
    }

    fn opt_type() -> OptType {
        OptType::Either(Box::new(OptType::Str), Box::new(OptType::Bool))
    }
}

impl SettingValue {
    fn toggle(&self) -> Option<bool> {
        match self {
            Self::Bool(on) => Some(*on),
            Self::Id(id) if &**id == "on" => Some(true),
            Self::Id(id) if &**id == "off" => Some(false),
            _ => None,
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Bool(true) => "true",
            Self::Bool(false) => "false",
        }
    }
}

struct Setting<'a> {
    id: &'a str,
    name: &'a str,
    category: Option<Category>,
    legacy_mode: bool,
    current: SettingValue,
    choices: Vec<Choice<'a>>,
}

struct Choice<'a> {
    value: SettingValue,
    name: &'a str,
    description: Option<&'a str>,
}

fn choice(option: &SessionConfigSelectOption) -> Choice<'_> {
    Choice {
        value: SettingValue::Id(Arc::clone(&option.value.0)),
        name: &option.name,
        description: option.description.as_deref(),
    }
}

fn setting(option: &SessionConfigOption) -> Option<Setting<'_>> {
    let (current, choices) = match &option.kind {
        SessionConfigKind::Select(select) => {
            let choices = match &select.options {
                SessionConfigSelectOptions::Ungrouped(items) => items.iter().map(choice).collect(),
                SessionConfigSelectOptions::Grouped(groups) => {
                    groups.iter().flat_map(|g| &g.options).map(choice).collect()
                }
                _ => return None,
            };
            (SettingValue::Id(Arc::clone(&select.current_value.0)), choices)
        }
        SessionConfigKind::Boolean(toggle) => {
            let choices = [false, true]
                .into_iter()
                .map(|on| Choice {
                    value: SettingValue::Bool(on),
                    name: if on { "On" } else { "Off" },
                    description: None,
                })
                .collect();
            (SettingValue::Bool(toggle.current_value), choices)
        }
        _ => return None,
    };
    Some(Setting {
        id: &option.id.0,
        name: &option.name,
        category: category(option),
        legacy_mode: false,
        current,
        choices,
    })
}

fn offered(ready: &Ready) -> Vec<Setting<'_>> {
    let options = ready.config_options.as_deref().unwrap_or_default();
    let mode = ned_acp::conn::mode_option(options).map(|option| &*option.id.0);
    let mut settings: Vec<_> = options
        .iter()
        .filter_map(setting)
        .map(|mut s| {
            // Other selectors such as approval_mode stay independently editable.
            if s.category == Some(Category::Mode) && mode != Some(s.id) {
                s.category = None;
            }
            s
        })
        .collect();
    // Some agents put the model in configOptions but still use session/set_mode.
    if let Some(modes) = &ready.modes
        && !modes.available_modes.is_empty()
        && !settings
            .iter()
            .any(|s| s.category == Some(Category::Mode) || s.id == "mode")
    {
        settings.push(Setting {
            id: "mode",
            name: "Mode",
            category: Some(Category::Mode),
            legacy_mode: true,
            current: SettingValue::Id(Arc::clone(&modes.current_mode_id.0)),
            choices: modes
                .available_modes
                .iter()
                .map(|mode| Choice {
                    value: SettingValue::Id(Arc::clone(&mode.id.0)),
                    name: &mode.name,
                    description: mode.description.as_deref(),
                })
                .collect(),
        });
    }
    settings
}

/// Carry the choices the agent reports, including changes made by a slash command.
pub(super) fn conversation_settings(ready: &Ready) -> impl Iterator<Item = Change> {
    offered(ready)
        .into_iter()
        .filter(|s| {
            matches!(
                s.category,
                Some(Category::Mode | Category::Model | Category::ThoughtLevel)
            )
        })
        .map(|s| s.change(&s.current, false))
}

fn offered_mode(ready: &Ready) -> Option<Setting<'_>> {
    offered(ready)
        .into_iter()
        .find(|s| s.category == Some(Category::Mode))
}

fn is_fast(id: &str) -> bool {
    matches!(id, "fast" | "fast-mode")
}

impl Setting<'_> {
    fn preference(&self) -> Option<Preference> {
        match (self.id, &self.category) {
            ("mode" | "agent", _) | (_, Some(Category::Mode)) => None,
            ("ultracode", _) => Some(Preference::Ultracode),
            (id, _) if is_fast(id) => Some(Preference::Fast),
            (_, Some(Category::Model)) => Some(Preference::Model),
            (_, Some(Category::ThoughtLevel)) => Some(Preference::Effort),
            _ => None,
        }
    }

    fn offered_value(&self, requested: &SettingValue) -> Option<&SettingValue> {
        let toggle = requested
            .toggle()
            .filter(|_| self.id == "ultracode" || is_fast(self.id));
        self.choices
            .iter()
            .map(|c| &c.value)
            .find(|&v| v == requested || toggle.is_some() && v.toggle() == toggle)
    }

    fn change(&self, value: &SettingValue, implicit: bool) -> Change {
        Change {
            key: Arc::from(self.id),
            value: value.clone(),
            mode: self.category == Some(Category::Mode),
            preference: self.preference(),
            implicit,
            model_applied: None,
        }
    }

    fn assignment(&self, value: &SettingValue) -> String {
        let key = field_name(self.id);
        let value = lua_value(&value.to_value());
        buffer::shown(&format!("{key} = {value}"))
    }

    fn current_name(&self) -> String {
        let name = self
            .choices
            .iter()
            .find(|choice| choice.value == self.current)
            .map_or_else(|| self.current.text(), |choice| choice.name);
        first_line(name)
    }
}

pub(super) fn status(link: &Link, out: &mut String) {
    let Some(ready) = link.ready.as_ref().filter(|_| link.phase == Phase::Ready) else {
        return;
    };
    let settings = offered(ready);
    if let Some(warning) = &link.mode_warning {
        let _ = writeln!(out, "{warning}");
    }
    let name = |kind| {
        settings
            .iter()
            .find(|s| s.category.as_ref() == Some(&kind))
            .map(Setting::current_name)
    };
    let mut values: Vec<_> = [Category::Model, Category::ThoughtLevel]
        .into_iter()
        .filter_map(name)
        .collect();
    for (kind, label) in [
        (Preference::Ultracode, "Ultracode"),
        (Preference::Fast, "Fast mode"),
    ] {
        if settings
            .iter()
            .any(|s| s.preference() == Some(kind) && s.current.toggle() == Some(true))
        {
            values.push(label.to_owned());
        }
    }
    values.extend(name(Category::Mode));
    if !values.is_empty() {
        let _ = writeln!(out, "{}", values.join(" · "));
    }
}

fn current(ed: &Editor, id: SessionId) -> Result<(&Ready, Option<&str>), CmdError> {
    let link = hub::acp_ref(ed, id).ok_or_else(|| CmdError::user("Choose an ACP agent"))?;
    if link.phase != Phase::Ready || link.turn.as_ref().is_some_and(|turn| turn.undelivered.is_some()) {
        return Err(CmdError::user("The agent is not ready"));
    }
    if link.turn.is_some() {
        return Err(CmdError::user(
            "Wait for the turn to end before changing settings",
        ));
    }
    // An asynchronous question can outlive its turn. A serial adapter may wait for the
    // answer before reading a setting, and the setting request could time out the session.
    if !link.forms.is_empty() {
        return Err(CmdError::user(
            "Answer or cancel the agent's question before changing settings",
        ));
    }
    if link.changing.is_some() {
        return Err(CmdError::user("The agent is still changing a setting"));
    }
    Ok((
        link.ready.as_ref().ok_or_else(hub::gone)?,
        link.mode_warning.as_deref(),
    ))
}

async fn change_setting(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = hub::target(&core, &inv).await?;
    let (ready, warning) = core.read(|r| {
        current(r.editor(), id).map(|(ready, warning)| (ready.clone(), warning.map(str::to_owned)))
    })??;
    let mut settings = offered(&ready);
    if warning.is_some() {
        settings.retain(|s| s.category != Some(Category::Mode) || !s.choices.is_empty());
    }
    let mut rows: Vec<_> = settings
        .iter()
        .map(|s| {
            Candidate::new(first_line(s.name)).with_fields(Arc::from([
                Field::value(s.current_name(), 0),
                Field::doc(s.assignment(&s.current)),
            ]))
        })
        .collect();
    if warning.is_some() && !settings.iter().any(|s| s.category == Some(Category::Mode)) {
        rows.push(Candidate::new("Reset mode").with_annotation("Use the agent's default"));
    }
    if rows.is_empty() {
        return Err(CmdError::user("The agent offers no settings"));
    }
    let index = pick_row(&core, Asker::of(&inv), "Change setting: ", rows).await?;
    let change = if let Some(setting) = settings.get(index) {
        Some((setting.id, pick_value(&core, Asker::of(&inv), setting).await?))
    } else {
        let question = "The agent offers no modes. Forget the saved mode and use the agent's default?";
        if !trusts(&core, Asker::of(&inv), question).await? {
            return Ok(());
        }
        None
    };
    core.update(|cx| {
        if current(cx.editor(), id)? != (&ready, warning.as_deref()) {
            return Err(CmdError::user("The agent's settings changed. Choose again."));
        }
        if let Some((key, value)) = change {
            return request(cx, id, key, &value, None);
        }
        sessions::forget_mode(cx, id);
        ned_core::session::record::changed(cx);
        status::refresh(cx, id);
        Ok(())
    })?
}

pub(super) struct ModelChoice {
    ready: Ready,
    key: String,
    value: SettingValue,
}

pub(super) async fn pick_model(core: &AsyncCx, id: SessionId, asker: Asker) -> Result<ModelChoice, CmdError> {
    let ready = core.read(|r| current(r.editor(), id).map(|(ready, _)| ready.clone()))??;
    let model = offered(&ready)
        .into_iter()
        .find(|s| s.preference() == Some(Preference::Model) && !s.choices.is_empty())
        .ok_or_else(|| CmdError::user("This agent offers no models for this conversation"))?;
    let value = pick_value(core, asker, &model).await?;
    let key = model.id.to_owned();
    Ok(ModelChoice { ready, key, value })
}

impl ModelChoice {
    pub(super) fn apply(self, cx: &mut Cx<'_>, id: SessionId) -> Result<oneshot::Receiver<Ready>, CmdError> {
        if current(cx.editor(), id)?.0 != &self.ready {
            return Err(CmdError::user("The agent's settings changed. Choose again."));
        }
        request(cx, id, &self.key, &self.value, None)?;
        let (notify, reply) = oneshot::channel();
        let link = hub::acp_link(cx.editor(), id).ok_or_else(hub::gone)?;
        if let Some(change) = &mut link.changing {
            change.model_applied = Some(notify);
        } else {
            // Selecting the current model needs no round trip.
            let _ = notify.send(self.ready);
        }
        Ok(reply)
    }
}

pub(super) async fn pick_effort(
    core: &AsyncCx,
    inv: &Invocation,
    id: SessionId,
    conn: u64,
    reply: oneshot::Receiver<Ready>,
) -> CmdResult {
    let Ok(ready) = cancellable(&inv.cancel, reply).await? else {
        // The session already reports a refused change or a disconnect.
        return Ok(());
    };
    let Some(effort) = offered(&ready)
        .into_iter()
        .find(|s| s.preference() == Some(Preference::Effort) && s.choices.len() > 1)
    else {
        return Ok(());
    };
    // A slow reply must not take focus from a new draft or another conversation.
    let still_here = |ed: &mut Editor| {
        ed.focused_frame() == Some(inv.frame)
            && ed.focused_view(inv.frame) == Some(inv.view)
            && ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer)
            && hub::session_in(ed, inv.buffer) == Some(id)
            && session::recipient(ed, id).is_some_and(|link| link.conn == conn)
            && current(ed, id).is_ok_and(|(now, _)| now == &ready)
            && buffer::prompt(ed, inv.buffer).as_deref() == Some("")
    };
    if !core.update(|cx| still_here(cx.editor()))? {
        return Ok(());
    }
    let value = pick_value(core, Asker::of(inv), &effort).await?;
    core.update(|cx| {
        if !still_here(cx.editor()) {
            return Err(CmdError::user("The conversation changed. Try again."));
        }
        request(cx, id, effort.id, &value, None)
    })?
}

async fn pick_value(core: &AsyncCx, asker: Asker, setting: &Setting<'_>) -> Result<SettingValue, CmdError> {
    if setting.choices.is_empty() {
        return Err(CmdError::user("The agent offers no values for this setting"));
    }
    let rows: Vec<_> = setting
        .choices
        .iter()
        .map(|choice| {
            let mut annotation = setting.assignment(&choice.value);
            if let Some(description) = choice.description {
                let _ = write!(annotation, " · {}", first_line(description));
            }
            Candidate::new(first_line(choice.name)).with_fields(Arc::from([Field::doc(annotation)]))
        })
        .collect();
    let current = setting.current_name();
    let title = format!("{} ({current}): ", first_line(setting.name));
    // Return can keep the current model to go straight to effort. Labels need not be unique.
    let default = (matches!(setting.preference(), Some(Preference::Model | Preference::Effort))
        && setting
            .choices
            .iter()
            .any(|choice| choice.value == setting.current)
        && rows.iter().filter(|row| *row.text == current).count() == 1)
        .then(|| Arc::from(current));
    let index = pick_row_with_default(core, asker, &title, rows, default).await?;
    Ok(setting.choices[index].value.clone())
}

// ACP has no flag for automatic approval. Cycle only through known presets for this agent,
// since the same id can grant different permissions elsewhere.
fn can_cycle(choice: &Choice<'_>) -> bool {
    matches!(
        (choice.value.text(), choice.name),
        ("ask", "Ask")
            | ("plan", "Plan")
            | ("code", "Code")
            | ("read-only", "Read-only")
            | ("workspace-write", "Workspace access")
            | ("agent", "Auto review")
    )
}

async fn next_mode(core: AsyncCx, inv: Invocation) -> CmdResult {
    let id = hub::target(&core, &inv).await?;
    let (ready, codex) = core.read(|r| {
        let ed = r.editor();
        (
            current(ed, id).map(|(ready, warning)| (ready.clone(), warning.map(str::to_owned))),
            hub::session_ref(ed, id).is_some_and(|s| &*s.kind == "codex"),
        )
    })?;
    let (ready, warning) = ready?;
    let Some(mode) = offered(&ready)
        .into_iter()
        .find(|s| s.category == Some(Category::Mode) && !s.choices.is_empty())
    else {
        core.update(|cx| cx.editor().message_literal("The agent offers no modes"))?;
        return Ok(());
    };
    let next = mode
        .choices
        .iter()
        .position(|c| c.value == mode.current)
        .map_or(0, |i| i + 1);
    if codex
        && let Some(choice) = mode
            .choices
            .iter()
            .cycle()
            .skip(next)
            .take(mode.choices.len())
            .find(|choice| choice.value != mode.current && can_cycle(choice))
    {
        return core.update(|cx| request(cx, id, mode.id, &choice.value, None))?;
    }
    let value = pick_value(&core, Asker::of(&inv), &mode).await?;
    core.update(|cx| {
        if current(cx.editor(), id)? != (&ready, warning.as_deref()) {
            return Err(CmdError::user("The agent's settings changed. Choose again."));
        }
        request(cx, id, mode.id, &value, None)
    })?
}

pub(super) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(CommandDef::anywhere(
        "agents.change_setting",
        "Choose a setting for the current ACP conversation, such as model, effort or mode. The agent supplies the choices.",
        Handler::Async(|core, inv, _| Box::pin(change_setting(core, inv))),
    ))?;
    reg.command(CommandDef::anywhere(
        "agents.next_mode",
        "Cycle through known Codex modes, skipping Full access. For other ACP agents or when there is no other known mode, choose from the modes the agent offers.",
        Handler::Async(|core, inv, _| Box::pin(next_mode(core, inv))),
    ))?;
    Ok(())
}

pub(super) struct Change {
    pub(super) key: Arc<str>,
    pub(super) value: SettingValue,
    pub(super) mode: bool,
    pub(super) preference: Option<Preference>,
    /// A stored preference may have expired. Only explicit settings report refusals.
    pub(super) implicit: bool,
    /// Only /model needs the choices returned with the confirmed model.
    pub(super) model_applied: Option<oneshot::Sender<Ready>>,
}

fn request(
    cx: &mut Cx<'_>,
    id: SessionId,
    key: &str,
    value: &SettingValue,
    preference: Option<Preference>,
) -> CmdResult {
    let ed = cx.editor();
    let link = hub::acp_ref(ed, id).ok_or_else(hub::gone)?;
    let ready = link.ready.as_ref().ok_or_else(hub::gone)?;
    let restoring_mode = link.phase == Phase::Starting && sessions::mode_key(ed, id).as_deref() == Some(key);
    let verify_only = restoring_mode && sessions::verify_mode(ed, id);
    let settings = offered(ready);
    let Some((setting, value)) = settings
        .iter()
        .find(|s| s.id == key)
        .filter(|s| !restoring_mode || s.category == Some(Category::Mode))
        .filter(|s| preference.is_none() || s.preference() == preference)
        .and_then(|s| s.offered_value(value).map(|v| (s, v)))
        // An unsolicited report can only be verified. A mismatch stops the queued prompt.
        .filter(|(s, v)| !verify_only || !ready.mode_conflict && s.current == **v)
    else {
        return Err(CmdError::user(format!(
            "{} does not offer {} = {}.",
            link.adapter.label,
            first_line(key),
            first_line(value.text())
        )));
    };
    let change = setting.change(value, preference.is_some());
    let confirm = change.mode && link.phase == Phase::Starting && ready.mode_conflict;
    if setting.current == *value && !confirm {
        let clear_warning = change.mode && link.mode_warning.is_some();
        confirmed(cx, id, change);
        if clear_warning {
            status::refresh(cx, id);
        }
        return Ok(());
    }
    if setting.legacy_mode {
        session::send(ed, id, Command::SetMode(SessionModeId::new(value.text())))?;
    } else {
        let value = match value {
            SettingValue::Id(id) => SessionConfigOptionValue::value_id(Arc::clone(id)),
            SettingValue::Bool(on) => SessionConfigOptionValue::boolean(*on),
        };
        let command = Command::SetOption {
            config_id: SessionConfigId::new(key),
            value,
        };
        session::send(ed, id, command)?;
    }
    let notice = (link.phase == Phase::Ready)
        .then(|| format!("{}: changing {}", link.adapter.label, first_line(setting.name)));
    let activity = notice.map(|text| WorkerActivity::begin(cx, text, None));
    let link = hub::acp_link(cx.editor(), id).ok_or_else(hub::gone)?;
    link.changing = Some(change);
    if activity.is_some() {
        link.activity = activity;
    }
    Ok(())
}

pub(super) fn start(cx: &mut Cx<'_>, id: SessionId, ready: Ready) {
    if let Some(link) = hub::acp_link(cx.editor(), id) {
        link.ready = Some(ready);
        session::set_phase(cx, id, Phase::Starting);
        defaults(cx, id);
    }
}

fn defaults(cx: &mut Cx<'_>, id: SessionId) {
    while !hub::was_killed(cx.editor(), id) {
        let saved_mode = sessions::mode_key(cx.editor(), id);
        let Some(link) = hub::acp_link(cx.editor(), id) else {
            return;
        };
        if link.changing.is_some() {
            return;
        }
        let options = link
            .ready
            .as_ref()
            .and_then(|ready| ready.config_options.as_deref())
            .unwrap_or_default();
        let key = |kind| {
            options
                .iter()
                .find(|s| category(s).as_ref() == Some(&kind))
                .map(|s| &*s.id.0)
        };
        let model = key(Category::Model).unwrap_or("model");
        let mode = saved_mode
            .as_deref()
            .or_else(|| ned_acp::conn::mode_option(options).map(|option| &*option.id.0))
            .unwrap_or("mode");
        let pending = &mut link.adapter.settings;
        if !pending.contains_key(model)
            && let Some((kind, (key, value))) = link.preferences.pop_first()
        {
            // An agent can keep an option id but drop the saved value.
            let _ = request(cx, id, &key, &value, Some(kind));
            continue;
        }
        // Restore the mode last so no later setting can reset it before the queued prompt.
        let next = pending.remove_entry(model).or_else(|| {
            let key = pending.keys().find(|&key| key.as_ref() != mode).cloned();
            pending.remove_entry(key.as_deref().unwrap_or(mode))
        });
        let Some((key, value)) = next else {
            sessions::snapshot_model_and_effort(cx, id);
            return session::ready(cx, id);
        };
        if let Err(err) = request(cx, id, &key, &value, None) {
            refused(cx, id, &key, &value, &err.to_string());
        }
    }
}

pub(super) fn replace(cx: &mut Cx<'_>, id: SessionId, list: Vec<SessionConfigOption>) {
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    let Some(ready) = &mut link.ready else { return };
    let previous = ready.config_options.replace(list).unwrap_or_default();
    if link.phase != Phase::Ready {
        return;
    }
    // An effort change can also turn off Ultracode.
    let mut changed = Vec::new();
    let settings = offered(ready);
    for s in &settings {
        if s.preference().is_some_and(|kind| !kind.per_agent())
            && link.changing.as_ref().is_none_or(|change| &*change.key != s.id)
            && let Some(old) = previous.iter().find(|o| &*o.id.0 == s.id).and_then(setting)
            && old.current != s.current
        {
            changed.push(s.change(&s.current, false));
        }
    }
    let current: Defaults = settings
        .into_iter()
        .map(|s| (Arc::from(s.id), s.current))
        .collect();
    sessions::reconcile(cx.editor(), id, &current);
    sessions::snapshot_model_and_effort(cx, id);
    preferences::reconcile(cx, id, &current);
    for change in changed {
        confirmed(cx, id, change);
    }
    save_mode(cx, id);
}

pub(super) fn mode_changed(cx: &mut Cx<'_>, id: SessionId, mode: SessionModeId) {
    if let Some(link) = hub::acp_link(cx.editor(), id)
        && let Some(ready) = &mut link.ready
    {
        ready.set_mode(mode);
        save_mode(cx, id);
    }
}

fn save_mode(cx: &mut Cx<'_>, id: SessionId) {
    let Some(mode) = hub::acp_ref(cx.editor(), id)
        .filter(|link| link.phase == Phase::Ready && link.mode_warning.is_none())
        .filter(|link| link.changing.as_ref().is_none_or(|change| !change.mode))
        .and_then(|link| link.ready.as_ref())
        .and_then(offered_mode)
    else {
        return;
    };
    let change = mode.change(&mode.current, false);
    sessions::reported_mode(cx, id, change);
}

fn refused(cx: &mut Cx<'_>, id: SessionId, key: &str, value: &SettingValue, why: &str) {
    let ed = cx.editor();
    let saved_mode = sessions::mode_key(ed, id).as_deref() == Some(key);
    let binding = KeyNames::here(ed).key("agents.change_setting");
    let Some(link) = hub::acp_link(ed, id) else { return };
    if saved_mode
        || key == "mode"
        || link
            .ready
            .as_ref()
            .and_then(offered_mode)
            .is_some_and(|mode| mode.id == key)
    {
        let action = if link.phase == Phase::Starting && saved_mode {
            "restore"
        } else {
            "set"
        };
        let requested = first_line(value.text());
        let warning =
            format!("Could not {action} mode {requested}. Use {binding} to choose or reset the mode.");
        link.mode_warning = Some(warning.clone());
        ed.message_literal(warning);
        sessions::refused_mode(cx, id, key, value);
        ned_core::session::record::changed(cx);
    } else {
        session::note(cx, id, &first_line(why));
    }
}

fn confirmed(cx: &mut Cx<'_>, id: SessionId, change: Change) {
    let chosen = hub::acp_ref(cx.editor(), id).is_some_and(|link| link.phase == Phase::Ready);
    if let Some(kind) = change.preference
        && (chosen || !kind.per_agent() && !change.implicit)
    {
        preferences::remember(cx, id, kind, &change);
    }
    sessions::remember(cx, id, change);
}

pub(super) fn applied(cx: &mut Cx<'_>, id: SessionId) {
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    let Some(mut change) = link.changing.take() else {
        return;
    };
    let applied = link.ready.as_ref().is_some_and(|ready| {
        offered(ready).iter().any(|s| {
            s.id == change.key.as_ref()
                && s.current == change.value
                && s.preference() == change.preference
                && (!change.mode || s.category == Some(Category::Mode))
        })
    });
    if applied {
        if let Some(notify) = change.model_applied.take()
            && let Some(ready) = &link.ready
        {
            let _ = notify.send(ready.clone());
        }
        confirmed(cx, id, change);
    } else if !change.implicit {
        refused(
            cx,
            id,
            &change.key,
            &change.value,
            "The agent did not apply the setting.",
        );
    }
    finished(cx, id);
}

pub(super) fn failed(cx: &mut Cx<'_>, id: SessionId, why: &str) -> bool {
    let Some(change) = hub::acp_link(cx.editor(), id).and_then(|link| link.changing.take()) else {
        return false;
    };
    if !change.implicit {
        refused(cx, id, &change.key, &change.value, why);
    }
    finished(cx, id);
    true
}

fn finished(cx: &mut Cx<'_>, id: SessionId) {
    let Some(link) = hub::acp_link(cx.editor(), id) else {
        return;
    };
    if link.phase == Phase::Starting {
        defaults(cx, id);
    } else {
        link.activity = None;
        if link.turn.is_none()
            && link.next.is_some()
            && !hub::was_killed(cx.editor(), id)
            && !prompt::send_next(cx, id)
        {
            // A refused mode gave the queued draft back without starting a turn.
            session::report(cx, id, AgentState::Idle, None);
        }
    }
}
