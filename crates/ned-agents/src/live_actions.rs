// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Actions on an identified Live row. The actions menu and close confirmations retain the process
//! generation they were opened for.

use std::sync::Arc;

use ned_base::{BufferId, FrameId, ViewId};
use ned_complete::session;
use ned_complete::source::Candidate;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Initial, SourceSpec};
use ned_core::command::{CommandDef, Handler, Invocation, StaticPlace};
use ned_core::event::{self, EventKind};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::list::grammar::goto_item;
use ned_core::option::{OptScope, opt};
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::session::recipe::agent_draft;
use ned_core::space::SpaceId;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor, Value};

use crate::live_rows::{self, Entry, Scope};
use crate::{context, detect, hub, live, live_panel};

fn no_row() -> CmdError {
    CmdError::user("Choose a Live entry first")
}

/// The switcher still has an origin when no row matches or no sessions are running.
pub(crate) fn picker(ed: &Editor, frame: FrameId) -> Option<(ViewId, session::SessionInfo)> {
    let prompt = prompt::buffer::innermost(ed, frame)?;
    let owner = ed.prompts.get(prompt)?;
    if ed.focused_view(frame) != Some(owner.view) {
        return None;
    }
    let info = session::session(ed, prompt)?;
    if !is_live_picker(info.picker.as_deref()) {
        return None;
    }
    Some((owner.origin, info))
}

pub(crate) fn entry_of(ed: &Editor, row: Candidate) -> Option<Entry> {
    let ned_core::list::Target::Buffer(b) = row.target? else {
        return None;
    };
    let entry = Entry::of(ed, b)?;
    row.key
        .as_deref()
        .is_none_or(|key| key == entry.key())
        .then_some(entry)
}

pub(crate) fn saved_at(ed: &Editor, view: ViewId) -> bool {
    live_panel::at(ed, view)
        .or_else(|| {
            let frame = ed.focused_frame()?;
            if ed.focused_view(frame) != Some(view) {
                return None;
            }
            let (_, info) = picker(ed, frame)?;
            entry_of(ed, info.current?)
        })
        .is_some_and(Entry::saved)
}

/// Free the keyboard for the sender without closing another window's picker.
pub(crate) fn close_picker(cx: &mut Cx<'_>, sender: ViewId) {
    let ed = cx.editor();
    if let Some(frame) = ed.frame_showing(sender)
        && let Some((origin, _)) = picker(ed, frame)
        && (origin == sender || ned_core::view::side::kept(ed, origin) == Some(sender))
    {
        prompt::buffer::abort_in_frame(cx, frame);
    }
}

fn is_live_picker(name: Option<&str>) -> bool {
    matches!(name, Some("live" | "live-shells" | "live-agents" | "terminals"))
}

pub(crate) async fn current_entry(
    core: &AsyncCx,
    inv: &Invocation,
) -> Result<Option<(Entry, ViewId)>, CmdError> {
    if let Some((origin, info)) = core.read(|r| picker(r.editor(), inv.frame))? {
        let mut rows = session::matching_candidates(core, info.id, &inv.cancel, false).await?;
        let Some(row) = rows.pop() else {
            return Ok(None);
        };
        let entry = core.read(|r| entry_of(r.editor(), row))?.ok_or_else(no_row)?;
        return Ok(Some((entry, origin)));
    }
    Ok(core.update(|cx| {
        let ed = cx.editor();
        ed.flush(inv.buffer);
        live_panel::at(ed, inv.view).map(|entry| (entry, inv.view))
    })?)
}

#[derive(Clone, Copy)]
enum Action {
    Visit(Option<SpaceId>),
    Kill,
    Rename,
    Send,
    Copy,
    CloseFinished,
}

