// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! ACP access is independent of project trust. All ACP agents share a grant for the project
//! root or, outside a project, the working directory. Only grants persist.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::CancelToken;
use ned_core::command::cancellable;
use ned_core::command::def::CmdResult;
use ned_core::command::invocation::Invocation;
use ned_core::files::visit::abbreviate;
use ned_core::project::root::find_root;
use ned_core::prompt::{Asker, choice};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::{AsyncCx, CmdError};
use ned_store::schema::acp_trust::{AcpTrust, DOCUMENT};
use ned_store::{DocHandle, DocSchema};

/// Keep a failed read distinct from quit. Only a failed read may lead to a new trust question.
async fn lookup(
    core: &AsyncCx,
    cwd: &Path,
    cancel: &CancelToken,
    store: &DocHandle<AcpTrust>,
) -> Result<(PathBuf, Result<Arc<AcpTrust>, String>), CmdError> {
    cancel.check()?;
    let _quit = cancel.offer_quit();
    let dir = find_root(core, cwd)
        .await?
        .map_or_else(|| cwd.to_path_buf(), |root| root.dir);
    let text = format!("Checking ACP trust for {}", abbreviate(&dir));
    let _activity = RunningActivity::begin_for(core, "agents.acp_trust", text, Some(cancel))?;
    let path = cancellable(cancel, core.services().vfs.canonicalize(&dir))
        .await?
        .unwrap_or(dir);
    let trust = cancellable(cancel, store.read_fresh()).await?;
    cancel.check()?;
    Ok((path, trust))
}

fn key(folder: &Path) -> Result<&str, CmdError> {
    folder.to_str().ok_or_else(|| {
        let shown = folder.display();
        CmdError::UserLiteral(format!("ACP agents cannot work in {shown}: its name is not valid text").into())
    })
}

/// A declined installation must leave no new folder grant. Merge the answer at its
/// original time so a later revocation during the download still wins.
pub(super) struct Grant {
    store: DocHandle<AcpTrust>,
    folder: String,
    pending: Option<AcpTrust>,
}

impl Grant {
    pub(super) fn remember(self) -> Result<(), CmdError> {
        if let Some(answer) = self.pending {
            self.store
                .update(|current| *current = AcpTrust::merge(answer, std::mem::take(current)));
        }
        if !self.store.get().trusts(&self.folder) {
            return Err(CmdError::Cancelled);
        }
        Ok(())
    }
}

/// Ask before starting an agent in a folder without a recorded grant.
///
/// # Errors
///
/// [`CmdError::Quit`] if the user quits. ACP requires UTF-8 paths, so an invalid folder name
/// returns [`CmdError::UserLiteral`].
pub(super) async fn allowed(
    core: &AsyncCx,
    asker: Asker,
    label: &str,
    cwd: &Path,
    origin: &mut choice::QuestionOrigin,
) -> Result<Option<Grant>, CmdError> {
    key(cwd)?;
    if !ned_acp::sessions::local(cwd) {
        return Err(CmdError::user(format!(
            "This buffer has no folder for {label} to work in"
        )));
    }
    let store = core.services().store.document::<AcpTrust>(DOCUMENT);
    let cancel = asker.cancel.clone();
    let (folder, trust) = lookup(core, cwd, &cancel, &store).await?;
    let key = key(&folder)?;
    if trust.is_ok_and(|trust| trust.trusts(key)) {
        return Ok(Some(Grant {
            store,
            folder: key.to_owned(),
            pending: None,
        }));
    }
    let question = format!(
        "Let {label} and other ACP agents work in {}? They can read and change files and run commands.",
        abbreviate(&folder)
    );
    if !origin.ask(core, choice::trusts(core, asker, &question)).await? {
        return Ok(None);
    }
    cancel.check()?;
    let now = ned_store::unix_seconds(SystemTime::now());
    let mut answer = (*store.get()).clone();
    answer.trust(key, now);
    Ok(Some(Grant {
        store,
        folder: key.to_owned(),
        pending: Some(answer),
    }))
}

/// `agents.acp_forget_trust`: forgets that ACP agents may work in the current buffer's folder.
pub(crate) async fn forget_command(core: AsyncCx, inv: Invocation) -> CmdResult {
    let dir = core.read(|r| inv.directory(r.editor()))?;
    let dir = dir
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| CmdError::user("This buffer has no folder"))?;
    let store = core.services().store.document::<AcpTrust>(DOCUMENT);
    let (folder, trust) = lookup(&core, &dir, &inv.cancel, &store).await?;
    trust.map_err(CmdError::user)?;
    let key = key(&folder)?;
    let mut forgot = false;
    inv.cancel.check()?;
    let now = ned_store::unix_seconds(SystemTime::now());
    store.update(|trust| forgot = trust.forget(key, now));
    let shown = abbreviate(&folder);
    let message = if forgot {
        format!("ACP agents will ask again before they work in {shown}")
    } else {
        format!("ACP agents were not trusted in {shown}")
    };
    core.update(|cx| cx.editor().message_literal(message))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ned_base::{CpuPool, PoolConfig, Prio};
    use ned_store::{StoreConfig, StoreService};

    use super::*;

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test holds the store's only I/O worker"
    )]
    fn quit_reaches_a_backgrounded_trust_lookup() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        let dir = h.fixture().dir().to_path_buf();
        let cpu = CpuPool::new(PoolConfig {
            io_workers: 1,
            ..PoolConfig::small()
        });
        let store = StoreService::open(StoreConfig {
            dir: dir.clone(),
            cpu: cpu.clone(),
            clock: h.core().services().clock.clone(),
            rt: h.core().services().rt.clone(),
        });
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let _worker = cpu.run(Prio::Io, CancelToken::never(), move |_| hold.recv());
        let doc = store.document::<AcpTrust>(DOCUMENT);
        let cancel = CancelToken::quit_scoped(&h.core().services().interrupt.quit);
        let token = cancel.clone();
        let (done, mut result) = tokio::sync::oneshot::channel();
        h.run("trust", move |core| async move {
            let _ = done.send(lookup(&core, &dir, &token, &doc).await);
        });
        cancel.detach();
        h.advance(Duration::from_millis(500));
        assert!(h.echo().is_some_and(|text| text.contains("Checking ACP trust")));
        h.interrupt();
        assert!(matches!(result.try_recv(), Ok(Err(CmdError::Cancelled))));
        drop(release);
    }
}
