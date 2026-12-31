// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Load fonts off the UI thread. Keep drawing with the old book until the core
//! lays out a frame with the new metrics, or glyphs will not fit their cells.

use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::Receiver;
use ned_base::reaper::defer_drop;
use ned_display::{MetricsTable, PointSize, Rgba};
use ned_platform::fonts::{FontError, FontSource};
use ned_render::{FaceLoading, FontBook, FontConfig};

#[derive(Clone, Debug, PartialEq)]
pub struct FontChange {
    pub family: String,
    pub prose_family: String,
    pub size_pt: f32,
    pub fallback_lang: Option<String>,
}

impl FontChange {
    pub(crate) fn of(config: &FontConfig) -> FontChange {
        FontChange {
            family: config.family.clone(),
            prose_family: config.prose_family.clone(),
            size_pt: config.size_pt,
            fallback_lang: config.fallback_lang.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FontRequest {
    pub config: FontConfig,
    /// The first window's scale or the startup scale hint, used to pre-rasterize ASCII.
    pub scale: f32,
    /// Whether the first window is opaque (subpixel text needs it).
    pub opaque: bool,
    pub background: Rgba,
    pub serial: u64,
}

#[derive(Debug)]
pub(crate) enum FontAnswer {
    First(FontBook),
    /// No usable first book. A server can try the same request when a window opens.
    Unavailable(FontError, Box<FontRequest>),
    Reloaded(FontBook),
    /// A `Reloaded` can follow if the size or language changed with the rejected family.
    Kept {
        err: FontError,
        family: String,
    },
    /// Covers all requests through this serial, including unchanged and coalesced requests.
    Served(u64),
}

/// Reopen the source on font changes to pick up newly installed fonts.
#[expect(
    clippy::disallowed_methods,
    reason = "runs on ned-font-init, which waits for requests; never on the UI thread"
)]
pub(crate) fn serve(
    open: impl Fn() -> Result<Box<dyn FontSource>, FontError>,
    requests: &Receiver<FontRequest>,
    mut answer: impl FnMut(FontAnswer) -> bool,
) {
    let mut opened = Some(open());
    let (book, kept, serial) = loop {
        let Ok(first) = requests.recv() else {
            return;
        };
        let first = newest(first, requests);
        let serial = first.serial;
        let source = opened.take().unwrap_or_else(&open);
        match source.and_then(|source| first_book(&*source, &first)) {
            Ok((book, kept)) => break (book, kept, serial),
            Err(err) => {
                if !answer(FontAnswer::Unavailable(err, Box::new(first)))
                    || !answer(FontAnswer::Served(serial))
                {
                    return;
                }
            }
        }
    };
    // The settings of the book that loaded, which may be a fallback family.
    let mut current = book.config().clone();
    if !answer(FontAnswer::First(book)) {
        return;
    }
    if let Some(err) = kept
        && !answer(FontAnswer::Kept {
            err,
            family: current.family.clone(),
        })
    {
        return;
    }
    if !answer(FontAnswer::Served(serial)) {
        return;
    }
    while let Ok(request) = requests.recv() {
        let started = Instant::now();
        let request = newest(request, requests);
        let serial = request.serial;
        let reload = reload(&open, request, &current);
        if !requests.is_empty() {
            // The newer request's `Served` will cover this one too.
            continue;
        }
        tracing::debug!(target: "ned_ui", took = ?started.elapsed(), family = %reload.config.family, size = reload.config.size_pt, "fonts reloaded");
        if let Some(err) = reload.kept
            && !answer(FontAnswer::Kept {
                err,
                family: current.family.clone(),
            })
        {
            return;
        }
        if let Some(book) = reload.book {
            current = reload.config;
            if !answer(FontAnswer::Reloaded(book)) {
                return;
            }
        }
        if !answer(FontAnswer::Served(serial)) {
            return;
        }
    }
}

fn newest(request: FontRequest, requests: &Receiver<FontRequest>) -> FontRequest {
    requests.try_iter().last().unwrap_or(request)
}

fn installed(source: &dyn FontSource, family: &str) -> Result<(), FontError> {
    if source.has_family(family)? {
        Ok(())
    } else {
        Err(FontError::NotInstalled(family.to_owned()))
    }
}

fn first_book(
    source: &dyn FontSource,
    request: &FontRequest,
) -> Result<(FontBook, Option<FontError>), FontError> {
    let mut config = request.config.clone();
    let mut kept = installed(source, &config.family).err();
    if kept.is_some() {
        config.family = FontConfig::default().family;
    }
    let mut book = match FontBook::load(source, &config, FaceLoading::Deferred) {
        Ok(book) => book,
        Err(err) => {
            tracing::warn!(target: "ned_ui", family = %config.family, %err, "font unusable; falling back to monospace");
            config.family = "monospace".to_owned();
            let book = FontBook::load(source, &config, FaceLoading::Deferred)?;
            kept.get_or_insert(err);
            book
        }
    };
    book.prewarm(request.scale, request.opaque, request.background);
    Ok((book, kept))
}

struct Reload {
    config: FontConfig,
    kept: Option<FontError>,
    /// The book; `None` when it failed or nothing it depends on changed.
    book: Option<FontBook>,
}

/// If the new family fails, still apply size and language changes to the current family.
fn reload(
    open: impl Fn() -> Result<Box<dyn FontSource>, FontError>,
    request: FontRequest,
    current: &FontConfig,
) -> Reload {
    let FontRequest {
        mut config,
        scale,
        opaque,
        background,
        ..
    } = request;
    if same_font(&config, current) {
        // Reopening fonts when init.lua repeats a cached size would delay the first frame.
        return Reload {
            config,
            kept: None,
            book: None,
        };
    }
    let source = match open() {
        Ok(source) => source,
        Err(err) => {
            return Reload {
                config,
                kept: Some(err),
                book: None,
            };
        }
    };
    let load = |config: &FontConfig| -> Result<Option<FontBook>, FontError> {
        if same_font(config, current) {
            return Ok(None);
        }
        let mut book = FontBook::load(&*source, config, FaceLoading::Deferred)?;
        book.prewarm(scale, opaque, background);
        Ok(Some(book))
    };
    let mut kept = installed(&*source, &config.family).err();
    if kept.is_some() {
        config.family.clone_from(&current.family);
    }
    let loaded = match load(&config) {
        Err(err) if config.family != current.family => {
            kept = Some(err);
            config.family.clone_from(&current.family);
            load(&config)
        }
        loaded => loaded,
    };
    match loaded {
        Ok(book) => Reload { config, kept, book },
        Err(err) => Reload {
            config,
            kept: Some(err),
            book: None,
        },
    }
}

fn same_font(a: &FontConfig, b: &FontConfig) -> bool {
    a.family == b.family
        && a.prose_family == b.prose_family
        && a.size_pt == b.size_pt
        && a.fallback_lang == b.fallback_lang
}

/// Tracks whether the first frame is ready to show the font `init.lua` sets. Every request must be
/// served and the frame laid out on the metrics of the newest book.
#[derive(Debug, Default)]
pub(crate) struct FontWait {
    retry: Option<Box<FontRequest>>,
    asked: u64,
    served: u64,
    /// The epoch of the first metrics measured with the newest book.
    epoch: u64,
}

impl FontWait {
    pub fn ask(&mut self) -> u64 {
        self.retry = None;
        self.asked += 1;
        self.asked
    }

