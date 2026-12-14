//! The in-app chat: a conversation with the coding agent the user already uses, over the Agent
//! Client Protocol (`od_agent::acp`). This holds the conversation and the connection; it has no Qt
//! in it, and the editor object forwards to it. The agent edits the design through the same MCP
//! server as any other agent, so its work is attributed, checkpointed and outlined as usual.

use std::sync::Arc;

use od_agent::acp::{AcpSession, AgentCommand, ChatEvent, McpEndpoint, RpcId};
use od_agent::mcp_servers::McpServer;
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

enum ChatInputKind {
    Started(Result<AcpSession, String>),
    Event(ChatEvent),
}

/// What reaches the editor from the connection, tagged with the session generation that sent it
/// so stale shut-down events from a previous session never corrupt a newer one.
pub struct ChatInput {
    generation: u64,
    kind: ChatInputKind,
}

impl ChatInput {
    fn started(generation: u64, result: Result<AcpSession, String>) -> Self {
        Self {
            generation,
            kind: ChatInputKind::Started(result),
        }
    }

    fn event(generation: u64, event: ChatEvent) -> Self {
        Self {
            generation,
            kind: ChatInputKind::Event(event),
        }
    }
}

pub type ChatHook = Arc<dyn Fn(ChatInput) + Send + Sync>;

const MAX_MESSAGES: usize = 400;

fn take_next_wanted(
    wanted: &mut Vec<(String, String)>,
    config: &[od_agent::acp::ConfigOption],
) -> Vec<(String, String)> {
    if wanted.is_empty() || config.is_empty() {
        return Vec::new();
    }
    if let Some(pos) = wanted.iter().position(|(cat, _)| cat == "model") {
        let (_, value) = wanted.remove(pos);
        if let Some(o) = config.iter().find(|o| o.category == "model") {
            if o.current != value && o.choices.iter().any(|c| c.value == value) {
                return vec![(o.id.clone(), value)];
            }
        }
    }
    std::mem::take(wanted)
        .into_iter()
        .filter_map(|(cat, value)| {
            let o = config.iter().find(|o| o.category == cat)?;
            (o.current != value && o.choices.iter().any(|c| c.value == value))
                .then(|| (o.id.clone(), value))
        })
        .collect()
}

/// What every in-app session starts with, so the quality bar applies whether or not the agent
/// has the skill installed (`od_agent::playbook`).
fn preamble(servers: &[McpServer]) -> String {
    let names: Vec<String> = servers.iter().map(|s| s.name.clone()).collect();
    format!(
        "You are connected to OpenDesigner, a design and video editor, through its MCP server. \
         Call get_guidance first: it returns what the user has selected, the notes they pinned, \
         the workspace's brief and what they changed by hand since your last turn. Change the \
         design with apply_ops, look at it with render_preview, and say in the user's terms what \
         you changed. For a video, first take inventory (list_media, list_footage, list_sounds, \
         search_assets), then read get_playbook video, and build with the bundled icons and \
         generated art.\n\n{}\n\n{}\n\n",
        od_agent::playbook::QUALITY_BAR,
        od_agent::mcp_servers::agent_note(&names)
    )
}

/// What goes to the agent for `text`. The first message carries the preamble, except a slash
/// command: the agent only recognizes `/name` at the start of the prompt, so a command goes out
/// untouched and the preamble waits for the first message that is not one.
fn prompt_text(text: &str, preamble_pending: &mut bool, servers: &[McpServer]) -> String {
    if text.starts_with('/') || !std::mem::take(preamble_pending) {
        return text.to_string();
    }
    format!("{}{text}", preamble(servers))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Off,
    Starting,
    Ready,
    Busy,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Off => "off",
            Status::Starting => "starting",
            Status::Ready => "ready",
            Status::Busy => "busy",
        }
    }
}

pub struct Chat {
    runtime: Runtime,
    session: Option<Arc<AcpSession>>,
    events: Option<mpsc::UnboundedSender<ChatEvent>>,
    messages: Vec<Value>,
    status: Status,
    permission: Option<Value>,
    /// The agent's current plan: `[{content, status, priority}]`, replaced whole by each update.
    plan: Vec<Value>,
    first_prompt: bool,
    /// Sent as soon as the agent is ready (the task the user typed on the start screen).
    waiting_prompt: Option<String>,
    /// Settings picked before the agent started, `(category, value)`; each is applied once the
    /// agent offers that setting.
    wanted: Vec<(String, String)>,
    /// Messages typed while the agent was working; each goes out when the turn ends.
    queued: std::collections::VecDeque<String>,
    /// Answer the agent's permission requests with "allow" without asking.
    auto_allow: bool,
    /// The settings the agent offers (model, mode, effort), as the panel shows them.
    config: Vec<od_agent::acp::ConfigOption>,
    /// The slash commands the agent understands.
    commands: Vec<od_agent::acp::SlashCommand>,
    /// The MCP servers the user added, which the agent may call as well.
    servers: Vec<McpServer>,
    /// Incremented on every `stop()` / `start()` so stale async tasks/events are ignored.
    generation: u64,
}

