// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! File prompts use the same SSH host files as TRAMP (Emacs 31.1), plus recent hosts.
//! Host completion stops after a sudo or container hop because users and containers live on the host.
//! `~` is the `HOME` ned's processes get (`ned.env.set` may change it).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use futures_util::future::BoxFuture;
use ned_base::{CancelToken, Prio};
use ned_core::command::args::cancellable;
use ned_core::prompt::notify::{Action, Level, Notification, notify};
use ned_core::runtime::TaskScope;
use ned_core::value::Callback;
use ned_core::{CmdError, Cx};
use ned_match::FrecencyRanks;
use ned_platform::fs::ssh::{self, Hop, Reach, RemoteName};
use ned_platform::path::{PromptRoot, Style};
use ned_proc::ChildContext;

use super::CHUNK;
use super::distros::Distros;
use crate::source::builtin::FileSource;
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};
use crate::{history, lock};

const SYSTEM: &str = "/etc/ssh";

/// How deep `Include` lines nest: OpenSSH's `READCONF_MAX_DEPTH`.
const INCLUDE_DEPTH: usize = 16;

/// Byte offset of the pending host or remote path in the original input, including any restart.
pub(crate) fn boundary(input: &str, style: Style) -> Option<usize> {
    let start = ned_platform::path::restart_in(input, style);
    let name = &input[start..];
    let at = ssh::host_start(name).or_else(|| ssh::path_start(name))?;
    Some(start + at)
}

/// At an empty host such as `/ssh:me@`, submitting input should list hosts.
pub(crate) fn awaits_host(input: &str) -> bool {
    let start = ned_platform::path::restart_in(input, Style::HOST);
    let name = &input[start..];
    ssh::host_start(name) == Some(name.len())
}

fn method_candidates() -> Vec<Candidate> {
    ssh::first_hop_methods()
        .into_iter()
        .map(|m| {
            let what = match m.reach {
                Reach::Ssh => "ssh host",
                _ if m.name == ned_platform::remote::wsl::WSL => "WSL distribution",
                _ => "host",
            };
            Candidate::new(format!("{}:", m.name)).with_annotation(what)
        })
        .collect()
}

pub(crate) struct FilesOrHosts {
    files: FileSource,
    distros: Option<RefCell<Rc<Distros>>>,
}

impl FilesOrHosts {
    pub(crate) fn new(cx: &mut Cx<'_>, files: FileSource) -> FilesOrHosts {
        FilesOrHosts {
            files,
            distros: Distros::prefetch(cx).map(RefCell::new),
        }
    }

    /// At the root, `/ws` can match both `wsl:` and a folder `/wsl`.
    fn start_files(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let methods = if req.input.as_ref() == "/" {
            method_candidates()
        } else {
            Vec::new()
        };
        self.files.start_with(cx, req, sink, methods)
    }
}

/// A WSL prefix supplies its own candidates, even when no distribution is visible.
pub(crate) enum WslListing {
    Distros { suffix: &'static str },
    Servers(fn() -> Vec<String>),
}

impl WslListing {
    pub(crate) fn at(dir: &Path) -> Option<Self> {
        if ssh::share_hosts(dir).is_some() {
            return Some(Self::Distros { suffix: "/" });
        }
        if let Some(servers) = ssh::share_servers(dir) {
            return Some(Self::Servers(servers));
        }
        let method = dir.to_str()?;
        (method.starts_with("/wsl:") && ssh::program_hosts(method).is_some())
            .then_some(Self::Distros { suffix: ":" })
    }
}

impl Source for FilesOrHosts {
    fn reading(&self) -> Option<&'static str> {
        Some("Reading directory…")
    }

    fn name(&self) -> &str {
        self.files.name()
    }

