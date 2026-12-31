// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! At sign-in Explorer may reject the tray icon before the notification area is ready.
//! Remember the request and retry on `TaskbarCreated`.

use std::cell::RefCell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::UI::Shell::{
    ExtractIconExW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, HICON, IDI_APPLICATION, LoadIconW, MF_SEPARATOR, MF_STRING,
    PostMessageW, SetForegroundWindow, SetMenuDefaultItem, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx,
    WM_CONTEXTMENU, WM_NULL,
};

use super::host::{self, TRAY_MESSAGE, TrayEvent, wide};
use crate::gui::menu::{MenuAction, MenuItem, MenuSpec};

/// `NIN_KEYSELECT`: `NIN_SELECT | NINF_KEY`.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

const ICON_ID: u32 = 1;

type Items = Vec<Option<(String, MenuAction)>>;

type Chosen = Rc<dyn Fn(MenuAction)>;

struct Tray {
    items: Items,
    chosen: Chosen,
    wanted: bool,
    shown: bool,
    icon: HICON,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

fn items(spec: &MenuSpec) -> Items {
    spec.menus
        .first()
        .map(|menu| {
            menu.items
                .iter()
                .map(|item| match item {
                    MenuItem::Action { title, action, .. } => Some((title.clone(), *action)),
                    MenuItem::Separator => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What a left click does: the first command of the menu.
fn default_action(items: &[Option<(String, MenuAction)>]) -> Option<MenuAction> {
    items
        .iter()
        .flatten()
        .map(|(_, action)| *action)
        .find(|action| matches!(action, MenuAction::Command(_)))
}

fn load_icon() -> HICON {
    let mut path = vec![0_u16; 32_768];
    // SAFETY: the buffer's length is given; the call writes a NUL-terminated path of this executable.
    let len = unsafe { GetModuleFileNameW(std::ptr::null_mut(), path.as_mut_ptr(), 32_768) };
    let mut small: HICON = std::ptr::null_mut();
    if len > 0 {
        // SAFETY: a NUL-terminated path; one small icon asked for, none large.
        unsafe { ExtractIconExW(path.as_ptr(), 0, std::ptr::null_mut(), &raw mut small, 1) };
    }
    if small.is_null() {
        // SAFETY: a system icon, shared and never destroyed.
        small = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
    }
    small
}

fn data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or_default(),
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: TRAY_MESSAGE,
        hIcon: icon,
        ..NOTIFYICONDATAW::default()
    };
    for (slot, unit) in data.szTip.iter_mut().zip(crate::PRODUCT_NAME.encode_utf16()) {
        *slot = unit;
    }
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    data
}

fn add(hwnd: HWND, icon: HICON) -> bool {
    let data = data(hwnd, icon);
    // SAFETY: all requests use the same live structure for ned's icon and window.
    add_with(|operation| unsafe { Shell_NotifyIconW(operation, &raw const data) != 0 })
}

fn add_with(mut notify: impl FnMut(u32) -> bool) -> bool {
    if !notify(NIM_ADD) {
        return false;
    }
    if notify(NIM_SETVERSION) {
        return true;
    }
    notify(NIM_DELETE);
    false
}

pub(in crate::gui) fn install(spec: &MenuSpec, chosen: Box<dyn Fn(MenuAction)>) {
    let tray = Tray {
        items: items(spec),
        chosen: Rc::from(chosen),
        wanted: false,
        shown: false,
        icon: std::ptr::null_mut(),
    };
    TRAY.with_borrow_mut(|slot| *slot = Some(tray));
    host::on_tray(Rc::new(event));
}

/// Returns whether the icon is actually shown.
pub(in crate::gui) fn show(shown: bool) -> bool {
    let Some(hwnd) = host::window() else {
        return false;
    };
    TRAY.with_borrow_mut(|slot| {
        let Some(tray) = slot else {
            return false;
        };
        tray.wanted = shown;
        settle(
            tray,
            |icon| add(hwnd, icon),
            |icon| {
                let data = data(hwnd, icon);
                // SAFETY: the icon added on ned's own window.
                unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) != 0 }
            },
        );
        tray.shown
    })
}

fn settle(tray: &mut Tray, add: impl FnOnce(HICON) -> bool, delete: impl FnOnce(HICON) -> bool) {
    if tray.shown == tray.wanted {
        return;
    }
    if tray.wanted {
        if tray.icon.is_null() {
            tray.icon = load_icon();
        }
        tray.shown = add(tray.icon);
        if !tray.shown {
            tracing::warn!(target: "ned_platform", error = %std::io::Error::last_os_error(), "the notification area refused ned's icon");
        }
    } else {
        tray.shown = !delete(tray.icon);
    }
}

/// Explorer's notification area starts empty on launch or restart (`TaskbarCreated`), so the icon
/// needs adding again if still wanted.
fn recreated(tray: &mut Tray, add: impl FnOnce(HICON) -> bool) {
    tray.shown = false;
    settle(tray, add, |_| true);
}

pub(in crate::gui) fn shown() -> bool {
    TRAY.with_borrow(|slot| slot.as_ref().is_some_and(|tray| tray.shown))
}

/// Clones the items and the handler so the menu's modal loop runs without a borrow.
fn menu_and_handler() -> Option<(Items, Chosen)> {
    TRAY.with_borrow(|slot| {
        slot.as_ref()
            .map(|tray| (tray.items.clone(), Rc::clone(&tray.chosen)))
    })
}

fn event(event: TrayEvent) {
    match event {
        TrayEvent::Recreated => {
            let Some(hwnd) = host::window() else {
                return;
            };
            TRAY.with_borrow_mut(|slot| {
                if let Some(tray) = slot.as_mut() {
                    recreated(tray, |icon| add(hwnd, icon));
                }
            });
        }
        TrayEvent::Icon { event, .. } if event == NIN_SELECT || event == NIN_KEYSELECT => {
            if let Some((items, chosen)) = menu_and_handler()
                && let Some(action) = default_action(&items)
            {
                chosen(action);
            }
        }
        TrayEvent::Icon { event, x, y } if event == WM_CONTEXTMENU => {
            if let Some((items, chosen)) = menu_and_handler()
                && let Some(action) = pick(&items, x, y)
            {
                chosen(action);
            }
        }
        TrayEvent::Icon { .. } => {}
    }
}

fn pick(items: &[Option<(String, MenuAction)>], x: i32, y: i32) -> Option<MenuAction> {
    let hwnd = host::window()?;
    // SAFETY: a menu of ned's own, filled with NUL-terminated titles (copied by the calls), tracked on ned's
    // window and destroyed after; the window comes to the foreground first, as `TrackPopupMenuEx` asks,
    // and hears `WM_NULL` after, so that the menu closes properly.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        let mut default = None;
        for (index, item) in items.iter().enumerate() {
            let id = index + 1;
            match item {
                Some((title, action)) => {
                    let title = wide(title);
                    AppendMenuW(menu, MF_STRING, id, title.as_ptr());
                    if default.is_none() && matches!(action, MenuAction::Command(_)) {
                        default = Some(id);
                    }
                }
                None => {
                    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                }
            }
        }
        if let Some(id) = default {
            SetMenuDefaultItem(menu, u32::try_from(id).unwrap_or_default(), 0);
        }
        SetForegroundWindow(hwnd);
        let picked = TrackPopupMenuEx(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            x,
            y,
            hwnd,
            std::ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        let index = usize::try_from(picked).ok()?.checked_sub(1)?;
        items.get(index)?.as_ref().map(|(_, action)| *action)
    }
}
