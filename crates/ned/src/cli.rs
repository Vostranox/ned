// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

use ned_api_proto::handoff;
use ned_app::check_config::TextForm;
use ned_app::render_cli::RenderArgs;
use ned_app::runtime::StartupFile;
use ned_platform::autostart::{CLIENT_FRAME, FG_DAEMON};
use ned_platform::gui::keeper;

pub const USAGE: &str = "\
Usage: ned-editor [-Q | --safe] [--daemon | --fg-daemon] [[+LINE[:COL]] FILE…]
       ned-editor --render SCENE.lua [--size COLSxROWS] [--scale S]
               [--fonts-conf FILE] --out FILE.png
       ned-editor --test SCENARIO.lua
       ned-editor --check-config [--json]
       ned-editor --gen-meta [DIR]
       ned-editor --print-defaults toml|lua

Arguments:
  FILE…                       Visit the files, the last one in the window
  FILE:N[:C] or FILE:N-M      Visit a line, a column, or a range of whole lines
  +LINE[:COL]                 Put the next file's point at line LINE (and column
                              COL), counted from 1

Options:
  -Q, --bare                  Use the built-in defaults only: no startup files,
                              no state read or written
  --safe                      Skip your Lua code (init.lua, local.lua)
  --daemon                    Start ned's server without a window, detached from
                              this terminal; return once it answers (ned -c
                              opens its windows)
  --fg-daemon                 Run the server without a window, in the
                              foreground (systemd, launchd)
  --                          Take every later argument as a file
  -h, --help                  Print this help
  -V, --version               Print the version

Headless modes:
  --render SCENE.lua          Run a headless scene and draw its final frame
                              offscreen (default size 120x40, scale 1);
                              --fonts-conf FILE draws with only the fonts
                              that fontconfig file lists (the test fonts)
  --test SCENARIO.lua         Run a headless scenario of ned.test; exit status 1
                              when it fails
  --check-config              Load the startup files headless and report them;
                              exit status 1 on an error
  --json                      Print the --check-config report as JSON
  --gen-meta [DIR]            Write the LuaLS stubs of the API (default
                              <data>/meta) and exit
  --print-defaults toml|lua   Print defaults for global options as settings.toml
                              or for all options as init.lua

If ned is running, ned-editor opens a new window in it, like ned -c, then exits.
Use `server.exit` to stop the server. Without a daemon option, -Q and --safe
each open a separate editor that exits when you close its last window.";

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Gui(GuiArgs),
    Render(RenderArgs),
    Test(PathBuf),
    CheckConfig {
        json: bool,
    },
    GenMeta {
        /// The directory to write, `None` for the default (`<data>/meta`).
        dir: Option<PathBuf>,
    },
    PrintDefaults(TextForm),
    Vkbd,
    /// Started by `ned-clip` to serve copies after ned exits.
    KeepClipboard,
    Help,
    Version,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuiArgs {
    pub files: Vec<StartupFile>,
    /// `-Q`: built-in defaults only, no state read or written.
    pub bare: bool,
    /// `--safe`: no user Lua code.
    pub safe: bool,
    pub windowless: Option<Windowless>,
}

impl GuiArgs {
    pub fn options(&self) -> Vec<OsString> {
        let start = self.windowless.map(|mode| match mode {
            Windowless::Detach => "--daemon",
            Windowless::Foreground => FG_DAEMON,
            Windowless::ClientFrame => CLIENT_FRAME,
        });
        [start, self.bare.then_some("-Q"), self.safe.then_some("--safe")]
            .into_iter()
            .flatten()
            .map(OsString::from)
            .collect()
    }