    fn category(&self) -> Category {
        self.files.category()
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let wsl = WslListing::at(&req.dir);
        if let Some(WslListing::Distros { suffix }) = wsl
            && let Some(distros) = &self.distros
        {
            // Keep a retry alive even when the prompt can show the last good names at once.
            let distros = {
                let mut current = distros.borrow_mut();
                if current.failed()
                    && let Some(retry) = Distros::prefetch(cx)
                {
                    *current = retry;
                }
                Rc::clone(&current)
            };
            let include = ned_core::files::remote::suggested_distro(cx.editor());
            let ranks = history::frecency_ranks(&cx.services().store);
            cx.spawn(TaskScope::Detached, "complete.distros", move |core| {
                Box::pin(async move {
                    let Ok((visible, failed)) = cancellable(&req.cancel, distros.visible(include)).await
                    else {
                        return;
                    };
                    if let Some(why) = failed {
                        let what = "Cannot list WSL distributions";
                        let _ = core.update(|cx| listing_failed(cx, what, &why, req.cancel.clone()));
                    }
                    send_batches(batches(visible, suffix, &ranks), sink).await;
                })
            });
            return Ok(());
        }
        let dir = req.dir.to_str().unwrap_or_default();
        let (list, ends): (Option<Lister>, _) = if let Some(WslListing::Servers(list)) = wsl {
            (Some(Box::pin(std::future::ready(Ok(list())))), "/")
        } else if let Some(list) = ssh::program_hosts(dir) {
            (Some(list()), ":")
        } else if ssh::host_start(dir) == Some(dir.len()) {
            (None, ":")
        } else {
            match ned_platform::path::prompt_root_in(&req.input, Style::HOST) {
                Some(PromptRoot::Drive(drive)) => {
                    let root = Candidate::new(format!("{drive}/"));
                    crate::source::deliver(cx, sink, CandidateBatch(vec![root]));
                }
                Some(PromptRoot::Server) => sink.close(),
                _ => return self.start_files(cx, req, sink),
            }
            return Ok(());
        };
        let files = cx.editor().ext.get_or_default::<HostFiles>().clone();
        let recent = recent_hosts(&super::recent::recent_files(cx));
        let env = cx.services().env.build(ChildContext::Job, &[]);
        let home = ned_platform::env::var(&env, "HOME").map(PathBuf::from);
        let ranks = history::frecency_ranks(&cx.services().store);
        let cpu = cx.services().cpu.clone();
        cx.spawn(TaskScope::Detached, "complete.hosts", move |core| {
            Box::pin(async move {
                let listed = match list {
                    Some(list) => match cancellable(&req.cancel, list).await {
                        Ok(listed) => Some(listed),
                        Err(_) => return,
                    },
                    None => None,
                };
                let job = cpu.run(Prio::Interactive, req.cancel.clone(), move |cancel| {
                    let hosts = match listed {
                        Some(listed) => listed?,
                        None => hosts(&files, home.as_deref(), Path::new(SYSTEM), recent, cancel),
                    };
                    Ok::<_, std::io::Error>(batches(hosts, ends, &ranks))
                });
                match job.await {
                    Ok(Ok(batches)) => send_batches(batches, sink).await,
                    Ok(Err(err)) => {
                        let why = err.to_string();
                        let _ = core
                            .update(|cx| listing_failed(cx, "Cannot list hosts", &why, req.cancel.clone()));
                        sink.close();
                    }
                    Err(_) => {}
                }
            })
        });
        Ok(())
    }
}

type Lister = BoxFuture<'static, std::io::Result<Vec<String>>>;

/// A late failure or retry belongs only to the prompt still waiting for this listing.
fn listing_failed(cx: &mut Cx<'_>, what: &str, why: &str, token: CancelToken) {
    if crate::session::listing_session(cx.editor(), &token).is_none() {
        return;
    }
    let mut notice = Notification::info(&format!("{what}: {why}"));
    notice.level = Level::Warning;
    notice.actions.push(Action {
        label: Arc::from("Retry"),
        run: Callback::Rust(std::rc::Rc::new(move |cx, _| {
            crate::session::retry_listing(cx, &token)
        })),
    });
    notify(cx, notice);
}

async fn send_batches(batches: Vec<Vec<Candidate>>, sink: CandidateSink) {
    for batch in batches {
        if sink.push(CandidateBatch(batch)).await.is_err() {
            return;
        }
    }
    sink.close();
}

