// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Acrylic behind the editor. wgpu owns the HWND's lower DirectComposition target. The upper
//! desktop target displays the live host backdrop and the same DXGI swapchain above it.
//! Both visuals move with the HWND and share the quick panel's clipping region.

mod effect;
mod noise;

use std::cell::RefCell;
use std::sync::{Arc, OnceLock, Weak};
use windows::System::{DispatcherQueue, DispatcherQueueController};
use windows::UI::Composition::Core::CompositorController;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    CompositionStretch, CompositionSurfaceBrush, Compositor as WinCompositor, SpriteVisual,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::Win32::System::WinRT::Composition::{ICompositorDesktopInterop, ICompositorInterop};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_CURRENT, DispatcherQueueOptions,
};
use windows::core::{Interface, Result};
use windows_numerics::Vector2;
use winit::window::Window;

use crate::gui::blur::{Compositor, Material, Protocol, UNSUPPORTED_WINDOWS};
use crate::gui::presentation::HalSurface;

struct Resources {
    noise: CompositionSurfaceBrush,
    controller: CompositorController,
    _queue: Option<DispatcherQueueController>,
}

impl Resources {
    fn new() -> Result<Self> {
        let queue = if DispatcherQueue::GetForCurrentThread().is_ok() {
            None
        } else {
            // SAFETY: the winit event loop dispatches this thread's messages.
            Some(unsafe {
                CreateDispatcherQueueController(DispatcherQueueOptions {
                    dwSize: size_of::<DispatcherQueueOptions>() as u32,
                    threadType: DQTYPE_THREAD_CURRENT,
                    apartmentType: DQTAT_COM_STA,
                })?
            })
        };
        let controller = CompositorController::new()?;
        let noise = noise::brush(&controller.Compositor()?)?;
        Ok(Self {
            noise,
            controller,
            _queue: queue,
        })
    }
}

thread_local! {
    static RESOURCES: RefCell<Option<Resources>> = const { RefCell::new(None) };
}

type Completion = OnceLock<std::result::Result<(), String>>;

fn expire(commit: &Completion) -> bool {
    commit
        .set(Err("Windows acrylic commit: timed out".into()))
        .is_ok()
}

struct Tree {
    target: DesktopWindowTarget,
    material: SpriteVisual,
    editor: SpriteVisual,
    committed: Arc<Completion>,
}

impl Tree {
    fn bind(&self, compositor: &WinCompositor, chain: &IDXGISwapChain3) -> Result<()> {
        let interop: ICompositorInterop = compositor.cast()?;
        // SAFETY: wgpu's configured composition swapchain, retained while the visual stands.
        let surface = unsafe { interop.CreateCompositionSurfaceForSwapChain(chain)? };
        let content = compositor.CreateSurfaceBrushWithSurface(&surface)?;
        content.SetStretch(CompositionStretch::Fill)?;
        self.editor.SetBrush(&content)
    }

    fn commit(&mut self, controller: &CompositorController, window: Weak<Window>) -> Result<()> {
        let committed = Arc::new(OnceLock::new());
        self.committed = Arc::clone(&committed);
        controller.Commit()?;
        let (done, wait) = std::sync::mpsc::channel();
        let pending = Arc::downgrade(&committed);
        let wake = window.clone();
        controller
            .EnsurePreviousCommitCompletedAsync()?
            .when(move |result| {
                let _ = committed.set(result.map_err(|error| format!("Windows acrylic commit: {error}")));
                let _ = done.send(());
                if let Some(window) = window.upgrade() {
                    window.request_redraw();
                }
            })?;
        // No input or further redraw is guaranteed while reveal waits on the first commit.
        if let Err(err) = ned_base::spawn_named("ned-acrylic".to_owned(), ned_base::Role::Init, move || {
            if wait.recv_timeout(std::time::Duration::from_secs(2)).is_err()
                && let Some(commit) = pending.upgrade()
                && expire(&commit)
                && let Some(window) = wake.upgrade()
            {
                window.request_redraw();
            }
        }) {
            let _ = self.committed.set(Err(err.to_string()));
        }
        Ok(())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = self.target.Close();
    }
}