    /// Whether this start can open its window in the user's running ned.
    pub fn hands_off(&self) -> bool {
        self.windowless.is_none() && !self.bare && !self.safe
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Windowless {
    Detach,
    Foreground,
    ClientFrame,
}

const MODES: [&str; 8] = [
    CLIENT_FRAME,
    "--render",
    "--test",
    "--check-config",
    "--gen-meta",
    "--print-defaults",
    "--vkbd",
    keeper::FLAG,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageError(pub String);

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

fn usage(message: impl Into<String>) -> UsageError {
    UsageError(message.into())
}

/// Parses the arguments after the program name.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, UsageError> {
    let mut args = args.into_iter();
    let mut gui = GuiArgs::default();
    let mut options_done = false;
    // The next file's `+LINE[:COL]`, zero-based.
    let mut at: Option<(u32, Option<u32>)> = None;
    while let Some(arg) = args.next() {
        let text = arg.to_str();
        if !options_done
            && let Some(position) = text.and_then(|a| a.strip_prefix('+')).and_then(handoff::position)
        {
            if at.replace(position).is_some() {
                return Err(usage("+LINE[:COL] needs a file"));
            }
            continue;
        }
        let option = text.filter(|a| !options_done && a.starts_with('-') && *a != "-");
        let Some(option) = option else {
            gui.files.push(StartupFile {
                path: arg.into(),
                at: at.take().map(|(line, col)| (line, col.unwrap_or(0))),
            });
            continue;
        };
        if MODES.contains(&option) && (gui != GuiArgs::default() || at.is_some()) {
            return Err(usage(format!(
                "{option} excludes FILE…, -Q, --safe and the daemon options"
            )));
        }
        match option {
            "--" => options_done = true,
            "-Q" | "--bare" => gui.bare = true,
            "--safe" => gui.safe = true,
            CLIENT_FRAME => {
                no_more(args, CLIENT_FRAME)?;
                gui.windowless = Some(Windowless::ClientFrame);
                return Ok(Command::Gui(gui));
            }
            "--daemon" | FG_DAEMON => {
                let mode = if option == "--daemon" {
                    Windowless::Detach
                } else {
                    Windowless::Foreground
                };
                if gui.windowless.replace(mode).is_some_and(|before| before != mode) {
                    return Err(usage("--daemon and --fg-daemon exclude each other"));
                }
            }
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--render" => return render(value(&mut args, "--render")?.into(), args),
            "--test" => {
                let file = value(&mut args, "--test")?;
                no_more(args, "--test")?;
                return Ok(Command::Test(file.into()));
            }
            "--check-config" => return check_config(args),
            "--gen-meta" => {
                let dir = args.next().map(PathBuf::from);
                no_more(args, "--gen-meta")?;
                return Ok(Command::GenMeta { dir });
            }
            "--print-defaults" => {
                let name = self::text(&mut args, "--print-defaults")?;
                let form = TextForm::named(&name)
                    .ok_or_else(|| usage(format!("--print-defaults takes toml or lua, not `{name}`")))?;
                no_more(args, "--print-defaults")?;
                return Ok(Command::PrintDefaults(form));
            }
            "--vkbd" => {
                no_more(args, "--vkbd")?;
                return Ok(Command::Vkbd);
            }
            keeper::FLAG => {
                no_more(args, keeper::FLAG)?;
                return Ok(Command::KeepClipboard);
            }
            other => return Err(usage(format!("unknown option `{other}`"))),
        }
    }
    if at.is_some() {
        return Err(usage("+LINE[:COL] needs a file"));
    }
    if gui.bare && gui.safe {
        return Err(usage("-Q and --safe exclude each other"));
    }
    Ok(Command::Gui(gui))
}

fn value(args: &mut impl Iterator<Item = OsString>, option: &str) -> Result<OsString, UsageError> {
    args.next()
        .ok_or_else(|| usage(format!("{option} needs a value")))
}

fn text(args: &mut impl Iterator<Item = OsString>, option: &str) -> Result<String, UsageError> {
    value(args, option)?
        .into_string()
        .map_err(|_| usage(format!("the value of {option} is not text")))
}

fn no_more(mut args: impl Iterator<Item = OsString>, mode: &str) -> Result<(), UsageError> {
    match args.next() {
        None => Ok(()),
        Some(extra) => Err(usage(format!(
            "unexpected `{}` after {mode}",
            extra.to_string_lossy()
        ))),
    }
}

fn render(scene: PathBuf, mut args: impl Iterator<Item = OsString>) -> Result<Command, UsageError> {
    let (mut cols, mut rows, mut scale, mut out, mut fonts_conf) = (120, 40, 1.0, None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--size") => (cols, rows) = size(&text(&mut args, "--size")?)?,
            Some("--scale") => scale = scale_of(&text(&mut args, "--scale")?)?,
            Some("--out") => out = Some(PathBuf::from(value(&mut args, "--out")?)),
            Some("--fonts-conf") => fonts_conf = Some(PathBuf::from(value(&mut args, "--fonts-conf")?)),
            _ => {
                return Err(usage(format!(
                    "unexpected `{}` after --render",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    let out = out.ok_or_else(|| usage("--render needs --out FILE.png"))?;
    Ok(Command::Render(RenderArgs {
        scene,
        cols,
        rows,
        scale,
        out,
        fonts_conf,
    }))
}

fn size(value: &str) -> Result<(u16, u16), UsageError> {
    let bad = || usage(format!("--size `{value}`: give COLSxROWS, as in 80x24"));
    let (cols, rows) = value.split_once('x').ok_or_else(bad)?;
    let cells = |n: &str| n.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(bad);
    Ok((cells(cols)?, cells(rows)?))
}

fn scale_of(value: &str) -> Result<f32, UsageError> {
    value
        .parse::<f32>()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
        .ok_or_else(|| {
            usage(format!(
                "--scale `{value}`: give a positive number, as in 2 or 1.5"
            ))
        })
}

fn check_config(args: impl Iterator<Item = OsString>) -> Result<Command, UsageError> {
    let mut json = false;
    for arg in args {
        match arg.to_str() {
            Some("--json") => json = true,
            _ => {
                return Err(usage(format!(
                    "unexpected `{}` after --check-config",
                    arg.to_string_lossy()
                )));
            }
        }
    }
    Ok(Command::CheckConfig { json })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Command, UsageError> {
        parse(args.iter().map(OsString::from))
    }

    fn file(path: &str) -> StartupFile {
        PathBuf::from(path).into()
    }

    #[test]
    fn help_fits_the_terminal_and_aligns_descriptions() {
        let problems = ned_api_proto::usage::misalignments(USAGE);
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn render_requires_an_output_and_positive_dimensions_and_scale() {
        assert_eq!(
            parse_str(&["--render", "scene.lua"]),
            Err(usage("--render needs --out FILE.png"))
        );
        for (flag, value) in [
            ("--size", "0x24"),
            ("--size", "80x0"),
            ("--size", "65536x24"),
            ("--size", "80,24"),
            ("--scale", "0"),
            ("--scale", "-1"),
            ("--scale", "NaN"),
            ("--scale", "inf"),
        ] {
            let error = parse_str(&["--render", "scene.lua", "--out", "scene.png", flag, value]).unwrap_err();
            assert!(error.0.contains(flag), "{flag} {value}: {error}");
        }
    }

    #[test]
    fn a_line_and_column_go_to_the_next_file() {
        assert!(parse_str(&["+2", "+3", "file"]).is_err());
        assert!(parse_str(&["file", "+2"]).is_err());
        let at = |path: &str, at| StartupFile {
            path: path.into(),
            at: Some(at),
        };
        assert_eq!(
            parse_str(&[
                "+3:7", "a.txt", "b.txt", "+2", "-", "+x", "++3", "+3:+7", "--", "+4", "+5"
            ]),
            Ok(Command::Gui(GuiArgs {
                files: vec![
                    at("a.txt", (2, 6)),
                    file("b.txt"),
                    at("-", (1, 0)),
                    file("+x"),
                    file("++3"),
                    file("+3:+7"),
                    file("+4"),
                    file("+5"),
                ],
                ..GuiArgs::default()
            })),
            "a malformed position and everything after -- are files"
        );
        assert!(
            parse_str(&["+3", "--test", "s.lua"]).is_err(),
            "a mode takes no position"
        );
    }

    #[test]
    fn headless_modes_take_their_own_arguments_only() {
        assert_eq!(parse_str(&["--test", "t.lua"]), Ok(Command::Test("t.lua".into())));
        assert!(parse_str(&["--test"]).is_err());
        assert!(parse_str(&["--test", "a.lua", "b.lua"]).is_err());
        assert_eq!(
            parse_str(&["--check-config", "--json"]),
            Ok(Command::CheckConfig { json: true })
        );
        assert!(parse_str(&["--check-config", "init.lua"]).is_err());
        assert_eq!(parse_str(&["--gen-meta"]), Ok(Command::GenMeta { dir: None }));
        assert_eq!(
            parse_str(&["--gen-meta", "meta"]),
            Ok(Command::GenMeta {
                dir: Some("meta".into())
            })
        );
        assert!(parse_str(&["--gen-meta", "a", "b"]).is_err());
        assert_eq!(
            parse_str(&["--print-defaults", "lua"]),
            Ok(Command::PrintDefaults(TextForm::Lua))
        );
        assert!(parse_str(&["--print-defaults"]).is_err());
        assert!(parse_str(&["--print-defaults", "json"]).is_err());
        assert!(parse_str(&["--print-defaults", "toml", "x"]).is_err());
        assert_eq!(parse_str(&["--keep-clipboard"]), Ok(Command::KeepClipboard));
        assert!(parse_str(&["--keep-clipboard", "x"]).is_err());
        assert_eq!(parse_str(&["--help"]), Ok(Command::Help));
        assert_eq!(parse_str(&["-V"]), Ok(Command::Version));
    }

    #[test]
    fn a_headless_mode_after_the_windows_arguments_is_a_usage_error() {
        for args in [
            &["README.md", "--render", "s.lua", "--out", "x.png"][..],
            &["-Q", "--check-config"],
            &["--safe", "--test", "t.lua"],
            &["--bare", "--vkbd"],
            &["README.md", "--keep-clipboard"],
        ] {
            let mode = args.iter().find(|a| MODES.contains(a)).expect("a mode");
            assert_eq!(
                parse_str(args),
                Err(usage(format!(
                    "{mode} excludes FILE…, -Q, --safe and the daemon options"
                ))),
                "{args:?}"
            );
        }
        assert_eq!(
            parse_str(&["--", "--test"]),
            Ok(Command::Gui(GuiArgs {
                files: vec![file("--test")],
                ..GuiArgs::default()
            })),
            "after -- a mode's name is a file"
        );
    }

    #[test]
    fn only_a_window_of_the_users_ned_goes_to_the_one_that_runs() {
        let hands_off = |args: &[&str]| matches!(parse_str(args), Ok(Command::Gui(gui)) if gui.hands_off());
        for args in [
            &[][..],
            &["notes.txt"],
            &["+3:7", "notes.txt"],
            &["--", "notes.txt"],
        ] {
            assert!(hands_off(args), "{args:?} opens a window of the running ned");
        }
        for args in [
            &["-Q"][..],
            &["--bare", "notes.txt"],
            &["--safe"],
            &["--daemon"],
            &["--fg-daemon"],
            &[CLIENT_FRAME],
            &["--test", "s.lua"],
            &["--render", "s.lua", "--out", "x.png"],
            &["--check-config"],
            &["--gen-meta"],
            &["--print-defaults", "toml"],
            &["--version"],
            &["--help"],
        ] {
            assert!(!hands_off(args), "{args:?} keeps an instance of its own");
        }
    }
}