fn batches(hosts: Vec<String>, ends: &str, ranks: &FrecencyRanks) -> Vec<Vec<Candidate>> {
    let texts: Vec<String> = hosts.into_iter().map(|host| format!("{host}{ends}")).collect();
    let order = ranks.presort(&texts);
    let mut texts: Vec<Option<String>> = texts.into_iter().map(Some).collect();
    let mut sorted = order
        .into_iter()
        .filter_map(|k| texts.get_mut(k as usize).and_then(Option::take))
        .map(Candidate::new)
        .peekable();
    let mut batches = Vec::new();
    while sorted.peek().is_some() {
        batches.push(sorted.by_ref().take(CHUNK).collect());
    }
    batches
}

fn hosts(
    files: &HostFiles,
    home: Option<&Path>,
    system: &Path,
    recent: Vec<String>,
    cancel: &CancelToken,
) -> Vec<String> {
    let mut active = HashSet::new();
    let mut hosts = recent;
    if let Some(home) = home {
        let dir = home.join(".ssh");
        config_hosts(
            files,
            &dir.join("config"),
            &dir,
            Some(home),
            &mut active,
            cancel,
            &mut hosts,
        );
    }
    config_hosts(
        files,
        &system.join("ssh_config"),
        system,
        home,
        &mut active,
        cancel,
        &mut hosts,
    );
    let known = [
        home.map(|home| home.join(".ssh/known_hosts")),
        Some(system.join("ssh_known_hosts")),
    ];
    for path in known.into_iter().flatten() {
        if let Some(read) = files.read(&path, HostFile::Known) {
            hosts.extend(read.hosts.iter().cloned());
        }
    }
    let mut seen = HashSet::new();
    hosts.retain(|host| seen.insert(host.clone()));
    hosts
}

/// Resolve relative includes from the SSH config directory even in nested files.
fn config_hosts(
    files: &HostFiles,
    path: &Path,
    dir: &Path,
    home: Option<&Path>,
    active: &mut HashSet<PathBuf>,
    cancel: &CancelToken,
    out: &mut Vec<String>,
) {
    if cancel.is_cancelled() || active.contains(path) {
        return;
    }
    let Some(config) = files.read(path, HostFile::Config) else {
        return;
    };
    out.extend(config.hosts.iter().cloned());
    if active.len() == INCLUDE_DEPTH {
        return;
    }
    active.insert(path.to_owned());
    for word in &config.includes {
        if cancel.is_cancelled() {
            break;
        }
        let word = Path::new(word);
        let named = if word.starts_with("~") {
            let Some(home) = home else { continue };
            ned_platform::path::expand_tilde_in(word, Some(home), ned_platform::path::Style::HOST)
                .into_owned()
        } else {
            dir.join(word)
        };
        for file in expand(&named) {
            if cancel.is_cancelled() {
                break;
            }
            config_hosts(files, &file, dir, home, active, cancel, out);
        }
    }
    active.remove(path);
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Hosts {
    hosts: Vec<String>,
    includes: Vec<String>,
}

/// SSH accepts both `Host name` and `Host=name`, with case-insensitive keywords.
fn parse_config(text: &str) -> Hosts {
    let mut config = Hosts::default();
    for line in text.lines() {
        let line = line.trim_start();
        let Some(at) = line.find(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        let (keyword, rest) = line.split_at(at);
        let rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '=');
        let mut quoted = false;
        let words = rest
            .split(|c: char| {
                if c == '"' {
                    quoted = !quoted;
                }
                !quoted && c.is_whitespace()
            })
            .filter(|s| !s.is_empty())
            .take_while(|word| !word.starts_with('#'))
            .map(|word| word.trim_matches('"'));
        if keyword.eq_ignore_ascii_case("host") {
            config.hosts.extend(
                words
                    .filter(|name| ssh::is_ssh_host(name))
                    .map(|name| hop_host(name, None)),
            );
        } else if keyword.eq_ignore_ascii_case("include") {
            config.includes.extend(words.map(str::to_owned));
        }
    }
    config
}

/// Skip hashed hosts (`|`) and marker lines (`@cert-authority` and `@revoked`).
fn parse_known_hosts(text: &str) -> Hosts {
    let hosts = text
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|names| !names.starts_with(['#', '@', '|']))
        .flat_map(|names| names.split(','))
        .filter_map(|name| match name.strip_prefix('[') {
            Some(ported) => {
                let (host, port) = ported.split_once("]:")?;
                ssh::is_ssh_host(host).then_some(hop_host(host, Some(port.parse().ok()?)))
            }
            None => ssh::is_ssh_host(name).then(|| hop_host(name, None)),
        })
        .collect();
    Hosts {
        hosts,
        includes: Vec::new(),
    }
}

