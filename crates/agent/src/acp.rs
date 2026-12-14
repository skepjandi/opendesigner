//! A client for the Agent Client Protocol (v1): the in-app chat starts the coding agent the user
//! already uses (an ACP adapter such as `gemini --acp`) as a child process, speaks newline-delimited
//! JSON-RPC 2.0 to it over stdio, and points it at OpenDesigner's local MCP server so what it does
//! goes through the same validated, attributed, reversible operations as any other agent.
//!
//! What this client does **not** do: it declares no file-system or terminal capability (agents do
//! their own file work in their own process, inside the session's working directory, and ask for
//! permission themselves), it never starts anything except the command the user configured, and it
//! holds no agent credentials: the agent signs in on its own.
//!
//! The MCP servers the user added are handed to the agent as connection details: the agent starts
//! them, in its own process, and says so when it cannot.
//!
//! Spec: <https://agentclientprotocol.com/protocol/v1/overview>. The protocol is moving (a v2 is
//! being drafted); this speaks v1 and refuses an agent that answers with another version.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

use crate::error::AgentError;
use crate::mcp_servers::{self, McpServer};
use crate::program;

const PROTOCOL_VERSION: u64 = 1;
/// Long enough for `npx` to download an adapter the first time (measured: over a minute).
const SETUP_TIMEOUT: Duration = Duration::from_secs(240);
const STDERR_LINES: usize = 40;
/// Longest line read from the agent (a guard against an agent that never ends one).
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOOL_DETAIL_CHARS: usize = 4000;
const MAX_TOOL_LOCATIONS: usize = 20;

/// What to start and where.
#[derive(Debug, Clone)]
pub struct AgentCommand {
    pub program: String,
    pub args: Vec<String>,
    /// The session's working directory: the project folder.
    pub cwd: PathBuf,
}

/// The local MCP server the agent should use.
#[derive(Debug, Clone)]
pub struct McpEndpoint {
    pub url: String,
    pub token: String,
}

/// A JSON-RPC 2.0 request id (either an integer or a string), preserved verbatim in replies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcId {
    Int(u64),
    Str(String),
}

impl RpcId {
    pub fn from_json(v: &Value) -> Option<Self> {
        v.as_u64()
            .map(Self::Int)
            .or_else(|| v.as_str().map(|s| Self::Str(s.to_string())))
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Int(n) => json!(n),
            Self::Str(s) => json!(s),
        }
    }

    /// Encodes into a single string without losing the integer-vs-string distinction (`7` -> `"7"`, `"1"` -> `"\"1\""`).
    pub fn encode(&self) -> String {
        self.to_json().to_string()
    }

    pub fn decode(s: &str) -> Result<Self, String> {
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            if let Some(id) = Self::from_json(&v) {
                return Ok(id);
            }
        }
        if !s.is_empty() {
            return Ok(Self::Str(s.to_string()));
        }
        Err("bad request id".into())
    }
}

/// One choice offered with a permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    /// `allow_once`, `allow_always`, `reject_once` or `reject_always`.
    pub kind: String,
}

/// One step of the agent's plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEntry {
    pub content: String,
    /// `pending`, `in_progress` or `completed`.
    pub status: String,
    /// `high`, `medium` or `low`.
    pub priority: String,
}

/// One choice of a setting the agent offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigChoice {
    pub value: String,
    pub name: String,
    pub description: String,
}

/// How a setting is changed: the current protocol's `session/set_config_option`, or the older
/// `session/set_mode` and `session/set_model` that some agents still use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigVia {
    Option,
    Mode,
    Model,
}

/// A setting of the session the agent lets the user change: its model, its mode, how hard it
/// thinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    /// `model`, `mode`, `thought_level` or something the agent made up.
    pub category: String,
    pub current: String,
    pub choices: Vec<ConfigChoice>,
    pub via: ConfigVia,
}

/// A slash command the agent understands (`/compact`, `/model`, ...). The user types it in a
/// message like any other text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    /// What follows the command, when it takes input.
    pub hint: String,
}