    /// A later change of settings takes precedence over a failed request.
    pub fn failed(&mut self, request: Box<FontRequest>) -> bool {
        if request.serial != self.asked {
            return false;
        }
        self.retry = Some(request);
        true
    }

    /// A server's windows wait for the first book. One window starts the retry for all of them.
    pub fn can_open_window(&mut self, load: impl FnOnce(FontRequest)) -> bool {
        if let Some(mut request) = self.retry.take() {
            request.serial = self.ask();
            load(*request);
        }
        self.epoch != 0
    }

    pub fn served(&mut self, serial: u64) {
        self.served = self.served.max(serial);
    }

    pub fn measured(&mut self, epoch: u64) {
        self.epoch = epoch;
    }

    #[cfg(feature = "test-hooks")]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn ready(&self, laid_out: Option<u64>) -> bool {
        self.served >= self.asked && laid_out.is_some_and(|epoch| epoch >= self.epoch)
    }
}

#[derive(Debug, Default)]
pub(crate) struct PendingFonts {
    book: Option<FontBook>,
    measured: Option<u64>,
}

impl PendingFonts {
    pub fn wait(&mut self, book: FontBook) {
        self.measured = None;
        if let Some(stale) = self.book.replace(book) {
            defer_drop(stale);
        }
    }

    pub fn measured(&mut self, epoch: u64) {
        if self.book.is_some() {
            self.measured = Some(epoch);
        }
    }

    pub fn book(&self) -> Option<&FontBook> {
        self.book.as_ref()
    }

    pub fn due(&mut self, laid_out: u64) -> Option<FontBook> {
        if self.measured.is_some_and(|epoch| laid_out >= epoch) {
            self.measured = None;
            self.book.take()
        } else {
            None
        }
    }
}

pub(crate) fn frame_metrics(
    fonts: &FontBook,
    shared: &Arc<MetricsTable>,
    scale: f32,
    size: Option<PointSize>,
    next: impl FnOnce() -> u64,
) -> Arc<MetricsTable> {
    if size.is_none() && (scale - shared.scale).abs() <= f32::EPSILON {
        return Arc::clone(shared);
    }
    let size_pt = size.map_or(fonts.config().size_pt, PointSize::points);
    Arc::new(fonts.metrics_table_at(size_pt, scale, next()))
}

