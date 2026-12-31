// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Claim the instance and listen on its socket. Directory, lock and helper setup
//! can block and belong on the blocking pool.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ned_core::registry::{RegisterError, Registrar};
use ned_platform::env::shell::ShellKind;
use ned_platform::ipc::{self, instance};
use ned_proc::{EnvPolicy, Reach};

use super::{
    ASKPASS_HELPER, CLI, EDIT_HELPER, Endpoint, ServerOptions, Shared, Status, conn, down, program_file,
    sibling_cli,
};

/// An exhausted descriptor table can make accept fail in a tight loop.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

const EDITOR_VARS: [&str; 4] = ["EDITOR", "VISUAL", "GIT_EDITOR", "GIT_SEQUENCE_EDITOR"];

const ASKPASS_VARS: [&str; 3] = ["GIT_ASKPASS", "SSH_ASKPASS", "SUDO_ASKPASS"];

pub(crate) async fn run(shared: Arc<Shared>, options: ServerOptions) {
    let export = options.export;
    let prepared = tokio::task::spawn_blocking(move || prepare(options)).await;
    let (mut claimed, endpoint) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(why)) => return fail(&shared, why),
        Err(join) => return fail(&shared, format!("the server's setup failed: {join}")),
    };
    let listener = match claimed.listen() {
        Ok(listener) => listener,
        Err(err) => return fail(&shared, down("cannot listen", &err)),
    };
    let endpoint = shared.endpoint.get_or_init(|| endpoint).clone();
    if export {
        publish(&shared.env, &endpoint, true);
    }
    shared.status.send_replace(Status::Listening);
    tracing::info!(target: "ned_api", socket = %endpoint.socket, "listening");
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, cred)) => {
                    shared.rt.spawn(conn::serve(Arc::clone(&shared), stream, cred));
                }
                Err(err) => {
                    tracing::warn!(target: "ned_api", %err, "a connection could not be accepted");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                }
            },
            () = shared.stop.cancelled() => break,
        }
    }
    if export {
        publish(&shared.env, &endpoint, false);
    }
    drop(listener);
    // Dropping the claim removes the socket and releases the lock: a few syscalls, off the core.
    let _ = tokio::task::spawn_blocking(move || drop(claimed)).await;
    shared.status.send_replace(Status::Down("stopped".to_owned()));
}

fn fail(shared: &Shared, why: String) {
    tracing::warn!(target: "ned_api", "ned-api does not listen: {why}");
    shared.status.send_replace(Status::Down(why));
}

#[expect(clippy::disallowed_methods, reason = "runs on a blocking thread")]
fn prepare(options: ServerOptions) -> Result<(instance::Instance, Endpoint), String> {
    let pid = std::process::id();
    let claimed = if options.secondary {
        instance::claim_secondary(&options.dir, pid)
    } else {
        instance::claim(&options.dir, pid)
    }
    .map_err(|err| down("the socket directory", &err))?;
    let cli = options
        .cli
        .or_else(|| std::env::current_exe().ok().and_then(|exe| sibling_cli(&exe)));
    let links = claimed.bin_dir();
    let edit = cli.as_deref().and_then(|cli| helper(&links, cli, EDIT_HELPER));
    let askpass = cli.as_deref().and_then(|cli| helper(&links, cli, ASKPASS_HELPER));
    // Put only the link directory on `PATH` so shells cannot pick up sibling build artifacts.
    let bin = cli
        .as_deref()
        .and_then(|cli| bin_link(&links, cli, CLI))
        .map(|_| links);
    let endpoint = Endpoint {
        socket: claimed.endpoint().clone(),
        instance: claimed.name().to_owned(),
        cli,
        edit,
        askpass,
        bin,
    };
    Ok((claimed, endpoint))
}

#[expect(
    clippy::disallowed_methods,
    reason = "called by `prepare` on a blocking thread"
)]
fn helper(bin: &Path, cli: &Path, name: &str) -> Option<PathBuf> {
    let installed = cli
        .parent()
        .map(|d| d.join(program_file(name)))
        .filter(|p| p.exists());
    installed.or_else(|| bin_link(bin, cli, name))
}

