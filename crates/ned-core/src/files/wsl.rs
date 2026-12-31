// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Only `wsl.exe` knows which distribution a plain `wsl` command will start.

use std::path::Path;
use std::sync::Arc;

use ned_base::CancelToken;
use ned_platform::remote::wsl::{self, Feature};

use crate::command::{CmdError, CmdResult, cancellable};
use crate::cx::{AsyncCx, Cx};
use crate::option::OptType;
use crate::registry::{RegisterError, Registrar};
use crate::runtime::gate::InterruptOffer;
use crate::value::Value;

crate::declare_options! {
    /// What runs inside the WSL distribution for its folders (`/wsl:Debian:/home/me/p`, or
    /// `\\wsl.localhost\Debian\…`); everything else runs on Windows, in the folder as Windows names it.
    /// Windows only; ssh hosts run everything on the host.
    ///
    /// - `git`: the git UI and ned's git calls.
    /// - `search`: `grep.project`, `file.find_project`, the rg and fd pickers.
    /// - `lsp`: language servers.
    /// - `index`: `index.files`' listing command.
    /// - `compile`: compile, recompile, project tasks.
    /// - `shell`: the async shell, the directory buffers' `!` and `&`.
    /// - `terminal`: terminals opened in a WSL folder.
    ///
    /// The default keeps ned's own tools inside, where reading the files is fast (over Windows' share it
    /// is slow), and runs what you type on Windows, as in any other Windows folder: type `wsl make` to run
    /// a Linux command in the folder, or open the distribution's shell with `\[terminal.new_wsl]`. A
    /// feature moved inside runs its command line in the distribution's `sh`, and its terminals are your
    /// login shell there. A line that starts with `wsl` runs in the folder when it runs the folder's
    /// distribution (WSL's default, or named: `wsl -d Debian make`); in another distribution's folder a
    /// plain `wsl` runs as typed and ned says to add `-d`. A `wsl` later in the line (`cd build && wsl
    /// make`) or in a script starts in the home. `init.lua`: `ned.opt.wsl.run_inside = { "git", "search", "lsp", "index",
    /// "compile" }`; in `settings.toml`: `run_inside = ["git", "search", "lsp", "index", "compile"]` under
    /// `[wsl]`.
    pub RUN_INSIDE: Vec<Arc<str>> = "wsl.run_inside",
        default Feature::INSIDE_BY_DEFAULT.iter().map(|f| Arc::from(f.name())).collect(), scopes GLOBAL,
        type OptType::List(Box::new(OptType::Enum(Feature::ALL.iter().map(|f| Arc::from(f.name())).collect()))),
        example Feature::ALL.iter().map(|f| Arc::from(f.name())).collect(),
        apply apply_run_inside;
}

fn apply_run_inside(_cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    match args.first() {
        Some(Value::List(names)) => {
            wsl::set_run_inside(names.iter().filter_map(Value::as_str).filter_map(Feature::named));
        }
        _ => wsl::set_run_inside(Feature::INSIDE_BY_DEFAULT),
    }
    Ok(Value::Nil)
}

/// Looks up WSL's default distribution for a plain `wsl` command in a WSL folder.
/// If the lookup fails, the command runs without a hint.
pub async fn learn_default(core: &AsyncCx, feature: Feature, dir: &Path, line: &str) -> CmdResult {
    if !wsl::line_needs_default(feature, dir, line) {
        return Ok(());
    }
    let cancel = core.invocation().map_or_else(
        || CancelToken::quit_scoped(&core.services().interrupt.quit),
        |inv| inv.cancel,
    );
    // Keep quit working after the input gate releases a slow command.
    let _interrupt = InterruptOffer::for_work(core.runtime(), Some(&cancel));
    cancel.check()?;
    cancellable(&cancel, wsl::session_default()).await?;
    cancel.check()?;
    Ok(())
}

/// Show the shell's usual hint when a plain `wsl` will run in another distribution.
pub async fn shell_hint(core: &AsyncCx, dir: &Path, line: &str) -> CmdResult {
    learn_default(core, Feature::Shell, dir, line).await?;
    if let Some(hint) = wsl::line_hint(Feature::Shell, dir, line) {
        core.update(|cx| cx.editor().message(hint))?;
    }
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
