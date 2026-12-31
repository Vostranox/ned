// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::join_all;
use ned_base::CpuPool;
use ned_proc::Jobs;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use tokio::runtime::Handle;

use crate::handlers::{ClientDelegate, NoDelegate};
use crate::registry::ServerSpec;
use crate::server::{Context, ServerHandle, ServerPhase, Timeouts};

#[derive(Clone)]
#[non_exhaustive]
pub struct LspConfig {
    pub rt: Handle,
    pub jobs: Jobs,
    pub cpu: CpuPool,
    pub delegate: Arc<dyn ClientDelegate>,
    pub timeouts: Timeouts,
}

impl LspConfig {
    pub fn new(rt: Handle, jobs: Jobs, cpu: CpuPool) -> Self {
        Self {
            rt,
            jobs,
            cpu,
            delegate: Arc::new(NoDelegate),
            timeouts: Timeouts::default(),
        }
    }

    #[must_use]
    pub fn with_delegate(mut self, delegate: Arc<dyn ClientDelegate>) -> Self {
        self.delegate = delegate;
        self
    }

    #[must_use]
    pub fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }
}

#[derive(Clone)]
pub struct LspService(Arc<Service>);

struct Service {
    cx: Arc<Context>,
    servers: Mutex<FxHashMap<(PathBuf, u64), ServerHandle>>,
    next_id: AtomicU64,
}

impl LspService {
    pub fn new(config: LspConfig) -> Self {
        let cx = Context {
            rt: config.rt,
            jobs: config.jobs,
            cpu: config.cpu,
            delegate: config.delegate,
            timeouts: config.timeouts,
            request_ms: AtomicU64::new(3000),
        };
        Self(Arc::new(Service {
            cx: Arc::new(cx),
            servers: Mutex::default(),
            next_id: AtomicU64::new(1),
        }))
    }

    /// Sets the deadline in milliseconds for subsequent requests, including on existing servers.
    pub fn set_request_timeout_ms(&self, ms: u64) {
        self.0.cx.request_ms.store(ms.max(1), Ordering::Relaxed);
    }

    /// Starts or restarts a server in the background, reusing its handle per root and configuration.
    /// Startup failures can retry after [`Timeouts::reconnect_after`]. Exhausted retries
    /// require an explicit [`ServerHandle::restart`].
    pub fn ensure(&self, spec: Arc<ServerSpec>, root: PathBuf) -> ServerHandle {
        let key = (root, spec.config_hash());
        let mut servers = self.0.servers.lock();
        if let Some(server) = servers.get(&key) {
            // Hold the lock so concurrent buffers trigger only one restart.
            if server.0.wants_restart(self.0.cx.timeouts.reconnect_after) {
                server.restart();
            }
            return server.clone();
        }
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let server = ServerHandle::new(id, spec, key.0.clone(), Arc::clone(&self.0.cx));
        servers.insert(key, server.clone());
        drop(servers);
        server.supervise();
        server
    }

    pub fn get(&self, spec: &ServerSpec, root: &Path) -> Option<ServerHandle> {
        let key = (root.to_path_buf(), spec.config_hash());
        self.0.servers.lock().get(&key).cloned()
    }

    /// Every server, oldest first.
    pub fn servers(&self) -> Vec<ServerHandle> {
        let mut servers: Vec<ServerHandle> = self.0.servers.lock().values().cloned().collect();
        servers.sort_by_key(ServerHandle::id);
        servers
    }

    /// Returns immediately. A later [`LspService::ensure`] can restart a stopped server.
    pub fn shutdown_all(&self) {
        for server in self.servers() {
            server.shutdown();
        }
    }

    pub async fn stop_all(&self) {
        let servers = self.servers();
        for server in &servers {
            server.shutdown();
        }
        join_all(servers.iter().map(ServerHandle::stopped)).await;
    }

    /// Running servers count as idle once lifecycle transitions finish.
    pub fn is_idle(&self) -> bool {
        self.servers().iter().all(|server| {
            matches!(
                server.phase(),
                ServerPhase::Running | ServerPhase::Stopped | ServerPhase::Failed
            )
        })
    }
}

impl std::fmt::Debug for LspService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspService")
            .field("servers", &self.servers())
            .finish()
    }
}