fn bin_link(bin: &Path, cli: &Path, name: &str) -> Option<PathBuf> {
    ipc::prepare_private_dir(bin).ok()?;
    let link = bin.join(program_file(name));
    match ipc::link(cli, &link) {
        Ok(()) => Some(link),
        Err(err) => {
            tracing::warn!(target: "ned_api", %err, "no {name} link");
            None
        }
    }
}

fn publish(env: &EnvPolicy, endpoint: &Endpoint, on: bool) {
    let set = |name: &str, value: Option<&OsStr>| {
        let value = value.filter(|_| on).map(OsString::from);
        env.export(name, value, Reach::ALL);
    };
    let set_path = |name: &str, value: Option<&Path>| set(name, value.map(Path::as_os_str));
    set("NED_SOCKET", Some(endpoint.socket.as_os_str()));
    set_path("NED_BIN", endpoint.cli.as_deref());
    let editor = endpoint.edit.as_deref().map(editor_command);
    for name in EDITOR_VARS {
        set(name, editor.as_deref().map(OsStr::new));
    }
    for name in ASKPASS_VARS {
        set_path(name, endpoint.askpass.as_deref());
    }
    if let Some(bin) = &endpoint.bin {
        env.prepend_path(bin.as_os_str(), on.then_some(Reach::TERMINALS));
    }
}

/// Git passes the command to `sh -c`, where backslashes escape characters. Use `/`
/// and quote only when necessary because direct callers take quotes literally.
fn editor_command(path: &Path) -> String {
    let shown = ned_platform::path::shown(path);
    let special = |c: char| c.is_ascii_whitespace() || "'\"\\$`;&|<>()*?[]#~!{}".contains(c);
    if shown.chars().any(special) {
        ShellKind::Posix.quote(&shown)
    } else {
        shown.into_owned()
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_editor_command_is_its_path_in_slashes_quoted_where_sh_splits_it() {
        assert_eq!(
            editor_command(Path::new("/run/ned/bin/ned-edit")),
            "/run/ned/bin/ned-edit"
        );
        assert_eq!(
            editor_command(Path::new("/home/a b/ned-edit")),
            "'/home/a b/ned-edit'"
        );
        assert_eq!(
            editor_command(Path::new("/home/josé/.cargo/bin/ned-edit")),
            "/home/josé/.cargo/bin/ned-edit",
            "letters past ASCII stay bare"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test sets up and reads helper links"
    )]
    fn two_running_servers_keep_their_own_helpers() {
        let root = ned_platform::test_tools::Scratch::new("api-helpers").unwrap();
        let start = |build: &str, secondary| {
            let dir = root.join(build);
            std::fs::create_dir_all(&dir).unwrap();
            let cli = dir.join(program_file(CLI));
            std::fs::write(&cli, build).unwrap();
            let sibling = sibling_cli(&dir.join(program_file("ned-editor")));
            assert_eq!(sibling.as_ref(), Some(&cli));
            prepare(ServerOptions {
                dir: root.join("run"),
                cli: sibling,
                export: false,
                secondary,
            })
            .unwrap()
        };
        let helpers = |endpoint: &Endpoint| {
            let bin = endpoint.bin.as_ref().unwrap().join(program_file(CLI));
            [
                endpoint.edit.clone().unwrap(),
                endpoint.askpass.clone().unwrap(),
                bin,
            ]
        };
        let installed = ".cargo/bin";
        let built = "target/release";
        let (first, first_endpoint) = start(installed, false);
        let (second, second_endpoint) = start(built, true);
        for (endpoint, build) in [(&first_endpoint, installed), (&second_endpoint, built)] {
            for helper in helpers(endpoint) {
                assert_eq!(std::fs::read_to_string(&helper).unwrap(), build, "{helper:?}");
            }
        }
        let gone = helpers(&second_endpoint);
        drop(second);
        assert!(
            gone.iter().all(|helper| !helper.exists()),
            "a second editor's go with it"
        );
        assert!(helpers(&first_endpoint).iter().all(|helper| helper.exists()));
        drop(first);
    }
}