/// Use the size from the frame's layout epoch for text, overlays and pointer cells.
#[derive(Debug, Default)]
pub(crate) struct FrameSizes {
    sent: Vec<(Option<PointSize>, Arc<MetricsTable>)>,
}

impl FrameSizes {
    pub fn sent(&mut self, size: Option<PointSize>, table: Arc<MetricsTable>, laid_out: Option<u64>) {
        // A hidden window can advance through many layouts without a draw.
        if let Some(epoch) = laid_out {
            let _ = self.drawn(epoch);
        }
        self.sent.push((size, table));
    }

    /// Before the first draw, discard stale metrics so a frame with its own size waits for layout.
    pub fn clear(&mut self) {
        self.sent.clear();
    }

    /// `None` waits for layout at the frame's own size. `Some(None)` uses the book's size.
    pub fn drawn(&mut self, laid_out: u64) -> Option<Option<PointSize>> {
        match self.newest_by(laid_out) {
            Some(at) => {
                self.sent.drain(..at);
                Some(self.sent[0].0)
            }
            None => match self.sent.last() {
                Some((Some(_), _)) => None,
                _ => Some(None),
            },
        }
    }

    pub fn metrics(&self, laid_out: u64) -> Option<&Arc<MetricsTable>> {
        self.newest_by(laid_out).map(|at| &self.sent[at].1)
    }

    fn newest_by(&self, laid_out: u64) -> Option<usize> {
        self.sent.iter().rposition(|(_, table)| table.epoch <= laid_out)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    use crossbeam_channel::Sender;
    use ned_platform::fonts::{FaceRef, FallbackFace, FontSpec};

    use super::*;
    use crate::startup::FontSourceChoice;

    fn conf() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fonts/fonts.conf")
    }

    fn pinned() -> Result<Box<dyn FontSource>, FontError> {
        FontSourceChoice::Config(conf()).open()
    }

    fn request(family: &str, size_pt: f32) -> FontRequest {
        FontRequest {
            config: FontConfig {
                family: family.to_owned(),
                size_pt,
                px_per_pt: ned_platform::fonts::PINNED_PX_PER_PT,
                portable_glyphs: true,
                ..FontConfig::default()
            },
            scale: 1.0,
            opaque: true,
            background: Rgba::rgb(0x18, 0x18, 0x18),
            serial: 0,
        }
    }

    fn answers_from(
        open: impl Fn() -> Result<Box<dyn FontSource>, FontError>,
        (tx, rx): (Sender<FontRequest>, Receiver<FontRequest>),
        first: FontRequest,
        later: Vec<FontRequest>,
    ) -> Vec<FontAnswer> {
        tx.send(first).expect("queued");
        let mut sender = Some((tx, later));
        let mut answers = Vec::new();
        serve(open, &rx, |answer| {
            if let Some((tx, later)) = sender.take() {
                for request in later {
                    tx.send(request).expect("queued");
                }
            }
            if !matches!(answer, FontAnswer::Served(_)) {
                answers.push(answer);
            }
            true
        });
        answers
    }

    fn book(size_pt: f32) -> FontBook {
        let source = pinned().expect("the pinned fonts");
        FontBook::load(&*source, &request(FAMILY, size_pt).config, FaceLoading::Inline).expect("loads")
    }

    fn reloaded(answer: &FontAnswer) -> Result<(String, f32), String> {
        match answer {
            FontAnswer::Reloaded(book) => Ok((book.config().family.clone(), book.config().size_pt)),
            FontAnswer::Kept { err, family } => Err(format!("{err}; {family}")),
            FontAnswer::First(_) => Err("the first book again".to_owned()),
            FontAnswer::Unavailable(err, _) => Err(err.to_string()),
            FontAnswer::Served(serial) => Err(format!("served {serial}")),
        }
    }

    const FAMILY: &str = "JetBrainsMono Nerd Font Mono";

    /// An installed family whose file is not a font (a bitmap family to the font loader).
    const UNLOADABLE: &str = "Unloadable Family";

    struct WithUnloadable(Box<dyn FontSource>);

    impl FontSource for WithUnloadable {
        fn resolve(&self, spec: &FontSpec) -> Result<FaceRef, FontError> {
            let face = self.0.resolve(spec)?;
            Ok(if spec.family == UNLOADABLE {
                FaceRef { path: conf(), ..face }
            } else {
                face
            })
        }

        fn has_family(&self, family: &str) -> Result<bool, FontError> {
            Ok(family == UNLOADABLE || self.0.has_family(family)?)
        }

        fn fallback_list(
            &self,
            spec: &FontSpec,
            lang: Option<&str>,
            color: bool,
        ) -> Result<Vec<FallbackFace>, FontError> {
            self.0.fallback_list(spec, lang, color)
        }
    }