impl Action {
    async fn run(self, core: &AsyncCx, asker: Asker, source: ViewId, entry: Entry) -> CmdResult {
        core.read(|r| {
            let ed = r.editor();
            entry.check(ed)?;
            if matches!(self, Self::Send | Self::Copy) {
                live_rows::reject_saved(ed, entry.buffer)?;
            }
            Ok::<_, CmdError>(())
        })??;
        match self {
            Self::CloseFinished => {
                let buffer = core
                    .read(|r| r.editor().views.get(source).map(|v| v.buffer))?
                    .ok_or_else(no_row)?;
                close_finished(core, &asker, buffer).await
            }
            Self::Visit(within) => core.update(|cx| {
                if picker(cx.editor(), asker.frame).is_some() {
                    prompt::buffer::abort_in_frame(cx, asker.frame);
                }
                entry.check(cx.editor())?;
                live::visit_in(cx, asker.frame, entry.buffer, within)
            })?,
            Self::Kill => {
                let activity = |ed: &Editor| ed.reg.hooks.term_router.as_ref()?.activity(ed, entry.buffer);
                let (stop, panel_terminal, before) = core.read(|r| {
                    let ed = r.editor();
                    let stop = entry.agent.is_some() && !entry.exited(ed);
                    let panel_terminal = entry.agent.is_none()
                        && ed
                            .views
                            .get(source)
                            .is_some_and(|v| Some(v.buffer) == live_panel::existing(ed))
                        && picker(ed, asker.frame).is_none()
                        && !ed
                            .buffers
                            .get(entry.buffer)
                            .and_then(|b| live_rows::Saved::of(ed, b))
                            .is_some_and(|s| s.agent);
                    (stop, panel_terminal, activity(ed))
                })?;
                let approved = if stop {
                    prompt::ask_about_buffer(core, asker, entry.buffer, hub::kill_question).await?
                        == ArgValue::Bool(true)
                } else if panel_terminal {
                    ned_term::lifecycle::confirm_kill(core, asker, entry.buffer).await?
                } else {
                    event::query(core, EventKind::BufferKillQuery, Some(entry.buffer), vec![])
                        .await
                        .is_ok()
                };
                if !approved {
                    return Ok(());
                }
                core.update(|cx| {
                    entry.check(cx.editor())?;
                    if panel_terminal && activity(cx.editor()) != before {
                        return Err(CmdError::user(
                            "The terminal's activity changed. Try closing it again",
                        ));
                    }
                    if stop {
                        if let Some(id) = entry.agent
                            && !entry.exited(cx.editor())
                        {
                            hub::kill(cx, id)?;
                        }
                    } else {
                        cx.editor().kill_buffer(entry.buffer);
                    }
                    Ok(())
                })?
            }
            Self::Rename => ned_core::buffer::name::ask_rename(core, asker, entry.buffer).await,
            Self::Send => {
                let (sender, buffer, initial) =
                    core.update(|cx| live::agent_selection(cx.editor(), source))??;
                if let Some(id) = entry.agent {
                    ned_term::copy::prepare_selection(core, buffer, sender, &asker.cancel).await?;
                    let ctx = core.update(|cx| {
                        let ed = cx.editor();
                        entry.check(ed)?;
                        let (view, b, region) = live::agent_selection(ed, source)?;
                        if (view, b) != (sender, buffer) || region.shape != initial.shape {
                            return Err(CmdError::Cancelled);
                        }
                        context::gather_at(
                            ed,
                            buffer,
                            Some(region.range.start),
                            Some(region),
                            hub::cwd(ed, id),
                            matches!(hub::surface_of(ed, id), Some(crate::session::Surface::Acp(_))),
                        )
                    })??;
                    context::send_to(
                        core,
                        Asker {
                            origin: source,
                            ..asker
                        },
                        id,
                        ctx,
                        buffer,
                    )
                    .await
                } else {
                    let selected = ned_term::copy::selection_text(
                        core,
                        buffer,
                        sender,
                        Some(initial.range),
                        &asker.cancel,
                    )
                    .await?;
                    core.update(|cx| crate::send_target::paste_terminal(cx, sender, buffer, entry, selected))?
                }
            }
            Self::Copy => copy_output(core, &asker, entry).await,
        }
    }
}

