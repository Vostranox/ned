// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `ned-editor` runs the UI on the main thread and the editor on `ned-core`.

mod cli;
mod gui;
mod logging;
mod marker;
#[cfg(feature = "probes")]
mod probe;
#[cfg(feature = "test-hooks")]
mod vkbd;
mod vulkan;

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use ned_app::check_config;
use ned_app::headless::lua;
use ned_platform::autostart;
use ned_platform::dirs::Dirs;

use crate::cli::Command;

fn main() -> ExitCode {
    ned_platform::proc::install_interrupt_sender();
    let process_start = Instant::now();
    let command = match cli::parse(env::args_os().skip(1)) {
        Ok(command) => command,
        Err(err) => {
            ned_platform::gui::say_failure(
                "ned-editor",
                &format!("Usage: ned-editor [OPTION…] [FILE…] (see ned --help or ned-editor --help)\n{err}"),
            );
            return ExitCode::from(2);
        }
    };
    match &command {
        Command::KeepClipboard => {}
        Command::Gui(_) if autostart::detached() => {}
        // On Windows, join a waiting client's console for Ctrl-C without tying a window
        // to the lifetime of a shell that launched it directly.
        Command::Gui(args) if args.windowless.is_none() => ned_platform::gui::attach_handing_console(),
        _ => ned_platform::gui::attach_console(),
    }
    if !matches!(command, Command::Gui(_))
        && let Err(err) = ned_platform::proc::contain_editor()
    {
        ned_platform::gui::say_failure("ned-editor", &err.to_string());
        return ExitCode::FAILURE;
    }
    match command {
        Command::Gui(args) => gui::run(args, process_start),
        Command::Render(args) => render(&args),
        Command::Test(scenario) => test(&scenario),
        Command::CheckConfig { json } => check(json),
        Command::GenMeta { dir } => gen_meta(dir),
        Command::PrintDefaults(form) => print_defaults(form),
        Command::Vkbd => vkbd(),
        Command::KeepClipboard => ned_platform::gui::keeper::run(),
        Command::Help => report(format_args!("{}\n", cli::USAGE)),
        Command::Version => report(concat!("ned-editor ", env!("CARGO_PKG_VERSION"), "\n")),
    }
}

fn report(text: impl std::fmt::Display) -> ExitCode {
    if ned_cli::write_report("ned-editor", text) == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// PNG goldens require plain text rendering and, for pinned fonts, the same rasterizer
/// (swash) and pixels per point on every platform.
#[cfg(feature = "offscreen")]
fn render(args: &ned_app::render_cli::RenderArgs) -> ExitCode {
    use std::io;

    use ned_display::TextRendering;
    use ned_render::{FaceLoading, FontBook, FontConfig};

    logging::init(None, None);
    let pinned = args.fonts_conf.clone();
    let config = FontConfig {
        text: TextRendering::PLAIN,
        portable_glyphs: pinned.is_some(),
        px_per_pt: if pinned.is_some() {
            ned_platform::fonts::PINNED_PX_PER_PT
        } else {
            ned_platform::fonts::dpi_rule()
        },
        ..FontConfig::default()
    };
    let load = |config: &FontConfig| {
        match &pinned {
            Some(conf) => ned_platform::fonts::config_source(conf),
            None => ned_platform::fonts::system_source(),
        }
        .and_then(|source| FontBook::load(&*source, config, FaceLoading::Inline))
        .map_err(io::Error::other)
    };
    let fonts = match load(&config) {
        Ok(fonts) => fonts,
        Err(err) => {
            eprintln!("ned-editor: no usable font: {err}");
            return ExitCode::FAILURE;
        }
    };
    match ned_app::render_cli::render(args, fonts, load) {
        Ok(rendered) => report(format_args!(
            "ned-editor: {} -> {} ({}x{})\n",
            args.scene.display(),
            args.out.display(),
            rendered.size_px.0,
            rendered.size_px.1
        )),
        Err(err) => {
            eprintln!("ned-editor: {}: {err}", args.scene.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(feature = "offscreen"))]
fn render(_args: &ned_app::render_cli::RenderArgs) -> ExitCode {
    eprintln!("ned-editor: this build has no offscreen renderer (feature `offscreen`)");
    ExitCode::FAILURE
}

fn test(scenario: &Path) -> ExitCode {
    logging::init(None, None);
    match lua::run_file(scenario) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ned-editor: {}: {err}", scenario.display());
            ExitCode::FAILURE
        }
    }
}

fn check(json: bool) -> ExitCode {
    logging::init(None, None);
    let checked = Dirs::from_env().map_err(|err| err.to_string()).and_then(|dirs| {
        check_config::check(&dirs, env::current_dir().unwrap_or_default()).map_err(|err| err.to_string())
    });
    let units = match checked {
        Ok(units) => units,
        Err(err) => {
            eprintln!("ned-editor: {err}");
            return ExitCode::FAILURE;
        }
    };
    let output = if json {
        check_config::json_report(&units)
    } else {
        check_config::text_report(&units)
    };
    let status = report(output);
    if check_config::passed(&units) {
        status
    } else {
        ExitCode::FAILURE
    }
}

fn print_defaults(form: check_config::TextForm) -> ExitCode {
    logging::init(None, None);
    let text = Dirs::from_env().map_err(|err| err.to_string()).and_then(|dirs| {
        check_config::print_defaults(&dirs, env::current_dir().unwrap_or_default(), form)
            .map_err(|err| err.to_string())
    });
    match text {
        Ok(text) => report(text),
        Err(err) => {
            eprintln!("ned-editor: {err}");
            ExitCode::FAILURE
        }
    }
}

fn gen_meta(dir: Option<PathBuf>) -> ExitCode {
    logging::init(None, None);
    let written = Dirs::from_env().map_err(|err| err.to_string()).and_then(|dirs| {
        let out = dir.unwrap_or_else(|| check_config::default_meta_dir(&dirs));
        check_config::gen_meta(&dirs, env::current_dir().unwrap_or_default(), &out)
            .map_err(|err| format!("{}: {err}", out.display()))
    });
    match written {
        Ok(files) => {
            for file in files {
                if report(format_args!("{}\n", file.display())) == ExitCode::FAILURE {
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("ned-editor: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(feature = "test-hooks")]
fn vkbd() -> ExitCode {
    vkbd::run()
}

#[cfg(not(feature = "test-hooks"))]
fn vkbd() -> ExitCode {
    eprintln!("ned-editor: the virtual keyboard is part of test-hooks builds only");
    ExitCode::from(2)
}
