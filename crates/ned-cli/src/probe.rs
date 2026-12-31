// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Resolve `--socket` before `NED_SOCKET`, then fall back to the default instance.
//! Bind the caller's `NED_TOKEN`, if set, before sending requests.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};

use ned_api_proto::client::{Client, ClientError, resolve_endpoint};
use ned_api_proto::errors::exit;
use ned_api_proto::handoff::targets;
use ned_api_proto::methods::{NotUnicode, absolute_path, wire_path};
use ned_base::{ErrorKind, Kinded};
use ned_platform::ipc::Endpoint;
use ned_rpc::{Limits, RawJson};
use serde_json::Value as Json;
use tokio::runtime::Runtime;

use crate::{exec, server};

pub(crate) fn working_directory() -> Result<Option<String>, NotUnicode> {
    ned_platform::dirs::launch_dir()
        .ok()
        .as_deref()
        .map(wire_path)
        .transpose()
}

/// Resolve arguments before releasing the working directory.
pub(crate) fn release_cwd(who: &str) -> Result<(), i32> {
    ned_platform::dirs::release_working_directory().map_err(|err| {
        eprintln!("{who}: {err}");
        exit::FAILED
    })
}

/// Allow room for the method, request id and JSON-RPC version around the parameters.
pub(crate) const MAX_PARAMS: usize = Limits::API.max_message - (1 << 10);

pub(crate) fn too_large(source: impl std::fmt::Display) -> String {
    format!(
        "{source} is larger than ned takes ({} MiB)",
        Limits::API.max_message >> 20
    )
}

fn input_name(path: Option<&Path>) -> std::borrow::Cow<'_, str> {
    path.map_or("standard input".into(), Path::to_string_lossy)
}

/// `None` means the input needs more than one request, even before JSON escaping.
pub(crate) fn input_bytes(path: Option<&Path>) -> Result<Option<Vec<u8>>, String> {
    ned_platform::dirs::release_working_directory().map_err(|err| err.to_string())?;
    let mut bytes = Vec::new();
    let limit = MAX_PARAMS as u64 + 1;
    match path {
        Some(path) => std::fs::File::open(path).and_then(|file| file.take(limit).read_to_end(&mut bytes)),
        None => std::io::stdin().take(limit).read_to_end(&mut bytes),
    }
    .map_err(|err| format!("{}: {err}", input_name(path)))?;
    Ok((bytes.len() <= MAX_PARAMS).then_some(bytes))
}

/// Lossy decoding would silently change the proposed text or agent prompt.
pub(crate) fn read_input(path: Option<&Path>) -> Result<String, String> {
    let bytes = input_bytes(path)?.ok_or_else(|| too_large(input_name(path)))?;
    String::from_utf8(bytes).map_err(|_| format!("{}: stream did not contain valid UTF-8", input_name(path)))
}

pub fn runtime() -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

/// Errors are reported on stderr before returning the exit code.
pub fn call(method: &str, params: &Json, socket: Option<PathBuf>) -> Result<RawJson, i32> {
    let Ok(rt) = runtime() else {
        eprintln!("ned: cannot start its runtime");
        return Err(exit::FAILED);
    };
    rt.block_on(async move {
        let Ok(params) = RawJson::encode(params) else {
            eprintln!("ned: the parameters cannot be sent");
            return Err(exit::FAILED);
        };
        if params.len() > MAX_PARAMS {
            eprintln!("ned: {}", too_large("the request"));
            return Err(exit::FAILED);
        }
        let called = async {
            let client = connect(socket.as_deref()).await?;
            Ok::<_, Failure>(client.call(method, Some(params)).await?)
        };
        called.await.map_err(|failure| failure.report("ned"))
    })
}

pub(crate) fn decoded(result: &RawJson) -> Result<Json, i32> {
    result.decode::<Json>().map_err(|err| {
        eprintln!("ned: {err}");
        exit::FAILED
    })
}

#[derive(Debug)]
pub enum Failure {
    WorkingDirectory(std::io::Error),
    NoInstance(Option<Endpoint>),
    Call(ClientError),
}

impl Failure {
    /// Preserve JSON errors for scripts, except for refusals.
    pub fn report(&self, who: &str) -> i32 {
        match self {
            Failure::WorkingDirectory(err) => {
                eprintln!("{who}: {err}");
                exit::FAILED
            }
            Failure::NoInstance(endpoint) => {
                let at = endpoint.as_ref().map_or_else(String::new, |e| format!(" on {e}"));
                eprintln!("{who}: no running editor{at}");
                exit::NO_INSTANCE
            }
            Failure::Call(err) => {
                match err.remote() {
                    Some(remote)
                        if std::io::stderr().is_terminal()
                            || remote.kind() == ErrorKind::PermissionDenied =>
                    {
                        eprintln!("{who}: {}", remote.message);
                    }
                    Some(remote) => eprintln!(
                        "{}",
                        serde_json::json!({ "error": { "code": remote.code, "message": remote.message, "data": remote.data } })
                    ),
                    None => eprintln!("{who}: {err}"),
                }
                exit::FAILED
            }
        }
    }

    /// Shell commands report only the message.
    pub fn say(&self, who: &str) -> i32 {
        match self {
            Failure::Call(err) => {
                match err.remote() {
                    Some(remote) => eprintln!("{who}: {}", remote.message),
                    None => eprintln!("{who}: {err}"),
                }
                exit::FAILED
            }
            Failure::NoInstance(_) | Failure::WorkingDirectory(_) => self.report(who),
        }
    }
}

impl From<ClientError> for Failure {
    fn from(err: ClientError) -> Failure {
        match err {
            ClientError::NotRunning(endpoint) => Failure::NoInstance(Some(endpoint)),
            other => Failure::Call(other),
        }
    }
}

impl From<NotUnicode> for Failure {
    fn from(err: NotUnicode) -> Failure {
        Failure::Call(err.into())
    }
}

pub async fn connect(socket: Option<&Path>) -> Result<Client, Failure> {
    let explicit = socket.map(Endpoint::named);
    let endpoint = resolve_endpoint(explicit.as_ref()).ok_or(Failure::NoInstance(None))?;
    // Even connecting can wait for a pipe or a token handshake.
    ned_platform::dirs::release_working_directory().map_err(Failure::WorkingDirectory)?;
    Ok(Client::connect_as_caller(&endpoint).await?)
}

pub fn absolute(path: &Path) -> PathBuf {
    absolute_path(path, &ned_platform::dirs::launch_dir().unwrap_or_default())
}

pub fn open_or_start(args: Vec<OsString>, socket: Option<&Path>) -> i32 {
    if args.is_empty() {
        return server::open(&[], true, socket);
    }
    match targets(&args) {
        Some(files) => server::open(&files, true, socket),
        None if socket.is_some() => crate::usage("GUI startup options cannot target a running socket"),
        None => exec::gui(&args),
    }
}
