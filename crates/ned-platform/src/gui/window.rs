// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! On Windows, keep the window cloaked at its final size until the first present
//! or timeout to avoid flashing white or briefly showing the restored size.

use winit::dpi::LogicalSize;
use winit::window::{UserAttentionType, Window, WindowAttributes};

#[derive(Clone, Debug, PartialEq)]
pub struct WindowOpts {
    pub title: String,
    /// The initial inner size in logical pixels; `None` lets the platform choose.
    pub inner_size: Option<(f64, f64)>,
    pub maximized: bool,
    pub decorations: bool,
    pub opacity: f32,
    pub backdrop: ned_display::Backdrop,
    /// Initial blur radius in logical pixels.
    pub blur: ned_display::BlurRadius,
    /// The application id (Wayland) and class (X11).
    pub app_id: String,
    /// Horizontal and vertical padding in logical pixels, drawn by the UI.
    pub padding: (u16, u16),
    /// Client activation tokens are single-use. Later raises need a fresh token.
    pub activation: Option<String>,
    pub visible: bool,
}

impl Default for WindowOpts {
    fn default() -> Self {
        Self {
            title: crate::PRODUCT_NAME.to_owned(),
            inner_size: Some((1280.0, 800.0)),
            maximized: false,
            decorations: true,
            opacity: 1.0,
            backdrop: ned_display::Backdrop::None,
            blur: ned_display::BlurRadius::new(ned_display::DEFAULT_BLUR),
            app_id: "ned".to_owned(),
            padding: (0, 0),
            activation: None,
            visible: true,
        }
    }
}

impl WindowOpts {
    pub fn translucent(&self) -> bool {
        self.opacity < 1.0
    }
}

pub fn veiled(opts: &WindowOpts) -> bool {
    cfg!(windows) && opts.visible
}

/// Maximizing with winit shows a hidden window. Defer it until [`prepare`] can cloak it.
pub fn window_attributes(opts: &WindowOpts) -> WindowAttributes {
    let veiled = veiled(opts);
    let mut attrs = Window::default_attributes()
        .with_title(opts.title.clone())
        .with_maximized(opts.maximized && !veiled)
        .with_visible(opts.visible && !veiled)
        .with_decorations(opts.decorations)
        // Without it winit marks the surface opaque on Wayland, and the translucent background composites
        // as black.
        .with_transparent(opts.translucent());
    if let Some((w, h)) = opts.inner_size {
        attrs = attrs.with_inner_size(LogicalSize::new(w, h));
    }
    platform_attributes(attrs, opts)
}

#[cfg(target_os = "linux")]
fn platform_attributes(attrs: WindowAttributes, opts: &WindowOpts) -> WindowAttributes {
    use winit::platform::startup_notify::WindowAttributesExtStartupNotify;
    use winit::window::ActivationToken;
    // The Wayland and X11 extension traits set the same name; one call covers both backends.
    let attrs = winit::platform::wayland::WindowAttributesExtWayland::with_name(
        attrs,
        opts.app_id.clone(),
        opts.app_id.clone(),
    )
    .with_window_icon(x11_icon());
    match opts.activation.as_ref().filter(|token| !token.is_empty()) {
        Some(token) => attrs.with_activation_token(ActivationToken::from_raw(token.clone())),
        None => attrs,
    }
}

/// Wayland uses the app ID's desktop entry for the icon.
#[cfg(target_os = "linux")]
fn x11_icon() -> Option<winit::window::Icon> {
    static PIXELS: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let pixels = PIXELS.get_or_init(|| crate::icon::rgba(X11_ICON, crate::icon::Shape::Square));
    winit::window::Icon::from_rgba(pixels.clone(), X11_ICON, X11_ICON).ok()
}

/// Balance task switcher resolution against the size of the X11 icon property.
#[cfg(target_os = "linux")]
const X11_ICON: u32 = 128;

/// Call before creating the surface. Returns whether [`reveal`] is needed.
pub fn prepare(window: &Window, opts: &WindowOpts, background: (u8, u8, u8)) -> bool {
    #[cfg(windows)]
    {
        // The UI starts with composition disabled and only sends changes. Detach the IME before
        // the window can take focus.
        set_ime_allowed(window, false);
        // The first frame can miss the reveal deadline. The caption, border and dark-mode flag
        // need to match the class brush even before the first draw.
        super::title_bar::apply(
            window,
            &super::title_bar::TitleBar {
                background,
                alpha: opts.opacity,
            },
        );
        if !veiled(opts) {
            return false;
        }
        let cloaked = super::windows::veil::cloak(window, true);
        window.set_visible(true);
        if opts.maximized {
            window.set_maximized(true);
        }
        cloaked
    }
    #[cfg(not(windows))]
    {
        let _ = (window, opts, background);
        false
    }
}

pub fn reveal(window: &Window) {
    #[cfg(windows)]
    super::windows::veil::cloak(window, false);
    #[cfg(not(windows))]
    let _ = window;
}

