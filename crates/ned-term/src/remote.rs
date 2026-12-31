// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::command::args::{ArgSpec, ArgValue, Args, Choice, SourceSpec};
use ned_core::command::invocation::Invocation;
use ned_core::prompt::{self, Asker};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::shell::ShellKind;
use ned_core::{AsyncCx, CmdError, CmdResult, CommandDef, Handler};
use ned_display::TermState;
use ned_platform::fs::ssh::RemoteName;
use ned_platform::remote::{host, names, process, wsl};

use crate::manager::{self, Placement, TermKind, TermSpec};

/// `mosh` execs `mosh-client`.
pub(crate) const REMOTE_CLIENTS: [&str; 3] = ["ssh", "mosh", "mosh-client"];

pub fn host_prefix(dir: &Path) -> Option<String> {
    RemoteName::parse(dir).map(|name| name.prefix())
}

/// While the host name for `prefix` is unknown, any host name passes. Once the probe supplies it,
/// the URI must have an empty host, `localhost` or a name with the same first label.
pub fn reported_dir(prefix: &str, raw: &str) -> Option<PathBuf> {
    names::reported_dir(prefix, raw, host::node_of(prefix).as_deref())
}

/// A missing file allows another location to be tried. A failed lookup on a host does not.
pub(crate) fn path_kind(
    path: &Path,
    status: std::io::Result<ned_platform::fs::Stat>,
) -> Result<Option<ned_platform::fs::FileKind>, String> {
    match status {
        Ok(stat) => Ok(Some(stat.kind)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

/// A control character can clear the prompt and run the rest of the name as a command.
pub(crate) fn typeable(dir: &Path) -> CmdResult {
    let typed = dir
        .to_str()
        .is_some_and(|s| !s.is_empty() && !s.chars().any(char::is_control));
    typed
        .then_some(())
        .ok_or_else(|| CmdError::user("That directory cannot be typed at a shell prompt"))
}

/// Let WSL translate drive paths so it uses the distribution's configured mount root.
pub(crate) async fn shell_directory(
    kind: ShellKind,
    start_dir: &Path,
    dir: &Path,
) -> Result<(ShellKind, PathBuf), CmdError> {
    typeable(dir)?;
    let dir = ned_platform::fs::ssh::as_remote(dir);
    let Some(host) = RemoteName::parse(start_dir) else {
        if let Some(share) = wsl::windows_dir(&dir) {
            return Ok((kind, share));
        }
        if RemoteName::parse(&dir).is_some() {
            return Err(CmdError::user("That directory is on another host"));
        }
        return Ok((kind, dir.into_owned()));
    };
    let path = if let Some(remote) = RemoteName::parse(&dir) {
        if host.hops() != remote.hops() {
            return Err(CmdError::user("That directory is on another host"));
        }
        if ned_platform::path::is_posix_absolute(remote.path()) {
            remote.path().to_owned()
        } else {
            let probe = ned_platform::remote::connection_of(start_dir)
                .and_then(|(conn, _)| conn.probe())
                .ok_or_else(|| CmdError::user("The remote home directory is unknown"))?;
            remote.host_path(&probe.home)
        }
    } else if dir.is_absolute() && !ned_platform::path::is_posix_absolute(&dir) {
        if wsl::distro_of(start_dir).is_none() {
            return Err(CmdError::user("That directory is on another host"));
        }
        let (conn, _) = ned_platform::remote::connection_of(start_dir)
            .ok_or_else(|| CmdError::user("The WSL connection is unavailable"))?;
        let argv = [
            OsString::from("wslpath"),
            OsString::from("-u"),
            dir.into_owned().into_os_string(),
        ];
        let out = conn
            .exec(&argv, None, &[])
            .await
            .map_err(|err| CmdError::user(err.to_string()))?;
        if !out.success() {
            return Err(CmdError::user(format!(
                "wslpath: {}",
                String::from_utf8_lossy(&out.stderr).trim_end()
            )));
        }
        names::host_path_of_bytes(out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout))
    } else if dir.has_root() {
        // A local root may lack a drive letter on Windows.
        if wsl::distro_of(start_dir).is_some() {
            let name = host.with_path(&dir).to_path();
            let path = ned_platform::path::shown(&name);
            return Err(CmdError::UserLiteral(
                format!("For WSL, use {path} or include the Windows drive letter.").into(),
            ));
        }
        return Err(CmdError::user("That directory is on another host"));
    } else {
        dir.into_owned()
    };
    Ok((kind, path))
}

pub(crate) async fn discover<T>(
    core: &AsyncCx,
    cancel: &ned_base::CancelToken,
    listing: impl Future<Output = T>,
) -> Result<T, CmdError> {
    cancel.check()?;
    let _activity = core.update(|cx| {
        ned_core::redisplay::modeline::WorkerActivity::begin(
            cx,
            "Checking WSL distributions".to_owned(),
            Some("keyboard.quit_dwim"),
        )
    })?;
    let found = ned_core::command::args::cancellable(cancel, listing).await?;
    cancel.check()?;
    Ok(found)
}

/// Skip the WSL default lookup unless it could change the selection.
async fn preferred(
    distros: &[String],
    here: Option<&str>,
    default: impl Future<Output = Option<String>>,
) -> usize {
    let position = |name: &str| distros.iter().position(|d| d.eq_ignore_ascii_case(name));
    match here.and_then(position) {
        Some(at) => at,
        None if distros.len() > 1 => default.await.as_deref().and_then(position).unwrap_or(0),
        None => 0,
    }
}

fn new_wsl(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if !wsl::offered() {
            return Err(CmdError::user("terminal.new_wsl: wsl.exe is not installed"));
        }
        let dir = core
            .read(|r| inv.directory(r.editor()))?
            .ok_or(CmdError::Cancelled)?;
        let here = wsl::distro_of(&dir);
        let (cached, listing) = core.update(|cx| ned_core::files::remote::list_distros(cx.editor()))?;
        let (listed, first) = discover(&core, &inv.cancel, async {
            let listed = listing.await;
            let names = listed.as_ref().map_or(&cached, |d| &d.visible);
            let first = preferred(names, here.as_deref(), wsl::default_distro()).await;
            (listed, first)
        })
        .await?;
        let mut distros = match listed {
            Ok(listed) if listed.all_hidden => {
                return Err(CmdError::user(
                    "wsl.hidden_distros hides all installed WSL distributions",
                ));
            }
            Ok(listed) => listed.visible,
            Err(err) if cached.is_empty() => {
                return Err(CmdError::user(format!("WSL discovery failed: {err}")));
            }
            Err(err) => {
                core.update(|cx| {
                    cx.editor().message(format!(
                        "WSL discovery failed: {err}. Using the last distribution list."
                    ))
                })?;
                cached
            }
        };
        if distros.is_empty() {
            return Err(CmdError::user(
                "No WSL distribution is installed (wsl.exe -l lists none)",
            ));
        }
        distros[..=first].rotate_right(1);
        let spec = ArgSpec::Choose {
            prompt: Arc::from(format!("WSL distribution (default {}): ", distros[0])),
            source: SourceSpec::Ordered(distros.iter().map(|d| Choice::new(d.as_str(), [])).collect()),
        };
        let ArgValue::Text(chosen) = prompt::ask(&core, Asker::of(&inv), &spec, None).await? else {
            return Err(CmdError::Cancelled);
        };
        let chosen = if chosen.trim().is_empty() {
            Arc::from(distros[0].as_str())
        } else {
            chosen
        };
        if !distros.iter().any(|d| **d == *chosen) {
            return Err(CmdError::user(format!("No WSL distribution {chosen}")));
        }
        let cwd = if here
            .as_ref()
            .is_some_and(|here| here.eq_ignore_ascii_case(&chosen))
        {
            dir
        } else {
            PathBuf::from(format!("/{}:{chosen}:~", wsl::WSL))
        };
        let spec = TermSpec {
            name: Arc::clone(&chosen),
            kind: TermKind::Shell,
            // An explicit login shell overrides `wsl.run_inside` for this distribution.
            argv: process::login_shell(),
            cwd,
            env: Vec::new(),
            placement: Placement::Window,
            state: TermState::Char,
            follow: false,
        };
        core.update(|cx| manager::spawn(cx, spec).map(drop))?
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.command(
        CommandDef::anywhere(
            "terminal.new_wsl",
            "Open a terminal running a WSL distribution's shell (Windows only): the distribution asked \
             for, this folder's or WSL's default first, started in this folder when it is that \
             distribution's, else in its home. A terminal opened in a WSL folder otherwise runs Windows' \
             shell there (`wsl.run_inside`).",
            Handler::Async(new_wsl),
        )
        .only_on("Windows", ned_platform::RUNNING_ON_WINDOWS),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_error_does_not_allow_a_fallback_to_a_different_file() {
        use ned_platform::fs::{FileKind, Stat};
        use std::io::ErrorKind;
        let path = Path::new("/ssh:host:/work/main.c");
        assert_eq!(path_kind(path, Err(ErrorKind::NotFound.into())), Ok(None));
        for kind in [ErrorKind::PermissionDenied, ErrorKind::ConnectionReset] {
            assert!(path_kind(path, Err(kind.into())).unwrap_err().contains("main.c"));
        }
        assert_eq!(path_kind(path, Ok(Stat::default())), Ok(Some(FileKind::File)));
    }

    #[test]
    fn cancelling_discovery_releases_the_editor_before_the_listing_returns() {
        use futures_util::FutureExt;
        use ned_app::headless::{Harness, HarnessOpts};
        let h = Harness::new(HarnessOpts::default()).expect("editor");
        let cancel = ned_base::CancelToken::detached();
        let (finish, listing) = tokio::sync::oneshot::channel::<()>();
        let mut wait = Box::pin(discover(h.core(), &cancel, listing));
        assert!(wait.as_mut().now_or_never().is_none());
        cancel.cancel();
        assert!(matches!(wait.now_or_never(), Some(Err(CmdError::Cancelled))));
        drop(finish);
    }

    #[test]
    fn cd_uses_the_shells_path_and_syntax_on_its_host() {
        use futures_util::FutureExt;
        let cd = |kind, start: &str, dir: &str| {
            shell_directory(kind, Path::new(start), Path::new(dir))
                .now_or_never()
                .expect("answered at once")
        };
        let (start, picked) = ("/ssh:dev@box:/home/dev", "/ssh:dev@box:/srv/a b");
        for kind in [ShellKind::Posix, ShellKind::Fish, ShellKind::Pwsh] {
            assert_eq!(
                cd(kind, start, picked).expect("same host"),
                (kind, PathBuf::from("/srv/a b")),
                "the host's own shell"
            );
        }
        assert!(cd(ShellKind::Posix, "/ssh:other:/", picked).is_err());
        assert!(cd(ShellKind::Posix, "/home/dev", picked).is_err());
        assert_eq!(
            cd(ShellKind::Posix, start, "/ssh:dev@box:/").expect("its root"),
            (ShellKind::Posix, PathBuf::from("/"))
        );
        for local in ["/srv", &ned_platform::test_tools::abs("/srv")] {
            assert!(cd(ShellKind::Posix, start, local).is_err(), "local path {local}");
        }
        assert_eq!(
            cd(ShellKind::Posix, start, "src/lib").expect("relative to the remote shell"),
            (ShellKind::Posix, PathBuf::from("src/lib"))
        );
        assert!(
            cd(ShellKind::Posix, start, "/ssh:dev@box:/a\nb").is_err(),
            "a control character"
        );

        ned_platform::fs::ssh::register_method(wsl::METHOD);
        let start = "/wsl:Debian:/home/dev";
        let err = cd(ShellKind::Posix, start, "/srv").expect_err("no drive or distribution");
        let suggestion = "/wsl:Debian:/srv";
        assert!(err.to_string().contains(suggestion), "{err}");
        assert_eq!(
            cd(ShellKind::Posix, start, suggestion).expect("the suggested WSL path"),
            (ShellKind::Posix, PathBuf::from("/srv"))
        );
    }
}