/// A coding agent the chat knows how to start.
struct Preset {
    label: &'static str,
    command: &'static str,
    /// Programs that must be on `PATH` for it to work; all of them.
    needs: &'static [&'static str],
}

/// Agents that speak ACP, most direct first. `omp`, `gemini`, `agy` and `opencode` serve it
/// themselves; the other two run through the adapters their vendors publish.
const PRESETS: &[Preset] = &[
    Preset {
        label: "omp",
        command: "omp acp",
        needs: &["omp"],
    },
    Preset {
        label: "Claude Code",
        command: "npx -y @agentclientprotocol/claude-agent-acp",
        needs: &["npx", "claude"],
    },
    Preset {
        label: "Codex",
        command: "npx -y @agentclientprotocol/codex-acp",
        needs: &["npx", "codex"],
    },
    Preset {
        label: "Gemini CLI",
        command: "gemini --acp",
        needs: &["gemini"],
    },
    Preset {
        label: "Antigravity CLI",
        command: "agy acp",
        needs: &["agy"],
    },
    Preset {
        label: "opencode",
        command: "opencode acp",
        needs: &["opencode"],
    },
    Preset {
        label: "Other",
        command: "",
        needs: &[],
    },
];

/// The settings an agent offers, as JSON for the window.
pub fn config_json(options: &[od_agent::acp::ConfigOption]) -> Vec<Value> {
    options
        .iter()
        .map(|o| {
            json!({
                "id": o.id, "name": o.name, "category": o.category, "current": o.current,
                "choices": o.choices.iter().map(|c| json!({
                    "value": c.value, "name": c.name, "description": c.description,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// Starts the agent just long enough to read the settings it offers (its models and efforts),
/// then stops it. Blocks; run it on a thread. Returns `{config: [...]}` or `{error}`.
pub fn probe_options(command_line: &str) -> Value {
    let run = || -> Result<Vec<Value>, String> {
        let (program, args) = split_command(command_line)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        runtime.block_on(async {
            let (tx, mut rx) = mpsc::unbounded_channel::<ChatEvent>();
            let command = AgentCommand {
                program,
                args,
                cwd: std::env::temp_dir(),
            };
            // there is no editor to connect to yet, so the agent is given none
            let mcp = McpEndpoint {
                url: String::new(),
                token: String::new(),
            };
            let session = tokio::time::timeout(
                std::time::Duration::from_secs(45),
                AcpSession::start(&command, &mcp, &[], tx),
            )
            .await
            .map_err(|_| "the agent did not answer in 45 seconds".to_string())?
            .map_err(|e| e.to_string())?;
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let mut found = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let ChatEvent::Config(o) = event {
                    found = config_json(&o);
                }
            }
            session.shutdown().await;
            Ok(found)
        })
    };
    match run() {
        Ok(config) => json!({"config": config}),
        Err(error) => json!({"error": error}),
    }
}

/// Whether an executable called `program` is in one of the `PATH` directories.
fn on_path(program: &str) -> bool {
    od_agent::program::which(program).is_some()
}

/// The chat's agent choices as JSON: `[{label, command, found}]`. `found` is whether the agent
/// is installed here, judged by the programs it needs being on `PATH`.
pub fn presets_json() -> String {
    let rows: Vec<serde_json::Value> = PRESETS
        .iter()
        .map(|p| {
            serde_json::json!({
                "label": p.label,
                "command": p.command,
                "found": !p.needs.is_empty() && p.needs.iter().all(|n| on_path(n)),
            })
        })
        .collect();
    serde_json::Value::Array(rows).to_string()
}

/// The option to pick for "allow": always, else once, else the first that is not a rejection.
fn best_allow(options: Option<&Vec<Value>>) -> Option<String> {
    let options = options?;
    let pick = |kind: &str| options.iter().find(|o| o["kind"] == kind);
    pick("allow_always")
        .or_else(|| pick("allow_once"))
        .or_else(|| {
            options
                .iter()
                .find(|o| !o["kind"].as_str().unwrap_or("").starts_with("reject"))
        })
        .and_then(|o| o["id"].as_str().map(str::to_string))
}

/// Splits a command line into program and arguments: spaces separate, single or double quotes
/// group. No shell is involved, so nothing is expanded or piped.
pub fn split_command(line: &str) -> Result<(String, Vec<String>), String> {
    let mut parts: Vec<String> = Vec::new();
    let (mut current, mut quote, mut started) = (String::new(), None::<char>, false);
    for c in line.chars() {
        match (c, quote) {
            ('\'' | '"', None) => {
                quote = Some(c);
                started = true;
            }
            (q, Some(open)) if q == open => quote = None,
            (c, None) if c.is_whitespace() => {
                if started {
                    parts.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (c, _) => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("the command has an unclosed quote".to_string());
    }
    if started {
        parts.push(current);
    }
    let mut parts = parts.into_iter();
    let program = parts
        .next()
        .ok_or("type the command that starts your agent")?;
    Ok((program, parts.collect()))
}

impl Chat {
    pub fn new() -> Result<Chat, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Chat {
            runtime,
            session: None,
            events: None,
            messages: Vec::new(),
            status: Status::Off,
            permission: None,
            plan: Vec::new(),
            first_prompt: true,
            waiting_prompt: None,
            wanted: Vec::new(),
            queued: Default::default(),
            auto_allow: false,
            config: Vec::new(),
            commands: Vec::new(),
            servers: Vec::new(),
            generation: 0,
        })
    }

    pub fn is_running(&self) -> bool {
        self.status != Status::Off
    }

    fn push(&mut self, message: Value) {
        self.messages.push(message);
        if self.messages.len() > MAX_MESSAGES {
            self.messages.remove(0);
        }
    }

    /// Starts the agent in the background; `Started` arrives through `hook`. The agent is given
    /// the editor's MCP server and the MCP servers the user added.
    pub fn start(
        &mut self,
        command: AgentCommand,
        mcp: McpEndpoint,
        servers: Vec<McpServer>,
        hook: ChatHook,
    ) {
        self.stop();
        self.messages.clear();
        self.permission = None;
        self.plan.clear();
        self.first_prompt = true;
        self.config.clear();
        self.commands.clear();
        self.servers = servers.clone();
        self.status = Status::Starting;
        let generation = self.generation;
        let (tx, mut rx) = mpsc::unbounded_channel::<ChatEvent>();
        self.events = Some(tx.clone());
        let forward = Arc::clone(&hook);
        self.runtime.spawn(async move {
            while let Some(event) = rx.recv().await {
                forward(ChatInput::event(generation, event));
            }
        });
        self.runtime.spawn(async move {
            let started = AcpSession::start(&command, &mcp, &servers, tx)
                .await
                .map_err(|e| e.to_string());
            hook(ChatInput::started(generation, started));
        });
    }

    /// Says something in the conversation that is not the agent's words.
    pub fn note(&mut self, text: &str) {
        self.push(json!({"role": "note", "text": text}));
    }

    /// Settings to apply when the agent is up: its model and how hard it thinks, as chosen on the
    /// start screen. Empty values are left at the agent's default.
    pub fn set_wanted(&mut self, model: &str, effort: &str) {
        self.wanted = [("model", model), ("thought_level", effort)]
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(c, v)| (c.to_string(), v.to_string()))
            .collect();
        self.apply_wanted();
    }

    fn apply_wanted(&mut self) {
        if self.session.is_none() || self.wanted.is_empty() || self.config.is_empty() {
            return;
        }
        let todo = take_next_wanted(&mut self.wanted, &self.config);
        for (id, value) in todo {
            if let Err(e) = self.set_config(&id, &value) {
                self.push(json!({"role": "error", "text": e}));
            }
        }
    }

    /// Has the agent start on `prompt` once it is connected.
    pub fn set_first_prompt(&mut self, prompt: &str) {
        let prompt = prompt.trim();
        self.waiting_prompt = (!prompt.is_empty()).then(|| prompt.to_string());
    }

    pub fn send(&mut self, text: &str) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(());
        }
        if self.status == Status::Busy {
            // typed while the agent works: it goes out when the turn ends
            self.queued.push_back(text.to_string());
            self.push(json!({"role": "user", "text": text, "queued": true}));
            return Ok(());
        }
        self.send_now(text)?;
        Ok(())
    }

    /// Sends the next queued message if the agent is free.
    fn send_queued(&mut self) {
        if self.status != Status::Ready {
            return;
        }
        let Some(text) = self.queued.pop_front() else {
            return;
        };
        // it was shown where it was typed; show it again where the agent now answers it
        if let Some(at) = self.messages.iter().position(|m| m["queued"] == true) {
            self.messages.remove(at);
        }
        if let Err(e) = self.send_now(&text) {
            self.push(json!({"role": "error", "text": e}));
        }
    }

    fn send_now(&mut self, text: &str) -> Result<(), String> {
        let (session, events) = match (&self.session, &self.events) {
            (Some(s), Some(e)) if self.status == Status::Ready => (Arc::clone(s), e.clone()),
            _ => return Err("the chat is not connected".into()),
        };
        if !self
            .messages
            .iter()
            .any(|m| m["queued"] == true && m["text"] == text)
        {
            self.push(json!({"role": "user", "text": text}));
        }
        self.plan.clear();
        let prompt = prompt_text(text, &mut self.first_prompt, &self.servers);
        self.status = Status::Busy;
        let _enter = self.runtime.enter();
        session.prompt(&prompt, events);
        Ok(())
    }

    /// Answers the pending permission request with `option` (`None` cancels it).
    pub fn answer(&mut self, request: RpcId, option: Option<&str>) -> Result<(), String> {
        let session = self.session.as_ref().ok_or("the chat is not connected")?;
        session.answer_permission(request, option);
        self.permission = None;
        Ok(())
    }

    /// Changes a setting of the agent's session (its model, mode or effort).
    pub fn set_config(&mut self, id: &str, value: &str) -> Result<(), String> {
        let (session, events) = match (&self.session, &self.events) {
            (Some(s), Some(e)) => (Arc::clone(s), e.clone()),
            _ => return Err("the chat is not connected".into()),
        };
        let option = self
            .config
            .iter()
            .find(|o| o.id == id)
            .ok_or_else(|| format!("the agent has no setting {id:?}"))?;
        if !option.choices.iter().any(|c| c.value == value) {
            return Err(format!("{value:?} is not one of the choices for {id}"));
        }
        let _enter = self.runtime.enter();
        session.set_config(id, value, option.via, events);
        Ok(())
    }

    /// Stops the agent's turn; messages typed meanwhile are dropped.
    pub fn cancel(&mut self) {
        self.queued.clear();
        self.messages.retain(|m| m["queued"] != true);
        if let Some(s) = &self.session {
            s.cancel();
        }
    }

    /// Turns "always allow" on or off. Turning it on also answers a request that is waiting.
    pub fn set_auto_allow(&mut self, on: bool) {
        self.auto_allow = on;
        if on {
            if let Some(p) = self.permission.clone() {
                let request = p["request"].as_str().and_then(|r| RpcId::decode(r).ok());
                let option = best_allow(p["options"].as_array());
                if let (Some(request), Some(option), Some(session)) =
                    (request, option, self.session.as_ref())
                {
                    session.answer_permission(request, Some(&option));
                    self.permission = None;
                }
            }
        }
    }

    pub fn stop(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(session) = self.session.take() {
            self.runtime.spawn(async move { session.shutdown().await });
        }
        self.events = None;
        self.permission = None;
        self.waiting_prompt = None;
        self.wanted.clear();
        self.queued.clear();
        self.status = Status::Off;
    }

    /// Folds something the connection reported into the conversation.
    pub fn apply(&mut self, input: ChatInput) {
        if input.generation != self.generation {
            if let ChatInputKind::Started(Ok(session)) = input.kind {
                self.runtime.spawn(async move { session.shutdown().await });
            }
            return;
        }
        match input.kind {
            ChatInputKind::Started(Ok(session)) => {
                if self.status != Status::Starting || self.events.is_none() {
                    self.runtime.spawn(async move { session.shutdown().await });
                    return;
                }
                self.session = Some(Arc::new(session));
                self.status = Status::Ready;
                self.apply_wanted();
                self.push(json!({"role": "note", "text": "Connected. Ask for a change."}));
                if !self.servers.is_empty() {
                    let names: Vec<String> = self
                        .servers
                        .iter()
                        .map(|server| {
                            let mut line = server.name.clone();
                            line.push_str(" (");
                            line.push_str(&server.command);
                            for arg in &server.args {
                                line.push(' ');
                                line.push_str(arg);
                            }
                            line.push(')');
                            line
                        })
                        .collect();
                    self.push(json!({
                        "role": "note",
                        "text": format!("The agent can also use these MCP servers: {}", names.join(", ")),
                    }));
                }
                if let Some(prompt) = self.waiting_prompt.take() {
                    if let Err(e) = self.send(&prompt) {
                        self.push(json!({"role": "error", "text": e}));
                    }
                }
            }
            ChatInputKind::Started(Err(message)) => {
                self.status = Status::Off;
                self.events = None;
                self.push(json!({"role": "error", "text": message}));
            }
            ChatInputKind::Event(event) => self.event(event),
        }
    }

    fn event(&mut self, event: ChatEvent) {
        match event {
            ChatEvent::Text(t) => self.append("agent", &t),
            ChatEvent::Thought(t) => self.append("thought", &t),
            ChatEvent::Plan(entries) => {
                self.plan = entries
                    .into_iter()
                    .map(|e| json!({"content": e.content, "status": e.status, "priority": e.priority}))
                    .collect();
            }
            ChatEvent::ToolCall {
                id,
                title,
                kind,
                status,
                input,
                output,
                locations,
            } => {
                self.push(json!({
                    "role": "tool",
                    "id": id,
                    "title": title,
                    "kind": kind,
                    "status": status,
                    "input": input,
                    "output": output,
                    "locations": locations,
                }));
            }
            ChatEvent::ToolUpdate {
                id,
                title,
                kind,
                status,
                input,
                output,
                locations,
            } => {
                if let Some(m) = self
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|m| m["role"] == "tool" && m["id"] == id.as_str())
                {
                    if let Some(t) = title.filter(|s| !s.is_empty()) {
                        m["title"] = json!(t);
                    }
                    if let Some(k) = kind.filter(|s| !s.is_empty()) {
                        m["kind"] = json!(k);
                    }
                    if let Some(s) = status {
                        m["status"] = json!(s);
                    }
                    if let Some(i) = input.filter(|s| !s.is_empty()) {
                        m["input"] = json!(i);
                    }
                    if let Some(o) = output.filter(|s| !s.is_empty()) {
                        m["output"] = json!(o);
                    }
                    if let Some(l) = locations.filter(|v| !v.is_empty()) {
                        m["locations"] = json!(l);
                    }
                } else {
                    self.push(json!({
                        "role": "tool",
                        "id": id,
                        "title": title.unwrap_or_else(|| "tool call".into()),
                        "kind": kind.unwrap_or_default(),
                        "status": status.unwrap_or_else(|| "in_progress".into()),
                        "input": input.unwrap_or_default(),
                        "output": output.unwrap_or_default(),
                        "locations": locations.unwrap_or_default(),
                    }));
                }
            }
            ChatEvent::Permission {
                request,
                title,
                options,
            } => {
                let options: Vec<Value> = options
                    .iter()
                    .map(|o| json!({"id": o.id, "name": o.name, "kind": o.kind}))
                    .collect();
                if self.auto_allow {
                    if let (Some(option), Some(session)) =
                        (best_allow(Some(&options)), self.session.as_ref())
                    {
                        session.answer_permission(request, Some(&option));
                        self.push(json!({"role": "note", "text": format!("Allowed: {title}")}));
                        return;
                    }
                }
                self.permission = Some(json!({
                    "request": request.encode(), "title": title, "options": options,
                }));
            }
            ChatEvent::TurnEnded(reason) => {
                if self.status == Status::Busy {
                    self.status = Status::Ready;
                }
                self.permission = None;
                if reason != "end_turn" {
                    self.push(json!({"role": "note", "text": format!("Stopped: {reason}")}));
                }
                self.send_queued();
            }
            ChatEvent::Failed(message) => {
                if self.status == Status::Busy {
                    self.status = Status::Ready;
                }
                self.permission = None;
                self.push(json!({"role": "error", "text": message}));
                self.send_queued();
            }
            ChatEvent::Config(options) => {
                self.config = options;
                self.apply_wanted();
            }
            ChatEvent::ConfigSet { id, value } => {
                if let Some(o) = self.config.iter_mut().find(|o| o.id == id) {
                    o.current = value;
                }
                self.apply_wanted();
            }
            ChatEvent::Commands(list) => self.commands = list,
            ChatEvent::Notice {
                severity,
                title,
                detail,
            } => {
                let text = if detail.is_empty() {
                    title
                } else {
                    format!("{title}: {detail}")
                };
                let role = if severity == "error" { "error" } else { "note" };
                self.push(json!({"role": role, "text": text}));
            }
            ChatEvent::Exited(why) => {
                self.session = None;
                self.events = None;
                self.status = Status::Off;
                self.permission = None;
                self.push(json!({"role": "error", "text": format!("The agent exited. {why}")}));
            }
        }
    }

    /// Streamed text extends the last message of the same kind instead of starting a new one.
    fn append(&mut self, role: &str, text: &str) {
        if let Some(last) = self.messages.last_mut() {
            if last["role"] == role {
                let joined = format!("{}{text}", last["text"].as_str().unwrap_or(""));
                last["text"] = json!(joined);
                return;
            }
        }
        self.push(json!({"role": role, "text": text}));
    }

    /// Live summary of the current turn (since the last user message).
    fn turn_summary(&self) -> (String, Value) {
        let start = self
            .messages
            .iter()
            .rposition(|m| m["role"] == "user" && m["queued"] != true)
            .map_or(0, |i| i + 1);
        let turn = &self.messages[start..];
        let mut tools_total = 0usize;
        let mut tools_done = 0usize;
        let mut tools_running = 0usize;
        let mut thoughts = 0usize;
        let mut active_tool: Option<&str> = None;

        for m in turn {
            match m["role"].as_str() {
                Some("thought") => thoughts += 1,
                Some("tool") => {
                    tools_total += 1;
                    match m["status"].as_str().unwrap_or("") {
                        "completed" | "failed" => tools_done += 1,
                        _ => {
                            tools_running += 1;
                            if let Some(title) = m["title"].as_str().filter(|t| !t.is_empty()) {
                                active_tool = Some(title);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let activity = if self.status != Status::Busy {
            String::new()
        } else if let Some(title) = active_tool {
            format!("Running: {title}")
        } else {
            match turn.last().and_then(|m| m["role"].as_str()) {
                Some("thought") => "Thinking…".into(),
                Some("agent") => "Writing response…".into(),
                _ => "The agent is working…".into(),
            }
        };

        (
            activity,
            json!({
                "tools_total": tools_total,
                "tools_done": tools_done,
                "tools_running": tools_running,
                "thoughts": thoughts,
            }),
        )
    }

    /// What the panel shows before any chat was started.
    pub fn idle_view() -> Value {
        json!({
            "status": "off",
            "activity": "",
            "turn_stats": {"tools_total": 0, "tools_done": 0, "tools_running": 0, "thoughts": 0},
            "messages": [],
            "permission": null,
            "plan": [],
            "auto_allow": false,
            "queued": 0,
            "config": [],
            "commands": []
        })
    }

    pub fn view(&self) -> Value {
        let (activity, turn_stats) = self.turn_summary();
        json!({
            "status": self.status.name(),
            "activity": activity,
            "turn_stats": turn_stats,
            "messages": self.messages,
            "permission": self.permission,
            "plan": self.plan,
            "auto_allow": self.auto_allow,
            "queued": self.queued.len(),
            "config": config_json(&self.config),
            "commands": self.commands.iter().map(|c| json!({
                "name": c.name, "description": c.description, "hint": c.hint,
            })).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_agent::acp::PermissionOption;

    #[test]
    fn the_first_message_names_the_users_servers_and_never_their_commands_or_values() {
        let server = McpServer {
            name: "minimax-mcp".into(),
            command: "uvx".into(),
            args: vec!["minimax-mcp".into()],
            env: vec![od_agent::mcp_servers::EnvVar {
                name: "MINIMAX_API_KEY".into(),
                value: "sk-secret-value".into(),
            }],
        };
        let text = preamble(&[server]);
        assert!(text.contains("minimax-mcp = MiniMax speech"));
        assert!(text.contains("make_sound") && text.contains("search_sounds"));
        assert!(!text.contains("uvx") && !text.contains("MINIMAX_API_KEY"));
        assert!(!text.contains("sk-secret-value"));
        assert!(!preamble(&[]).contains("also added these MCP servers"));
    }

    #[test]
    fn commands_split_on_spaces_and_respect_quotes_without_a_shell() {
        assert_eq!(
            split_command("npx -y @agentclientprotocol/claude-agent-acp").unwrap(),
            (
                "npx".to_string(),
                vec![
                    "-y".to_string(),
                    "@agentclientprotocol/claude-agent-acp".to_string()
                ]
            )
        );
        assert_eq!(
            split_command(r#"  "/Applications/My Agent/agent" --flag 'a b' "#).unwrap(),
            (
                "/Applications/My Agent/agent".to_string(),
                vec!["--flag".to_string(), "a b".to_string()]
            )
        );
        assert_eq!(split_command("agent ''").unwrap().1, vec![String::new()]);
        assert!(split_command("").is_err());
        assert!(split_command("   ").is_err());
        assert!(split_command("agent 'open").is_err());
        // no expansion: a pipe or a variable is just an argument
        assert_eq!(
            split_command("agent | rm $HOME").unwrap().1,
            ["|", "rm", "$HOME"]
        );
    }

    #[test]
    fn presets_include_antigravity_cli_and_existing_agents() {
        let rows: Vec<Value> = serde_json::from_str(&presets_json()).unwrap();
        for label in [
            "omp",
            "Claude Code",
            "Codex",
            "Gemini CLI",
            "Antigravity CLI",
            "opencode",
            "Other",
        ] {
            assert!(
                rows.iter().any(|r| r["label"] == label),
                "missing preset {label}"
            );
        }
        let agy = rows
            .iter()
            .find(|r| r["label"] == "Antigravity CLI")
            .unwrap();
        assert_eq!(agy["command"], "agy acp");
        assert_eq!(
            split_command("agy acp").unwrap(),
            ("agy".to_string(), vec!["acp".to_string()])
        );
    }

    fn chat() -> Chat {
        Chat::new().unwrap()
    }

    #[test]
    fn a_slash_command_goes_out_as_typed_and_keeps_the_preamble_for_the_next_message() {
        let mut pending = true;
        assert_eq!(prompt_text("/compact", &mut pending, &[]), "/compact");
        assert!(pending, "a command does not use up the preamble");
        let first = prompt_text("make an icon", &mut pending, &[]);
        assert!(first.starts_with("You are connected to OpenDesigner"));
        assert!(first.ends_with("make an icon"));
        assert_eq!(prompt_text("more", &mut pending, &[]), "more");
        assert_eq!(prompt_text("/model x", &mut pending, &[]), "/model x");
    }

    #[test]
    fn the_plan_is_replaced_whole_by_each_update_and_cleared_by_the_next_message() {
        let mut c = chat();
        c.status = Status::Busy;
        let entry = |content: &str, status: &str| od_agent::acp::PlanEntry {
            content: content.into(),
            status: status.into(),
            priority: "medium".into(),
        };
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Plan(vec![
                entry("Look", "in_progress"),
                entry("Change", "pending"),
            ]),
        ));
        assert_eq!(c.view()["plan"].as_array().map(Vec::len), Some(2));
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Plan(vec![entry("Look", "completed")]),
        ));
        let v = c.view();
        assert_eq!(v["plan"][0]["status"], "completed");
        assert_eq!(
            v["plan"].as_array().map(Vec::len),
            Some(1),
            "replaced, not merged"
        );
        assert!(
            v["messages"].as_array().unwrap().is_empty(),
            "a plan is not a chat line"
        );
    }

    #[test]
    fn streamed_text_joins_tool_calls_update_in_place_and_turns_return_to_ready() {
        let mut c = chat();
        c.status = Status::Busy;
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Thought("hm".into()),
        ));
        assert_eq!(c.view()["activity"], "Thinking…");
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Text("Hel".into()),
        ));
        c.apply(ChatInput::event(c.generation, ChatEvent::Text("lo".into())));
        assert_eq!(c.view()["activity"], "Writing response…");
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::ToolCall {
                id: "t1".into(),
                title: "get_guidance".into(),
                kind: "read".into(),
                status: "pending".into(),
                input: r#"{"include": "selection"}"#.into(),
                output: String::new(),
                locations: vec!["opendesigner/od.toml:1".into()],
            },
        ));
        assert_eq!(c.view()["activity"], "Running: get_guidance");
        assert_eq!(c.view()["turn_stats"]["tools_running"], 1);
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::ToolUpdate {
                id: "t1".into(),
                title: None,
                kind: None,
                status: Some("completed".into()),
                input: None,
                output: Some("frame hero selected".into()),
                locations: None,
            },
        ));
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Text("Done.".into()),
        ));
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::TurnEnded("end_turn".into()),
        ));
        let v = c.view();
        assert_eq!(v["status"], "ready");
        assert_eq!(v["activity"], "");
        assert_eq!(v["turn_stats"]["tools_total"], 1);
        assert_eq!(v["turn_stats"]["tools_done"], 1);
        assert_eq!(v["turn_stats"]["tools_running"], 0);
        let roles: Vec<&str> = v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["thought", "agent", "tool", "agent"]);
        assert_eq!(v["messages"][1]["text"], "Hello");
        assert_eq!(v["messages"][2]["status"], "completed");
        assert_eq!(v["messages"][2]["kind"], "read");
        assert!(
            v["messages"][2]["input"]
                .as_str()
                .unwrap()
                .contains("selection")
        );
        assert_eq!(v["messages"][2]["output"], "frame hero selected");
        assert_eq!(v["messages"][2]["locations"][0], "opendesigner/od.toml:1");
    }

    #[test]
    fn tool_update_without_prior_call_adds_an_action_card_and_updates_later() {
        let mut c = chat();
        c.push(json!({"role": "user", "text": "go"}));
        c.status = Status::Busy;
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::ToolUpdate {
                id: "u1".into(),
                title: Some("Read file".into()),
                kind: Some("read".into()),
                status: Some("in_progress".into()),
                input: Some("SKILL.md".into()),
                output: None,
                locations: Some(vec!["SKILL.md".into()]),
            },
        ));
        assert_eq!(c.view()["activity"], "Running: Read file");
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::ToolUpdate {
                id: "u1".into(),
                title: None,
                kind: None,
                status: Some("completed".into()),
                input: None,
                output: Some("ok".into()),
                locations: None,
            },
        ));
        let msg = &c.view()["messages"][1];
        assert_eq!(msg["title"], "Read file");
        assert_eq!(msg["input"], "SKILL.md");
        assert_eq!(msg["output"], "ok");
        assert_eq!(msg["locations"][0], "SKILL.md");
        assert_eq!(c.view()["turn_stats"]["tools_done"], 1);
    }

    #[test]
    fn a_permission_request_waits_for_the_user_and_failures_are_shown() {
        let mut c = chat();
        c.status = Status::Busy;
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Permission {
                request: RpcId::Int(7),
                title: "Run a command".into(),
                options: vec![PermissionOption {
                    id: "yes".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                }],
            },
        ));
        let v = c.view();
        assert_eq!(v["permission"]["request"], "7");
        assert_eq!(v["permission"]["options"][0]["id"], "yes");
        assert!(
            c.send("more").is_ok(),
            "typing while the agent works queues the message"
        );
        assert_eq!(c.view()["queued"], 1);

        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Failed("rate limited".into()),
        ));
        let v = c.view();
        assert_eq!(v["status"], "ready");
        assert!(v["permission"].is_null());
        assert!(
            v["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "error")
        );

        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Exited("exit status: 1".into()),
        ));
        assert_eq!(c.view()["status"], "off");
        assert!(
            c.send("hello?").is_err(),
            "not connected after the agent exits"
        );
    }

    #[test]
    fn best_allow_prefers_always_then_once_and_never_a_rejection() {
        let opts = |kinds: &[&str]| -> Vec<Value> {
            kinds
                .iter()
                .enumerate()
                .map(|(i, k)| json!({"id": format!("o{i}"), "kind": k}))
                .collect()
        };
        assert_eq!(
            best_allow(Some(&opts(&["reject_once", "allow_once", "allow_always"]))).as_deref(),
            Some("o2")
        );
        assert_eq!(
            best_allow(Some(&opts(&["reject_once", "allow_once"]))).as_deref(),
            Some("o1")
        );
        assert_eq!(
            best_allow(Some(&opts(&["reject_once", "reject_always"]))),
            None
        );
    }

    #[test]
    fn a_failed_start_leaves_the_chat_off_with_the_reason() {
        let mut c = chat();
        c.status = Status::Starting;
        c.apply(ChatInput::started(
            c.generation,
            Err("cannot start \"x\"".into()),
        ));
        let v = c.view();
        assert_eq!(v["status"], "off");
        assert!(
            v["messages"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cannot start")
        );
    }

    #[test]
    fn stale_exit_from_previous_session_does_not_clear_new_session_events() {
        let mut c = chat();
        c.stop();
        assert_eq!(c.generation, 1);
        let (tx, _rx) = mpsc::unbounded_channel();
        c.events = Some(tx);
        c.status = Status::Starting;

        c.apply(ChatInput::event(
            0,
            ChatEvent::Exited("exit status: 1".into()),
        ));

        assert_eq!(c.view()["status"], "starting");
        assert!(c.view()["messages"].as_array().unwrap().is_empty());
        assert!(c.events.is_some());
    }

    #[test]
    fn stale_started_error_after_stop_is_ignored() {
        let mut c = chat();
        let old_gen = c.generation;
        c.stop();
        c.apply(ChatInput::started(old_gen, Err("late failure".into())));
        assert_eq!(c.view()["status"], "off");
        assert!(c.view()["messages"].as_array().unwrap().is_empty());
    }

    #[test]
    fn string_permission_id_encodes_with_type_and_decodes_back() {
        let mut c = chat();
        c.status = Status::Busy;
        c.apply(ChatInput::event(
            c.generation,
            ChatEvent::Permission {
                request: RpcId::Str("1".into()),
                title: "Read SKILL.md".into(),
                options: vec![PermissionOption {
                    id: "allow".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                }],
            },
        ));
        let encoded = c.view()["permission"]["request"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(encoded, "\"1\"");
        assert_eq!(RpcId::decode(&encoded).unwrap(), RpcId::Str("1".into()));
    }

    #[test]
    fn a_setting_cannot_be_changed_when_the_chat_is_not_connected() {
        let mut chat = Chat::new().unwrap();
        assert!(chat.set_config("model", "other").is_err());
    }

    #[test]
    fn wanted_applies_model_before_effort_and_skips_unoffered_effort() {
        use od_agent::acp::{ConfigChoice, ConfigOption, ConfigVia};
        let choice = |v: &str| ConfigChoice {
            value: v.into(),
            name: v.into(),
            description: String::new(),
        };
        let model_opt = |cur: &str| ConfigOption {
            id: "model".into(),
            name: "Model".into(),
            category: "model".into(),
            current: cur.into(),
            choices: vec![choice("neon"), choice("orch")],
            via: ConfigVia::Option,
        };
        let effort_opt = ConfigOption {
            id: "thought_level".into(),
            name: "Thinking Level".into(),
            category: "thought_level".into(),
            current: "low".into(),
            choices: vec![choice("low"), choice("high")],
            via: ConfigVia::Option,
        };

        // switching to a model that does not offer `thought_level` drops effort on the next step
        let mut wanted = vec![
            ("model".into(), "orch".into()),
            ("thought_level".into(), "high".into()),
        ];
        assert_eq!(
            take_next_wanted(&mut wanted, &[model_opt("neon"), effort_opt.clone()]),
            vec![("model".into(), "orch".into())]
        );
        assert_eq!(wanted, vec![("thought_level".into(), "high".into())]);
        assert!(take_next_wanted(&mut wanted, &[model_opt("orch")]).is_empty());
        assert!(wanted.is_empty());

        // switching to a model that keeps `thought_level` applies effort in the second step
        let mut wanted = vec![
            ("model".into(), "orch".into()),
            ("thought_level".into(), "high".into()),
        ];
        assert_eq!(
            take_next_wanted(&mut wanted, &[model_opt("neon"), effort_opt.clone()]),
            vec![("model".into(), "orch".into())]
        );
        assert_eq!(
            take_next_wanted(&mut wanted, &[model_opt("orch"), effort_opt]),
            vec![("thought_level".into(), "high".into())]
        );
        assert!(wanted.is_empty());
    }
}
