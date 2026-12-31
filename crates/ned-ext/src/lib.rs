// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The SDK of out-of-process Rust extensions: a typed client of ned-api's `command.register`,
//! `keymap.bind`, `option.define` and the extension lifecycle.
//!
//! An engine crate. Threads: the extension's own process, on its tokio runtime.
//! Main types: [`Extension`], [`Call`].
//!
//! An extension is a program the user's configuration names (`ned.extension.add`). ned starts it once its
//! server listens and gives it `NED_EXTENSION_TOKEN` and, by default, `NED_SOCKET`. [`Extension::connect`]
//! attaches to that run. The extension then registers its commands, bindings and options and calls
//! [`Extension::run`], which serves the commands until the editor ends the run or the connection closes.
//! [`Extension::request`] calls other ned-api methods.
//!
//! When the process ends, ned removes the run's registrations. When the extension restarts, ned
//! tries to restore the user's values as the extension defines its options again.
//! ned reports a crash and starts the program again unless it has crashed three times in a minute.
//!
//!
//! ```no_run
//! # async fn example() -> Result<(), ned_ext::Error> {
//! let mut ext = ned_ext::Extension::connect().await?;
//! ext.command("hello.greet", "Says hello from the extension.", |_call| async {
//!     Ok(Some("Hello from Rust".to_owned()))
//! })
//! .await?;
//! ext.bind("C-S-r", "hello.greet").await?;
//! ext.run().await
//! # }
//! ```

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::FutureExt;
use ned_api_proto::client::{Client, ClientError, resolve_endpoint};
use ned_api_proto::methods::{
    CommandRegister, CommandRegisterParams, EXTENSION_TOKEN_ENV, Empty, ExtensionAttach,
    ExtensionAttachParams, ExtensionCall, ExtensionCallKind, ExtensionNext, ExtensionReply,
    ExtensionReplyParams, KeymapBind, KeymapBindParams, Method, OptionDefine, OptionDefineParams,
};
use ned_base::{ErrorKind, Kinded};

/// What a command's handler answers: a message for the echo area (or none), or why it failed.
pub type Reply = Result<Option<String>, String>;

/// A command's handler, as the extension keeps it.
type Handler = Arc<dyn Fn(Call) -> Pin<Box<dyn Future<Output = Reply> + Send>> + Send + Sync>;

/// A watcher of an option's changes.
type Watcher = Arc<dyn Fn(&serde_json::Value) + Send + Sync>;

