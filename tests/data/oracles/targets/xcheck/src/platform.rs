//! Platform-specific window, font-fallback and lifecycle calls ned needs.

use winit::window::WindowAttributes;

#[cfg(target_os = "macos")]
pub fn window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    use winit::platform::macos::{OptionAsAlt, WindowAttributesExtMacOS};
    // Emacs parity: left Option = Meta, right Option composes characters; dark transparent title bar.
    attrs
        .with_option_as_alt(OptionAsAlt::OnlyLeft)
        .with_titlebar_transparent(true)
        .with_fullsize_content_view(true)
        .with_title_hidden(true)
        .with_tabbing_identifier("ned")
}

#[cfg(target_os = "macos")]
pub fn event_loop() -> Result<winit::event_loop::EventLoop<()>, winit::error::EventLoopError> {
    use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
    let mut builder = winit::event_loop::EventLoop::builder();
    // ned installs its own menu so that Cmd-Q runs a ned command (confirm-kill) instead of terminate:.
    builder.with_default_menu(false).with_activation_policy(ActivationPolicy::Regular);
    builder.build()
}

/// CoreText fallback: the face macOS would use for `text` after `primary`, honouring a language
/// (Han unification: "ja" picks Hiragino/PingFang JP glyph variants).
#[cfg(target_os = "macos")]
pub fn fallback_font_path(primary: &str, text: &str, lang: Option<&str>) -> Option<std::path::PathBuf> {
    use objc2_core_foundation::{CFRange, CFRetained, CFString, CFURL};
    use objc2_core_text::{CTFont, kCTFontURLAttribute};
    let name = CFString::from_str(primary);
    let font = unsafe { CTFont::with_name(&name, 14.0, std::ptr::null()) };
    let s = CFString::from_str(text);
    let range = CFRange { location: 0, length: s.length() };
    let lang = lang.map(CFString::from_str);
    let fallback = unsafe { font.for_string_with_language(&s, range, lang.as_deref()) };
    let url = unsafe { fallback.attribute(kCTFontURLAttribute) }?;
    let url: CFRetained<CFURL> = url.downcast::<CFURL>().ok()?;
    url.to_file_path()
}

#[cfg(windows)]
pub fn window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    use winit::platform::windows::{CornerPreference, WindowAttributesExtWindows};
    attrs
        .with_class_name("ned")
        .with_corner_preference(CornerPreference::Round)
        .with_drag_and_drop(true)
}

#[cfg(windows)]
pub fn event_loop() -> Result<winit::event_loop::EventLoop<()>, winit::error::EventLoopError> {
    winit::event_loop::EventLoop::builder().build()
}

/// DirectWrite fallback via IDWriteFontFallback::MapCharacters with a locale (e.g. "ja-JP").
#[cfg(windows)]
pub fn fallback_font_path(primary: &str, text: &str, lang: Option<&str>) -> Option<std::path::PathBuf> {
    use std::borrow::Cow;
    struct Source(String);
    impl dwrote::TextAnalysisSourceMethods for Source {
        fn get_locale_name(&self, _pos: u32) -> (Cow<'_, str>, u32) {
            (Cow::Borrowed(self.0.as_str()), u32::MAX)
        }
        fn get_paragraph_reading_direction(&self) -> winapi::um::dwrite::DWRITE_READING_DIRECTION {
            winapi::um::dwrite::DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
        }
    }
    let utf16: Vec<u16> = text.encode_utf16().collect();
    let len = utf16.len() as u32;
    let source = dwrote::TextAnalysisSource::from_text(
        Box::new(Source(lang.unwrap_or("en-US").to_owned())),
        Cow::Owned(utf16),
    );
    let fallback = dwrote::FontFallback::get_system_fallback()?;
    let collection = dwrote::FontCollection::system();
    let result = fallback.map_characters(
        &source,
        0,
        len,
        &collection,
        Some(primary),
        dwrote::FontWeight::Regular,
        dwrote::FontStyle::Normal,
        dwrote::FontStretch::Normal,
    );
    let face = result.mapped_font?.create_font_face();
    face.files().ok()?.first()?.font_file_path().ok()
}

#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    use winit::platform::wayland::WindowAttributesExtWayland;
    attrs.with_name("ned", "ned")
}

#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn fallback_font_path(primary: &str, text: &str, lang: Option<&str>) -> Option<std::path::PathBuf> {
    let fc = fontconfig::Fontconfig::new()?;
    let _ = (text, lang);
    fc.find(primary, None).ok().map(|f| f.path)
}
