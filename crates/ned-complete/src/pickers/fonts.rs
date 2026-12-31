// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Completion of installed font families for settings and the font command.
use crate::session::{self, PickerDef, SessionSpec, SortOrder};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use futures_util::future::{BoxFuture, FutureExt, Shared};
use ned_core::command::Choice;
use ned_core::event::{EventKind, Scope, Subscription};
use ned_core::prompt::annotation::Field;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::{FontFamilies, TaskScope, font_families};
use ned_core::value::{Callback, Value};
use ned_core::view::frame::{FONT_FAMILY, FONT_PROSE_FAMILY};
use ned_core::{CmdError, Cx};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

/// Every platform resolves these aliases, including CoreText and DirectWrite stand-ins.
const GENERIC: [&str; 3] = ["monospace", "sans-serif", "serif"];

const KIND_WIDTH: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Family {
    name: Arc<str>,
    kind: &'static str,
}

fn ordered(families: &FontFamilies, monospace_first: bool) -> Vec<Family> {
    let fixed: HashSet<&str> = families.monospace.iter().map(|name| &**name).collect();
    let mut out: Vec<Family> = families
        .all
        .iter()
        .map(|name| Family {
            name: Arc::clone(name),
            kind: if fixed.contains(&**name) {
                "monospace"
            } else {
                "proportional"
            },
        })
        .collect();
    if monospace_first {
        // Stable: each group keeps its sorted order.
        out.sort_by_key(|family| family.kind != "monospace");
    }
    out.extend(GENERIC.iter().map(|name| Family {
        name: Arc::from(*name),
        kind: "generic",
    }));
    out
}

impl Family {
    fn choice(self) -> Choice {
        Choice::new(self.name, [Field::value(self.kind, KIND_WIDTH)])
    }
}

fn same_family(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Keep the current family selectable even after an uninstall.
fn choices(families: &FontFamilies, current: &str, grid: bool) -> Vec<Choice> {
    let mut list = ordered(families, grid);
    match list.iter().position(|family| same_family(&family.name, current)) {
        Some(at) => {
            let family = list.remove(at);
            list.insert(0, family);
        }
        None => list.insert(
            0,
            Family {
                name: Arc::from(current),
                kind: "not listed",
            },
        ),
    }
    list.into_iter().map(Family::choice).collect()
}

type Reading = Shared<BoxFuture<'static, Result<Arc<FontFamilies>, String>>>;

#[derive(Default)]
struct Inventory {
    last: Option<Arc<FontFamilies>>,
    reading: Option<Reading>,
}

fn inventory(cx: &mut Cx<'_>) -> (Option<Arc<FontFamilies>>, Reading) {
    let services = cx.services().clone();
    let inventory = cx.editor().ext.get_or_default::<Inventory>();
    let last = inventory.last.clone();
    if let Some(reading) = &inventory.reading {
        return (last, reading.clone());
    }
    let reading = async move { font_families(&services).await.map(Arc::new) }
        .boxed()
        .shared();
    inventory.reading = Some(reading.clone());
    let cache = reading.clone();
    cx.spawn(TaskScope::Detached, "installed fonts", move |core| {
        Box::pin(async move {
            let result = cache.await;
            let _ = core.update(|cx| {
                let inventory = cx.editor().ext.get_or_default::<Inventory>();
                inventory.reading = None;
                if let Ok(families) = result {
                    inventory.last = Some(families);
                }
            });
        })
    });
    (last, reading)
}

struct Families {
    current: Arc<str>,
    grid: bool,
}

fn family_rows(families: Option<&FontFamilies>, current: &str, grid: bool) -> Vec<Candidate> {
    match families {
        None => vec![Candidate::new(current).with_annotation("Current family")],
        Some(families) => choices(families, current, grid)
            .into_iter()
            .map(|c| Candidate::new(c.name).with_fields(c.annotation))
            .collect(),
    }
}

impl Source for Families {
    fn name(&self) -> &str {
        "font families"
    }
    fn category(&self) -> Category {
        Category::Text
    }
    fn reading(&self) -> Option<&'static str> {
        Some("Listing installed fonts…")
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let (last, reading) = inventory(cx);
        let (current, grid) = (Arc::clone(&self.current), self.grid);
        cx.spawn(TaskScope::Detached, "font choices", move |core| {
            Box::pin(async move {
                if req.picker.is_some() {
                    let initial = CandidateBatch(family_rows(last.as_deref(), &current, grid));
                    if sink.push(initial).await.is_err() {
                        return;
                    }
                }
                match reading.await {
                    Ok(families) if !req.cancel.is_cancelled() => {
                        if let Some(id) = req.picker {
                            if last.as_deref() != Some(&families) {
                                let rows = CandidateBatch(family_rows(Some(&families), &current, grid));
                                let _ = core.update(|cx| session::replace_listing(cx, id, &req.cancel, rows));
                            }
                        } else {
                            let rows = CandidateBatch(family_rows(Some(&families), &current, grid));
                            let _ = sink.push(rows).await;
                        }
                    }
                    Err(why) => req.failed(&core.services().core, why),
                    Ok(_) => {}
                }
                sink.close();
            })
        });
        Ok(())
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    for (name, grid) in [("font-families", true), ("prose-font-families", false)] {
        session::define_picker(
            reg,
            PickerDef {
                name: name.into(),
                build: Rc::new(move |cx, ctx| {
                    let ed = cx.editor();
                    let key = if grid {
                        FONT_FAMILY.name
                    } else {
                        FONT_PROSE_FAMILY.name
                    };
                    let current = ctx
                        .default
                        .clone()
                        .or_else(|| {
                            ed.reg.options.id(key).and_then(|id| {
                                ned_core::option::store::value(ed, id, Some(ctx.buffer), Some(ctx.view))
                                    .as_str()
                                    .map(Arc::from)
                            })
                        })
                        .unwrap_or_else(|| Arc::from("monospace"));
                    Ok(SessionSpec {
                        require_match: false,
                        sort: SortOrder::Store,
                        ..SessionSpec::new("Font: ", Rc::new(Families { current, grid }))
                    })
                }),
            },
        )?;
    }
    reg.on(Subscription {
        id: Default::default(),
        kind: EventKind::StartupIdle,
        priority: 0,
        scope: Scope::Global,
        once: true,
        is_async: false,
        owner: reg.unit(),
        callback: Callback::Rust(Rc::new(|cx, _| {
            drop(inventory(cx));
            Ok(Value::Nil)
        })),
    });
    Ok(())
}