/// Why the extension could not talk to the editor.
#[derive(Debug)]
pub enum Error {
    /// The process was not started by ned: `NED_EXTENSION_TOKEN` or the socket is missing.
    NotStarted(&'static str),
    /// The connection failed or ended, the editor refused a call, or message encoding or decoding failed.
    Client(ClientError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotStarted(what) => write!(f, "not started by ned: {what}"),
            Error::Client(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<ClientError> for Error {
    fn from(err: ClientError) -> Self {
        Error::Client(err)
    }
}

/// One call of a command the extension registered.
#[derive(Clone)]
pub struct Call {
    /// The command's name.
    pub command: String,
    /// The numeric prefix argument it was called with.
    pub prefix: Option<i64>,
    /// The wire id of the buffer it was called in (for `buffer.read`'s `buffer`).
    pub buffer: Option<u64>,
    client: Arc<Client>,
}

impl Call {
    /// Calls method `M` of ned-api while the command runs (reading the buffer, showing a notification).
    ///
    /// # Errors
    ///
    /// The editor's refusal, or the connection's end.
    pub async fn request<M: Method>(&self, params: &M::Params) -> Result<M::Result, Error> {
        Ok(self.client.request::<M>(params).await?)
    }
}

/// An extension's connection to the editor that started it.
pub struct Extension {
    client: Arc<Client>,
    name: String,
    handlers: HashMap<String, Handler>,
    watchers: HashMap<String, Watcher>,
    values: Arc<Mutex<HashMap<String, serde_json::Value>>>,
}

impl fmt::Debug for Extension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extension")
            .field("name", &self.name)
            .field("commands", &self.handlers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Drop for Extension {
    fn drop(&mut self) {
        self.client.close();
    }
}

impl Extension {
    /// Connects to the editor that started this process and attaches to the run identified by
    /// `NED_EXTENSION_TOKEN`. Requires a Tokio runtime.
    ///
    /// # Errors
    ///
    /// [`Error::NotStarted`] if the token or socket address is missing. [`Error::Client`] if the
    /// connection fails or the editor refuses the token.
    pub async fn connect() -> Result<Extension, Error> {
        let token = std::env::var(EXTENSION_TOKEN_ENV)
            .ok()
            .filter(|t| !t.is_empty())
            .ok_or(Error::NotStarted("NED_EXTENSION_TOKEN is not set"))?;
        let socket = resolve_endpoint(None).ok_or(Error::NotStarted("no editor socket"))?;
        Self::connect_at(&socket, token).await
    }

    async fn connect_at(socket: &ned_platform::ipc::Endpoint, token: String) -> Result<Extension, Error> {
        let params = ExtensionAttachParams { token };
        // Own the client before awaiting attachment so cancellation closes the peer too.
        let mut extension = Extension {
            client: Arc::new(Client::connect(socket).await?),
            name: String::new(),
            handlers: HashMap::new(),
            watchers: HashMap::new(),
            values: Arc::default(),
        };
        let mut info = extension.client.request::<ExtensionAttach>(&params).await?;
        // A connection opened before process registration keeps job permissions.
        // After attachment the process is registered and can connect as the user.
        if info.reconnect {
            extension.client.close();
            extension.client = Arc::new(Client::connect(socket).await?);
            info = extension.client.request::<ExtensionAttach>(&params).await?;
        }
        extension.name = info.name;
        Ok(extension)
    }

    /// The extension's name, as the configuration gave it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Registers command `name` (`noun.verb`), documented by `doc` (its first line a summary of at most 80
    /// characters), run by `handler` in this process.
    ///
    /// # Errors
    ///
    /// The editor's refusal: a name another package defined, a doc without a summary.
    pub async fn command<F, Fut>(&mut self, name: &str, doc: &str, handler: F) -> Result<(), Error>
    where
        F: Fn(Call) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Reply> + Send + 'static,
    {
        let params = CommandRegisterParams {
            name: name.to_owned(),
            doc: doc.to_owned(),
        };
        self.client.request::<CommandRegister>(&params).await?;
        let handler: Handler = Arc::new(move |call| Box::pin(handler(call)));
        self.handlers.insert(name.to_owned(), handler);
        Ok(())
    }

    /// Binds `keys` to `command` in the global keymap while the extension runs.
    ///
    /// # Errors
    ///
    /// The editor's refusal: an unknown command, keys that do not parse.
    pub async fn bind(&self, keys: &str, command: &str) -> Result<(), Error> {
        self.bind_in("global", keys, command).await
    }

    /// Binds `keys` to `command` in `keymap` while the extension runs.
    ///
    /// # Errors
    ///
    /// As [`Extension::bind`].
    pub async fn bind_in(&self, keymap: &str, keys: &str, command: &str) -> Result<(), Error> {
        let params = KeymapBindParams {
            keys: keys.to_owned(),
            command: command.to_owned(),
            keymap: Some(keymap.to_owned()),
        };
        self.client.request::<KeymapBind>(&params).await?;
        Ok(())
    }

    /// Defines option `name` (`group.name`) and returns its value. The JSON type of `default` gives the
    /// option's type (a boolean, an integer, a number, a string or a list of strings).
    /// [`Extension::value`] reads the initial value. During [`Extension::run`], `on_change` sees each
    /// new value the user sets.
    ///
    /// # Errors
    ///
    /// The editor's refusal: a name taken, a default of no option type.
    pub async fn option(
        &mut self,
        name: &str,
        doc: &str,
        default: serde_json::Value,
        on_change: impl Fn(&serde_json::Value) + Send + Sync + 'static,
    ) -> Result<serde_json::Value, Error> {
        let params = OptionDefineParams {
            name: name.to_owned(),
            doc: doc.to_owned(),
            default,
        };
        let value = self.client.request::<OptionDefine>(&params).await?.value;
        self.store(name, value.clone());
        self.watchers.insert(name.to_owned(), Arc::new(on_change));
        Ok(value)
    }

    /// The value returned by [`Extension::option`] for `name`, or `None` if the extension hasn't defined it.
    pub fn value(&self, name: &str) -> Option<serde_json::Value> {
        self.values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    fn store(&self, name: &str, value: serde_json::Value) {
        self.values
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), value);
    }

    /// Calls method `M` of ned-api: the whole API, as the user.
    ///
    /// # Errors
    ///
    /// The editor's refusal, or the connection's end.
    pub async fn request<M: Method>(&self, params: &M::Params) -> Result<M::Result, Error> {
        Ok(self.client.request::<M>(params).await?)
    }

    /// Serves the commands until `extension.next` reports that the run ended (a restart, a rebuild
    /// or removal of the extension) or the connection closes. Each command runs in its own task so
    /// the extension can serve other calls while a handler awaits a result.
    ///
    /// # Errors
    ///
    /// A refusal of `extension.next` or `extension.reply` while the run and call are still active.
    pub async fn run(self) -> Result<(), Error> {
        let (failed, mut errors) = tokio::sync::mpsc::channel(1);
        loop {
            let next = tokio::select! {
                Some(err) = errors.recv() => return Err(Error::Client(err)),
                next = self.client.request::<ExtensionNext>(&Empty {}) => next,
            };
            let call = match next {
                Ok(call) => call,
                Err(err) if (err.remote().is_none() && self.client.is_closed()) || gone(&err) => {
                    return Ok(());
                }
                Err(err) => return Err(err.into()),
            };
            self.dispatch(call, &failed);
        }
    }

    /// Hands `call` to its handler or watcher.
    fn dispatch(&self, call: ExtensionCall, failed: &tokio::sync::mpsc::Sender<ClientError>) {
        if call.kind == ExtensionCallKind::Option {
            let value = call.value.unwrap_or(serde_json::Value::Null);
            self.store(&call.name, value.clone());
            if let Some(on_change) = self.watchers.get(&call.name) {
                on_change(&value);
            }
            return;
        }
        let client = Arc::clone(&self.client);
        let handler = self.handlers.get(&call.name).cloned();
        let failed = failed.clone();
        tokio::spawn(async move {
            let id = call.id;
            let reply = match handler {
                Some(handler) => {
                    let invocation = Call {
                        command: call.name,
                        prefix: call.prefix,
                        buffer: call.buffer,
                        client: Arc::clone(&client),
                    };
                    invoke(|| handler(invocation)).await
                }
                None => Err(format!("no handler for {}", call.name)),
            };
            // If the call was cancelled or the run ended, nobody waits for the answer.
            if let Err(err) = client.request::<ExtensionReply>(&answer(id, reply)).await
                && !gone(&err)
                && (err.remote().is_some() || !client.is_closed())
            {
                // The first delivery failure ends the run.
                let _ = failed.try_send(err);
            }
        });
    }
}

/// Construct the future inside the unwind boundary as well as polling it there.
async fn invoke<F: Future<Output = Reply>>(start: impl FnOnce() -> F) -> Reply {
    AssertUnwindSafe(async { start().await })
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err("extension command panicked".into()))
}

/// A run or a cancelled call is gone. An unknown RPC method also has kind NotFound.
fn gone(err: &ClientError) -> bool {
    err.remote().is_some_and(|remote| {
        remote.code == ned_rpc::error::code::APPLICATION_ERROR && remote.kind() == ErrorKind::NotFound
    })
}

/// `extension.reply`'s parameters for `reply` to call `id`.
fn answer(id: u64, reply: Reply) -> ExtensionReplyParams {
    match reply {
        Ok(message) => ExtensionReplyParams {
            id,
            message,
            error: None,
        },
        Err(error) => ExtensionReplyParams {
            id,
            message: None,
            error: Some(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_command_answers_with_an_error() {
        let constructing = invoke(|| -> std::future::Ready<Reply> { panic!("creating") }).await;
        let polling = invoke(|| async {
            tokio::task::yield_now().await;
            panic!("polling")
        })
        .await;
        for reply in [constructing, polling] {
            assert!(answer(2, reply).error.unwrap().contains("panicked"));
        }
    }

    #[tokio::test]
    async fn cancelling_an_attachment_closes_the_waiting_connection() {
        use ned_platform::ipc::{Listener, instance};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        let dir = ned_platform::test_tools::Scratch::new("ext-cancel").unwrap();
        let endpoint = instance::endpoint(&dir, "ext");
        let listener = Listener::bind(&endpoint).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for reconnect in [false, true] {
                let socket = endpoint.clone();
                let attaching =
                    tokio::spawn(async move { Extension::connect_at(&socket, "token".into()).await });
                for first in [true, false] {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let request: serde_json::Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(request["method"], "extension.attach");
                    if first && reconnect {
                        let reply = serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                            "result":{"name":"example","reconnect":true}});
                        write.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                    } else {
                        attaching.abort();
                    }
                    // A cancelled request can send its cancellation before EOF.
                    while lines.next_line().await.unwrap().is_some() {}
                    if !first || !reconnect {
                        break;
                    }
                }
                assert!(attaching.await.unwrap_err().is_cancelled());
            }
        })
        .await
        .expect("the server sees EOF even without answering extension.attach");
    }

    #[tokio::test]
    async fn reconnect_and_failed_attachment_close_both_connections() {
        use ned_platform::ipc::{Listener, instance};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        let dir = ned_platform::test_tools::Scratch::new("ext-attach").unwrap();
        let endpoint = instance::endpoint(&dir, "ext");
        let listener = Listener::bind(&endpoint).unwrap();
        let server = async {
            for reconnect in [true, false] {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let request: serde_json::Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let mut reply = serde_json::json!({"jsonrpc":"2.0","id":request["id"]});
                if reconnect {
                    reply["result"] = serde_json::json!({"name":"example","reconnect":true});
                } else {
                    reply["error"] = serde_json::json!({"code":-32000,"message":"bad token"});
                }
                write.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                assert!(lines.next_line().await.unwrap().is_none());
            }
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(Extension::connect_at(&endpoint, "token".into()), server)
        })
        .await
        .expect("both connections close");
        assert!(result.unwrap_err().to_string().contains("bad token"));
    }

    #[tokio::test]
    async fn a_cancelled_call_is_harmless_but_a_busy_reply_ends_the_run() {
        use ned_platform::ipc::{Listener, instance};
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        let dir = ned_platform::test_tools::Scratch::new("ext-reply").unwrap();
        let endpoint = instance::endpoint(&dir, "ext");
        let listener = Listener::bind(&endpoint).unwrap();
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut calls = 0;
            let mut replies = 0;
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
                match request["method"].as_str().unwrap() {
                    "extension.attach" => reply["result"] = json!({"name":"example"}),
                    "extension.next" if calls < 2 => {
                        calls += 1;
                        reply["result"] = json!({"kind":"command","id":calls,"name":"example.run"});
                    }
                    "extension.reply" => {
                        replies += 1;
                        let err = if replies == 1 {
                            ned_rpc::RpcError::new(ErrorKind::NotFound, "cancelled")
                        } else {
                            ned_rpc::RpcError::new(ErrorKind::Busy, "busy")
                        };
                        reply["error"] = json!(err);
                    }
                    _ => continue,
                }
                write.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            }
            assert_eq!(replies, 2);
        };
        let sdk = async {
            Extension::connect_at(&endpoint, "token".into())
                .await
                .unwrap()
                .run()
                .await
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(sdk, server)
        })
        .await
        .expect("the command does not hang");
        assert!(result.unwrap_err().to_string().contains("busy"));
    }
}
