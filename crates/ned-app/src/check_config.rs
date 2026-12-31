// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Headless configuration checks and Lua metadata generation use the user's configuration
//! without starting network services or writing editor state.

use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_base::{CpuPool, PoolConfig, RealClock};
use ned_core::AsyncCx;
use ned_display::MetricsTable;
pub use ned_edit::settings::TextForm;
use ned_lua::stubs::{self, StubError};
use ned_lua::unit::{self, Diagnostic, DiagnosticLevel, UnitOutcome, UnitReport};
use ned_platform::dirs::Dirs;
use serde_json::{Value, json};
use tokio::task::LocalSet;

use crate::assemble::{self, AssembleError, AssemblyConfig, ServiceOverrides};
use crate::runtime;

#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    #[error("cannot start the check: {0}")]
    Io(#[from] io::Error),
    #[error("cannot {operation} {}: {source}", path.display())]
    Output {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error(transparent)]
    Assemble(#[from] AssembleError),
    #[error(transparent)]
    Stubs(#[from] StubError),
}

fn headless<T, F>(dirs: &Dirs, cwd: PathBuf, f: impl FnOnce(AsyncCx) -> F) -> Result<T, CheckError>
where
    F: Future<Output = T>,
{
    assemble::init_process();
    let services = runtime::services_runtime()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (core_parts, _ui) = assemble::parts(AssemblyConfig {
        clock: Arc::new(RealClock),
        services_rt: services.handle().clone(),
        cpu: CpuPool::new(PoolConfig::for_machine()),
        dirs: dirs.clone(),
        cwd,
        size_px: (640, 480),
        scale: 1.0,
        metrics: MetricsTable::default(),
        wake_ui: Arc::new(|| {}),
        services: ServiceOverrides::default(),
    });
    let local = LocalSet::new();
    let core_loop = local.block_on(&rt, async { assemble::build_core(core_parts) })?;
    let core = core_loop.core().clone();
    local.spawn_local(core_loop.run());
    Ok(local.block_on(&rt, f(core)))
}

/// Returns the reports in the same order as windowed startup.
pub fn check(dirs: &Dirs, cwd: PathBuf) -> Result<Vec<UnitReport>, CheckError> {
    let config = dirs.config().to_path_buf();
    headless(dirs, cwd, |core| async move {
        let info = runtime::StartupInfo::default();
        let mut reports = runtime::early_config(&core, info, &config).await;
        unit::begin_config_check(&core).await;
        runtime::startup_lua(&core, info, &config, &mut reports).await;
        unit::finish_config_check(&core, &mut reports).await;
        reports
    })
}

pub fn default_meta_dir(dirs: &Dirs) -> PathBuf {
    dirs.data().join("meta")
}

/// Load the configuration so the stubs include the user's commands and options.
#[expect(
    clippy::disallowed_methods,
    reason = "writes the stubs after its editor has ended"
)]
pub fn gen_meta(dirs: &Dirs, cwd: PathBuf, out: &Path) -> Result<Vec<PathBuf>, CheckError> {
    let config = dirs.config().to_path_buf();
    let generated = headless(dirs, cwd, |core| async move {
        unit::run_startup(&core, &config).await;
        stubs::generate(&core)
    })??;
    fs::create_dir_all(out).map_err(|source| CheckError::Output {
        operation: "create stub directory",
        path: out.to_path_buf(),
        source,
    })?;
    let mut written = Vec::with_capacity(generated.files.len());
    for file in generated.files {
        let path = out.join(file.name);
        fs::write(&path, file.text).map_err(|source| CheckError::Output {
            operation: "write stub",
            path: path.clone(),
            source,
        })?;
        written.push(path);
    }
    Ok(written)
}

/// Load the user's packages so their options appear among the defaults.
pub fn print_defaults(dirs: &Dirs, cwd: PathBuf, form: TextForm) -> Result<String, CheckError> {
    let config = dirs.config().to_path_buf();
    headless(dirs, cwd, move |core| async move {
        unit::run_startup(&core, &config).await;
        core.read(|r| ned_edit::settings::defaults_text(r.editor(), form))
            .unwrap_or_default()
    })
}

fn diagnostics(units: &[UnitReport]) -> impl Iterator<Item = &Diagnostic> {
    units.iter().flat_map(|unit| &unit.diagnostics)
}

pub fn passed(units: &[UnitReport]) -> bool {
    units.iter().all(UnitReport::ok) && diagnostics(units).all(|d| d.level != DiagnosticLevel::Error)
}

