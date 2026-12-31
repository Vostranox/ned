// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The core and features share these service handles. They stay fixed after startup.

use std::fmt;
use std::sync::Arc;

use arc_swap::ArcSwap;
use ned_base::{CancelToken, Clock, CpuPool, InterruptState, Prio};
use ned_display::{ClipboardClient, MetricsTable, Publisher, RouteEpoch};
use ned_platform::fs::Vfs;
use ned_platform::proc::ProcessInspector;
use ned_platform::time::{self, Zone};
use ned_platform::watch::WatchHub;
use ned_proc::{EnvPolicy, Jobs};
use ned_store::StoreService;

use super::inbox::CoreSender;
use crate::registry::{RegisterError, Registrar};

#[derive(Clone)]
pub struct UiWaker(Arc<dyn Fn() + Send + Sync>);

impl UiWaker {
    pub fn new(f: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn none() -> Self {
        Self::new(|| {})
    }

    pub fn wake(&self) {
        (self.0)();
    }
}

impl fmt::Debug for UiWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UiWaker")
    }
}

#[derive(Clone)]
pub struct Services {
    pub clock: Arc<dyn Clock>,
    pub interrupt: Arc<InterruptState>,
    pub core: CoreSender,
    pub ui: UiWaker,
    pub rt: tokio::runtime::Handle,
    pub cpu: CpuPool,
    pub jobs: Jobs,
    pub env: Arc<EnvPolicy>,
    /// Stores are in memory under `-Q` or without a factory.
    pub store: StoreService,
    pub vfs: Arc<dyn Vfs>,
    pub watch: WatchHub,
    pub inspector: Arc<dyn ProcessInspector>,
    pub clipboard: ClipboardClient,
    pub fonts: Arc<dyn FontLister>,
    pub publisher: Publisher,
    pub metrics: Arc<ArcSwap<MetricsTable>>,
    pub route: RouteEpoch,
}

impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Services")
            .field("jobs", &self.jobs)
            .field("store", &self.store)
            .field("watch", &self.watch)
            .field("clipboard", &self.clipboard)
            .finish_non_exhaustive()
    }
}

/// Falls back to UTC if the pool cannot run the read, for example during shutdown.
pub async fn local_zone(cpu: &CpuPool) -> &'static Zone {
    if let Some(zone) = time::local() {
        return zone;
    }
    cpu.run(Prio::Io, CancelToken::detached(), |_| time::load_local())
        .await
        .unwrap_or(&time::UTC)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontFamilies {
    /// Every family, sorted ignoring case.
    pub all: Vec<Arc<str>>,
    pub monospace: Vec<Arc<str>>,
}

/// Reading the platform font index can block. Use [`font_families`] to run it on the CPU pool.
pub trait FontLister: Send + Sync {
    /// Include newly installed fonts and return errors suitable for the echo area.
    fn families(&self) -> Result<FontFamilies, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoFonts;

impl FontLister for NoFonts {
    fn families(&self) -> Result<FontFamilies, String> {
        Err("no font source runs here".to_owned())
    }
}

pub async fn font_families(sv: &Services) -> Result<FontFamilies, String> {
    let lister = Arc::clone(&sv.fonts);
    sv.cpu
        .run(Prio::Io, CancelToken::detached(), move |_| lister.families())
        .await
        .unwrap_or_else(|_| Err("the font families could not be listed: ned is shutting down".to_owned()))
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}
