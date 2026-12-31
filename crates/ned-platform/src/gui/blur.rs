// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_display::Backdrop;

/// Parameters used by native blur materials, in physical pixels and theme sRGB.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Material {
    pub radius: f32,
    pub tint: (u8, u8, u8),
    /// Background opacity in percent.
    pub opacity: u8,
}

pub const UNSUPPORTED_WAYLAND: &str = "frame.blur: this compositor offers windows no blur protocol; its own \
     settings decide (sway, Hyprland: a window rule)";

pub const UNSUPPORTED_X11: &str = "frame.blur: this X11 compositor offers no blur hint (KWin's \
     _KDE_NET_WM_BLUR_BEHIND_REGION); its own settings decide (picom: blur-background)";

pub const UNSUPPORTED_MACOS: &str = "frame.blur: the AppKit window is unavailable";

pub const UNSUPPORTED_WINDOWS: &str =
    "frame.blur: acrylic needs Windows 11 host backdrop support and a DX12 composition surface";

pub const UNSUPPORTED_UNKNOWN: &str = "frame.blur: the window's system could not be read; no blur asked";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protocol {
    BackgroundEffect,
    KdeBlur,
    KdeX11,
    Acrylic,
    WindowRadius,
    VisualEffect,
    Glass,
}

impl Protocol {
    /// The protocols in the order a window prefers them.
    const BLUR: [Protocol; 6] = [
        Protocol::BackgroundEffect,
        Protocol::KdeBlur,
        Protocol::KdeX11,
        Protocol::Acrylic,
        Protocol::WindowRadius,
        Protocol::VisualEffect,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Protocol::BackgroundEffect => "ext_background_effect_manager_v1",
            Protocol::KdeBlur => "org_kde_kwin_blur_manager",
            Protocol::KdeX11 => "_KDE_NET_WM_BLUR_BEHIND_REGION",
            Protocol::Acrylic => "Windows.UI.Composition acrylic",
            Protocol::WindowRadius => "CGSSetWindowBackgroundBlurRadius",
            Protocol::VisualEffect => "NSVisualEffectView",
            Protocol::Glass => "NSGlassEffectView",
        }
    }
}

pub trait Compositor {
    /// Whether the material's first composition commit has completed.
    /// On error, withdraw the material with [`Blur::commit_failed`].
    fn ready(&self) -> Result<bool, String> {
        Ok(true)
    }

    /// Binds a configured renderer surface, including one made after the early material.
    fn bind_surface(&mut self, _: Option<&super::presentation::HalSurface>) -> Result<(), String> {
        Ok(())
    }

    fn offers(&self, protocol: Protocol) -> bool;

    fn create(&mut self, protocol: Protocol, _: Material) -> Result<(), String>;

    fn destroy(&mut self, protocol: Protocol);

    fn unsupported(&self) -> &'static str;

