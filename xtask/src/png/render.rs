// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Render JSON and Lua scenes in isolation with pinned fonts. Check the reported adapter
//! because a renderer may select another backend even with lavapipe installed.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::entries;
use super::scenes::{Scene, SceneKind};
use crate::cargo::{self, Build, Graph};
use crate::cmd;
use crate::isolated::{self, Isolation};
use crate::repo::Repo;
use crate::tree::{file_name, fresh_dir};

/// How lavapipe names itself as an adapter: it is Mesa's llvmpipe behind Vulkan.
pub(super) const LAVAPIPE_ADAPTER: &str = "llvmpipe";

const RENDER_LIMIT: Duration = Duration::from_secs(120);

const SCENE_RENDERER: (&str, &str) = ("ned-render", "scenes");

const GUI: (&str, &str) = ("ned", "ned-editor");

const TEST_LSP: (&str, &str) = ("ned-lsp", "ned-test-lsp");

const ICD_DIRS: &[&str] = &[
    "/usr/share/vulkan/icd.d",
    "/etc/vulkan/icd.d",
    "/usr/local/share/vulkan/icd.d",
];

#[derive(Debug, Default)]
pub(super) struct Renderers {
    pub(super) frame: Option<PathBuf>,
    pub(super) gui: Option<PathBuf>,
}

impl Renderers {
    pub(super) fn build(repo: &Repo, scenes: &[&Scene]) -> Result<Renderers> {
        let frames = scenes.iter().any(|s| s.kind == SceneKind::Frame);
        let lua = scenes.iter().any(|s| matches!(s.kind, SceneKind::Lua(_)));
        let frame = if frames { Some(scene_renderer(repo)?) } else { None };
        let gui = if lua { Some(gui(repo)?) } else { None };
        Ok(Renderers { frame, gui })
    }
}

pub(super) fn scene_renderer(repo: &Repo) -> Result<PathBuf> {
    let (package, name) = SCENE_RENDERER;
    let metadata = cargo::metadata(&repo.root, Graph::MembersOnly)?;
    let target = metadata
        .members()
        .filter(|p| p.name == package)
        .flat_map(|p| &p.targets)
        .find(|t| t.name == name && t.kind.iter().any(|k| k == "test"))
        .with_context(|| format!("{package} has no `{name}` test target to draw FrameSnap scenes"))?;
    let mut build = Build::new(repo, ["test", "-p", package, "--test", name, "--no-run"])?;
    build.add_required_features(&target.required_features);
    build
        .executables(true)?
        .remove(name)
        .with_context(|| format!("cargo built {package} but reported no `{name}` executable"))
}

/// Lua scenes using `t.lsp.server()` need `ned-test-lsp` beside `ned-editor`.
fn gui(repo: &Repo) -> Result<PathBuf> {
    let (package, name) = GUI;
    let (server_package, server) = TEST_LSP;
    Build::new(
        repo,
        [
            "build",
            "-p",
            package,
            "-p",
            server_package,
            "--bin",
            name,
            "--bin",
            server,
        ],
    )?
    .executables(false)?
    .remove(name)
    .with_context(|| format!("cargo built {package} but reported no `{name}` executable"))
}

pub(crate) fn lavapipe_manifest() -> Option<PathBuf> {
    env::var_os(LAVAPIPE_ICD_VAR)
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| find_lavapipe(ICD_DIRS.iter().map(Path::new)))
}

/// An external ICD manifest needs an absolute `library_path`.
const LAVAPIPE_ICD_VAR: &str = "NED_LAVAPIPE_ICD";

/// Prefer the host architecture on multilib systems.
fn find_lavapipe<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> Option<PathBuf> {
    let mut manifests: Vec<PathBuf> = dirs
        .into_iter()
        .filter_map(|dir| entries(dir).ok())
        .flatten()
        .filter(|path| {
            let name = file_name(path);
            name.starts_with("lvp_icd") && name.ends_with(".json")
        })
        .collect();
    manifests.sort_by_key(|path| !file_name(path).contains(env::consts::ARCH));
    manifests.into_iter().next()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Adapter {
    Lavapipe(PathBuf),
    Default,
}

impl Adapter {
    pub(crate) fn detect() -> Adapter {
        lavapipe_manifest().map_or(Adapter::Default, Adapter::Lavapipe)
    }

    /// Older Vulkan loaders use `VK_ICD_FILENAMES`. Inherited driver filters can hide lavapipe.
    pub(crate) fn apply(&self, cmd: &mut Command) {
        if let Adapter::Lavapipe(manifest) = self {
            cmd.env("VK_DRIVER_FILES", manifest)
                .env("VK_ICD_FILENAMES", manifest)
                .env_remove("VK_LOADER_DRIVERS_SELECT")
                .env_remove("VK_LOADER_DRIVERS_DISABLE");
        }
    }

    fn check(&self, named: &str) -> Result<()> {
        if let Adapter::Lavapipe(_) = self {
            ensure!(
                named.to_ascii_lowercase().contains(LAVAPIPE_ADAPTER),
                "it rendered on {named}, not on lavapipe ({LAVAPIPE_ADAPTER}): goldens are blessed and \
                 compared on lavapipe only"
            );
        }
        Ok(())
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Adapter::Lavapipe(manifest) => format!("rendering on lavapipe ({})", manifest.display()),
            Adapter::Default => format!(
                "lavapipe is not installed and `{LAVAPIPE_ICD_VAR}` names no manifest, so renders use the \
                 default adapter; the goldens are blessed on lavapipe, and pixels off by 1 are taken for this \
                 adapter's rounding (on Linux the user installs lavapipe with `sudo pacman -S vulkan-swrast`)"
            ),
        }
    }
}