/// What the agent reports while a turn runs, in the order it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    Text(String),
    Thought(String),
    ToolCall {
        id: String,
        title: String,
        kind: String,
        status: String,
        input: String,
        output: String,
        locations: Vec<String>,
    },
    ToolUpdate {
        id: String,
        title: Option<String>,
        kind: Option<String>,
        status: Option<String>,
        input: Option<String>,
        output: Option<String>,
        locations: Option<Vec<String>>,
    },
    /// The agent wants permission; answer with [`AcpSession::answer_permission`].
    /// The agent's whole plan as it stands; each one replaces the last.
    Plan(Vec<PlanEntry>),
    Permission {
        request: RpcId,
        title: String,
        options: Vec<PermissionOption>,
    },
    /// The turn finished (`end_turn`, `cancelled`, `max_tokens`, ...).
    TurnEnded(String),
    /// The agent refused or failed a request.
    Failed(String),
    /// The settings the agent offers, whole (each replaces the last).
    Config(Vec<ConfigOption>),
    /// One setting changed (the agent switched its own mode, or a legacy set call succeeded).
    ConfigSet {
        id: String,
        value: String,
    },
    /// The slash commands the agent understands, whole.
    Commands(Vec<SlashCommand>),
    /// Something the agent tells the user that does not end the turn: a live notice (the agent
    /// could not start one of the MCP servers, for example) or a refused setting.
    Notice {
        /// `info`, `warning` or `error`.
        severity: String,
        title: String,
        detail: String,
    },
    /// The agent process ended.
    Exited(String),
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// A running agent and its one session.
pub struct AcpSession {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: AtomicU64,
    session_id: String,
    child: Arc<tokio::sync::Mutex<Child>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
}

fn rpc_error(v: &Value) -> String {
    let message = v["message"].as_str().unwrap_or("unknown error");
    match v["code"].as_i64() {
        Some(-32000) => {
            format!("the agent needs you to sign in first (run it once in a terminal): {message}")
        }
        Some(code) => format!("{message} (code {code})"),
        None => message.to_string(),
    }
}

/// The server as the agent is told about it: the ACP stdio form, with the program as the path to
/// the executable (the agent inherits our environment, so a name on `PATH` is resolved here).
fn acp_server(server: &McpServer, session_cwd: &Path) -> Value {
    let mut value = mcp_servers::to_acp(server);
    value["command"] = json!(program_path(&server.command, session_cwd));
    value
}

/// The program as the agent should start it: the path to the executable.
fn program_path(program: &str, session_cwd: &Path) -> String {
    let path = Path::new(program);
    if path.is_absolute() {
        return program.to_string();
    }
    if program.contains('/') || program.contains('\\') {
        // a relative path is taken from the session's folder
        return session_cwd.join(program).display().to_string();
    }
    program::which(program)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| program.to_string())
}

fn choices_of(options: &Value) -> Vec<ConfigChoice> {
    let mut out = Vec::new();
    for o in options.as_array().into_iter().flatten() {
        // a group holds its own list of options
        if o["options"].is_array() {
            out.extend(choices_of(&o["options"]));
        } else if let Some(value) = o["value"].as_str() {
            out.push(ConfigChoice {
                value: value.to_string(),
                name: o["name"].as_str().unwrap_or(value).to_string(),
                description: o["description"].as_str().unwrap_or("").to_string(),
            });
        }
    }
    out
}

/// The settings in a `session/new` or `session/set_config_option` result or a
/// `config_option_update`: `configOptions` when the agent has them, else the older `modes` and
/// `models` fields turned into the same shape.
pub fn config_from(v: &Value) -> Vec<ConfigOption> {
    let mut out: Vec<ConfigOption> = Vec::new();
    for o in v["configOptions"].as_array().into_iter().flatten() {
        // only choices (selects) are offered; other kinds are not understood here
        if o["type"].as_str().is_some_and(|t| t != "select") {
            continue;
        }
        let (Some(id), Some(current)) = (o["id"].as_str(), o["currentValue"].as_str()) else {
            continue;
        };
        let choices = choices_of(&o["options"]);
        if choices.is_empty() {
            continue;
        }
        out.push(ConfigOption {
            id: id.to_string(),
            name: o["name"].as_str().unwrap_or(id).to_string(),
            category: o["category"].as_str().unwrap_or("").to_string(),
            current: current.to_string(),
            choices,
            via: ConfigVia::Option,
        });
    }
    if !out.is_empty() || v["configOptions"].is_array() {
        return out;
    }
    let legacy = |node: &Value, current: &str, id_key: &str, id: &str, name: &str, via| {
        let list: Vec<ConfigChoice> = node
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let value = m[id_key].as_str()?;
                Some(ConfigChoice {
                    value: value.to_string(),
                    name: m["name"].as_str().unwrap_or(value).to_string(),
                    description: m["description"].as_str().unwrap_or("").to_string(),
                })
            })
            .collect();
        (!list.is_empty()).then(|| ConfigOption {
            id: id.to_string(),
            name: name.to_string(),
            category: id.to_string(),
            current: current.to_string(),
            choices: list,
            via,
        })
    };
    out.extend(legacy(
        &v["models"]["availableModels"],
        v["models"]["currentModelId"].as_str().unwrap_or(""),
        "modelId",
        "model",
        "Model",
        ConfigVia::Model,
    ));
    out.extend(legacy(
        &v["modes"]["availableModes"],
        v["modes"]["currentModeId"].as_str().unwrap_or(""),
        "id",
        "mode",
        "Mode",
        ConfigVia::Mode,
    ));
    out
}