pub fn text_report(units: &[UnitReport]) -> String {
    if units.is_empty() {
        return "[ned][ok] no startup files\n".to_owned();
    }
    let mut text = String::new();
    for line in units.iter().flat_map(UnitReport::lines) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

pub fn json_report(units: &[UnitReport]) -> String {
    let report = json!({
        "ok": passed(units),
        "units": units.iter().map(unit_json).collect::<Vec<_>>(),
        "diagnostics": diagnostics(units).map(diagnostic_json).collect::<Vec<_>>(),
    });
    format!("{report}\n")
}

fn unit_json(unit: &UnitReport) -> Value {
    let mut entry = json!({
        "unit": unit.name.as_ref(),
        "status": unit.outcome.status(),
        "ms": unit.millis(),
    });
    if unit.io_millis() > 0.0 {
        entry["io_ms"] = json!(unit.io_millis());
    }
    if let Some(error) = unit.outcome.error() {
        entry["error"] = json!(error);
        entry["rolled_back"] = json!({
            "commands": unit.rolled_back.commands,
            "bindings": unit.rolled_back.bindings,
            "hooks": unit.rolled_back.hooks,
            "tasks": unit.rolled_back.tasks,
        });
    }
    if let UnitOutcome::Failed {
        traceback: Some(traceback),
        ..
    } = &unit.outcome
    {
        entry["traceback"] = json!(traceback.as_ref());
    }
    entry
}

fn diagnostic_json(diagnostic: &Diagnostic) -> Value {
    json!({
        "level": diagnostic.level,
        "where": diagnostic.place.as_ref(),
        "message": diagnostic.message.as_ref(),
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_methods,
        reason = "the test thread prepares files and waits for the editor"
    )]

    use std::time::Duration;

    use ned_lua::unit::Registered;

    use super::*;

    #[test]
    fn configuration_tools_read_autostart_without_writing_a_login_item() {
        let iso = crate::headless::isolation::Isolation::new().unwrap();
        let config = iso.dirs().config().to_owned();
        fs::write(config.join("settings.toml"), "[server]\nautostart = true\n").unwrap();
        headless(iso.dirs(), iso.root().to_owned(), |core| async move {
            let reports = unit::run_startup(&core, &config).await;
            assert!(passed(&reports), "{}", text_report(&reports));
            let enabled = core
                .read(|r| {
                    ned_core::option::frame_opt(r.editor(), crate::server::AUTOSTART, Default::default())
                })
                .unwrap();
            assert!(enabled, "the setting must survive validation");
            let tasks = core.live_tasks();
            assert!(!tasks.iter().any(|(name, _)| name.as_ref() == "server.autostart"));
        })
        .unwrap();
    }

    fn report(outcome: UnitOutcome) -> UnitReport {
        UnitReport {
            name: Arc::from("init.lua"),
            outcome,
            elapsed: Duration::from_micros(4_130),
            rolled_back: Registered {
                commands: 1,
                bindings: 2,
                ..Registered::default()
            },
            io: Duration::ZERO,
            diagnostics: Vec::new(),
        }
    }

    fn settings(level: DiagnosticLevel) -> UnitReport {
        UnitReport {
            name: Arc::from("settings.toml"),
            diagnostics: vec![Diagnostic {
                level,
                place: Arc::from("settings.toml:7:8"),
                message: Arc::from("unknown option `x.y`"),
            }],
            ..report(UnitOutcome::Ok)
        }
    }

    #[test]
    fn json_reports_follow_g_cfg() {
        let ok = report(UnitOutcome::Ok);
        let failed = report(UnitOutcome::Failed {
            message: Arc::from("init.lua:42: attempt to index a nil value"),
            traceback: Some(Arc::from("stack traceback:")),
        });
        let parsed: Value =
            serde_json::from_str(&json_report(&[settings(DiagnosticLevel::Warning), ok, failed])).unwrap();
        assert_eq!(parsed["ok"], json!(false));
        assert_eq!(
            parsed["units"][1],
            json!({"unit": "init.lua", "status": "ok", "ms": 4.1})
        );
        assert_eq!(parsed["units"][2]["status"], json!("error"));
        assert_eq!(
            parsed["units"][2]["error"],
            json!("init.lua:42: attempt to index a nil value")
        );
        assert_eq!(parsed["units"][2]["traceback"], json!("stack traceback:"));
        assert_eq!(parsed["units"][2]["rolled_back"]["bindings"], json!(2));
        assert_eq!(
            parsed["diagnostics"],
            json!([{"level": "warning", "where": "settings.toml:7:8", "message": "unknown option `x.y`"}])
        );
    }
}