/// Keep renders and logs private so concurrent runs sharing a target directory cannot overwrite them.
pub(super) struct RenderEnv {
    pub(super) renderers: Renderers,
    pub(super) adapter: Adapter,
    /// `ned-editor --render` also needs `--fonts-conf` to read the pinned fonts on every platform.
    pub(super) fonts: Option<PathBuf>,
    pub(super) isolation: Isolation,
}

#[derive(Debug)]
pub(super) struct Render {
    pub(super) png: PathBuf,
    pub(super) adapter: String,
}

impl RenderEnv {
    pub(super) fn new(
        repo: &Repo,
        renderers: Renderers,
        fonts: Option<PathBuf>,
        adapter: Adapter,
    ) -> Result<RenderEnv> {
        Ok(RenderEnv {
            renderers,
            adapter,
            fonts,
            isolation: Isolation::new(repo)?,
        })
    }

    pub(super) fn renders(&self) -> PathBuf {
        self.isolation.dir().join("renders")
    }

    pub(super) fn keep_renders(&mut self) {
        self.isolation.keep();
    }

    pub(super) fn render(&self, scene: &Scene, dir: &Path) -> Result<Render> {
        let png = dir.join("render.png");
        let mut cmd = match scene.kind {
            SceneKind::Frame => {
                let mut cmd = Command::new(program(self.renderers.frame.as_deref(), SCENE_RENDERER)?);
                cmd.arg("render").arg(&scene.path).arg(&png);
                cmd
            }
            SceneKind::Lua(params) => {
                let mut cmd = Command::new(program(self.renderers.gui.as_deref(), GUI)?);
                cmd.arg("--render")
                    .arg(&scene.path)
                    .arg("--size")
                    .arg(format!("{}x{}", params.cols, params.rows))
                    .arg("--scale")
                    .arg(params.scale.to_string());
                if let Some(fonts) = &self.fonts {
                    cmd.arg("--fonts-conf").arg(fonts);
                }
                cmd.arg("--out").arg(&png);
                cmd
            }
        };
        self.run(&mut cmd, dir, png)
    }

    /// Clear stale output before checking for the PNG. A private home and UTC keep
    /// displayed fixture paths (`~/…`) and timestamps identical across machines.
    fn run(&self, cmd: &mut Command, dir: &Path, png: PathBuf) -> Result<Render> {
        fresh_dir(dir)?;
        let home = dir.join("home");
        fs::create_dir(&home).with_context(|| format!("cannot create {}", home.display()))?;
        self.isolation.apply(cmd);
        cmd.env("NED_TEST_HOME", &home).env("HOME", &home);
        self.adapter.apply(cmd);
        cmd.env("TZ", "UTC0");
        if let Some(fonts) = &self.fonts {
            cmd.env("FONTCONFIG_FILE", fonts);
        }
        isolated::check_home(cmd)?;
        let run = cmd::run_bounded(cmd, RENDER_LIMIT, dir)?;
        let line = cmd::describe(cmd);
        let Some(status) = run.status else {
            bail!("`{line}` did not finish within {} s", RENDER_LIMIT.as_secs());
        };
        ensure!(
            status.success(),
            "`{line}` failed ({status}):\n{}",
            tail(&run.log, 20)
        );
        ensure!(png.is_file(), "`{line}` wrote no {}", png.display());
        let adapter = named_adapter(&run.log).with_context(|| {
            format!("`{line}` named no adapter: a renderer prints `rendering on <adapter>`")
        })?;
        self.adapter
            .check(&adapter)
            .with_context(|| format!("`{line}`"))?;
        Ok(Render { png, adapter })
    }
}

fn program<'a>(path: Option<&'a Path>, (package, name): (&str, &str)) -> Result<&'a Path> {
    path.with_context(|| format!("{package} `{name}` was not built"))
}

fn named_adapter(log: &str) -> Option<String> {
    log.lines()
        .find_map(|line| line.split_once("rendering on "))
        .map(|(_, adapter)| adapter.trim().to_owned())
        .filter(|adapter| !adapter.is_empty())
}

fn tail(log: &str, n: usize) -> String {
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}