/// An agent's terminal can show an unfinished question alongside its last reply.
async fn copy_output(core: &AsyncCx, asker: &Asker, entry: Entry) -> CmdResult {
    let origin = core.read(|r| {
        let ed = r.editor();
        let session = hub::session_ref(ed, entry.agent?)?;
        Some(context::ReplyOrigin::of(ed, session))
    })?;
    let output = match &origin {
        Some(asked) if asked.reported() => asked.reported_reply(core).await?,
        _ if entry.agent.is_none() && entry.terminal.is_some() => {
            let text = ned_term::api::capture_output(core, entry.buffer, &asker.cancel).await?;
            Some(Arc::from(text))
        }
        _ => None,
    };
    let reading = match entry.agent {
        Some(id) if output.is_none() && entry.terminal.is_some() => {
            match detect::read_reply(core, id, &asker.cancel).await {
                Ok(reading) => reading,
                Err(CmdError::User(_)) => None,
                Err(err) => return Err(err),
            }
        }
        _ => None,
    };
    core.update(|cx| {
        asker.cancel.check()?;
        entry.check(cx.editor())?;
        let output = output.or_else(|| {
            reading
                .filter(|r| r.holds(cx.editor()))
                .map(|r| Arc::from(r.text))
        });
        let output = match origin {
            Some(asked) => asked.newest_reply(cx.editor(), output)?,
            None => output,
        };
        let label = cx
            .editor()
            .buffers
            .get(entry.buffer)
            .ok_or_else(no_row)?
            .name()
            .clone();
        let output = output
            .filter(|s| !s.is_empty())
            .ok_or_else(|| match entry.agent {
                Some(_) => CmdError::user(format!("{label} has no reply to copy")),
                None => CmdError::user("No output to copy"),
            })?;
        kill_new(cx, KillEntry::text(output));
        cx.editor().message_literal(format!("Copied output from {label}"));
        Ok(())
    })?
}

pub(crate) async fn confirm(core: &AsyncCx, asker: &Asker, question: String) -> Result<bool, CmdError> {
    Ok(prompt::ask(
        core,
        asker.clone(),
        &ArgSpec::YesNo {
            prompt: question.into(),
        },
        None,
    )
    .await?
        == ArgValue::Bool(true))
}

async fn text(core: &AsyncCx, asker: &Asker, label: String, initial: &str) -> Result<Arc<str>, CmdError> {
    match prompt::ask(
        core,
        asker.clone(),
        &ArgSpec::Text {
            prompt: label.into(),
            history: None,
            initial: Initial::Text(initial.into()),
        },
        None,
    )
    .await?
    {
        ArgValue::Text(s) => Ok(s),
        _ => Err(CmdError::Quit),
    }
}

async fn kill(core: AsyncCx, inv: Invocation, args: Args) -> CmdResult {
    let key = match args.get(0) {
        Some(ArgValue::Text(s) | ArgValue::Value(Value::Str(s))) => s,
        _ => return act(core, inv, Action::Kill).await,
    };
    let entry = core
        .update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            ed.buffers
                .get(inv.buffer)?
                .items
                .iter()
                .filter_map(|(_, _, i)| i.payload.as_ref()?.downcast_ref::<Entry>())
                .find(|e| e.key() == key.as_ref())
                .copied()
        })?
        .ok_or_else(no_row)?;
    Action::Kill.run(&core, Asker::of(&inv), inv.view, entry).await
}

async fn act(core: AsyncCx, inv: Invocation, action: Action) -> CmdResult {
    let (entry, source) = current_entry(&core, &inv).await?.ok_or_else(no_row)?;
    action.run(&core, Asker::of(&inv), source, entry).await
}

pub(crate) async fn menu(core: AsyncCx, view: ViewId, entry: Entry) -> CmdResult {
    let asker = Asker::for_task(&core, ned_base::CancelToken::detached())?.ok_or_else(no_row)?;
    let actions = core.read(|r| {
        let ed = r.editor();
        entry.check(ed)?;
        let buffer = ed.views.get(view).ok_or_else(no_row)?.buffer;
        let picker = picker(ed, asker.frame).is_some();
        let map = if picker { "picker:live" } else { "live-panel" };
        let mut keys = ned_core::keymap::describe::KeyNames::new(ed, buffer);
        let actions = [
            (
                "Open",
                if picker {
                    "prompt.submit_input"
                } else {
                    "list.visit_other"
                },
                Action::Visit(if picker {
                    live_rows::picker_space(ed, asker.frame, entry.buffer)
                } else {
                    None
                }),
            ),
            ("Rename", "buffer.rename", Action::Rename),
            ("Send editor selection", "live.send_selection", Action::Send),
            ("Copy output", "live.copy_output", Action::Copy),
            ("Close this entry", "live.kill", Action::Kill),
            (
                "Close exited entries in this filter",
                "live.close_finished",
                Action::CloseFinished,
            ),
        ]
        .map(|(label, cmd, action)| {
            (
                Arc::<str>::from(format!("{label}  {}", keys.key_in(map, cmd))),
                action,
            )
        });
        Ok::<_, CmdError>(actions)
    })??;
    let source = SourceSpec::Static(actions.iter().map(|(label, _)| label.clone()).collect());
    let ArgValue::Text(answer) =
        prompt::choose_for_buffer(&core, asker.clone(), entry.buffer, source).await?
    else {
        return Ok(());
    };
    let action = actions
        .into_iter()
        .find(|(name, _)| *name == answer)
        .ok_or_else(no_row)?
        .1;
    action.run(&core, asker, view, entry).await
}