/// A hop spells `[host]:port` from `known_hosts` as `host#port`, keeping brackets for IPv6.
fn hop_host(host: &str, port: Option<u16>) -> String {
    let mut out = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    if let Some(port) = port {
        let _ = write!(out, "#{port}");
    }
    out
}

fn recent_hosts(paths: &[PathBuf]) -> Vec<String> {
    let by_ssh = |hop: &&Hop| ssh::method(hop.method()).is_some_and(|m| matches!(m.reach, Reach::Ssh));
    paths
        .iter()
        .filter_map(|path| RemoteName::parse(path))
        .flat_map(|name| {
            name.hops()
                .iter()
                .filter(by_ssh)
                .map(|hop| hop_host(hop.host(), hop.port()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// As in glob(3), a leading `.` must appear explicitly in the pattern.
#[expect(
    clippy::disallowed_methods,
    reason = "runs only on the CPU pool (the host source's job), never on the core"
)]
fn expand(path: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for part in path.components() {
        let part = part.as_os_str();
        let Some(pattern) = part.to_str().filter(|p| p.contains(['*', '?'])) else {
            found.iter_mut().for_each(|at| at.push(part));
            continue;
        };
        found = found
            .into_iter()
            .flat_map(|dir| {
                let mut names: Vec<String> = fs::read_dir(&dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .filter(|name| {
                        wildcard(pattern, name) && (!name.starts_with('.') || pattern.starts_with('.'))
                    })
                    .collect();
                names.sort();
                names.into_iter().map(move |name| dir.join(name))
            })
            .collect();
    }
    found
}

fn wildcard(pattern: &str, name: &str) -> bool {
    let (pattern, name): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut p, mut n) = (0, 0);
    // The last `*` met and where the text it stands for ends so far.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((at, end)) => {
                    star = Some((at, end + 1));
                    p = at + 1;
                    n = end + 1;
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum HostFile {
    Config,
    Known,
}

struct Read {
    stamp: (Option<SystemTime>, u64),
    hosts: Arc<Hosts>,
}

#[derive(Clone, Default)]
struct HostFiles(Arc<Mutex<HashMap<(PathBuf, HostFile), Read>>>);

impl HostFiles {
    #[expect(
        clippy::disallowed_methods,
        reason = "runs only on the CPU pool (the host source's job), never on the core"
    )]
    fn read(&self, path: &Path, kind: HostFile) -> Option<Arc<Hosts>> {
        let meta = fs::metadata(path).ok()?;
        let stamp = (meta.modified().ok(), meta.len());
        let mut files = lock(&self.0);
        let key = (path.to_owned(), kind);
        if let Some(read) = files.get(&key)
            && read.stamp == stamp
        {
            return Some(Arc::clone(&read.hosts));
        }
        let parse = match kind {
            HostFile::Config => parse_config,
            HostFile::Known => parse_known_hosts,
        };
        let hosts = Arc::new(parse(&String::from_utf8_lossy(&fs::read(path).ok()?)));
        let read = Read {
            stamp,
            hosts: Arc::clone(&hosts),
        };
        files.insert(key, read);
        Some(hosts)
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "the tests write their ssh files in a directory of their own"
)]
mod tests {
    use super::*;
    use crate::session::file_split_in;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ned-hosts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("a parent")).expect("its directory");
        fs::write(path, text).expect("a file");
    }

    #[test]
    fn the_hosts_come_from_the_configs_their_includes_and_the_known_hosts() {
        let root = scratch("files");
        let (home, system) = (root.join("home"), root.join("etc/ssh"));
        let config = [
            "# Host commented",
            "Host alpha beta *.wild !neg machine/.host a|b u@h h#22 fe80::1",
            "  User bob",
            "Host=gamma",
            "host \"delta\" # a comment",
            "Match host x",
            "Include extra.conf conf.d/*.conf",
            "Include ~/.ssh/abs.conf",
            "Include \"work hosts/config\" known_hosts",
        ];
        write(&home.join(".ssh/config"), &config.join("\n"));
        write(&home.join(".ssh/extra.conf"), "Host epsilon\n");
        write(&home.join(".ssh/conf.d/a.conf"), "Host zeta\n");
        write(&home.join(".ssh/conf.d/b.txt"), "Host never\n");
        write(&home.join(".ssh/conf.d/.hidden.conf"), "Host hidden\n");
        write(
            &home.join(".ssh/work hosts/config"),
            "Host quoted\nInclude config\n",
        );
        write(&home.join(".ssh/abs.conf"), "Host eta beta\n");
        let known = [
            "plain.example ssh-ed25519 AAAA",
            "[ported.example]:2222 ssh-ed25519 AAAA",
            "one.example,two.example,10.0.0.1 ssh-rsa AAAA",
            "|1|abc=|def= ssh-ed25519 AAAA",
            "@revoked revoked.example ssh-rsa AAAA",
            "*.pattern.example ssh-rsa AAAA",
            "::1 ssh-ed25519 AAAA",
            "[bad/name]:22,odd|name ssh-ed25519 AAAA",
            "# comment.example ssh-rsa AAAA",
            "",
        ];
        write(&home.join(".ssh/known_hosts"), &known.join("\n"));
        write(
            &system.join("ssh_config"),
            "Host *\nHost sys\nInclude ssh_config.d/*.conf\n",
        );
        write(&system.join("ssh_config.d/x.conf"), "Host sysinc\n");
        write(&system.join("ssh_known_hosts"), "syskh.example ssh-rsa AAAA\n");
        let files = HostFiles::default();
        let recent = vec!["recent.example".to_owned(), "alpha".to_owned()];
        assert_eq!(
            hosts(&files, Some(&home), &system, recent, &CancelToken::never()),
            [
                "recent.example",
                "alpha",
                "beta",
                "[fe80::1]",
                "gamma",
                "delta",
                "epsilon",
                "zeta",
                "eta",
                "quoted",
                "sys",
                "sysinc",
                "plain.example",
                "ported.example#2222",
                "one.example",
                "two.example",
                "10.0.0.1",
                "[::1]",
                "syskh.example",
            ]
        );
        assert_eq!(
            hosts(&files, None, &system, Vec::new(), &CancelToken::never()),
            ["sys", "sysinc", "syskh.example"],
            "no HOME, no user's files"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_recent_files_give_their_ssh_hops_hosts() {
        let paths = [
            "/ssh:me@a#22|ssh:b:/x",
            "/home/u/x",
            "/ssh:[::1]:/y",
            "/ssh:a#22:/z",
        ]
        .map(PathBuf::from);
        assert_eq!(recent_hosts(&paths), ["a#22", "b", "[::1]", "a#22"]);
    }

    #[test]
    fn a_remote_name_moves_the_completion_boundary() {
        let file_split = |text| file_split_in(text, Style::HOST);
        assert_eq!(file_split("/ssh:"), ("/ssh:", ""));
        assert_eq!(file_split("/ssh:al"), ("/ssh:", "al"));
        assert_eq!(file_split("/ssh:me@al"), ("/ssh:me@", "al"));
        assert_eq!(file_split("/ssh:gate|ssh:in"), ("/ssh:gate|ssh:", "in"));
        assert_eq!(file_split("/ssh:alpha:"), ("/ssh:alpha:", ""), "the host's home");
        assert_eq!(file_split("/ssh:alpha:no"), ("/ssh:alpha:", "no"));
        assert_eq!(file_split("/ssh:alpha:/etc/ho"), ("/ssh:alpha:/etc/", "ho"));
        assert_eq!(
            file_split("/ssh:alpha:/x|ssh:"),
            ("/ssh:alpha:/", "x|ssh:"),
            "a `|` in the host's path"
        );
        assert_eq!(
            file_split("~/src//ssh:al"),
            ("~/src//ssh:", "al"),
            "a name started again"
        );
        assert_eq!(file_split("/home/u/a:b"), ("/home/u/", "a:b"));
        assert_eq!(file_split("/ss"), ("/", "ss"));
        assert_eq!(boundary("/home/u/", Style::HOST), None);
    }
}