    /// macOS can discard the glass when a title bar, zoom or full-screen change replaces the frame view.
    /// Even reading the zoom state can make winit add a temporary title bar.
    fn shows(&self, protocol: Protocol) -> bool {
        let _ = protocol;
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// No new request or diagnostic. The material may be unchanged or the protocol already refused.
    Kept,
    Asked(Protocol),
    Withdrawn,
    Unsupported(&'static str),
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Blur {
    asked: Option<Protocol>,
    material: Material,
    told: bool,
    /// Avoid repeating a refusal on every option change.
    refused: Vec<Protocol>,
}

impl Blur {
    pub fn follow(&mut self, compositor: &mut dyn Compositor, mode: Backdrop, material: Material) -> Applied {
        let enabled = mode != Backdrop::None && material.opacity < 100;
        let glass = mode == Backdrop::Glass && compositor.offers(Protocol::Glass);
        let wanted = if !enabled {
            None
        } else if glass {
            Some(Protocol::Glass)
        } else if material.radius == 0.0 {
            // The renderer already draws the frame tint at its requested opacity.
            None
        } else {
            Protocol::BLUR.into_iter().find(|p| compositor.offers(*p))
        };
        let effective = match wanted {
            Some(Protocol::Acrylic) => material,
            Some(Protocol::WindowRadius) => Material {
                radius: material.radius,
                ..Material::default()
            },
            _ => Material::default(),
        };
        let mut unchanged = Applied::Kept;
        if let Some(protocol) = self.asked {
            if wanted == self.asked && compositor.shows(protocol) {
                if self.material == effective {
                    return Applied::Kept;
                }
                // Radius and acrylic accept new parameters on the existing native object.
            } else {
                self.release(compositor);
                if wanted.is_none() && (!enabled || material.radius == 0.0) {
                    return Applied::Withdrawn;
                }
                unchanged = Applied::Withdrawn;
            }
        }
        match wanted {
            Some(protocol) if self.refused.contains(&protocol) => unchanged,
            Some(protocol) => match compositor.create(protocol, effective) {
                Ok(()) => {
                    self.asked = Some(protocol);
                    self.material = effective;
                    Applied::Asked(protocol)
                }
                Err(why) => {
                    self.asked = None;
                    compositor.destroy(protocol);
                    self.refused.push(protocol);
                    Applied::Failed(why)
                }
            },
            None if enabled && material.radius > 0.0 && !self.told => {
                self.told = true;
                Applied::Unsupported(compositor.unsupported())
            }
            None => unchanged,
        }
    }

    pub fn asked(&self) -> Option<Protocol> {
        self.asked
    }

    /// Withdraws a material whose first commit failed. A later redraw must not request it again.
    pub fn commit_failed(&mut self, compositor: &mut dyn Compositor) {
        if let Some(protocol) = self.asked {
            self.refused.push(protocol);
            self.release(compositor);
        }
    }

    pub fn release(&mut self, compositor: &mut dyn Compositor) {
        if let Some(protocol) = self.asked.take() {
            compositor.destroy(protocol);
        }
    }
}

/// On Windows the native backdrop includes the renderer's swapchain.
pub const USES_SWAPCHAIN: bool = cfg!(windows);

pub fn compositor_of(window: &std::sync::Arc<winit::window::Window>) -> Box<dyn Compositor> {
    #[cfg(target_os = "linux")]
    {
        if let Some(compositor) = linux::of(window) {
            return compositor;
        }
    }
    #[cfg(windows)]
    {
        if let Some(compositor) = super::windows::backdrop::of(window) {
            return compositor;
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(glass) = super::macos::glass_of(window) {
            return Box::new(glass);
        }
    }
    let _ = window;
    Box::new(Offerless(OFFERLESS))
}

pub fn glass_offered() -> bool {
    #[cfg(target_os = "macos")]
    {
        super::macos::glass_class().is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn glass_shown(window: &winit::window::Window) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        super::macos::glass_shown(window)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = window;
        None
    }
}

pub const OFFERLESS: &str = if cfg!(target_os = "macos") {
    UNSUPPORTED_MACOS
} else if cfg!(windows) {
    UNSUPPORTED_WINDOWS
} else {
    UNSUPPORTED_UNKNOWN
};

struct Offerless(&'static str);

impl Compositor for Offerless {
    fn offers(&self, _: Protocol) -> bool {
        false
    }

    fn create(&mut self, protocol: Protocol, _: Material) -> Result<(), String> {
        Err(format!("{} is not offered", protocol.name()))
    }

    fn destroy(&mut self, _: Protocol) {}

    fn unsupported(&self) -> &'static str {
        self.0
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use wayland_backend::client::{Backend, ObjectId};
    use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
    use wayland_client::protocol::wl_compositor::WlCompositor;
    use wayland_client::protocol::wl_region::WlRegion;
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_surface::WlSurface;
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
    use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1::{
        self, Capability, ExtBackgroundEffectManagerV1,
    };
    use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1;
    use wayland_protocols_plasma::blur::client::org_kde_kwin_blur::OrgKdeKwinBlur;
    use wayland_protocols_plasma::blur::client::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::{Compositor, Material, Protocol, UNSUPPORTED_WAYLAND, UNSUPPORTED_X11};

    #[allow(unsafe_code, reason = "the window's Wayland display and surface, from winit")]
    pub(super) fn of(window: &winit::window::Window) -> Option<Box<dyn Compositor>> {
        let display = window.display_handle().ok()?.as_raw();
        let handle = window.window_handle().ok()?.as_raw();
        match (display, handle) {
            (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) => {
                // SAFETY: winit's display outlives the window, which outlives this compositor (the window
                // drops it first), and the surface pointer is the window's own `wl_surface`.
                let (backend, id) = unsafe {
                    let backend = Backend::from_foreign_display(display.display.as_ptr().cast());
                    let id = ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast());
                    (backend, id)
                };
                Wayland::new(Connection::from_backend(backend), id.ok()?).map(|w| Box::new(w) as _)
            }
            (RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_), RawWindowHandle::Xlib(w)) => {
                X11::new(u32::try_from(w.window).ok()?).map(|x| Box::new(x) as _)
            }
            (RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_), RawWindowHandle::Xcb(w)) => {
                X11::new(w.window.get()).map(|x| Box::new(x) as _)
            }
            _ => None,
        }
    }

    #[derive(Default)]
    struct Events {
        effect_blurs: bool,
    }

    impl Dispatch<WlRegistry, GlobalListContents> for Events {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: <WlRegistry as Proxy>::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ExtBackgroundEffectManagerV1, ()> for Events {
        fn event(
            events: &mut Self,
            _: &ExtBackgroundEffectManagerV1,
            event: ext_background_effect_manager_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let ext_background_effect_manager_v1::Event::Capabilities { flags } = event {
                events.effect_blurs = flags.into_result().is_ok_and(|f| f.contains(Capability::Blur));
            }
        }
    }

    delegate_noop!(Events: ignore WlCompositor);
    delegate_noop!(Events: ignore WlRegion);
    delegate_noop!(Events: ignore ExtBackgroundEffectSurfaceV1);
    delegate_noop!(Events: ignore OrgKdeKwinBlurManager);
    delegate_noop!(Events: ignore OrgKdeKwinBlur);

    enum Request {
        Effect(ExtBackgroundEffectManagerV1, ExtBackgroundEffectSurfaceV1),
        Kde(OrgKdeKwinBlurManager, OrgKdeKwinBlur),
    }

    struct Wayland {
        conn: Connection,
        globals: GlobalList,
        queue: EventQueue<Events>,
        surface: WlSurface,
        effect_blurs: bool,
        request: Option<Request>,
    }

    impl Wayland {
        fn new(conn: Connection, id: ObjectId) -> Option<Wayland> {
            let surface = WlSurface::from_id(&conn, id).ok()?;
            let (globals, mut queue) = registry_queue_init::<Events>(&conn).ok()?;
            let effect_blurs = effect_blurs(&globals, &mut queue);
            Some(Wayland {
                conn,
                globals,
                queue,
                surface,
                effect_blurs,
                request: None,
            })
        }

        fn commit(&self) -> Result<(), String> {
            self.surface.commit();
            self.conn.flush().map_err(|err| err.to_string())
        }
    }

    /// Wait for capabilities after binding. A manager may advertise only other effects.
    fn effect_blurs(globals: &GlobalList, queue: &mut EventQueue<Events>) -> bool {
        let Ok(manager) = globals.bind::<ExtBackgroundEffectManagerV1, _, _>(&queue.handle(), 1..=1, ())
        else {
            return false;
        };
        let mut events = Events::default();
        let read = queue.roundtrip(&mut events).is_ok();
        manager.destroy();
        read && events.effect_blurs
    }

    impl Compositor for Wayland {
        fn offers(&self, protocol: Protocol) -> bool {
            match protocol {
                Protocol::BackgroundEffect => self.effect_blurs,
                _ => self
                    .globals
                    .contents()
                    .with_list(|list| list.iter().any(|g| g.interface == protocol.name())),
            }
        }

        fn create(&mut self, protocol: Protocol, _: Material) -> Result<(), String> {
            let qh = self.queue.handle();
            let bound = |err: wayland_client::globals::BindError| format!("{}: {err}", protocol.name());
            let request = match protocol {
                Protocol::BackgroundEffect => {
                    let manager: ExtBackgroundEffectManagerV1 =
                        self.globals.bind(&qh, 1..=1, ()).map_err(bound)?;
                    let compositor: WlCompositor = self.globals.bind(&qh, 1..=6, ()).map_err(bound)?;
                    let effect = manager.get_background_effect(&self.surface, &qh, ());
                    // The whole surface: the compositor clips the region to it.
                    let region = compositor.create_region(&qh, ());
                    region.add(0, 0, i32::MAX, i32::MAX);
                    effect.set_blur_region(Some(&region));
                    region.destroy();
                    Request::Effect(manager, effect)
                }
                Protocol::KdeBlur => {
                    let manager: OrgKdeKwinBlurManager = self.globals.bind(&qh, 1..=1, ()).map_err(bound)?;
                    let blur = manager.create(&self.surface, &qh, ());
                    // No region: the whole surface.
                    blur.set_region(None);
                    blur.commit();
                    Request::Kde(manager, blur)
                }
                _ => {
                    return Err(format!("{} is not Wayland's", protocol.name()));
                }
            };
            self.request = Some(request);
            self.commit()
        }

        fn destroy(&mut self, _: Protocol) {
            match self.request.take() {
                Some(Request::Effect(manager, effect)) => {
                    effect.destroy();
                    manager.destroy();
                }
                Some(Request::Kde(manager, blur)) => {
                    manager.unset(&self.surface);
                    blur.release();
                }
                None => return,
            }
            if let Err(err) = self.commit() {
                tracing::debug!(target: "ned_platform", "withdrawing the blur: {err}");
            }
        }

        fn unsupported(&self) -> &'static str {
            UNSUPPORTED_WAYLAND
        }
    }

    struct X11 {
        conn: RustConnection,
        root: u32,
        window: u32,
    }

    impl X11 {
        fn new(window: u32) -> Option<X11> {
            let (conn, screen) = x11rb::connect(None).ok()?;
            let root = conn.setup().roots.get(screen)?.root;
            Some(X11 { conn, root, window })
        }

        fn atom(&self, name: &str, existing: bool) -> Option<u32> {
            let atom = self
                .conn
                .intern_atom(existing, name.as_bytes())
                .ok()?
                .reply()
                .ok()?
                .atom;
            (atom != u32::from(AtomEnum::NONE)).then_some(atom)
        }
    }

    impl Compositor for X11 {
        fn offers(&self, protocol: Protocol) -> bool {
            if protocol != Protocol::KdeX11 {
                return false;
            }
            // KWin's blur effect announces the hint as a property of its name on the root window, not in
            // `_NET_SUPPORTED`.
            let Some(blur) = self.atom(protocol.name(), true) else {
                return false;
            };
            self.conn
                .list_properties(self.root)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.atoms.contains(&blur))
        }

        fn create(&mut self, protocol: Protocol, _: Material) -> Result<(), String> {
            let atom = self.atom(protocol.name(), false).ok_or("no atom")?;
            // An empty region: the whole window.
            self.conn
                .change_property32(PropMode::REPLACE, self.window, atom, AtomEnum::CARDINAL, &[])
                .map_err(|err| err.to_string())?;
            self.conn.flush().map_err(|err| err.to_string())
        }

        fn destroy(&mut self, protocol: Protocol) {
            if let Some(atom) = self.atom(protocol.name(), true) {
                let _ = self.conn.delete_property(self.window, atom);
                let _ = self.conn.flush();
            }
        }

        fn unsupported(&self) -> &'static str {
            UNSUPPORTED_X11
        }
    }
}
