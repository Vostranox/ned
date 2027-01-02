// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Configured programs and adapters on PATH take precedence over copies in ned's data directory.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, CancelToken, Prio, ViewId};
use ned_core::option::{OptType, OptValue, OptionError};
use ned_core::redisplay::modeline::RunningActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::Value;
use ned_core::{AsyncCx, CmdError, Editor};
use ned_proc::{ChildContext, find_program};

use super::options::Defaults;
use super::{installer, session};
use crate::detect;
use crate::git::Place;
use crate::hub::{self, AgentSpec};

const CODEX_PROGRAM: &str = "codex-acp";
const CLAUDE: &str = "claude";

// Anthropic lets other programs use a claude.ai subscription only with its approval.
// Once ned has that approval, set CLAUDE_ARGS to &[].
const CLAUDE_ARGS: &[&str] = &["--hide-claude-auth"];

const BUNDLED: &[(&str, &str, &[&str], &str)] = &[
    (
        "agy",
        "antigravity",
        &["acp", "--process-per-session"],
        "Google Antigravity",
    ),
    ("amp", "amp-acp", &[], "Amp"),
    (CLAUDE, "claude-agent-acp", CLAUDE_ARGS, "Claude Agent"),
    ("cline", "cline", &["--acp"], "Cline"),
    ("codex", CODEX_PROGRAM, &[], "Codex"),
    ("copilot", "copilot", &["--acp"], "GitHub Copilot"),
    ("cursor", "cursor-agent", &["acp"], "Cursor"),
    ("devin", "devin", &["acp"], "Devin"),
    (
        "droid",
        "droid",
        &["exec", "--output-format", "acp-daemon"],
        "Factory Droid",
    ),
    ("gemini", "gemini", &["--acp"], "Gemini CLI"),
    ("grok", "grok", &["agent", "stdio"], "Grok Build"),
    ("kilo", "kilo", &["acp"], "Kilo"),
    ("kimi", "kimi", &["acp"], "Kimi Code"),
    ("kiro", "kiro-cli", &["acp"], "Kiro CLI"),
    ("muse", "muse", &["acp"], "Muse Code"),
    ("opencode", "opencode", &["acp"], "OpenCode"),
    ("pi", "pi-acp", &[], "Pi"),
    ("qodercli", "qodercli", &["--acp"], "Qoder CLI"),
    ("qwen", "qwen", &["--acp"], "Qwen Code"),
];

fn default_use_acp() -> Vec<Arc<str>> {
    // Claude Agent is opt-in because login and billing are between the user and Anthropic.
    BUNDLED
        .iter()
        .map(|&(kind, ..)| kind)
        .filter(|&kind| kind != CLAUDE)
        .map(Arc::from)
        .collect()
}

pub(crate) fn install_hint(kind: &str, program: &str) -> String {
    if installer::package(kind).is_some_and(|p| program == p.program) {
        return format!("Run agents.install_adapter to install {program}.");
    }
    format!("Install {program}, or take {kind} out of agents.use_acp to run it in a terminal.")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub command: Arc<str>,
    pub args: Vec<Arc<str>>,
    pub env: BTreeMap<Arc<str>, Arc<str>>,
    pub(super) settings: Defaults,
    pub label: Arc<str>,
}

impl Adapter {
    fn bundled(command: &str, args: &[&str], label: &str) -> Self {
        Self {
            command: Arc::from(command),
            args: args.iter().map(|arg| Arc::from(*arg)).collect(),
            env: BTreeMap::new(),
            settings: Defaults::new(),
            label: Arc::from(label),
        }
    }

    pub(super) fn hides_claude_auth(&self) -> bool {
        self.args.iter().any(|arg| &**arg == "--hide-claude-auth")
    }