fn text_of(content: &Value) -> Option<String> {
    (content["type"] == "text")
        .then(|| content["text"].as_str().map(str::to_string))
        .flatten()
}

fn truncate_chars(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    let count = trimmed.chars().count();
    if count <= max {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max).collect();
        format!("{head}\n… (truncated)")
    }
}

fn format_raw(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| truncate_chars(trimmed, MAX_TOOL_DETAIL_CHARS))
        }
        Value::Object(map) if map.is_empty() => None,
        Value::Array(items) if items.is_empty() => None,
        other => serde_json::to_string_pretty(other)
            .ok()
            .map(|s| truncate_chars(&s, MAX_TOOL_DETAIL_CHARS)),
    }
}

fn format_tool_content(content: &Value) -> Option<String> {
    let items = content.as_array()?;
    let parts: Vec<String> = items
        .iter()
        .filter_map(|item| match item["type"].as_str() {
            Some("content") => text_of(&item["content"]),
            Some("text") => item["text"].as_str().map(str::to_string),
            Some("diff") => {
                let path = item["path"].as_str().unwrap_or("").trim();
                let new_text = item["newText"].as_str().unwrap_or("").trim();
                match (path.is_empty(), new_text.is_empty()) {
                    (false, false) => Some(format!("diff {path}\n{new_text}")),
                    (false, true) => Some(format!("diff {path}")),
                    (true, false) => Some(new_text.to_string()),
                    (true, true) => None,
                }
            }
            Some("terminal") => item["terminalId"]
                .as_str()
                .map(|id| format!("terminal {id}")),
            _ => None,
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| truncate_chars(&parts.join("\n"), MAX_TOOL_DETAIL_CHARS))
}

fn format_tool_output(update: &Value) -> Option<String> {
    format_tool_content(&update["content"]).or_else(|| format_raw(&update["rawOutput"]))
}

fn normalize_location_path(path: &str) -> &str {
    let trimmed = path.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &trimmed[1..]
    } else {
        trimmed
    }
}

fn locations_of(update: &Value) -> Option<Vec<String>> {
    let items = update["locations"].as_array()?;
    let locs: Vec<String> = items
        .iter()
        .filter_map(|loc| {
            let path = normalize_location_path(loc["path"].as_str()?);
            if path.is_empty() {
                return None;
            }
            match loc["line"].as_u64() {
                Some(line) => Some(format!("{path}:{line}")),
                None => Some(path.to_string()),
            }
        })
        .take(MAX_TOOL_LOCATIONS)
        .collect();
    (!locs.is_empty()).then_some(locs)
}