async fn close_finished(core: &AsyncCx, asker: &Asker, buffer: BufferId) -> CmdResult {
    let active = core.read(|r| {
        let ed = r.editor();
        prompt::buffer::innermost(ed, asker.frame)
            .map(|_| {
                picker(ed, asker.frame)
                    .map(|(_, info)| info.id)
                    .ok_or_else(no_row)
            })
            .transpose()
    })??;
    let matches = match active {
        Some(id) => Some(session::matching_candidates(core, id, &asker.cancel, true).await?),
        None => None,
    };
    let rows = core.update(|cx| {
        let now = cx.services().clock.now();
        let ed = cx.editor();
        ed.flush(buffer);
        let entries = if let Some(matches) = matches {
            matches
                .into_iter()
                .filter_map(|c| entry_of(ed, c))
                .collect::<Vec<_>>()
        } else if live_panel::existing(ed) == Some(buffer) {
            live_rows::groups(ed, now, Scope::All, live_panel::query(ed))
                .0
                .into_iter()
                .flat_map(|g| g.rows)
                .map(|r| r.entry)
                .collect()
        } else {
            return Err(no_row());
        };
        Ok::<_, CmdError>(
            entries
                .into_iter()
                .filter_map(|e| {
                    if !e.exited(ed) {
                        return None;
                    }
                    let name = ed.buffers.get(e.buffer)?.name().clone();
                    Some((e, name, agent_draft(ed, e.buffer).is_some()))
                })
                .collect::<Vec<_>>(),
        )
    })??;
    if rows.is_empty() {
        core.update(|cx| cx.editor().message("No finished entries in this list"))?;
        return Ok(());
    }
    let names = rows
        .iter()
        .map(|(_, name, _)| name.as_ref())
        .collect::<Vec<_>>()
        .join(", ");
    let discard = if rows.iter().any(|(_, _, draft)| *draft) {
        " and discard drafts"
    } else {
        ""
    };
    if !confirm(
        core,
        asker,
        format!("Close {} finished ({names}){discard}? ", rows.len()),
    )
    .await?
    {
        return Ok(());
    }
    core.update(|cx| {
        let ed = cx.editor();
        let (mut agents, mut terminals) = (0, 0);
        for (entry, _, draft) in rows {
            if entry.check(ed).is_ok()
                && entry.exited(ed)
                && (draft || agent_draft(ed, entry.buffer).is_none())
            {
                ed.kill_buffer(entry.buffer);
                if entry.agent.is_some() {
                    agents += 1
                } else {
                    terminals += 1
                }
            }
        }
        ed.message(format!(
            "Closed {} finished ({terminals} terminals, {agents} agents)",
            agents + terminals
        ));
    })?;
    Ok(())
}

async fn filter(core: AsyncCx, inv: Invocation) -> CmdResult {
    let current = core.read(|r| live_panel::query(r.editor()).to_owned())?;
    let q = text(&core, &Asker::of(&inv), "Filter Live: ".into(), &current).await?;
    core.update(|cx| live_panel::set_filter(cx, q.to_string()))?
}

/// `index` counts entries only. Group navigation must still reach folded groups by header.
fn navigate(cx: &mut Cx<'_>, inv: &Invocation, index: Option<usize>, forward: bool) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let items = &ed.buffers.get(inv.buffer).ok_or_else(no_row)?.items;
    let head = ed.views.get(inv.view).ok_or_else(no_row)?.sels.primary().head;
    let mut groups = Vec::new();
    let mut header = None;
    let mut current_group = 0;
    let mut entries = Vec::new();
    for (key, range, item) in items.iter() {
        if live_panel::is_heading(item) {
            groups.extend(header.replace(key));
            if range.start <= head {
                current_group = groups.len();
            }
            continue;
        }
        if item.target.is_none() {
            continue;
        }
        if header.take().is_some() || groups.is_empty() {
            groups.push(key);
        }
        if range.start <= head {
            current_group = groups.len() - 1;
        }
        entries.push(key);
    }
    groups.extend(header);
    if groups.is_empty() {
        return Err(no_row());
    }
    let key = if let Some(i) = index {
        entries.get(i)
    } else if forward {
        groups.get((current_group + 1) % groups.len())
    } else {
        groups.get((current_group + groups.len() - 1) % groups.len())
    }
    .ok_or_else(no_row)?;
    goto_item(cx, inv.view, inv.buffer, *key);
    Ok(())
}