/// Allows or forbids composition on the UI thread, preserving the user's input mode.
pub fn set_ime_allowed(window: &Window, allowed: bool) {
    #[cfg(windows)]
    super::windows::ime::set_allowed(window, allowed);
    #[cfg(not(windows))]
    window.set_ime_allowed(allowed);
}

/// `true` means focus was requested. Wait for `Focused(true)` before falling back
/// to [`ask_attention`]. Wayland can only request attention and returns `false`.
#[must_use = "a raise that asked for the focus waits for it, and asks for attention without it"]
pub fn raise(window: &Window) -> bool {
    if takes_no_focus(window) {
        ask_attention(window);
        false
    } else {
        focus(window);
        true
    }
}

/// winit's `focus_window` leaves minimized windows alone.
#[cfg(target_os = "macos")]
fn focus(window: &Window) {
    if !super::macos::bring_to_front(window) {
        window.focus_window();
    }
}

#[cfg(not(target_os = "macos"))]
fn focus(window: &Window) {
    if window.is_minimized() == Some(true) {
        window.set_minimized(false);
    }
    window.focus_window();
}

/// On Wayland the compositor may mark the window urgent instead of granting activation.
pub fn ask_attention(window: &Window) {
    window.request_user_attention(Some(UserAttentionType::Informational));
}

/// Physical client coordinates when a wheel event precedes the first pointer position.
/// winit sends a move when the pointer enters on Linux and with the wheel event on macOS.
pub fn wheel_position(window: &Window) -> Option<(f32, f32)> {
    #[cfg(windows)]
    return super::windows::wheel_position(window);
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

#[cfg(target_os = "linux")]
fn takes_no_focus(window: &Window) -> bool {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    window
        .window_handle()
        .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
}

#[cfg(not(target_os = "linux"))]
fn takes_no_focus(_window: &Window) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn platform_attributes(attrs: WindowAttributes, _opts: &WindowOpts) -> WindowAttributes {
    use winit::platform::macos::{OptionAsAlt, WindowAttributesExtMacOS};
    attrs.with_option_as_alt(OptionAsAlt::OnlyLeft)
}

#[cfg(windows)]
fn platform_attributes(attrs: WindowAttributes, _opts: &WindowOpts) -> WindowAttributes {
    use winit::platform::windows::WindowAttributesExtWindows;
    let (small, big) = super::windows::window_icons();
    attrs.with_window_icon(small).with_taskbar_icon(big)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_attributes(attrs: WindowAttributes, _opts: &WindowOpts) -> WindowAttributes {
    attrs
}

pub trait WindowControls {
    fn is_maximized(&self) -> bool;
    fn is_fullscreen(&self) -> bool;
    fn is_decorated(&self) -> bool;
    fn set_maximized(&self, maximized: bool);
    fn set_decorations(&self, decorations: bool);
    fn zoom_again(&self) {
        self.set_maximized(true);
    }
}

impl WindowControls for Window {
    fn is_maximized(&self) -> bool {
        Window::is_maximized(self)
    }

    fn is_fullscreen(&self) -> bool {
        self.fullscreen().is_some()
    }

    fn is_decorated(&self) -> bool {
        Window::is_decorated(self)
    }

    fn set_maximized(&self, maximized: bool) {
        Window::set_maximized(self, maximized);
    }

    fn set_decorations(&self, decorations: bool) {
        Window::set_decorations(self, decorations);
    }

    #[cfg(target_os = "macos")]
    fn zoom_again(&self) {
        if !super::macos::zoom_now(self) {
            Window::set_maximized(self, true);
        }
    }
}

/// On macOS `isZoomed` can stay true even when a title bar change leaves the window
/// short of the screen edges. Set the zoomed frame directly to avoid reentrant redraws
/// during AppKit's zoom animation. `None` means decorations already matched.
pub fn set_decorations(window: &impl WindowControls, decorations: bool) -> Option<bool> {
    if window.is_decorated() == decorations {
        return None;
    }
    let maximized = window.is_maximized() && !window.is_fullscreen();
    window.set_decorations(decorations);
    if maximized {
        remaximize(window);
    }
    Some(maximized)
}

fn remaximize(window: &impl WindowControls) {
    window.zoom_again();
}

pub const UI_ON_MAIN_THREAD: bool = cfg!(target_os = "macos");

/// winit requires the main thread by default, but Linux window checks run on test threads.
#[cfg(feature = "test-hooks")]
pub fn on_any_thread<T>(builder: &mut winit::event_loop::EventLoopBuilder<T>) {
    // Wayland's and X11's extensions set the same flag; one call covers both backends.
    #[cfg(target_os = "linux")]
    winit::platform::wayland::EventLoopBuilderExtWayland::with_any_thread(builder, true);
    #[cfg(not(target_os = "linux"))]
    let _ = builder;
}
