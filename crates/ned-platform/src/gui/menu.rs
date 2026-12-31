// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use crate::PRODUCT_NAME;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MenuAction {
    Command(&'static str),
    /// A windowless server may need to open a frame for the exit questions.
    Quit,
    Standard(Standard),
}

/// Actions handled by AppKit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Standard {
    About,
    Hide,
    HideOthers,
    ShowAll,
    Minimize,
    Zoom,
}

/// The command modifier is implicit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyEquivalent {
    /// The key, lower case.
    pub key: char,
    pub alt: bool,
    pub shift: bool,
}

impl KeyEquivalent {
    pub const fn command(key: char) -> KeyEquivalent {
        KeyEquivalent {
            key,
            alt: false,
            shift: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MenuItem {
    Action {
        title: String,
        action: MenuAction,
        key: Option<KeyEquivalent>,
    },
    Separator,
}

/// macOS uses the application name for the first menu regardless of its title.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Menu {
    pub title: &'static str,
    pub items: Vec<MenuItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MenuSpec {
    pub menus: Vec<Menu>,
}

fn item(title: impl Into<String>, action: MenuAction, key: Option<KeyEquivalent>) -> MenuItem {
    MenuItem::Action {
        title: title.into(),
        action,
        key,
    }
}

impl MenuSpec {
    pub fn application() -> MenuSpec {
        use MenuAction::{Command, Quit, Standard as Std};
        use Standard::{About, Hide, HideOthers, Minimize, ShowAll, Zoom};
        let cmd = |key| Some(KeyEquivalent::command(key));
        let hide_others = Some(KeyEquivalent {
            alt: true,
            ..KeyEquivalent::command('h')
        });
        MenuSpec {
            menus: vec![
                Menu {
                    title: PRODUCT_NAME,
                    items: vec![
                        item(format!("About {PRODUCT_NAME}"), Std(About), None),
                        MenuItem::Separator,
                        item(format!("Hide {PRODUCT_NAME}"), Std(Hide), cmd('h')),
                        item("Hide Others", Std(HideOthers), hide_others),
                        item("Show All", Std(ShowAll), None),
                        MenuItem::Separator,
                        item(format!("Quit {PRODUCT_NAME}"), Quit, cmd('q')),
                    ],
                },
                Menu {
                    title: "File",
                    items: vec![item("New Window", Command("frame.new"), cmd('n'))],
                },
                Menu {
                    title: "Edit",
                    items: vec![
                        item("Undo", Command("undo.undo"), None),
                        item("Redo", Command("undo.redo"), None),
                        MenuItem::Separator,
                        item("Cut", Command("edit.kill_region"), None),
                        item("Copy", Command("clipboard.copy"), None),
                        item("Paste", Command("clipboard.paste"), None),
                        item("Select All", Command("select.buffer"), None),
                    ],
                },
                Menu {
                    title: "Window",
                    items: vec![
                        item("Minimize", Std(Minimize), cmd('m')),
                        item("Zoom", Std(Zoom), None),
                    ],
                },
            ],
        }
    }

    pub fn tray() -> MenuSpec {
        MenuSpec {
            menus: vec![Menu {
                title: PRODUCT_NAME,
                items: vec![
                    item("New window", MenuAction::Command("frame.new"), None),
                    MenuItem::Separator,
                    item(format!("Exit {PRODUCT_NAME}"), MenuAction::Quit, None),
                ],
            }],
        }
    }

    pub fn commands(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.menus
            .iter()
            .flat_map(|menu| &menu.items)
            .filter_map(|item| match item {
                MenuItem::Action {
                    action: MenuAction::Command(name),
                    ..
                } => Some(*name),
                _ => None,
            })
    }
}

/// Install on the main thread before the event loop runs. Only editor actions
/// reach `chosen`.
pub fn install(spec: &MenuSpec, chosen: Box<dyn Fn(MenuAction)>) {
    #[cfg(target_os = "macos")]
    super::macos::install_menu(spec, chosen);
    #[cfg(not(target_os = "macos"))]
    let _ = (spec, chosen);
}

#[test]
fn edit_menu_dispatches_commands_without_intercepting_shortcuts() {
    let spec = MenuSpec::application();
    let edit = spec.menus.iter().find(|menu| menu.title == "Edit").unwrap();
    let mut commands = Vec::new();
    for item in &edit.items {
        match item {
            MenuItem::Separator => {}
            MenuItem::Action {
                action: MenuAction::Command(name),
                key: None,
                ..
            } => commands.push(*name),
            _ => panic!("{item:?}"),
        }
    }
    assert_eq!(
        commands,
        [
            "undo.undo",
            "undo.redo",
            "edit.kill_region",
            "clipboard.copy",
            "clipboard.paste",
            "select.buffer"
        ]
    );
}