struct Acrylic {
    hwnd: HWND,
    window: Weak<Window>,
    swapchain: Option<IDXGISwapChain3>,
    compatible: bool,
    tree: Option<Tree>,
}

pub(in crate::gui) fn of(window: &Arc<Window>) -> Option<Box<dyn Compositor>> {
    let acrylic = Acrylic {
        hwnd: HWND(super::veil::hwnd(window)?),
        window: Arc::downgrade(window),
        swapchain: None,
        compatible: true,
        tree: None,
    };
    // Probe with the material off so older DWM versions get transparency from the first frame.
    acrylic.host_backdrop(false).ok()?;
    Some(Box::new(acrylic))
}

impl Acrylic {
    fn host_backdrop(&self, enabled: bool) -> Result<()> {
        let enabled = i32::from(enabled);
        // SAFETY: the window is live and DWM reads a BOOL.
        unsafe {
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&raw const enabled).cast(),
                4,
            )
        }
    }

    fn apply(&mut self, resources: &Resources, material: Material) -> Result<()> {
        let compositor = resources.controller.Compositor()?;
        let brush = effect::brush(&compositor, material, &resources.noise)?;
        if let Some(tree) = &self.tree {
            tree.material.SetBrush(&brush)?;
            return resources.controller.Commit();
        }
        self.host_backdrop(true)?;
        let visual = compositor.CreateSpriteVisual()?;
        visual.SetRelativeSizeAdjustment(Vector2::one())?;
        visual.SetBrush(&brush)?;
        let editor = compositor.CreateSpriteVisual()?;
        editor.SetRelativeSizeAdjustment(Vector2::one())?;
        visual.Children()?.InsertAtTop(&editor)?;
        let desktop: ICompositorDesktopInterop = compositor.cast()?;
        // SAFETY: a live HWND owned by this UI thread. wgpu uses the non-topmost slot.
        let target = unsafe { desktop.CreateDesktopWindowTarget(self.hwnd, true)? };
        target.SetRoot(&visual)?;
        let mut tree = Tree {
            target,
            material: visual,
            editor,
            committed: Arc::default(),
        };
        if let Some(chain) = &self.swapchain {
            tree.bind(&compositor, chain)?;
        }
        tree.commit(&resources.controller, self.window.clone())?;
        self.tree = Some(tree);
        Ok(())
    }
}

impl Compositor for Acrylic {
    fn ready(&self) -> std::result::Result<bool, String> {
        match &self.tree {
            None => Ok(true),
            Some(tree) => tree
                .committed
                .get()
                .cloned()
                .transpose()
                .map(|done| done.is_some()),
        }
    }

    fn bind_surface(&mut self, surface: Option<&HalSurface>) -> std::result::Result<(), String> {
        self.swapchain = surface.and_then(HalSurface::swap_chain);
        self.compatible = self.swapchain.is_some();
        if let (Some(tree), Some(chain)) = (&mut self.tree, &self.swapchain) {
            let bound: Result<()> = RESOURCES.with_borrow(|slot| {
                let controller = &slot
                    .as_ref()
                    .ok_or(windows::Win32::Foundation::E_UNEXPECTED)?
                    .controller;
                tree.bind(&controller.Compositor()?, chain)?;
                tree.commit(controller, self.window.clone())
            });
            if let Err(error) = bound {
                self.compatible = false;
                return Err(format!("Windows acrylic swapchain: {error}"));
            }
        }
        Ok(())
    }

    fn offers(&self, protocol: Protocol) -> bool {
        protocol == Protocol::Acrylic && self.compatible
    }

    fn create(&mut self, _: Protocol, material: Material) -> std::result::Result<(), String> {
        RESOURCES
            .with_borrow_mut(|slot| {
                let resources = match slot {
                    Some(resources) => resources,
                    None => slot.insert(Resources::new()?),
                };
                self.apply(resources, material)
            })
            .map_err(|err| format!("Windows acrylic: {err}"))
    }

    fn destroy(&mut self, _: Protocol) {
        self.tree = None;
        let _ = self.host_backdrop(false);
        RESOURCES.with_borrow(|slot| {
            if let Some(resources) = slot {
                let _ = resources.controller.Commit();
            }
        });
    }

    fn unsupported(&self) -> &'static str {
        UNSUPPORTED_WINDOWS
    }
}