    #[test]
    fn daemon_windows_wait_for_one_font_retry_before_they_can_open() {
        let mut wait = FontWait::default();
        let mut first = request(FAMILY, 12.0);
        first.serial = wait.ask();
        assert!(wait.failed(Box::new(first)));
        wait.served(1);
        let mut retry = None;
        assert!(!wait.can_open_window(|request| retry = Some(request)));
        assert_eq!(retry.unwrap().serial, 2);
        assert!(!wait.can_open_window(|_| panic!("already loading")));
        wait.measured(1);
        assert!(wait.can_open_window(|_| panic!("already loaded")));
    }

    #[test]
    fn the_same_request_can_load_the_first_book_after_the_fonts_become_available() {
        let first = Cell::new(true);
        let answers = answers_from(
            || {
                if first.replace(false) {
                    Err(FontError::NotInstalled(FAMILY.to_owned()))
                } else {
                    pinned()
                }
            },
            crossbeam_channel::unbounded(),
            request(FAMILY, 12.0),
            vec![request(FAMILY, 12.0)],
        );
        assert!(matches!(
            &answers[..],
            [FontAnswer::Unavailable(..), FontAnswer::First(_)]
        ));
    }

    #[test]
    fn a_change_typed_while_a_book_loads_answers_instead_of_it() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let (typed, opened) = (Cell::new(Some(tx.clone())), Cell::new(0));
        let answers = answers_from(
            || {
                opened.set(opened.get() + 1);
                // The worker opens the fonts for the 12 pt book: 14 pt is typed meanwhile.
                if opened.get() == 2
                    && let Some(tx) = typed.take()
                {
                    tx.send(request(FAMILY, 14.0)).expect("queued");
                }
                pinned()
            },
            (tx, rx),
            request(FAMILY, 10.5),
            vec![request(FAMILY, 12.0)],
        );
        let reloads: Vec<_> = answers[1..].iter().map(reloaded).collect();
        assert_eq!(
            reloads,
            [Ok((FAMILY.to_owned(), 14.0))],
            "the 12 pt book is stale before it is answered"
        );
    }

    #[test]
    fn a_family_that_does_not_load_keeps_the_family_drawn_and_a_new_size_applies() {
        let open = || -> Result<Box<dyn FontSource>, FontError> { Ok(Box::new(WithUnloadable(pinned()?))) };
        let answers = answers_from(
            open,
            crossbeam_channel::unbounded(),
            request(UNLOADABLE, 10.5),
            vec![request(UNLOADABLE, 12.0)],
        );
        let [FontAnswer::First(first), started, rest @ ..] = &answers[..] else {
            panic!("the first book, then why: {answers:?}");
        };
        assert_eq!(first.config().family, "monospace", "as a terminal starts");
        assert!(
            reloaded(started).is_err_and(|why| why.ends_with("; monospace")),
            "{started:?}"
        );
        let reloads: Vec<_> = rest.iter().map(reloaded).collect();
        assert!(
            matches!(&reloads[..], [Err(why), Ok((family, 12.0))] if why.ends_with("; monospace") && family == "monospace"),
            "the size applies in the family drawn: {reloads:?}"
        );
    }

    #[test]
    fn the_first_frame_waits_for_the_fonts_asked_before_it() {
        let mut wait = FontWait::default();
        assert_eq!(wait.ask(), 1, "the early configuration's font");
        assert!(!wait.ready(Some(0)), "nothing loaded");
        wait.measured(2);
        wait.served(1);
        assert!(
            !wait.ready(Some(1)),
            "the frame is laid out on the default metrics"
        );
        assert!(wait.ready(Some(2)));
        assert_eq!(wait.ask(), 2, "init.lua changes the size");
        assert!(!wait.ready(Some(2)), "its book loads");
        wait.measured(3);
        assert!(!wait.ready(Some(3)), "a later answer may follow");
        wait.served(2);
        assert!(!wait.ready(Some(2)), "the old cells");
        assert!(wait.ready(Some(3)), "laid out on the new font");
        wait.ask();
        wait.served(3);
        assert!(wait.ready(Some(3)), "an unchanged font keeps the cells");
        assert!(!wait.ready(None), "no frame to draw");
    }

    #[test]
    fn a_newer_book_replaces_one_still_waiting() {
        let mut pending = PendingFonts::default();
        pending.wait(book(12.0));
        pending.measured(3);
        pending.wait(book(14.0));
        assert!(
            pending.due(3).is_none(),
            "the newer book waits for its own metrics"
        );
        pending.measured(5);
        assert!(pending.due(4).is_none(), "measured from epoch 5 on");
        assert_eq!(pending.due(5).map(|book| book.config().size_pt), Some(14.0));
    }
}