    pub(super) fn login_hint(&self) -> &'static str {
        if self.hides_claude_auth() {
            concat!(
                "Claude Agent needs an Anthropic API key or a Console account. ",
                "Retry with \\[agents.acp_retry].\n",
                r"With a claude.ai subscription, use \[prefix.universal] \[agents.new_here] ",
                "and choose claude in a terminal."
            )
        } else {
            r"Log in once in a terminal, then retry with \[agents.acp_retry]."
        }
    }

    /// For display only. Pass the arguments separately when launching.
    pub fn command_line(&self) -> String {
        std::iter::once(&self.command)
            .chain(&self.args)
            .map(|word| &**word)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Node must be an executable. A batch file would run the adapter through cmd.exe.
pub(super) fn is_batch(program: &Path) -> bool {
    program
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapters(pub BTreeMap<Arc<str>, Adapter>);

impl Adapters {
    pub fn bundled() -> Self {
        let mut entries = BTreeMap::new();
        for &(kind, command, args, label) in BUNDLED {
            let mut adapter = Adapter::bundled(command, args, label);
            if kind == "droid" {
                adapter
                    .env
                    .insert("DROID_DISABLE_AUTO_UPDATE".into(), "true".into());
                adapter
                    .env
                    .insert("FACTORY_DROID_AUTO_UPDATE_ENABLED".into(), "false".into());
            }
            entries.insert(Arc::from(kind), adapter);
        }
        Self(entries)
    }

    fn record() -> OptType {
        let text = || OptType::Str;
        OptType::Record(Arc::from([
            (Arc::from("command"), text()),
            (
                Arc::from("args"),
                OptType::Optional(Box::new(OptType::List(Box::new(text())))),
            ),
            (
                Arc::from("env"),
                OptType::Optional(Box::new(OptType::Map(Box::new(text())))),
            ),
            (Arc::from("label"), OptType::Optional(Box::new(text()))),
            (Arc::from("settings"), Option::<Defaults>::opt_type()),
        ]))
    }
}

fn command(entry: &Value) -> Option<&str> {
    let Value::Map(fields) = entry else {
        return None;
    };
    fields
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

impl OptValue for Adapters {
    fn from_value(v: &Value) -> Option<Self> {
        let map = match v {
            Value::Map(map) => map,
            Value::List(items) if items.is_empty() => return Some(Self(BTreeMap::new())),
            _ => return None,
        };
        let mut adapters = BTreeMap::new();
        for (kind, entry) in map.iter() {
            let Value::Map(fields) = entry else {
                return None;
            };
            if fields
                .keys()
                .any(|key| !matches!(&**key, "command" | "args" | "env" | "label" | "settings"))
            {
                return None;
            }
            let command = Arc::from(command(entry)?);
            let args = match fields.get("args") {
                None | Some(Value::Nil) => Vec::new(),
                Some(args) => Vec::<Arc<str>>::from_value(args)?,
            };
            let env = match fields.get("env") {
                None | Some(Value::Nil) => BTreeMap::new(),
                Some(env) => BTreeMap::<Arc<str>, Arc<str>>::from_value(env)?,
            };
            let settings = match fields.get("settings") {
                None | Some(Value::Nil) => Defaults::new(),
                Some(settings) => Defaults::from_value(settings)?,
            };
            let label = fields
                .get("label")
                .and_then(Value::as_str)
                .map_or_else(|| Arc::clone(kind), Arc::from);
            adapters.insert(
                Arc::clone(kind),
                Adapter {
                    command,
                    args,
                    env,
                    settings,
                    label,
                },
            );
        }
        Some(Self(adapters))
    }

    fn to_value(&self) -> Value {
        let entries = self
            .0
            .iter()
            .map(|(kind, adapter)| {
                let mut fields = BTreeMap::new();
                fields.insert(Arc::from("command"), Value::Str(Arc::clone(&adapter.command)));
                if !adapter.args.is_empty() {
                    fields.insert(Arc::from("args"), adapter.args.to_value());
                }
                if !adapter.env.is_empty() {
                    fields.insert(Arc::from("env"), adapter.env.to_value());
                }
                if !adapter.settings.is_empty() {
                    fields.insert(Arc::from("settings"), adapter.settings.to_value());
                }
                fields.insert(Arc::from("label"), Value::Str(Arc::clone(&adapter.label)));
                (Arc::clone(kind), Value::Map(Rc::new(fields)))
            })
            .collect();
        Value::Map(Rc::new(entries))
    }

    fn opt_type() -> OptType {
        OptType::Map(Box::new(Self::record()))
    }
}

ned_core::declare_options! {
    /// The program ned runs for each ACP agent, keyed by its name in `agents.use_acp`. For Codex and Claude Agent,
    /// ned checks PATH before using its own copy or offering to install it with npm.
    /// Use \[agents.install_adapter] to install or repair ned's copy.
    /// To run your own adapter, supply `command` and optionally
    /// `args`, `env` (variables set for it), `label` (the name ned shows) and `settings`.
    /// For new conversations, `settings` maps option ids to value ids or booleans. For example, use
    /// `settings = { reasoning_effort = "high" }` for Codex or `settings = { ultracode = "on" }` for Claude.
    /// Each setting takes priority over the last model or effort you chose for that agent with
    /// `\[agents.change_setting]`. Agents left out keep their bundled entries.
    /// Add a new entry's key to `agents.use_acp` too.
    /// An entry with any other field is refused.
    pub ADAPTERS: Adapters = "agents.acp_adapters", default Adapters::bundled(), scopes GLOBAL,
        example Adapters(BTreeMap::from([(
            Arc::from("codex"),
            Adapter::bundled("~/.local/bin/codex-acp", &[], "Codex"),
        )])), validate check_adapters;
    /// Agents offered as conversations when installed. The default list includes every bundled adapter
    /// except Claude, which you can add with `ned.opt.append("agents.use_acp", "claude")` in `init.lua`.
    /// Claude Agent works with an Anthropic API key or a Console account.
    /// With a claude.ai subscription, run Claude in a terminal.
    /// In `\[agents.new_here]`, `\[agents.new_project]` and `\[agents.new_worktree]`, the picker
    /// also offers installed terminal programs. Without a choice, ned uses only installed adapters.
    /// Sends that start an agent use the same choices.
    /// Set `ned.opt.agents.use_acp = {}` to start new agents in terminals only. This leaves saved
    /// ACP conversations available for session restore. A custom `agents.program` and starts
    /// on another host use a terminal.
    pub USE_ACP: Vec<Arc<str>> = "agents.use_acp",
        default default_use_acp(),
        scopes GLOBAL | PROJECT,
        example vec![Arc::from("codex"), Arc::from("gemini")];
}

// Record types check supplied fields, but a missing command makes the whole map unreadable.
fn check_adapters(value: &Value) -> Result<(), OptionError> {
    if let Value::Map(entries) = value
        && let Some((kind, _)) = entries.iter().find(|(_, entry)| command(entry).is_none())
    {
        return Err(OptionError::Invalid {
            name: Arc::from(format!("{}.{kind}.command", ADAPTERS.name)),
            message: Arc::from("missing command"),
        });
    }
    Ok(())
}

/// Use the picker's settings so an explicit terminal choice stays in the terminal.
///
/// # Errors
///
/// [`CmdError::User`] when `agents.use_acp` lists an agent that has no adapter.
pub(crate) fn route(
    ed: &Editor,
    spec: &AgentSpec,
    use_acp: &[Arc<str>],
) -> Result<Option<Adapter>, CmdError> {
    if !spec.argv.is_empty() || !listed(use_acp, &spec.kind, &spec.cwd) {
        return Ok(None);
    }
    adapter(ed, &spec.kind).map(Some)
}

pub(crate) fn listed(use_acp: &[Arc<str>], kind: &str, dir: &Path) -> bool {
    use_acp.iter().any(|agent| &**agent == kind) && !ned_platform::fs::ssh::is_remote(dir)
}

/// `agents.executables` also applies when the agent itself serves as the adapter.
///
/// # Errors
///
/// [`CmdError::User`] if neither the user's settings nor the bundled adapters include `kind`.
pub(crate) fn adapter(ed: &Editor, kind: &str) -> Result<Adapter, CmdError> {
    Adapters::configured(ed).require(ed, kind)
}

impl Adapters {
    pub(crate) fn configured(ed: &Editor) -> Self {
        let mut adapters = Self::bundled();
        let user = ned_core::option::opt(ed, ADAPTERS, BufferId::default(), ViewId::default());
        adapters.0.extend(user.0);
        adapters
    }

    pub(super) fn require(&self, ed: &Editor, kind: &str) -> Result<Adapter, CmdError> {
        self.get(ed, kind)
            .ok_or_else(|| CmdError::user(format!("agents.acp_adapters has no entry for {kind}")))
    }

    pub(crate) fn get(&self, ed: &Editor, kind: &str) -> Option<Adapter> {
        let mut adapter = self.0.get(kind)?.clone();
        if (*adapter.command == *detect::executable(kind)
            || (kind == "agy" && &*adapter.command == "antigravity"))
            && let Some(program) = hub::configured_executable(ed, kind)
        {
            adapter.command = program;
        }
        Some(adapter)
    }
}

/// The picker and a start look on the same PATH, including any adapter-specific variables.
pub(crate) struct Lookup {
    program: OsString,
    path: Option<OsString>,
    local: Option<installer::Local>,
}

impl Lookup {
    pub(crate) fn new(core: &AsyncCx, ed: &Editor, kind: &str, dir: &Path, adapter: &Adapter) -> Self {
        let extra = session::environment(ed, dir, adapter);
        let env = core.services().env.build(ChildContext::Job, &extra);
        let local = installer::package(kind)
            .filter(|p| p.program == &*adapter.command)
            .and_then(|p| installer::Local::new(ed, p));
        Self {
            program: OsString::from(&*adapter.command),
            path: ned_proc::env::var(&env, "PATH").map(OsStr::to_owned),
            local,
        }
    }

    #[expect(clippy::disallowed_methods, reason = "called on the I/O pool")]
    fn on_path(&self, dir: &Path) -> bool {
        find_program(&self.program, self.path.as_deref(), dir).is_ok()
    }

    /// An installed CLI also offers a conversation if ned can install its adapter.
    pub(crate) fn offered(&self, dir: &Path, kind: &str, terminal: bool) -> bool {
        terminal && installer::package(kind).is_some()
            || self.on_path(dir)
            || self
                .local
                .as_ref()
                .and_then(installer::Local::installed)
                .is_some()
    }
}

/// An automatic start needs the installed adapter now to decide on terminal fallback.
/// A deliberate ACP choice waits for folder trust before offering any download.
pub(crate) struct Choice {
    pub(super) adapter: Adapter,
    pub(super) may_install: bool,
    pub(super) place: Place,
}

pub(crate) async fn for_start(
    core: &AsyncCx,
    kind: &str,
    cwd: &Path,
    adapter: Adapter,
    cancel: &CancelToken,
    may_install: bool,
    place: Place,
) -> Result<Option<Choice>, CmdError> {
    let adapter = if may_install {
        adapter
    } else if let Some(installed) =
        resolve(core, kind, cwd, adapter, cancel, installer::Purpose::Installed).await?
    {
        installed
    } else {
        return Ok(None);
    };
    Ok(Some(Choice {
        adapter,
        may_install,
        place,
    }))
}

/// Only an explicit choice can prompt for installation. Automatic starts can fall back to a terminal.
pub(super) async fn resolve(
    core: &AsyncCx,
    kind: &str,
    dir: &Path,
    mut adapter: Adapter,
    cancel: &CancelToken,
    purpose: installer::Purpose<'_>,
) -> Result<Option<Adapter>, CmdError> {
    let lookup = core.read(|r| Lookup::new(core, r.editor(), kind, dir, &adapter))?;
    if lookup.local.is_none() && !matches!(purpose, installer::Purpose::Installed) {
        return Ok(Some(adapter));
    }
    let checking = RunningActivity::begin_for(
        core,
        "agents.adapter",
        format!("Looking for {}", adapter.label),
        Some(cancel),
    )?;
    let cwd = dir.to_owned();
    let (found, local) = core
        .services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |_| {
            (lookup.on_path(&cwd), lookup.local)
        })
        .await?;
    drop(checking);
    if found {
        return Ok(Some(adapter));
    }
    let Some(local) = local else { return Ok(None) };
    let Some((node, script)) = local.resolve(core, cancel, purpose, &adapter).await? else {
        return Ok(None);
    };
    let text = |path: std::path::PathBuf| {
        path.into_os_string()
            .into_string()
            .map(Arc::<str>::from)
            .map_err(|_| CmdError::user("The adapter path is not valid text"))
    };
    adapter.command = text(node)?;
    adapter.args.insert(0, text(script)?);
    Ok(Some(adapter))
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use ned_core::Cx;
    use ned_core::option::OptScope;
    use ned_core::option::provenance::Source;
    use ned_core::option::store::{self, SetRequest};

    use super::*;

    fn entry(fields: &[(&str, Value)]) -> Value {
        Value::Map(Rc::new(
            fields
                .iter()
                .map(|(key, value)| (Arc::from(*key), value.clone()))
                .collect(),
        ))
    }

    fn text(s: &str) -> Value {
        Value::Str(Arc::from(s))
    }

    fn set(cx: &mut Cx<'_>, name: &str, value: Value) {
        let request = SetRequest {
            option: cx.editor().reg.options.id(name).expect("the option"),
            scope: OptScope::Global,
            value: Some(value),
            source: Source::Session,
        };
        store::set_now(cx, request).expect("a valid value");
    }

    #[test]
    fn the_bundled_adapters_survive_a_round_trip() {
        let bundled = Adapters::bundled();
        assert_eq!(Adapters::from_value(&bundled.to_value()), Some(bundled.clone()));
        assert!(Adapters::opt_type().check(&bundled.to_value()).is_ok());
        let claude = &bundled.0["claude"];
        let expected = [&["claude-agent-acp"], CLAUDE_ARGS].concat().join(" ");
        assert_eq!(claude.command_line(), expected);
        assert_eq!(
            claude.login_hint().contains("claude in a terminal"),
            CLAUDE_ARGS.contains(&"--hide-claude-auth")
        );
        assert_eq!(&*claude.label, "Claude Agent");
        assert_eq!(bundled.0["copilot"].command_line(), "copilot --acp");
        assert_eq!(
            bundled.0["droid"].command_line(),
            "droid exec --output-format acp-daemon"
        );
        assert_eq!(
            bundled.0["agy"].command_line(),
            "antigravity acp --process-per-session"
        );
        assert_eq!(bundled.0["gemini"].command_line(), "gemini --acp");
        assert_eq!(bundled.0["opencode"].command_line(), "opencode acp");
        assert_eq!(bundled.0["codex"].command_line(), "codex-acp");
    }

    #[test]
    fn an_entry_with_an_unknown_field_is_refused_with_its_name() {
        let table = entry(&[(
            "codex",
            entry(&[("command", text("codex-acp")), ("argv", text("x"))]),
        )]);
        let error = Adapters::opt_type().check(&table).unwrap_err();
        assert!(error.contains("unknown field `argv`"), "{error}");
        assert_eq!(Adapters::from_value(&table), None);
    }

    #[test]
    fn an_entry_needs_a_command_and_takes_its_label_from_the_agent() {
        let table = entry(&[("mine", entry(&[("label", text("Mine"))]))]);
        assert_eq!(Adapters::from_value(&table), None);
        assert!(check_adapters(&table).is_err());
        let blank = entry(&[("mine", entry(&[("command", text("  "))]))]);
        assert!(check_adapters(&blank).is_err());
        assert_eq!(Adapters::from_value(&blank), None);
        let table = entry(&[("mine", entry(&[("command", text("mine-acp"))]))]);
        let adapters = Adapters::from_value(&table).expect("adapters");
        assert_eq!(&*adapters.0["mine"].label, "mine");
    }

    #[test]
    fn a_batch_file_is_known_by_its_extension_in_any_case() {
        assert!(is_batch(Path::new("npm/codex-acp.CMD")));
        assert!(is_batch(Path::new("codex-acp.bat")));
        assert!(!is_batch(Path::new("codex-acp.exe")));
        assert!(!is_batch(Path::new("bin.cmd/codex-acp")));
    }

    #[test]
    fn an_agent_left_out_of_the_table_keeps_its_bundled_adapter() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let mine = entry(&[("codex", entry(&[("command", text("~/bin/codex-acp"))]))]);
            set(cx, "agents.acp_adapters", mine);
            let ed = cx.editor();
            assert_eq!(&*adapter(ed, "codex").expect("codex").command, "~/bin/codex-acp");
            assert_eq!(
                adapter(ed, "opencode").expect("opencode"),
                Adapters::bundled().0["opencode"]
            );
            let error = adapter(ed, "mine").expect_err("no such adapter");
            assert!(error.to_string().contains("no entry for mine"), "{error}");
            set(
                cx,
                "agents.executables",
                entry(&[("gemini", text("~/bin/gemini"))]),
            );
            assert_eq!(
                adapter(cx.editor(), "gemini").expect("gemini").command_line(),
                "~/bin/gemini --acp"
            );
        });
    }

    #[test]
    fn only_claude_is_left_out_of_the_default_acp_list() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let default = ned_core::option::opt(ed, USE_ACP, BufferId::default(), ViewId::default());
            let mut bundled = Adapters::bundled().0;
            let claude = bundled.remove("claude").expect("Claude Agent");
            assert_eq!(default, bundled.into_keys().collect::<Vec<_>>());
            assert_eq!(adapter(ed, "claude").expect("configured adapter"), claude);
            assert_eq!(
                install_hint("claude", &claude.command),
                "Run agents.install_adapter to install claude-agent-acp."
            );
        });
    }

    #[test]
    fn remote_buffer_directories_pass_the_start_check_and_choose_a_terminal() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            set(cx, "agents.choose", Value::Bool(false));
            set(cx, "agents.default", text("codex"));
        });
        let wsl = ned_platform::fs::ssh::method("wsl").map(|_| "/wsl:distribution:/work");
        for dir in std::iter::once("/ssh:host:/work").chain(wsl) {
            let inv = h.update(|cx| {
                let inv = crate::first_prompt::tests::invocation(cx);
                cx.editor().buffers.get_mut(inv.buffer).expect("source").dir = dir.into();
                inv
            });
            let (spec, adapter) = h
                .run("remote start", move |core| async move {
                    hub::command_spec(&core, &inv, inv.buffer, inv.view, hub::At::Here).await
                })
                .expect("command")
                .expect("remote directory");
            assert_eq!(spec.cwd, Path::new(dir));
            assert!(adapter.is_none());
            assert!(!spec.argv.is_empty());
        }
    }

    #[test]
    fn a_start_with_its_own_command_or_on_another_host_runs_in_a_terminal() {
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        h.update(|cx| {
            let ed = cx.editor();
            let spec = |kind: &str, argv: &[&str], cwd: &str| AgentSpec {
                kind: Arc::from(kind),
                argv: argv.iter().map(Into::into).collect(),
                cwd: cwd.into(),
                project: None,
                placement: Default::default(),
            };
            assert!(
                route(ed, &spec("codex", &[], "/work"), &[])
                    .expect("a terminal start")
                    .is_none()
            );
            let use_acp = ned_core::option::opt(ed, USE_ACP, BufferId::default(), ViewId::default());
            let goes = |spec: &AgentSpec| route(ed, spec, &use_acp).expect("a route").is_some();
            assert!(goes(&spec("codex", &[], "/work")));
            assert!(!goes(&spec("claude", &[], "/work")));
            let opted_in = [Arc::from("claude")];
            assert!(
                route(ed, &spec("claude", &[], "/work"), &opted_in)
                    .expect("Claude after opt-in")
                    .is_some()
            );
            assert!(
                route(ed, &spec("claude", &["claude"], "/work"), &opted_in)
                    .expect("explicit terminal command")
                    .is_none()
            );
            assert!(!goes(&spec("codex", &["codex", "--yolo"], "/work")));
            assert!(!goes(&spec("codex", &[], "/ssh:host:/work")));
        });
    }
}