fn event_for(update: &Value) -> Option<ChatEvent> {
    match update["sessionUpdate"].as_str()? {
        "agent_message_chunk" => text_of(&update["content"]).map(ChatEvent::Text),
        "agent_thought_chunk" => text_of(&update["content"]).map(ChatEvent::Thought),
        "tool_call" => Some(ChatEvent::ToolCall {
            id: update["toolCallId"].as_str()?.to_string(),
            title: update["title"].as_str().unwrap_or("tool call").to_string(),
            kind: update["kind"].as_str().unwrap_or("").to_string(),
            status: update["status"].as_str().unwrap_or("pending").to_string(),
            input: format_raw(&update["rawInput"])
                .or_else(|| format_raw(&update["args"]))
                .unwrap_or_default(),
            output: format_tool_output(update).unwrap_or_default(),
            locations: locations_of(update).unwrap_or_default(),
        }),
        "tool_call_update" => Some(ChatEvent::ToolUpdate {
            id: update["toolCallId"].as_str()?.to_string(),
            title: update["title"].as_str().map(str::to_string),
            kind: update["kind"].as_str().map(str::to_string),
            status: update["status"].as_str().map(str::to_string),
            input: format_raw(&update["rawInput"]).or_else(|| format_raw(&update["args"])),
            output: format_tool_output(update),
            locations: locations_of(update),
        }),
        "plan" => Some(ChatEvent::Plan(
            update["entries"]
                .as_array()?
                .iter()
                .filter_map(|e| {
                    Some(PlanEntry {
                        content: e["content"].as_str()?.to_string(),
                        status: e["status"].as_str().unwrap_or("pending").to_string(),
                        priority: e["priority"].as_str().unwrap_or("medium").to_string(),
                    })
                })
                .collect(),
        )),
        "available_commands_update" => Some(ChatEvent::Commands(
            update["availableCommands"]
                .as_array()?
                .iter()
                .filter_map(|c| {
                    Some(SlashCommand {
                        name: c["name"].as_str()?.to_string(),
                        description: c["description"].as_str().unwrap_or("").to_string(),
                        hint: c["input"]["hint"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect(),
        )),
        "config_option_update" => Some(ChatEvent::Config(config_from(update))),
        "current_mode_update" => Some(ChatEvent::ConfigSet {
            id: "mode".to_string(),
            value: update["currentModeId"].as_str()?.to_string(),
        }),
        // a live notice: the agent telling the user about something, here that it could not
        // start one of the MCP servers
        "notice" => Some(ChatEvent::Notice {
            severity: update["severity"].as_str().unwrap_or("info").to_string(),
            title: update["title"].as_str().unwrap_or("").to_string(),
            detail: update["description"].as_str().unwrap_or("").to_string(),
        }),
        _ => None,
    }
}

fn permission_event(id: RpcId, params: &Value) -> ChatEvent {
    let options = params["options"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|o| {
                    Some(PermissionOption {
                        id: o["optionId"].as_str()?.to_string(),
                        name: o["name"].as_str().unwrap_or("").to_string(),
                        kind: o["kind"].as_str().unwrap_or("").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    ChatEvent::Permission {
        request: id,
        title: params["toolCall"]["title"]
            .as_str()
            .unwrap_or("the agent asks for permission")
            .to_string(),
        options,
    }
}

impl AcpSession {
    /// Starts the agent, negotiates the protocol and opens a session that uses `mcp` and the MCP
    /// servers the user added (`servers`). Events of the session arrive on `events` until the agent
    /// exits.
    pub async fn start(
        command: &AgentCommand,
        mcp: &McpEndpoint,
        servers: &[McpServer],
        events: mpsc::UnboundedSender<ChatEvent>,
    ) -> Result<AcpSession, AgentError> {
        let program = program_path(&command.program, &command.cwd);
        let mut child = Command::new(&program)
            .args(&command.args)
            .current_dir(&command.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                AgentError::Config(format!(
                    "cannot start {:?}: {e}. Is it installed and on your PATH?",
                    command.program
                ))
            })?;
        let (stdin, stdout, stderr) =
            match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                (Some(i), Some(o), Some(e)) => (i, o, e),
                _ => {
                    return Err(AgentError::Config(
                        "the agent's pipes are unavailable".into(),
                    ));
                }
            };

        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = out_rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
        });

        let stderr_log: Arc<Mutex<VecDeque<String>>> = Arc::default();
        let log = Arc::clone(&stderr_log);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut l) = log.lock() {
                    if l.len() >= STDERR_LINES {
                        l.pop_front();
                    }
                    l.push_back(line);
                }
            }
        });

        let pending: Pending = Arc::default();
        let child = Arc::new(tokio::sync::Mutex::new(child));
        let first_events = events.clone();
        spawn_reader(
            stdout,
            Arc::clone(&pending),
            out.clone(),
            events,
            Arc::clone(&child),
            Arc::clone(&stderr_log),
        );

        let mut session = AcpSession {
            out,
            pending,
            next_id: AtomicU64::new(1),
            session_id: String::new(),
            child,
            stderr: stderr_log,
        };
        let setup = async {
            let init = session
                .request(
                    "initialize",
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        // the agent may send live notices (that it could not start one of the
                        // MCP servers, for example), which the window shows in the chat
                        "clientCapabilities": {"session": {"notices": {}}},
                        "clientInfo": {"name": "opendesigner", "title": "OpenDesigner",
                                       "version": env!("CARGO_PKG_VERSION")},
                    }),
                )
                .await?;
            if init["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
                return Err(format!(
                    "the agent speaks ACP version {}, this build speaks {PROTOCOL_VERSION}",
                    init["protocolVersion"]
                ));
            }
            if init["agentCapabilities"]["mcpCapabilities"]["http"] != true {
                return Err("this agent cannot connect to MCP servers over HTTP, which the editor's local server needs"
                    .to_string());
            }
            // the editor's own server first, then the ones the user added
            // (no URL: the agent is only being asked what it offers, so it gets no editor to use)
            let mut mcp_servers = if mcp.url.is_empty() {
                Vec::new()
            } else {
                vec![json!({
                    "type": "http",
                    "name": "opendesigner",
                    "url": mcp.url,
                    "headers": [{"name": "Authorization",
                                 "value": format!("Bearer {}", mcp.token)}],
                })]
            };
            for server in servers {
                mcp_servers.push(acp_server(server, &command.cwd));
            }
            let created = session
                .request(
                    "session/new",
                    json!({
                        "cwd": command.cwd.display().to_string(),
                        "mcpServers": mcp_servers,
                    }),
                )
                .await?;
            let settings = config_from(&created);
            if !settings.is_empty() {
                let _ = first_events.send(ChatEvent::Config(settings));
            }
            created["sessionId"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "the agent did not return a session id".to_string())
        };
        match tokio::time::timeout(SETUP_TIMEOUT, setup).await {
            Ok(Ok(id)) => {
                session.session_id = id;
                Ok(session)
            }
            Ok(Err(message)) => Err(session.failure(message).await),
            Err(_) => Err(session
                .failure("the agent did not answer in time".to_string())
                .await),
        }
    }

    /// A setup failure with the tail of the agent's own error output, which usually says why.
    async fn failure(&self, message: String) -> AgentError {
        // the agent's own explanation is often still in flight on stderr
        tokio::time::sleep(Duration::from_millis(200)).await;
        let tail = self
            .stderr
            .lock()
            .map(|l| {
                l.iter()
                    .rev()
                    .take(5)
                    .rev()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        if tail.is_empty() {
            AgentError::Config(message)
        } else {
            AgentError::Config(format!("{message}\n{tail}"))
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| "internal error".to_string())?
            .insert(id, tx);
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.out
            .send(line.to_string())
            .map_err(|_| "the agent has exited".to_string())?;
        rx.await.map_err(|_| "the agent has exited".to_string())?
    }

    /// Sends a user message. The turn runs in the background: progress arrives as events, ending
    /// with `TurnEnded` or `Failed`.
    pub fn prompt(self: &Arc<Self>, text: &str, events: mpsc::UnboundedSender<ChatEvent>) {
        let me = Arc::clone(self);
        let text = text.to_string();
        tokio::spawn(async move {
            let result = me
                .request(
                    "session/prompt",
                    json!({"sessionId": me.session_id,
                           "prompt": [{"type": "text", "text": text}]}),
                )
                .await;
            let event = match result {
                Ok(v) => {
                    ChatEvent::TurnEnded(v["stopReason"].as_str().unwrap_or("end_turn").to_string())
                }
                Err(e) => ChatEvent::Failed(e),
            };
            let _ = events.send(event);
        });
    }

    /// Changes one of the session's settings (the model, the mode, the thinking effort). The
    /// result arrives as `Config` or `ConfigSet`; a refusal as `Notice`.
    pub fn set_config(
        self: &Arc<Self>,
        id: &str,
        value: &str,
        via: ConfigVia,
        events: mpsc::UnboundedSender<ChatEvent>,
    ) {
        let me = Arc::clone(self);
        let (id, value) = (id.to_string(), value.to_string());
        tokio::spawn(async move {
            let sid = &me.session_id;
            let result = match via {
                ConfigVia::Option => {
                    me.request(
                        "session/set_config_option",
                        json!({"sessionId": sid, "configId": id, "value": value}),
                    )
                    .await
                }
                ConfigVia::Mode => {
                    me.request(
                        "session/set_mode",
                        json!({"sessionId": sid, "modeId": value}),
                    )
                    .await
                }
                ConfigVia::Model => {
                    me.request(
                        "session/set_model",
                        json!({"sessionId": sid, "modelId": value}),
                    )
                    .await
                }
            };
            let event = match result {
                Ok(v) if via == ConfigVia::Option => {
                    let all = config_from(&v);
                    if all.is_empty() {
                        ChatEvent::ConfigSet { id, value }
                    } else {
                        ChatEvent::Config(all)
                    }
                }
                Ok(_) => ChatEvent::ConfigSet { id, value },
                Err(e) => ChatEvent::Notice {
                    severity: "error".to_string(),
                    title: "The agent did not accept that setting".to_string(),
                    detail: e,
                },
            };
            let _ = events.send(event);
        });
    }

    /// Asks the agent to stop the running turn.
    pub fn cancel(&self) {
        let line = json!({"jsonrpc": "2.0", "method": "session/cancel",
                          "params": {"sessionId": self.session_id}});
        let _ = self.out.send(line.to_string());
    }

    /// Answers a permission request: the option the user picked, or `None` to cancel.
    pub fn answer_permission(&self, request: RpcId, option: Option<&str>) {
        let outcome = match option {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        let line =
            json!({"jsonrpc": "2.0", "id": request.to_json(), "result": {"outcome": outcome}});
        let _ = self.out.send(line.to_string());
    }

    /// Ends the agent process.
    pub async fn shutdown(&self) {
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
    }
}

fn spawn_reader(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    out: mpsc::UnboundedSender<String>,
    events: mpsc::UnboundedSender<ChatEvent>,
    child: Arc<tokio::sync::Mutex<Child>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
) {
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > MAX_LINE_BYTES => {
                    let _ = events.send(ChatEvent::Failed(
                        "the agent sent an oversized message".into(),
                    ));
                    break;
                }
                Ok(_) => {}
            }
            // anything that is not a JSON-RPC message (a banner, a log line) is ignored
            let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            handle_message(&message, &pending, &out, &events);
        }
        // the agent is gone: fail whatever was waiting
        if let Ok(mut p) = pending.lock() {
            for (_, tx) in p.drain() {
                let _ = tx.send(Err("the agent has exited".to_string()));
            }
        }
        let code = child
            .lock()
            .await
            .try_wait()
            .ok()
            .flatten()
            .map_or("unknown".to_string(), |s| s.to_string());
        let tail = stderr
            .lock()
            .map(|l| {
                l.iter()
                    .rev()
                    .take(3)
                    .rev()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" / ")
            })
            .unwrap_or_default();
        let _ = events.send(ChatEvent::Exited(
            format!("{code} {tail}").trim().to_string(),
        ));
    });
}