async fn toggle_follow(core: AsyncCx, inv: Invocation) -> CmdResult {
    let (id, follow) = core.read(|r| {
        (
            r.editor().reg.options.id(live_rows::FOLLOW.name),
            opt(r.editor(), live_rows::FOLLOW, inv.buffer, inv.view),
        )
    })?;
    core.set_option(id.ok_or_else(no_row)?, OptScope::Global, Value::Bool(!follow))
        .await
        .map_err(|e| CmdError::user(e.to_string()))?;
    if !follow && let Some((entry, _)) = current_entry(&core, &inv).await? {
        core.update(|cx| live::preview(cx.editor(), inv.frame, entry.buffer))??;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let panel_or_picker = StaticPlace::States(&["live-panel", "picker:live"]);
    reg.command(CommandDef::at(
        panel_or_picker,
        "live.actions",
        "In the Live panel or picker (`live.switch`): show the actions for the selected entry.",
        Handler::Async(|c, i, _| {
            Box::pin(async move {
                let (entry, view) = current_entry(&c, &i).await?.ok_or_else(no_row)?;
                menu(c, view, entry).await
            })
        }),
    ))?;
    ned_complete::session::child_map(reg, "picker:live", ned_complete::session::SESSION_MAP);
    for (place, name, doc, handler) in [
        (
            panel_or_picker,
            "live.kill",
            "In the Live panel or picker (`live.side`): close the selected entry, asking before closing a terminal in the panel.",
            Handler::Async(|c, i, a| Box::pin(kill(c, i, a))),
        ),
        (
            panel_or_picker,
            "live.copy_output",
            "In the Live panel or picker (`live.side`): copy the selected entry’s last output or reply.",
            Handler::Async(|c, i, _| Box::pin(act(c, i, Action::Copy))),
        ),
        (
            panel_or_picker,
            "live.send_selection",
            "In the Live panel or picker (`live.side`): send the editor selection to the selected entry. An agent takes focus. A terminal opens in view and leaves focus here.",
            Handler::Async(|c, i, _| Box::pin(act(c, i, Action::Send))),
        ),
        (
            panel_or_picker,
            "live.close_finished",
            "In the Live panel or picker (`live.side`): close exited buffers matching the filter after confirmation.",
            Handler::Async(|c, i, _| {
                Box::pin(async move { close_finished(&c, &Asker::of(&i), i.buffer).await })
            }),
        ),
        (
            StaticPlace::Modes(&["live-panel"]),
            "live.filter",
            "In the Live panel (`live.side`): filter entries by name, kind, state, space or directory.",
            Handler::Async(|c, i, _| Box::pin(filter(c, i))),
        ),
        (
            StaticPlace::Modes(&["live-panel"]),
            "live.next_group",
            "In the Live panel (`live.side`): select the next group’s first entry or its header if folded.",
            Handler::Sync(|c, i, _| navigate(c, i, None, true)),
        ),
        (
            StaticPlace::Modes(&["live-panel"]),
            "live.previous_group",
            "In the Live panel (`live.side`): select the previous group’s first entry or its header if folded.",
            Handler::Sync(|c, i, _| navigate(c, i, None, false)),
        ),
        (
            StaticPlace::Internal,
            "live.select_index",
            "In the Live panel (`live.side`): highlight a numbered entry.",
            Handler::Sync(|c, i, args: &Args| {
                let n = match args.get(0) {
                    Some(ArgValue::Number(n) | ArgValue::Value(Value::Int(n))) if *n > 0 => *n,
                    _ => return Err(no_row()),
                };
                navigate(c, i, Some(usize::try_from(n - 1).map_err(|_| no_row())?), false)
            }),
        ),
        (
            StaticPlace::Modes(&["live-panel"]),
            "live.toggle_follow",
            "In the Live panel (`live.side`): toggle automatic previews as you move between entries.",
            Handler::Async(|c, i, _| Box::pin(toggle_follow(c, i))),
        ),
    ] {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    Ok(())
}
