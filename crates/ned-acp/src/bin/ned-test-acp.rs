// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The fixtures include recorded Claude settings, agent handshakes and a turn from codex-acp.
//! Run in a private test directory. The fake agent writes to paths supplied by the test.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Stdin, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use agent_client_protocol_schema::v1::{
    AvailableCommand, AvailableCommandsUpdate, ContentBlock, ContentChunk, Implementation,
    InitializeResponse, NewSessionResponse, SessionNotification, SessionUpdate,
};
use serde_json::{Value, json};

const CRASH: u8 = 5;

const AGENT_LOGIN: &str = "fake-login";

const ALLOW_OR_REJECT: [(&str, &str, &str); 2] = [
    ("allow", "Allow", "allow_once"),
    ("reject", "Reject", "reject_once"),
];

struct Args {
    scenario: String,
    handshake: Option<Value>,
    record: Option<PathBuf>,
    marker: Option<PathBuf>,
    login: Option<PathBuf>,
    delay: Duration,
    sleep: Option<Duration>,
}

fn args() -> Result<Args, String> {
    let mut args = Args {
        scenario: "ok".into(),
        handshake: None,
        record: None,
        marker: None,
        login: None,
        delay: Duration::from_millis(1500),
        sleep: None,
    };
    let mut hide_claude_auth = false;
    let mut argv = std::env::args().skip(1);
    while let Some(flag) = argv.next() {
        let mut value = || argv.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            file if std::path::Path::new(file).ends_with("dist/index.js") => {
                if !std::path::Path::new(file).is_absolute() || !std::path::Path::new(file).is_file() {
                    return Err(format!("expected an installed adapter, got {file}"));
                }
            }
            "--scenario" => args.scenario = value()?,
            "--hide-claude-auth" => hide_claude_auth = true,
            "--cli" => {
                if value()? != "auth"
                    || value()? != "login"
                    || !matches!(value()?.as_str(), "--claudeai" | "--console")
                {
                    return Err("unknown login command".into());
                }
                args.login = Some(args.marker.clone().ok_or("--cli needs --marker")?);
            }
            "--handshake" => {
                let mut fixtures: BTreeMap<String, Value> =
                    serde_json::from_str(include_str!("../../tests/data/handshakes.json"))
                        .map_err(|err| err.to_string())?;
                let name = value()?;
                args.handshake = Some(
                    fixtures
                        .remove(&name)
                        .ok_or_else(|| format!("unknown handshake {name}"))?,
                );
            }
            "--record" => args.record = Some(value()?.into()),
            "--marker" => args.marker = Some(value()?.into()),
            "--login" => args.login = Some(value()?.into()),
            "--delay-ms" => {
                let ms = value()?.parse().map_err(|error| format!("--delay-ms: {error}"))?;
                args.delay = Duration::from_millis(ms);
            }
            "--sleep-ms" => {
                let ms = value()?.parse().map_err(|error| format!("--sleep-ms: {error}"))?;
                args.sleep = Some(Duration::from_millis(ms));
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if hide_claude_auth
        && let Some(pair) = &mut args.handshake
        && let Some(hidden) = pair.get_mut("--hide-claude-auth")
    {
        let mut hidden = hidden.take();
        pair["initialize"]["authMethods"] = hidden["authMethods"].take();
        pair["error"] = hidden["error"].take();
    }
    Ok(args)
}

fn npm() -> std::io::Result<()> {
    let package = std::fs::read_to_string("package.json")?;
    let lock = std::fs::read_to_string("package-lock.json")?;
    let adapter = [
        "@agentclientprotocol/codex-acp",
        "@agentclientprotocol/claude-agent-acp",
    ]
    .into_iter()
    .find(|&name| package.contains(name) && lock.contains(name) && lock.contains("sha512-"))
    .ok_or_else(|| std::io::Error::other("missing locked packages"))?;
    let dist = std::path::Path::new("node_modules").join(adapter).join("dist");
    std::fs::create_dir_all(&dist)?;
    std::fs::write(dist.join("index.js"), "fake adapter")?;
    match std::env::var("NED_TEST_NPM").as_deref() {
        Ok("wait") => {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while !std::path::Path::new("../release").try_exists()? {
                if std::time::Instant::now() >= deadline {
                    return Err(std::io::Error::other("fake npm timed out"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok("fail") => return Err(std::io::Error::other("fake npm: \x1b[31moffline")),
        _ => {}
    }
    Ok(())
}

fn main() -> ExitCode {
    if std::env::args()
        .skip(1)
        .eq(["ci", "--ignore-scripts", "--no-audit", "--no-fund"])
    {
        return match npm() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("{err}");
                ExitCode::FAILURE
            }
        };
    }
    let args = match args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("ned-test-acp: {error}");
            return ExitCode::from(2);
        }
    };
    if let Some(sleep) = args.sleep {
        std::thread::sleep(sleep);
        return ExitCode::SUCCESS;
    }
    if let Some(marker) = &args.login {
        return match std::fs::write(marker, "logged in\n") {
            Ok(()) => {
                println!("logged in");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("ned-test-acp: cannot write {}: {error}", marker.display());
                ExitCode::from(2)
            }
        };
    }
    if args.scenario == "exit-before-init" {
        eprintln!("fake: starting");
        eprintln!("fake: broken before initialize");
        return ExitCode::from(3);
    }
    match Agent::new(args) {
        Ok(mut agent) => agent.serve(),
        Err(error) => {
            eprintln!("ned-test-acp: {error}");
            ExitCode::from(2)
        }
    }
}

enum TurnEnd {
    Stop(&'static str),
    StopWithForm(i64),
    StopAndExit(&'static str),
    Exit(ExitCode),
}

/// The harness releases the agent after observing the intermediate state.
fn wait_for_marker(marker: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Agent {
    args: Args,
    input: BufReader<Stdin>,
    record: Option<File>,
    /// Messages read while waiting for an answer, handled after it.
    later: VecDeque<Value>,
    next_id: i64,
    sessions: u32,
    session: String,
    options: Vec<Value>,
    logged_in: bool,
    cancelled: bool,
}

impl Agent {
    fn new(args: Args) -> Result<Self, String> {
        let record = match &args.record {
            Some(path) => {
                let mut file = File::create(path).map_err(|error| format!("{}: {error}", path.display()))?;
                let env: BTreeMap<String, String> = std::env::vars().collect();
                let start = json!({
                    "argv": std::env::args().collect::<Vec<_>>(),
                    "cwd": std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default(),
                    "env": env,
                });
                writeln!(file, "{start}").map_err(|error| error.to_string())?;
                Some(file)
            }
            None => None,
        };
        Ok(Self {
            args,
            input: BufReader::new(std::io::stdin()),
            record,
            later: VecDeque::new(),
            next_id: 1,
            sessions: 0,
            session: String::new(),
            options: Vec::new(),
            logged_in: false,
            cancelled: false,
        })
    }

    fn serve(&mut self) -> ExitCode {
        if self.args.scenario == "codex" && !self.replay_codex() {
            eprintln!("ned-test-acp: the conversation diverged from the Codex recording");
            return ExitCode::from(2);
        }
        while let Some(message) = self.next_message() {
            if let Some(code) = self.handle(&message) {
                return code;
            }
        }
        ExitCode::SUCCESS
    }

    /// Compare the exchange in order, allowing the editor to supply its own capabilities, cwd and prompt.
    fn replay_codex(&mut self) -> bool {
        for line in include_str!("../../tests/data/codex.ndjson").lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                return false;
            };
            let msg = &row["msg"];
            if row["dir"] == "out" {
                let Some(actual) = self.read() else {
                    return false;
                };
                if actual["method"] != msg["method"]
                    || actual["id"] != msg["id"]
                    || actual["result"] != msg["result"]
                {
                    return false;
                }
            } else {
                if let Some(session) = msg["result"]["sessionId"].as_str() {
                    self.session = session.to_owned();
                }
                Self::send(msg);
            }
        }
        true
    }

    fn next_message(&mut self) -> Option<Value> {
        if let Some(message) = self.later.pop_front() {
            return Some(message);
        }
        self.read()
    }

    fn read(&mut self) -> Option<Value> {
        loop {
            let mut line = Vec::new();
            match self.input.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            }
            if let Some(record) = &mut self.record {
                let _ = record.write_all(&line);
                if !line.ends_with(b"\n") {
                    let _ = record.write_all(b"\n");
                }
                let _ = record.flush();
            }
            match serde_json::from_slice(&line) {
                Ok(message) => return Some(message),
                Err(error) => eprintln!("fake: a line that is no JSON: {error}"),
            }
        }
    }

    fn write_line(line: &[u8]) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(line);
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }

    fn send(message: &Value) {
        Self::write_line(message.to_string().as_bytes());
    }

    fn reply(id: &Value, result: Value) {
        Self::send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn fail(id: &Value, code: i64, message: &str) {
        Self::send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
    }

    fn update(&self, update: Value) {
        let params = json!({"sessionId": self.session, "update": update});
        Self::send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": params}));
    }

    fn notify(&self, update: SessionUpdate) {
        let note = SessionNotification::new(self.session.clone(), update);
        Self::send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": note}));
    }

    fn say(&self, text: &str) {
        self.notify(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::from(text),
        )));
    }

    fn ask(&mut self, method: &str, params: &Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        Self::send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn answer(&mut self, id: i64) -> Value {
        // Replies can arrive out of order while another request is waiting.
        if let Some(at) = self.later.iter().position(|message| is_answer(message, id)) {
            return self.later.remove(at).unwrap_or_default();
        }
        while let Some(message) = self.read() {
            if is_answer(&message, id) {
                return message;
            }
            if message["method"] == "session/cancel" {
                self.cancelled = true;
            } else {
                self.later.push_back(message);
            }
        }
        json!({})
    }

    fn wait_for_cancel(&mut self) {
        while !self.cancelled {
            let Some(message) = self.read() else {
                return;
            };
            if message["method"] == "session/cancel" {
                self.cancelled = true;
            } else {
                self.later.push_back(message);
            }
        }
    }

    fn handle(&mut self, message: &Value) -> Option<ExitCode> {
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];
        let Some(id) = message.get("id") else {
            if method == "session/cancel" {
                self.cancelled = true;
            }
            return None;
        };
        match method {
            // A late reply has no method.
            "" => {}
            "initialize" => self.initialize(id),
            "authenticate" => self.authenticate(id, params),
            "session/new" => self.new_session(id),
            "session/list"
                if matches!(
                    self.args.scenario.as_str(),
                    "load-replay" | "slow-load" | "claude-options" | "options" | "refuse-mode"
                ) =>
            {
                Self::list_sessions(id, params);
            }
            "session/load" if matches!(self.args.scenario.as_str(), "load-replay" | "slow-load") => {
                self.load_session(id, params);
            }
            "session/load" if self.args.scenario == "claude-options" => {
                self.session = params["sessionId"].as_str().unwrap_or_default().to_owned();
                self.claude_options();
                // Exercise both forms of Ultracode. The recorded settings use a select.
                if let Some(toggle) = self.options.iter_mut().find(|o| o["id"] == "ultracode") {
                    *toggle = json!({
                        "id": "ultracode", "name": "Ultracode", "type": "boolean", "currentValue": false
                    });
                }
                Self::reply(id, json!({"configOptions": self.options}));
            }
            "session/load" if self.args.scenario == "bad-load" => Self::reply(id, json!({"modes": 1})),
            "session/load"
                if matches!(
                    self.args.scenario.as_str(),
                    "options" | "refuse-mode" | "dotted-id"
                ) =>
            {
                self.session = params["sessionId"].as_str().unwrap_or_default().to_owned();
                if self.args.scenario == "options" {
                    self.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "ask"}));
                }
                self.options = config_options("code");
                Self::reply(id, json!({"configOptions": self.options}));
            }
            "session/prompt" => return self.prompt(id, params),
            "session/set_mode" if self.args.scenario == "bad-mode" => Self::reply(id, json!(false)),
            "session/set_mode" if self.args.scenario == "conflicting-mode" => {
                self.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "ask"}));
                Self::reply(id, json!({}));
            }
            "session/set_mode" | "session/close" => Self::reply(id, json!({})),
            "session/set_config_option" if !self.options.is_empty() => {
                let key = &params["configId"];
                if *key == "mode" && self.args.scenario == "refuse-mode" {
                    if let Some(marker) = &self.args.marker {
                        wait_for_marker(marker);
                    }
                    self.update(
                        json!({"sessionUpdate": "config_option_update", "configOptions": self.options}),
                    );
                    Self::fail(id, -32602, "mode unavailable");
                    return None;
                }
                let Some(option) = self.options.iter_mut().find(|o| o["id"] == *key) else {
                    Self::fail(id, -32602, "unknown setting");
                    return None;
                };
                option["currentValue"] = params["value"].clone();
                if *key == "effort"
                    && let Some(toggle) = self.options.iter_mut().find(|o| o["id"] == "ultracode")
                {
                    toggle["currentValue"] = if toggle["type"] == "boolean" {
                        json!(false)
                    } else {
                        json!("off")
                    };
                }
                if *key == "model" {
                    self.options.retain(|o| o["id"] != "reasoning_effort");
                    if params["value"] == "slow" {
                        self.options.push(json!({
                            "id": "reasoning_effort", "category": "thought_level", "name": "Reasoning effort",
                            "type": "select", "currentValue": "low",
                            "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]
                        }));
                        if let Some(marker) = &self.args.marker {
                            // Codex can report the model before the request completes.
                            self.update(json!({"sessionUpdate": "config_option_update", "configOptions": self.options}));
                            wait_for_marker(marker);
                            if let Some(effort) = self.options.last_mut() {
                                effort["currentValue"] = json!("high");
                            }
                        }
                    }
                }
                Self::reply(id, json!({"configOptions": self.options}));
            }
            "session/set_config_option" => {
                Self::reply(id, json!({"configOptions": [model_option(&params["value"])]}));
            }
            other => Self::fail(id, -32601, &format!("method not found: {other}")),
        }
        None
    }

    fn initialize(&self, id: &Value) {
        if let Some(pair) = &self.args.handshake {
            return Self::reply(id, pair["initialize"].clone());
        }
        if matches!(self.args.scenario.as_str(), "slow-init" | "slow-load") {
            std::thread::sleep(self.args.delay);
        }
        let info = InitializeResponse::new(1.into()).agent_info(Implementation::new("ned-test-acp", "1.0"));
        let mut response = serde_json::to_value(info).unwrap_or_default();
        response["agentCapabilities"] = json!({
            "promptCapabilities": {
                "embeddedContext": self.args.scenario != "links-only",
                "image": self.args.scenario == "images"
            },
            "sessionCapabilities": {"close": {}}
        });
        match self.args.scenario.as_str() {
            "options" | "refuse-mode" | "bad-load" | "dotted-id" => {
                response["agentCapabilities"]["loadSession"] = json!(true);
                if matches!(self.args.scenario.as_str(), "options" | "refuse-mode") {
                    response["agentCapabilities"]["sessionCapabilities"]["list"] = json!({});
                }
            }
            "load-replay" | "slow-load" | "claude-options" => {
                response["agentCapabilities"]["loadSession"] = json!(true);
                response["agentCapabilities"]["sessionCapabilities"]["list"] = json!({});
                response["agentCapabilities"]["sessionCapabilities"]["resume"] = json!({});
            }
            "wrong-version" => response["protocolVersion"] = json!(2),
            "auth-required" => {
                let marker = self.args.marker.clone().unwrap_or_default();
                response["authMethods"] = json!([{
                    "type": "terminal",
                    "id": "fake-terminal",
                    "name": "Log in to the fake",
                    "args": ["--login", marker.display().to_string()]
                }]);
            }
            "auth-agent" | "slow-auth" | "auth-choice" => {
                let login = json!({"id": AGENT_LOGIN, "name": "Log in with the fake's browser"});
                response["authMethods"] = if self.args.scenario == "auth-choice" {
                    json!([login, {"id": "other", "name": "Other login"}])
                } else {
                    json!([login])
                };
            }
            _ => {}
        }
        Self::reply(id, response);
    }

    fn authenticate(&mut self, id: &Value, params: &Value) {
        if let Some(pair) = &self.args.handshake {
            if params["methodId"] != pair["initialize"]["authMethods"][0]["id"] {
                return Self::fail(id, -32602, "wrong login method");
            }
        } else if params["methodId"] != AGENT_LOGIN {
            return Self::fail(id, -32602, "no such login method");
        }
        if self.args.scenario == "slow-auth" {
            std::thread::sleep(self.args.delay);
        }
        self.logged_in = true;
        Self::reply(id, json!({}));
    }

    fn claude_options(&mut self) -> Value {
        let response: Value =
            serde_json::from_str(include_str!("../../tests/data/claude-options.json")).unwrap_or_default();
        self.options = response["configOptions"].as_array().cloned().unwrap_or_default();
        response
    }

    fn new_session(&mut self, id: &Value) {
        let terminal_login = self.args.marker.as_ref().is_some_and(|marker| marker.exists());
        if let Some(pair) = &self.args.handshake
            && !self.logged_in
            && !terminal_login
        {
            return Self::send(&json!({"jsonrpc": "2.0", "id": id, "error": pair["error"]}));
        }
        let must_log_in = match self.args.scenario.as_str() {
            "auth-required" => !terminal_login,
            "auth-agent" | "slow-auth" | "auth-choice" => !self.logged_in,
            _ => false,
        };
        if must_log_in {
            return Self::fail(id, -32000, "Authentication required");
        }
        self.sessions += 1;
        self.session = format!("fake-session-{}", self.sessions);
        if self.args.scenario == "dotted-id" {
            self.session.push_str(".test");
        }
        if self.args.scenario == "load-replay" {
            let other =
                json!({"sessionId": "another", "update": chunk("agent_message_chunk", None, "wrong thread")});
            Self::send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": other}));
        }
        let mut response =
            serde_json::to_value(NewSessionResponse::new(self.session.clone())).unwrap_or_default();
        if matches!(
            self.args.scenario.as_str(),
            "options" | "mixed" | "modes-only" | "bad-mode" | "conflicting-mode"
        ) {
            response["modes"] = json!({
                "currentModeId": "ask",
                "availableModes": [{"id": "ask", "name": "Ask"}, {"id": "code", "name": "Code"}]
            });
        }
        if self.args.scenario == "mixed" {
            let mut model = model_option(&json!("fast"));
            model["id"] = json!("modelId");
            response["configOptions"] = json!([model]);
            response["modes"]["availableModes"] = json!([
                {"id":"ask","name":"Ask"},
                {"id":"run","name":"Run","description":"Approves all requests automatically"},
                {"id":"plan","name":"Plan"}
            ]);
        }
        if self.args.scenario == "options" {
            self.options = config_options("ask");
            response["configOptions"] = json!(self.options);
        }
        if self.args.scenario == "claude-options" {
            self.session = "saved-1".to_owned();
            response = self.claude_options();
            response["sessionId"] = json!(self.session);
        }
        Self::reply(id, response);
        if self.args.scenario == "commands" {
            self.commands(&["plan", "review", "$docs:write-page"]);
        }
    }

    fn list_sessions(id: &Value, params: &Value) {
        let cwd = std::env::current_dir().unwrap_or_default();
        let page = match params["cursor"].as_str() {
            None => json!({"sessions": [], "nextCursor": "two"}),
            Some("two") => json!({
                "sessions": [
                    {"sessionId": "saved-1", "cwd": cwd, "title": "Fix the login"},
                    {"sessionId": "saved-1", "cwd": cwd, "title": "Duplicate"}
                ],
                "nextCursor": "two"
            }),
            _ => return Self::fail(id, -32602, "unexpected cursor"),
        };
        Self::reply(id, page);
    }

    fn load_session(&mut self, id: &Value, params: &Value) {
        self.session = params["sessionId"].as_str().unwrap_or_default().to_owned();
        self.update(chunk("user_message_chunk", Some("u1"), "Check the login"));
        self.update(json!({
            "sessionUpdate": "user_message_chunk", "messageId": "u1",
            "content": {"type":"image","mimeType":"image/png","data":"aGk="}
        }));
        self.update(json!({
            "sessionUpdate": "user_message_chunk", "messageId": "u1",
            "content": {"type":"resource_link", "name":"copy.txt", "uri":"notes.txt#L2"}
        }));
        self.update(chunk("agent_message_chunk", Some("m1"), "It fails"));
        self.update(chunk("user_message_chunk", Some("u2"), "Fix the "));
        self.update(chunk("user_message_chunk", Some("u2"), "login"));
        self.update(chunk("agent_message_chunk", Some("m1"), "I will "));
        let other = json!({"sessionId": "another", "update": chunk("agent_message_chunk", None, "not here")});
        Self::send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": other}));
        self.update(chunk("agent_message_chunk", Some("m1"), "look"));
        self.update(
            json!({"sessionUpdate": "config_option_update", "configOptions": [model_option(&json!("fast"))]}),
        );
        Self::reply(id, json!({}));
    }

    fn commands(&self, names: &[&str]) {
        let commands = names
            .iter()
            .map(|name| AvailableCommand::new(*name, format!("The {name} command")))
            .collect();
        self.notify(SessionUpdate::AvailableCommandsUpdate(
            AvailableCommandsUpdate::new(commands),
        ));
    }

    fn prompt(&mut self, id: &Value, params: &Value) -> Option<ExitCode> {
        self.cancelled = false;
        let text = params["prompt"]
            .as_array()
            .and_then(|blocks| blocks.iter().find_map(|block| block["text"].as_str()))
            .unwrap_or_default()
            .to_owned();
        let end = match text.strip_prefix("/script ") {
            Some(script) => {
                let (name, rest) = script.split_once(' ').unwrap_or((script, ""));
                self.script(name.trim(), rest.trim(), &text)
            }
            None => {
                self.say(&format!("You said: {text}"));
                TurnEnd::Stop("end_turn")
            }
        };
        match end {
            TurnEnd::Stop(reason) => {
                Self::reply(id, json!({"stopReason": reason}));
                None
            }
            TurnEnd::StopWithForm(form) => {
                Self::reply(id, json!({"stopReason": "end_turn"}));
                // The test waits for this later update before answering the form.
                self.say("Turn complete.");
                self.report_form(form);
                None
            }
            TurnEnd::StopAndExit(reason) => {
                Self::reply(id, json!({"stopReason": reason}));
                Some(ExitCode::SUCCESS)
            }
            TurnEnd::Exit(code) => Some(code),
        }
    }

    /// Scripts report permission answers and file reads as agent text so tests can inspect the thread.
    fn script(&mut self, name: &str, rest: &str, prompt: &str) -> TurnEnd {
        let cwd = std::env::current_dir().unwrap_or_default();
        let file = |name: &str| cwd.join(name).display().to_string();
        match name {
            "text" => {
                for part in ["Hello", ", ", "world"] {
                    self.update(chunk("agent_message_chunk", Some("m1"), part));
                }
            }
            "split-lines" => {
                self.update(chunk("agent_thought_chunk", Some("t1"), "\r"));
                self.update(chunk("agent_thought_chunk", Some("t1"), "\nThinking hard"));
                self.update(chunk("agent_message_chunk", Some("m1"), "abc\r"));
                self.terminal_output(&cwd.display().to_string(), &["one\r", "\ntwo\r", "three\r"]);
                self.update(chunk("agent_message_chunk", Some("m1"), "\ndef\r"));
            }
            "cancel-output" => {
                self.terminal_chunks("t1", &["before\r"]);
                self.wait_for_cancel();
                self.terminal_chunks("t1", &["\nafter\r"]);
                return TurnEnd::Stop("cancelled");
            }
            "no-ids" => {
                self.update(chunk("agent_message_chunk", None, "one "));
                self.update(chunk("agent_message_chunk", None, "two"));
                self.update(chunk("agent_thought_chunk", None, "hm"));
                self.update(chunk("agent_message_chunk", None, "three"));
            }
            "prompt-echo" => {
                self.update(chunk("user_message_chunk", None, prompt));
                self.update(chunk("agent_message_chunk", None, "echoed"));
            }
            "thought" => {
                self.update(chunk("agent_thought_chunk", Some("t1"), "Thinking"));
                self.update(chunk("agent_thought_chunk", Some("t1"), " hard"));
                self.update(chunk("agent_message_chunk", Some("m1"), "Done"));
            }
            "reply" => {
                self.update(json!({"sessionUpdate": "session_info_update", "title": "Fix notes"}));
                self.update(chunk("agent_message_chunk", Some("m1"), "  Checking"));
                self.update(chunk("agent_thought_chunk", None, "Thinking"));
                self.tool(&file("notes.txt"));
                self.update(chunk(
                    "agent_message_chunk",
                    Some("m2"),
                    "\tChanged café.\u{1b}[2J  \n",
                ));
                self.update(chunk("agent_message_chunk", Some("m1"), " notes.\n"));
                self.update(json!({"sessionUpdate": "session_info_update",
                    "_meta": {"codex": {"threadStatus": {"type": "idle"}}}}));
            }
            "final" => {
                self.update(chunk("agent_message_chunk", Some("progress"), "I'll check."));
                self.update(json!({"sessionUpdate": "tool_call", "toolCallId": "verify",
                    "title": "Check", "status": "completed"}));
                self.update(chunk("agent_message_chunk", Some("check"), "Editing."));
                self.tool(&file("notes.txt"));
                self.update(chunk("agent_message_chunk", Some("result"), "Updated "));
                self.update(chunk("agent_message_chunk", Some("result"), "notes.txt."));
                self.update(chunk("agent_message_chunk", Some("details"), "Checks passed."));
            }
            "report" => {
                let first = "---\n\nDo not deploy.\n\n---\n\nSee [docs][ref] and [Next](#results-1).\n\n## Results\n\nInitial.\n\n";
                let last = "## Results\n\nLatest.\n\n[ref]: notes.txt#L3\n";
                if rest == "stream" {
                    self.update(chunk("agent_message_chunk", Some("report"), first));
                    self.wait_for_cancel();
                    self.update(chunk("agent_message_chunk", Some("report"), last));
                } else {
                    self.say(&format!("{first}{last}"));
                }
            }
            "reference" => {
                let first = "[Open][r]\n\n[r]: notes.txt";
                self.update(chunk("agent_message_chunk", Some("link"), first));
                self.wait_for_cancel();
                self.update(chunk("agent_message_chunk", Some("link"), ".bak"));
            }
            "running-diff" => {
                self.edit_call(
                    "edit",
                    vec![
                        diff(&file("old notes.txt"), Some("old\n"), "revised\n"),
                        diff(&file("Makefile"), Some("old\n"), "build\n"),
                    ],
                );
                self.wait_for_cancel();
                self.update(
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": "edit", "status": "completed"}),
                );
            }
            "locations" => {
                let path = file("full.txt");
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "read",
                    "title": "Read old notes.txt from disk", "kind": "read", "status": "completed",
                    "locations": [{"path": file("old notes.txt"), "line": 2}]
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "edit", "title": "Edit",
                    "kind": "edit", "status": "completed", "locations": [{"path": path, "line": 2}],
                    "content": [diff(&path, Some("top\nbefore\nend\n"), "top\nafter\nend\n")]
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "search",
                    "title": "Search 'full.txt' and 'other.txt'",
                    "kind": "search", "status": "completed",
                    "locations": [{"path": path, "line": 1}, {"path": file("other.txt"), "line": 2}],
                    "content": [{"type": "content", "content": {
                        "type": "text", "text": "full.txt:1:1: first\nother.txt:2:3: second"
                    }}]
                }));
            }
            "fence" => {
                self.update(chunk(
                    "agent_message_chunk",
                    Some("m"),
                    "# Summary\n\n**Stable** &#x1b;\n\n```rust\nfn before() {}\n",
                ));
                self.wait_for_cancel();
                self.update(chunk(
                    "agent_message_chunk",
                    Some("m"),
                    "fn after() {}\n```\n\n**Finished**",
                ));
            }
            "steps" => {
                for n in 1..=4 {
                    let title = if n == 1 {
                        format!("check {} end-of-command", "very-long-path/".repeat(20))
                    } else {
                        format!("step {n}")
                    };
                    self.update(json!({
                        "sessionUpdate": "tool_call", "toolCallId": format!("step-{n}"),
                        "kind": "execute", "status": "completed", "title": title,
                        "content": [{"type": "content", "content": {"type": "text", "text": "result"}}]
                    }));
                }
                self.say("All checked.");
            }
            "tool" => self.tool(&file("notes.txt")),
            "read-title" => self.update(json!({
                "sessionUpdate": "tool_call", "toolCallId": "read", "kind": "read",
                "status": "completed", "title": format!("Read file '{}' and '{rest}'", file("main.rs"))
            })),
            "snippets" => {
                let path = file("notes.txt");
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "edit", "title": "Edit",
                    "kind": "edit", "status": "completed", "locations": [
                        {"path": path, "line": 1},
                        {"path": file("paired.txt"), "line": 1},
                        {"path": file("paired.txt"), "line": 3}
                    ],
                    "content": [
                        diff(&path, Some("old"), "one\ntwo"),
                        diff(&file("other.txt"), None, "twice"),
                        diff(&path, None, "alpha"),
                        diff(&file("paired.txt"), None, "first"),
                        diff(&file("paired.txt"), None, "last")
                    ]
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "read", "title": "Read the file",
                    "kind": "read", "status": "completed", "locations": [{"path": path, "line": 3}]
                }));
                self.say("See [notes](notes.txt#L3C2) or other.txt:2");
                self.update(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type":"resource_link", "name":"label.txt", "uri":"notes.txt#L2"}
                }));
            }
            "plan" => self.plan(),
            "usage" => self.update(json!({
                "sessionUpdate": "usage_update", "used": 1200, "size": 200_000,
                "cost": {"amount": 0.12, "currency": "USD"}
            })),
            "commands" if rest.is_empty() => self.commands(&["plan", "review", "test", "new"]),
            "commands" => self.commands(&rest.split_whitespace().collect::<Vec<_>>()),
            "options" => {
                self.options = vec![model_option(&json!("slow"))];
                self.update(json!({"sessionUpdate": "config_option_update", "configOptions": self.options}));
            }
            "mode-ask" => {
                self.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": "ask"}));
            }
            "options-ask" => {
                self.options = config_options("ask");
                self.update(json!({"sessionUpdate": "config_option_update", "configOptions": self.options}));
            }
            "terminal-output" => self.terminal_output(&cwd.display().to_string(), &["line 1\n", "line 2\n"]),
            "terminal-error" => {
                // The final chunk can carry the exit code after the tool has already completed.
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run the tests",
                    "kind": "execute", "status": "completed",
                    "_meta": {"terminal_output": {"terminal_id": "t1", "data": "test "}}
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "t1",
                    "_meta": {
                        "terminal_output": {"terminal_id": "t1", "data": "failed\n"},
                        "terminal_exit": {"terminal_id": "t1", "exit_code": 7}
                    }
                }));
            }
            "counts" => {
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "raw", "title": "Raw",
                    "status": "in_progress", "rawOutput": "Errors: 1"
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "structured", "title": "Structured",
                    "status": "in_progress", "rawOutput": "redundant",
                    "content": [{"type": "content", "content": {"type": "text", "text": "Errors: 2"}}]
                }));
                self.wait_for_cancel();
                for id in ["raw", "structured"] {
                    self.terminal_chunks(id, &["0 warn", "ings"]);
                    self.update(json!({"sessionUpdate": "tool_call_update", "toolCallId": id,
                        "status": "completed"}));
                }
            }
            "last-chunk-offload" => {
                self.say("start ");
                self.say(&"x".repeat(200 << 10));
            }
            "elicit" | "elicit-boolean" | "elicit-async" | "elicit-async-end" | "elicit-cancel"
            | "elicit-many" | "elicit-text" => {
                let id = self.ask_form(name);
                if !rest.is_empty() {
                    wait_for_marker(Path::new(rest));
                }
                if name == "elicit-async-end" {
                    return TurnEnd::StopWithForm(id);
                }
                if name == "elicit-cancel" {
                    Self::send(
                        &json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}),
                    );
                }
                self.report_form(id);
            }
            "codex-permission" | "codex-permission-after-work" => {
                if name == "codex-permission-after-work" {
                    self.say("Checking the project.");
                    wait_for_marker(Path::new(rest));
                }
                let command = if rest.is_empty() || name == "codex-permission-after-work" {
                    "printf 'hi' > notes.txt"
                } else {
                    rest
                };
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "exec", "kind": "execute",
                    "status": "in_progress", "title": command
                }));
                let id = self.ask(
                    "session/request_permission",
                    &json!({
                        "sessionId": self.session,
                        "toolCall": {"toolCallId": "exec", "kind": "execute", "status": "pending",
                                     "title": command, "rawInput": {"command": format!("\"{command}\"")}},
                        "options": [
                            {"optionId": "allow_once", "name": "Yes, proceed", "kind": "allow_once"},
                            {"optionId": "accept_execpolicy_amendment", "kind": "allow_always",
                             "name": "Yes, and don't ask again for commands that start with `printf`"},
                            {"optionId": "cancel", "kind": "reject_once",
                             "name": "No, and tell Codex what to do differently"}
                        ]
                    }),
                );
                let reply = self.answer(id);
                let refused = reply["result"]["outcome"]["optionId"] == "cancel";
                if !refused {
                    self.terminal_chunks("exec", &["command ", "output\n"]);
                }
                let status = if refused { "failed" } else { "completed" };
                self.update(
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": "exec", "status": status}),
                );
                return TurnEnd::Stop(if refused { "cancelled" } else { "end_turn" });
            }
            "permission-script" => {
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "exec", "kind": "execute",
                    "status": "pending", "title": "cat > Makefile <<'EOF'\nall:\n\t@echo hi\u{1b}\nEOF",
                    "rawInput": {"cwd": file("other")},
                    "content": [diff(&file("other/Makefile"), Some("\told\r\n"), "\tnew\r\n")]
                }));
                return self.ask_and_report("exec", &ALLOW_OR_REJECT);
            }
            "permission" => {
                self.edit_call("t1", vec![diff(&file("notes.txt"), Some("old"), "new")]);
                let options = [
                    ("allow", "Allow", "allow_once"),
                    ("always", "Always allow", "allow_always"),
                    ("reject", "Reject", "reject_once"),
                    ("never", "Never allow", "reject_always"),
                ];
                return self.ask_and_report("t1", &options);
            }
            "replacements" => {
                let path = file("notes.txt");
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "edits", "title": "Replace",
                    "kind": "edit", "status": "pending",
                    "locations": [{"path": path, "line": 2}, {"path": path, "line": 3}],
                    "content": [
                        diff(&path, Some("old"), "new"),
                        diff(&path, Some("one\ntwo"), "first\nsecond")
                    ]
                }));
                return self.ask_and_report("edits", &ALLOW_OR_REJECT);
            }
            "permission-revised" => {
                let path = file("notes.txt");
                self.edit_call("t1", vec![diff(&path, Some("old"), "first")]);
                let id = self.ask_permission("t1", &ALLOW_OR_REJECT);
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "Replacement",
                    "kind": "switch_mode", "content": [diff(&path, Some("old"), "second")]
                }));
                self.report_answers(&[id]);
            }
            "permission-command" => {
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "exec", "kind": "execute",
                    "title": "Check files", "status": "pending", "rawInput": {"command": "ls"}
                }));
                let id = self.ask_permission("exec", &ALLOW_OR_REJECT);
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "exec",
                    "rawInput": {"command": "cat notes.txt"}
                }));
                self.report_answers(&[id]);
            }
            "permission-follow-up" => {
                for call in ["first", "second"] {
                    self.edit_call(call, Vec::new());
                    let id = self.ask_permission(call, &ALLOW_OR_REJECT);
                    self.report_answers(&[id]);
                }
            }
            "permission-stream" => {
                self.edit_call("t1", Vec::new());
                let id = self.ask_permission("t1", &ALLOW_OR_REJECT);
                self.say(&"Still working.\n\n".repeat(10));
                self.report_answers(&[id]);
            }
            "permission-crossed" => {
                self.edit_call("t1", vec![diff(&file("notes.txt"), Some("old"), "new")]);
                let first = self.ask_permission("t1", &ALLOW_OR_REJECT);
                let second = self.ask_permission("t1", &ALLOW_OR_REJECT);
                self.report_answers(&[first, second]);
            }
            "permission-crossed-commands" => {
                let ids = ["make lint", "make test"].map(|command| {
                    self.ask_about(
                        json!({
                            "toolCallId": "exec", "title": "Run", "kind": "execute",
                            "rawInput": {"command": command}
                        }),
                        &ALLOW_OR_REJECT,
                    )
                });
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "exec",
                    "rawInput": {"command": "make install"}
                }));
                self.report_answers(&ids);
            }
            "permission-parallel" | "permission-ended" => {
                self.edit_call("a", vec![diff(&file("a.txt"), Some("a"), "A")]);
                self.edit_call("b", vec![diff(&file("b.txt"), Some("b"), "B")]);
                let first = self.ask_permission("a", &ALLOW_OR_REJECT);
                let second = self.ask_permission("b", &ALLOW_OR_REJECT);
                if name == "permission-ended" {
                    self.update(
                        json!({"sessionUpdate": "tool_call_update", "toolCallId": "b", "status": "failed"}),
                    );
                }
                self.report_answers(&[first, second]);
            }
            "late-results" => {
                self.say("All done.");
                self.update(
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "completed"}),
                );
                self.update(
                    json!({"sessionUpdate": "tool_call_update", "toolCallId": "b", "status": "in_progress"}),
                );
            }
            "permission-then-cancel" | "permission-then-refusal" => {
                self.edit_call("t1", vec![diff(&file("notes.txt"), Some("old"), "new")]);
                let id = self.ask_permission("t1", &ALLOW_OR_REJECT);
                self.report_answers(&[id]);
                if name == "permission-then-refusal" {
                    return TurnEnd::Stop("refusal");
                }
                self.wait_for_cancel();
                return TurnEnd::Stop("cancelled");
            }
            "exit-plan-mode" => {
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "plan-exit", "title": "Ready to code?",
                    "kind": "switch_mode", "status": "pending"
                }));
                let options = [
                    ("auto", "Yes, and use auto mode", "allow_always"),
                    ("bypassPermissions", "Yes, and bypass permissions", "allow_always"),
                    ("default", "Yes, and manually approve edits", "allow_once"),
                    ("plan", "No, keep planning", "reject_once"),
                ];
                return self.ask_and_report("plan-exit", &options);
            }
            "edit-snippet" => {
                self.edit_call(
                    "t1",
                    vec![diff(&file("src/lib.rs"), Some("fn a() {}"), "fn a() { b() }")],
                );
                return self.ask_and_report("t1", &ALLOW_OR_REJECT);
            }
            "multiedit" => {
                let path = file("src/lib.rs");
                let diffs = vec![
                    diff(&path, Some("one"), "ONE"),
                    diff(&path, Some("two"), "TWO"),
                    diff(&path, Some("three"), "THREE"),
                ];
                self.edit_call("t1", diffs);
                return self.ask_and_report("t1", &ALLOW_OR_REJECT);
            }
            "write-existing" => {
                self.edit_call("t1", vec![diff(&file("existing.txt"), None, "all new\n")]);
                return self.ask_and_report("t1", &ALLOW_OR_REJECT);
            }
            "cancel-ok" | "cancel-twice" => {
                self.say("working");
                self.wait_for_cancel();
                if name == "cancel-twice" {
                    self.cancelled = false;
                    self.wait_for_cancel();
                }
                return TurnEnd::Stop("cancelled");
            }
            "ignore-cancel" => {
                self.say("working");
                self.wait_for_cancel();
                self.say(" still going");
                self.say(" and done");
            }
            "cancel-request" => {
                self.edit_call("t1", vec![diff(&file("notes.txt"), Some("old"), "new")]);
                let id = self.ask_permission("t1", &ALLOW_OR_REJECT);
                std::thread::sleep(Duration::from_millis(100));
                Self::send(
                    &json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": id}}),
                );
                let answer = self.answer(id);
                self.say(&format!("withdrawn: {}", answer["error"]["code"]));
            }
            "unknown-update" => {
                self.say("before ");
                self.update(json!({"sessionUpdate": "brand_new_thing", "detail": 1}));
                self.say("after");
            }
            "unknown-stop-reason" => {
                self.say("stopping oddly");
                return TurnEnd::Stop("paused_for_lunch");
            }
            "repeated-names" => {
                self.edit_call("t1", Vec::new());
                let options = [
                    ("once", "Yes", "allow_once"),
                    ("always", "Yes", "allow_always"),
                    ("project", "Yes", "allow_always"),
                    ("reject", "  ", "reject_once"),
                ];
                return self.ask_and_report("t1", &options);
            }
            "unknown-option-kind" => {
                self.edit_call("t1", vec![diff(&file("notes.txt"), Some("old"), "new")]);
                let options = [
                    ("allow", "Allow", "allow_once"),
                    ("sometimes", "Sometimes", "allow_sometimes"),
                ];
                return self.ask_and_report("t1", &options);
            }
            "unknown-content-item" => {
                self.update(
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "video", "url": "x"}}),
                );
                self.update(json!({
                    "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Show",
                    "content": [
                        {"type": "hologram"},
                        {"type": "content", "content": {"type": "text", "text": "kept"}}
                    ]
                }));
            }
            "invalid-utf8" => {
                Self::write_line(
                    b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":\"\xff\xfe\"}",
                );
                self.say("survived");
            }
            "large-frame" => self.say(&"y".repeat(8 << 20)),
            "frame-over-limit" => self.say(&"z".repeat((64 << 20) + 1024)),
            "flood" => {
                let suffix = if rest.is_empty() {
                    String::new()
                } else {
                    format!("{rest}\n")
                };
                for n in 0..10_000 {
                    self.say(&format!("{n},{suffix}"));
                }
            }
            "flood-and-exit" => {
                for n in 0..rest.parse().unwrap_or(0) {
                    self.say(&format!("{n:01024}"));
                }
                self.say("last words");
                return TurnEnd::StopAndExit("end_turn");
            }
            "exit-mid-prompt" => {
                self.edit_call("t1", Vec::new());
                self.say("partial");
                eprintln!("fake: crashing in the middle of a turn");
                return TurnEnd::Exit(ExitCode::from(CRASH));
            }
            "stdout-closed-stderr-burst" => {
                self.say("about to go");
                for n in 0..200 {
                    eprintln!("fake: stderr line {n}");
                }
                return TurnEnd::Exit(ExitCode::from(1));
            }
            "fs-read" => self.read_files(rest),
            "leave-worker" => self.leave_worker(rest == "separate"),
            "fs-write" => {
                let params =
                    json!({"sessionId": self.session, "path": rest, "content": "written by ned-test-acp\n"});
                let id = self.ask("fs/write_text_file", &params);
                let answer = self.answer(id);
                self.say(&format!("wrote {rest}: {}", outcome(&answer)));
            }
            "unknown-method" => {
                let id = self.ask("ned_test/unknown_thing", &json!({}));
                let answer = self.answer(id);
                self.say(&format!("unknown method answered {}", answer["error"]["code"]));
            }
            other => self.say(&format!("no script {other}")),
        }
        TurnEnd::Stop("end_turn")
    }

    fn tool(&self, path: &str) {
        self.update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit notes.txt",
            "kind": "edit", "status": "pending", "locations": [{"path": path, "line": 1}]
        }));
        self.update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress"}),
        );
        self.update(json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "t1",
            "content": [
                diff(path, Some("old"), "new"),
                {"type": "content", "content": {"type": "text", "text": "Changed one word."}}
            ]
        }));
        self.update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}));
    }

    fn plan(&self) {
        self.update(json!({"sessionUpdate": "plan", "entries": [
            {"content": "Read the code", "priority": "high", "status": "completed"},
            {"content": "Write the fix", "priority": "medium", "status": "in_progress"}
        ]}));
        self.update(json!({"sessionUpdate": "plan_update", "plan": {
            "type": "items", "planId": "p1",
            "entries": [{"content": "Step", "priority": "low", "status": "pending"}]
        }}));
        self.update(json!({"sessionUpdate": "plan_update", "plan": {
            "type": "markdown", "planId": "p2", "content": "# The plan\n\n1. Fix it\n"
        }}));
        self.update(json!({"sessionUpdate": "plan_removed", "planId": "p1"}));
    }

    fn terminal_chunks(&self, id: &str, chunks: &[&str]) {
        for data in chunks {
            self.update(json!({
                "sessionUpdate": "tool_call_update", "toolCallId": id,
                "_meta": {"terminal_output": {"terminal_id": id, "data": data}}
            }));
        }
    }

    fn terminal_output(&self, cwd: &str, chunks: &[&str]) {
        self.update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run the tests",
            "kind": "execute", "status": "in_progress",
            "_meta": {"terminal_info": {"terminal_id": "t1", "cwd": cwd}}
        }));
        self.terminal_chunks("t1", chunks);
        self.update(json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
            "_meta": {"terminal_exit": {"terminal_id": "t1", "exit_code": 0, "signal": null}}
        }));
    }

    fn read_files(&mut self, specs: &str) {
        let requests = match file_requests(specs, &self.session) {
            Ok(requests) => requests,
            Err(error) => return self.say(&format!("fs-read: {error}")),
        };
        for params in requests {
            let id = self.ask("fs/read_text_file", &params);
            let answer = self.answer(id);
            let path = params["path"].as_str().unwrap_or_default();
            self.say(&format!("read {path}: {}\n", outcome(&answer)));
        }
    }

    fn leave_worker(&self, separate: bool) {
        let worker = std::env::current_exe().and_then(|exe| {
            let mut command = std::process::Command::new(exe);
            if separate {
                ned_platform::test_tools::own_interrupt_group(&mut command);
            }
            command
                .args(["--sleep-ms", "30000"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        });
        match worker {
            Ok(worker) => self.say(&format!("worker {}", worker.id())),
            Err(error) => self.say(&format!("no worker: {error}")),
        }
    }

    fn edit_call(&self, id: &str, diffs: Vec<Value>) {
        self.update(json!({
            "sessionUpdate": "tool_call", "toolCallId": id, "title": format!("Edit ({id})"),
            "kind": "edit", "status": "pending", "content": diffs
        }));
    }

    fn ask_form(&mut self, script: &str) -> i64 {
        let question = "Include examples?";
        let asynchronous = matches!(script, "elicit-async" | "elicit-async-end");
        let field = if script == "elicit-text" {
            json!({"type": "string", "title": "What is the project called?"})
        } else if script == "elicit-boolean" {
            json!({"type": "boolean", "title": question})
        } else {
            let mut choices = vec![
                json!({"const":"Yes", "title":"Yes"}),
                json!({"const":"No", "title":"No"}),
            ];
            if asynchronous {
                choices.push(json!({
                    "const": "None of the above", "title": "None of the above",
                    "description": "Provide a different answer in the note field."
                }));
            }
            json!({
                "title": question, "type": "string", "oneOf": choices,
                "_meta": {"codex": {"isOther": asynchronous, "isSecret": false}}
            })
        };
        let mut request = json!({
            "sessionId": self.session, "mode": "form",
            "message": "Codex needs your input to continue.",
            "requestedSchema": {"type": "object", "properties": {"question_0": field}}
        });
        if asynchronous {
            // Codex's async forms omit required and allow a free-form alternative.
            request["message"] = json!(question);
            request["_meta"] = json!({"codex": {"delivery": "async"}});
            request["requestedSchema"]["properties"]["question_0_note"] = json!({
                "type": "string", "title": "Additional answer or note",
                "_meta": {"codex": {"questionId": "question_0", "role": "user_note", "isSecret": false}}
            });
        } else {
            request["toolCallId"] = json!("input");
            request["_meta"] = json!({"codex": {"autoResolutionMs": null}});
            request["requestedSchema"]["required"] = json!(["question_0"]);
            if script == "elicit-many" {
                // The required order differs from the alphabetical order of the keys.
                request["requestedSchema"]["required"] = json!(["question_0", "format"]);
                request["requestedSchema"]["properties"]["format"] = json!({
                    "type": "string", "title": "Which format?",
                    "oneOf": [{"const": "md", "title": "Markdown"}, {"const": "txt", "title": "Plain text"}]
                });
            }
        }
        self.ask("elicitation/create", &request)
    }

    fn report_form(&mut self, id: i64) {
        let answer = self.answer(id);
        if let Some(result) = answer.get("result") {
            self.say(&format!("Form reply: {result}"));
        } else {
            self.say(&format!("Form error: {}", answer["error"]["code"]));
        }
    }

    fn ask_permission(&mut self, call: &str, options: &[(&str, &str, &str)]) -> i64 {
        self.ask_about(json!({"toolCallId": call}), options)
    }

    fn ask_about(&mut self, call: Value, options: &[(&str, &str, &str)]) -> i64 {
        let options: Vec<_> = options
            .iter()
            .map(|(id, name, kind)| json!({"optionId": id, "name": name, "kind": kind}))
            .collect();
        let params = json!({"sessionId": self.session, "toolCall": call, "options": options});
        self.ask("session/request_permission", &params)
    }

    fn ask_and_report(&mut self, call: &str, options: &[(&str, &str, &str)]) -> TurnEnd {
        let id = self.ask_permission(call, options);
        let chose = self.report_answers(&[id]);
        let allowed = options
            .iter()
            .any(|(id, _, kind)| kind.starts_with("allow") && chose.iter().any(|chosen| chosen == id));
        let status = if allowed { "completed" } else { "failed" };
        self.update(json!({"sessionUpdate": "tool_call_update", "toolCallId": call, "status": status}));
        TurnEnd::Stop(if self.cancelled { "cancelled" } else { "end_turn" })
    }

    fn report_answers(&mut self, ids: &[i64]) -> Vec<String> {
        let mut chosen = Vec::new();
        for &id in ids {
            let answer = self.answer(id);
            let outcome = &answer["result"]["outcome"];
            let chose = match outcome["outcome"].as_str() {
                Some("selected") => outcome["optionId"].as_str().unwrap_or_default().to_owned(),
                Some("cancelled") => "cancelled".to_owned(),
                _ => format!("error {}", answer["error"]["code"]),
            };
            self.say(&format!("request {id}: {chose}\n"));
            chosen.push(chose);
        }
        chosen
    }
}

/// Use JSON to preserve spaces and Windows drive letters in file paths.
fn file_requests(specs: &str, session: &str) -> Result<Vec<Value>, String> {
    let specs: Value = serde_json::from_str(specs).map_err(|error| error.to_string())?;
    let specs = specs.as_array().ok_or("the files are no JSON array")?;
    specs
        .iter()
        .map(|spec| {
            let path = spec["path"].as_str().ok_or("a file without its path")?;
            let mut params = json!({"sessionId": session, "path": path});
            for key in ["line", "limit"] {
                if let Some(number) = spec.get(key).and_then(Value::as_u64) {
                    params[key] = json!(number);
                }
            }
            Ok(params)
        })
        .collect()
}

fn is_answer(message: &Value, id: i64) -> bool {
    message.get("method").is_none() && message["id"] == id
}

fn chunk(kind: &str, message_id: Option<&str>, text: &str) -> Value {
    let mut chunk = json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
    if let Some(id) = message_id {
        chunk["messageId"] = json!(id);
    }
    chunk
}

fn diff(path: &str, old: Option<&str>, new: &str) -> Value {
    json!({"type": "diff", "path": path, "oldText": old, "newText": new})
}

fn config_options(mode: &str) -> Vec<Value> {
    vec![
        model_option(&json!("fast")),
        json!({
            "id": "mode", "category": "mode", "name": "Mode", "type": "select",
            "currentValue": mode,
            "options": [
                {"value": "ask", "name": "Ask"}, {"value": "code", "name": "Code"},
                {"value": "agent-full-access", "name": "Full access"},
                {"value": "bypassPermissions", "name": "Unrestricted"},
                {"value": "auto", "name": "YOLO"},
                {"value": "dangerouslySkipPermissions", "name": "Skip permissions"},
                {"value": "silent", "name": "Don't ask"}
            ]
        }),
        json!({
            "id": "fast-mode", "name": "Fast mode", "type": "select", "currentValue": "off",
            "options": [{"value": "off", "name": "Off"}, {"value": "on", "name": "On"}]
        }),
    ]
}

fn model_option(value: &Value) -> Value {
    json!({
        "id": "model", "name": "Model", "type": "select", "currentValue": value,
        "options": [{"value": "fast", "name": "Fast"}, {"value": "slow", "name": "Slow"}]
    })
}

fn outcome(answer: &Value) -> String {
    match answer.get("error") {
        Some(error) => format!(
            "error {} {}",
            error["code"],
            error["message"].as_str().unwrap_or_default()
        ),
        None => answer["result"]["content"]
            .as_str()
            .map_or_else(|| "ok".to_owned(), str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_requests_keep_drive_letters_and_spaces() {
        let specs = json!([
            {"path": "C:\\work\\my notes.txt", "line": 2, "limit": 1},
            {"path": "/home/a b/c.txt"}
        ]);
        let requests = file_requests(&specs.to_string(), "s1").unwrap();
        assert_eq!(
            requests,
            [
                json!({"sessionId": "s1", "path": "C:\\work\\my notes.txt", "line": 2, "limit": 1}),
                json!({"sessionId": "s1", "path": "/home/a b/c.txt"}),
            ]
        );
        assert!(file_requests("notes.txt:3", "s1").is_err());
    }
}