fn handle_message(
    message: &Value,
    pending: &Pending,
    out: &mpsc::UnboundedSender<String>,
    events: &mpsc::UnboundedSender<ChatEvent>,
) {
    let id = RpcId::from_json(&message["id"]);
    match (message["method"].as_str(), id) {
        // a response to one of our requests
        (None, Some(RpcId::Int(id))) => {
            let result = if message["error"].is_null() {
                Ok(message["result"].clone())
            } else {
                Err(rpc_error(&message["error"]))
            };
            if let Ok(mut p) = pending.lock() {
                if let Some(tx) = p.remove(&id) {
                    let _ = tx.send(result);
                }
            }
        }
        (Some("session/update"), None) => {
            if let Some(event) = event_for(&message["params"]["update"]) {
                let _ = events.send(event);
            }
        }
        (Some("session/request_permission"), Some(id)) => {
            let _ = events.send(permission_event(id, &message["params"]));
        }
        // a request we do not serve (files, terminals): no such capability was declared
        (Some(_), Some(id)) => {
            let reply = json!({"jsonrpc": "2.0", "id": id.to_json(),
                               "error": {"code": -32601, "message": "method not supported by this client"}});
            let _ = out.send(reply.to_string());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_call_extracts_kind_input_locations_and_truncates_long_details() {
        let long_text = "x".repeat(MAX_TOOL_DETAIL_CHARS + 50);
        let update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "tc-1",
            "title": "Edit scene",
            "kind": "edit",
            "status": "in_progress",
            "rawInput": {"node": "hero", "note": long_text},
            "content": [
                {"type": "content", "content": {"type": "text", "text": "applied"}},
                {"type": "diff", "path": "opendesigner/od.toml", "newText": "title = 'Hi'"}
            ],
            "locations": [
                {"path": "opendesigner/od.toml", "line": 12},
                {"path": "README.md"}
            ]
        });
        let Some(ChatEvent::ToolCall {
            id,
            title,
            kind,
            status,
            input,
            output,
            locations,
        }) = event_for(&update)
        else {
            panic!("expected ToolCall");
        };
        assert_eq!(id, "tc-1");
        assert_eq!(title, "Edit scene");
        assert_eq!(kind, "edit");
        assert_eq!(status, "in_progress");
        assert!(input.ends_with("… (truncated)"));
        assert!(input.chars().count() <= MAX_TOOL_DETAIL_CHARS + 20);
        assert_eq!(output, "applied\ndiff opendesigner/od.toml\ntitle = 'Hi'");
        assert_eq!(locations, ["opendesigner/od.toml:12", "README.md"]);
    }

    #[test]
    fn tool_update_falls_back_to_raw_output_and_ignores_empty_raw_input() {
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-2",
            "status": "completed",
            "rawInput": {},
            "rawOutput": {"exitCode": 0, "stdout": "ok"}
        });
        let Some(ChatEvent::ToolUpdate {
            id,
            status,
            input,
            output,
            ..
        }) = event_for(&update)
        else {
            panic!("expected ToolUpdate");
        };
        assert_eq!(id, "tc-2");
        assert_eq!(status.as_deref(), Some("completed"));
        assert_eq!(input, None);
        let output = output.expect("rawOutput fallback");
        assert!(output.contains("\"exitCode\": 0"));
        assert!(output.contains("\"stdout\": \"ok\""));
    }

    #[test]
    fn rpc_id_round_trips_distinct_int_and_string_ids() {
        let int_id = RpcId::Int(7);
        let str_id = RpcId::Str("1".into());
        assert_eq!(int_id.encode(), "7");
        assert_eq!(str_id.encode(), "\"1\"");
        assert_eq!(RpcId::decode(&int_id.encode()).unwrap(), int_id);
        assert_eq!(RpcId::decode(&str_id.encode()).unwrap(), str_id);
    }

    #[test]
    fn handle_message_accepts_string_ids_for_permissions_and_unsupported_methods() {
        let pending: Pending = Arc::default();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        let perm = json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "session/request_permission",
            "params": {
                "toolCall": {"title": "File SKILL.md"},
                "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
            }
        });
        handle_message(&perm, &pending, &out_tx, &ev_tx);
        match ev_rx.try_recv().expect("permission event") {
            ChatEvent::Permission { request, title, .. } => {
                assert_eq!(request, RpcId::Str("1".into()));
                assert_eq!(title, "File SKILL.md");
            }
            other => panic!("unexpected {other:?}"),
        }

        let unsupported = json!({
            "jsonrpc": "2.0",
            "id": "req-9",
            "method": "fs/read_text_file",
            "params": {"path": "foo"}
        });
        handle_message(&unsupported, &pending, &out_tx, &ev_tx);
        let reply: Value = serde_json::from_str(&out_rx.try_recv().expect("rpc reply")).unwrap();
        assert_eq!(reply["id"], json!("req-9"));
        assert_eq!(reply["error"]["code"], -32601);
    }

    #[test]
    fn tool_call_falls_back_to_args_when_raw_input_is_missing() {
        let update = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1",
            "title": "File SKILL.md",
            "kind": "read",
            "status": "in_progress",
            "args": {"Path": "SKILL.md", "StartLine": 1}
        });
        let Some(ChatEvent::ToolCall { input, .. }) = event_for(&update) else {
            panic!("expected ToolCall");
        };
        assert!(input.contains("\"Path\": \"SKILL.md\""), "{input}");
    }

    #[test]
    fn windows_drive_locations_strip_leading_slash_while_posix_paths_stay_intact() {
        let update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call_1",
            "locations": [
                {"path": "/C:/Users/me/SKILL.md"},
                {"path": "/etc/hosts", "line": 4}
            ]
        });
        let Some(ChatEvent::ToolUpdate { locations, .. }) = event_for(&update) else {
            panic!("expected ToolUpdate");
        };
        assert_eq!(
            locations.expect("locations"),
            ["C:/Users/me/SKILL.md", "/etc/hosts:4"]
        );
    }
}
