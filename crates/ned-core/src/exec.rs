// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Child process options. Executable lookup uses the child's `PATH`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use ned_base::{BufferId, ViewId};
use ned_proc::Reach;

use crate::command::CmdError;
use crate::cx::Cx;
use crate::files::visit::resolve_path;
use crate::option::store::opt;
use crate::option::{Opt, OptType, OrFalse};
use crate::registry::{RegisterError, Registrar};
use crate::value::Value;

const PROXIES: [(&str, [&str; 2]); 4] = [
    ("http", ["http_proxy", "HTTP_PROXY"]),
    ("https", ["https_proxy", "HTTPS_PROXY"]),
    ("ftp", ["ftp_proxy", "FTP_PROXY"]),
    ("no_proxy", ["no_proxy", "NO_PROXY"]),
];

crate::declare_options! {
    /// Environment variables for every program ned starts. Each name gets its value, and `false` takes the
    /// variable away, also hiding the value ned itself started with: compilations, shell commands,
    /// terminals, git, language servers and agents started from then on get them, and so do ned's own
    /// lookups through that environment (programs looked up on `PATH`, `ned.env.get`, `\[lookup.env]`).
    /// `\[env.set]` and `\[env.unset]` change a variable for the session; the latest change of a name wins.
    /// `env.path_prepend` and `env.path_append` go around the `PATH` set here. ned's own variables are set
    /// over these: `EDITOR`, `VISUAL` and `GIT_EDITOR` while its server runs, `TERM`, `INSIDE_NED`,
    /// `NED_SOCKET`, the askpass and proxy variables. Programs already running keep the environment they
    /// started with.
    pub VARS: BTreeMap<Arc<str>, OrFalse<Arc<str>>> = "env.vars", default BTreeMap::new(), scopes GLOBAL,
        example BTreeMap::from([
            (Arc::from("RUST_BACKTRACE"), OrFalse::Value(Arc::from("1"))),
            (Arc::from("RUST_LOG"), OrFalse::Value(Arc::from("debug"))),
            (Arc::from("PAGER"), OrFalse::False),
        ]),
        apply apply_vars;
    /// Directories searched first for the programs ned starts, before their `PATH`. They lead the `PATH` of
    /// every program ned starts, in this order, each once (an occurrence further on is removed), so ned also
    /// looks there first for the programs it starts itself (git, language servers, checkers, the shell). `~`
    /// is your home directory. They come before what `env.vars`, `ned.env.set("PATH", …)` and
    /// `ned.env.path_prepend` set;
    /// a change applies to the programs started from then on. `ned.env.path_prepend(dir)` puts one directory
    /// first from Lua.
    pub PATH_PREPEND: Vec<Arc<str>> = "env.path_prepend", default Vec::new(), scopes GLOBAL,
        type OptType::List(Box::new(OptType::Path)), example vec![Arc::from("~/bin")],
        apply apply_exec_path;
    /// Directories searched last for the programs ned starts, after their `PATH`. They end the `PATH` of
    /// every program ned starts, in this order, each once; one the `PATH` already holds stays where it is.
    /// `~` is your home directory; a change applies to the programs started from then on.
    /// `ned.env.path_append(dir)` puts one directory last from Lua.
    pub PATH_APPEND: Vec<Arc<str>> = "env.path_append", default Vec::new(), scopes GLOBAL,
        type OptType::List(Box::new(OptType::Path)), example vec![Arc::from("~/go/bin")],
        apply apply_exec_path;
    /// The proxies of the programs ned starts, by scheme. `http`, `https` and `ftp` are each a proxy
    /// (`"proxy.example.com:8080"`, or a URL such as `"socks5://localhost:1080"`; a value without a scheme is
    /// an `http://` proxy), and `no_proxy` the hosts reached without one, comma separated
    /// (`"localhost,127.0.0.1,.internal"`, in the form the `no_proxy` variable takes). Every program ned starts
    /// gets them as `http_proxy` and `HTTP_PROXY`, `https_proxy` and `HTTPS_PROXY`, `ftp_proxy` and
    /// `FTP_PROXY`, `no_proxy` and `NO_PROXY`, over what ned's own environment had; a scheme left out keeps
    /// what that environment gives. A change applies to the programs started from then on.
    pub PROXY: BTreeMap<Arc<str>, Arc<str>> = "net.proxy", default BTreeMap::new(), scopes GLOBAL,
        type proxy_type(),
        example BTreeMap::from([
            (Arc::from("http"), Arc::from("proxy.example.com:8080")),
            (Arc::from("no_proxy"), Arc::from("localhost,127.0.0.1")),
        ]),
        apply apply_proxy;
    /// The Git executable. Repository commands need Git 2.39 or later on the host running them.
    /// A path (`~` is your home directory), or a name looked up in `PATH` (`env.path_prepend` included).
    /// git's buffers, the project file pickers, the agents' checkpoints and package installs run it, and the
    /// language packs fetch their grammars with it. An empty value uses `git`. A change applies to new
    /// commands.
    pub GIT_PROGRAM: Arc<str> = "git.program", default Arc::from("git"), scopes GLOBAL,
        example Arc::from("/opt/git/bin/git"), apply program_applier("git");
}

fn proxy_type() -> OptType {
    OptType::Record(
        PROXIES
            .iter()
            .map(|(scheme, _)| (Arc::from(*scheme), OptType::Str))
            .collect(),
    )
}

/// An empty value restores the executable name for future launches.
pub fn program_applier(name: &'static str) -> impl Fn(&mut Cx<'_>, &[Value]) -> Result<Value, CmdError> {
    move |cx, args| {
        let program = args
            .first()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|program| !program.is_empty() && *program != name)
            .map(OsString::from);
        cx.services().env.set_program(name, program);
        Ok(Value::Nil)
    }
}

fn apply_vars(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let vars = opt(cx.editor(), VARS, BufferId::default(), ViewId::default());
    if let Some(bad) = vars.keys().find(|name| !valid_name(name)) {
        return Err(CmdError::user(format!(
            "env.vars: {bad:?} is not a variable name"
        )));
    }
    let vars = vars
        .iter()
        .map(|(name, value)| {
            (
                OsString::from(&**name),
                value.value().map(|v| OsString::from(&**v)),
            )
        })
        .collect();
    cx.services().env.set_option_vars(vars);
    Ok(Value::Nil)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

fn apply_exec_path(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let dirs = |key: Opt<Vec<Arc<str>>>| {
        opt(ed, key, BufferId::default(), ViewId::default())
            .iter()
            .filter(|dir| !dir.trim().is_empty())
            .map(|dir| expand_home(dir))
            .collect::<Vec<_>>()
    };
    let (prepend, append) = (dirs(PATH_PREPEND), dirs(PATH_APPEND));
    std::env::join_paths(prepend.iter().chain(&append)).map_err(|err| CmdError::user(err.to_string()))?;
    cx.services().env.set_exec_path(prepend, append);
    Ok(Value::Nil)
}

pub fn expand_home(dir: &str) -> OsString {
    resolve_path(Path::new(""), Path::new(dir.trim())).into_os_string()
}

fn apply_proxy(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let proxies = opt(cx.editor(), PROXY, BufferId::default(), ViewId::default());
    let env = &cx.services().env;
    for (scheme, names) in PROXIES {
        let value = proxies
            .get(scheme)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(|value| match scheme {
                "no_proxy" => OsString::from(value),
                _ if value.contains("://") => OsString::from(value),
                _ => OsString::from(format!("http://{value}")),
            });
        for name in names {
            env.export(name, value.clone(), Reach::ALL);
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}
