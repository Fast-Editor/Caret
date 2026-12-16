//! Caret as an ACP *agent* (`caret acp`): the inverse of `bridge.rs`. An ACP client such as T3 Code spawns this
//! process, creates a session in a worktree, and drives Caret's built-in agent (its providers/keys, tools, policy
//! and sandbox) inside it. Because the thread is owned by the ACP client, it shows up in every client that client
//! offers — T3 Code's desktop, web and iPhone apps — with approvals answered from there (docs/T3.md).
//!
//! The agent runs headless: an `AgentManager` with no Tauri `AppHandle` attached (settings, secrets and the
//! session store are read from `~/.caret` exactly as in tests). UI-only tools degrade honestly in this mode:
//! MCP tools, the codebase index and the browser tool need the desktop app and report that instead of running.
//! Approvals are the one behaviour that must not degrade: a Caret `ApprovalRequest` is re-issued to the ACP
//! client as `session/request_permission`, and only the client's answer resolves it. Blocked/denylisted shell
//! commands are denied by policy before any approval exists, so they never reach the client at all.
use crate::acp::protocol::*;
use crate::ai::agent::manager::{AgentManager, SessionHandle};
use crate::ai::agent::policy::PermissionMode;
use crate::ai::agent::session::*;
use crate::error::Result;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::watch;

pub const ACP_AGENT_NAME: &str = "caret";
/// Marker stored on sessions born through this agent (`Session.origin`), so the desktop can tell them apart.
pub const ORIGIN: &str = "t3-acp";

struct Shared {
    handle: Arc<SessionHandle>,
    effort: Mutex<Option<String>>,
    /// Set by the event forwarder when a turn ends (`MessageEnd` / `Error`); `session/prompt` waits on it.
    done: watch::Sender<Option<String>>,
}

struct Core {
    mgr: Arc<AgentManager>,
    rpc: Mutex<Option<Arc<Rpc>>>,
    sessions: DashMap<String, Arc<Shared>>,
    /// Filled in by `Core::new` so `&self` methods can spawn tasks that need `Arc<Core>`.
    me: std::sync::OnceLock<std::sync::Weak<Core>>,
}

/// The ACP handler handed to the RPC transport; delegates to the shared `Core`.
pub struct AgentHost { core: Arc<Core> }

impl AgentHost {
    pub fn new(mgr: Arc<AgentManager>) -> Arc<Self> { Arc::new(Self { core: Core::new(mgr) }) }
}

impl Core {
    fn new(mgr: Arc<AgentManager>) -> Arc<Self> {
        let core = Arc::new(Self { mgr, rpc: Mutex::new(None), sessions: DashMap::new(), me: std::sync::OnceLock::new() });
        let _ = core.me.set(Arc::downgrade(&core));
        core
    }
    fn arc(&self) -> Arc<Self> { self.me.get().and_then(|w| w.upgrade()).expect("ACP agent core not linked") }
    fn rpc(&self) -> Option<Arc<Rpc>> { self.rpc.lock().clone() }
    fn notify(&self, session_id: &str, update: Value) {
        if let Some(rpc) = self.rpc() { rpc.notify("session/update", json!({ "sessionId": session_id, "update": update })); }
    }
    fn register(&self, handle: Arc<SessionHandle>) -> Arc<Shared> {
        if let Some(s) = self.sessions.get(&handle.id()) { return s.clone(); }
        let (done, _) = watch::channel(None::<String>);
        let shared = Arc::new(Shared { handle: handle.clone(), effort: Mutex::new(None), done });
        self.sessions.insert(handle.id(), shared.clone());
        self.arc().start_forwarder(shared.clone());
        shared
    }
    fn shared(&self, session_id: &str) -> std::result::Result<Arc<Shared>, RpcError> {
        if let Some(s) = self.sessions.get(session_id) { return Ok(s.clone()); }
        let h = self.mgr.handle(session_id).map_err(|e| RpcError::invalid_params(e.message.clone()))?;
        Ok(self.register(h))
    }

    fn modes_json(&self, handle: &SessionHandle) -> Value {
        let current = handle.session.lock().mode.clone();
        json!({ "currentModeId": current, "availableModes": MODES.iter().map(|(id, name, desc)| json!({ "id": id, "name": name, "description": desc })).collect::<Vec<_>>() })
    }

    fn config_options(&self, shared: &Shared) -> Vec<ConfigOption> {
        let s = shared.handle.session.lock();
        let root = s.root();
        let settings = self.mgr.settings_for(root.as_deref());
        let mut out = vec![];
        let models: Vec<ConfigOptionChoice> = settings.models.iter().filter(|m| m.enabled).map(|m| ConfigOptionChoice { value: m.id.clone(), name: if m.display_name.is_empty() { m.model.clone() } else { m.display_name.clone() }, description: None }).collect();
        if !models.is_empty() {
            let cur = s.model_id.clone().or_else(|| settings.default_model().map(|m| m.id.clone())).unwrap_or_else(|| "auto".into());
            out.push(ConfigOption { id: "model".into(), name: "Model".into(), description: Some("Your Caret models (Settings → Models)".into()), category: Some("model".into()), kind: "select".into(), current_value: json!(cur), options: models });
        }
        let cur_effort = shared.effort.lock().clone().unwrap_or_else(|| settings.agent.effort.clone());
        out.push(ConfigOption { id: "effort".into(), name: "Effort".into(), description: None, category: Some("thought_level".into()), kind: "select".into(), current_value: json!(cur_effort), options: ["low", "medium", "high", "xhigh", "max"].iter().map(|v| ConfigOptionChoice { value: v.to_string(), name: v.to_string(), description: None }).collect() });
        let pm = crate::ai::agent::policy::effective_permission_mode(&settings, &s);
        out.push(ConfigOption { id: "permissionMode".into(), name: "Permissions".into(), description: Some("Capped by Caret's own maximum permission mode".into()), category: None, kind: "select".into(), current_value: json!(pm.id()), options: PermissionMode::ALL.iter().map(|p| ConfigOptionChoice { value: p.id().into(), name: p.label().into(), description: None }).collect() });
        out
    }

    /// Forward one session's `AgentEvent`s to the ACP client as `session/update` notifications, and bridge
    /// approvals/questions back. Runs for the life of the process (or until the broadcast closes).
    fn start_forwarder(self: &Arc<Self>, shared: Arc<Shared>) {
        let host: Arc<Core> = self.clone();
        let sid = shared.handle.id();
        let mut rx = self.mgr.subscribe_events();
        tokio::spawn(async move {
            loop {
                let ev = match rx.recv().await { Ok(e) => e, Err(e) => { if matches!(e, tokio::sync::broadcast::error::RecvError::Closed) { break; } continue; } };
                if ev.session_id() != sid { continue; }
                host.on_event(&shared, ev).await;
            }
        });
    }

    async fn on_event(&self, shared: &Arc<Shared>, ev: AgentEvent) {
        let sid = shared.handle.id();
        match ev {
            AgentEvent::TextDelta { text, .. } => self.notify(&sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })),
            AgentEvent::ThinkingDelta { text, .. } => self.notify(&sid, json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": text } })),
            AgentEvent::ToolStart { call, .. } => self.notify(&sid, tool_update_json(&call, true)),
            AgentEvent::ToolUpdate { call, .. } => {
                let mut u = tool_update_json(&call, false);
                if matches!(call.status, ToolStatus::Done | ToolStatus::Error) {
                    let diffs = diff_blocks(shared, &call.id);
                    if !diffs.is_empty() { u["content"] = json!(diffs); }
                }
                self.notify(&sid, u);
            }
            AgentEvent::ApprovalRequest { request, .. } => { let host = self.arc(); let shared = shared.clone(); tokio::spawn(async move { host.bridge_approval(shared, request).await; }); }
            AgentEvent::Question { question, .. } => {
                // ACP v1 has no question channel. Show the question in the transcript and answer the runner with an
                // explicit "unanswerable here" so the turn continues instead of hanging forever.
                self.notify(&sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": format!("\n\n{}\n", question.question) } }));
                let _ = self.mgr.resolve_question(&question.question_id, "(This ACP client has no way to answer questions interactively; proceed with your best judgment.)".into());
            }
            AgentEvent::Todos { todos, .. } => self.notify(&sid, json!({ "sessionUpdate": "plan", "entries": todos.iter().map(|t| json!({ "content": t.content, "priority": "medium", "status": t.status })).collect::<Vec<_>>() })),
            AgentEvent::Usage { usage, context_tokens, .. } => self.notify(&sid, json!({ "sessionUpdate": "usage_update", "used": context_tokens, "size": context_tokens.max(128_000), "inputTokens": usage.input_tokens, "outputTokens": usage.output_tokens })),
            AgentEvent::Title { title, .. } => self.notify(&sid, json!({ "sessionUpdate": "session_info_update", "title": title })),
            AgentEvent::MessageEnd { status, error, .. } => {
                if let Some(e) = &error { self.notify(&sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": format!("\n\n({e})\n") } })); }
                let _ = shared.done.send(Some(stop_reason(status)));
            }
            AgentEvent::Error { .. } => { let _ = shared.done.send(Some("refusal".into())); }
            _ => {}
        }
    }

    /// Caret approval → ACP `session/request_permission` → resolve the runner's pending approval.
    async fn bridge_approval(&self, shared: Arc<Shared>, req: ApprovalRequest) {
        let sid = shared.handle.id();
        let (title, kind, input, locations) = {
            let s = shared.handle.session.lock();
            s.messages.iter().filter_map(|m| m.parts.iter().find_map(|p| if let MessagePart::Tool { call } = p { if call.id == req.tool_call_id { Some(call) } else { None } } else { None })).map(|c| (c.display_name.clone(), c.raw_kind.clone().unwrap_or_else(|| c.name.clone()), c.input.clone(), c.locations.clone().unwrap_or_default())).next().unwrap_or_else(|| (req.title.clone(), "other".into(), Value::Null, vec![]))
        };
        let options = offered_options(&req);
        let params = json!({
            "sessionId": sid,
            "toolCall": { "toolCallId": req.tool_call_id, "title": title, "kind": kind, "status": "pending", "rawInput": input, "locations": locations.iter().map(|l| json!({ "path": l.path, "line": l.line })).collect::<Vec<_>>() },
            "options": options.iter().map(|(id, name, k)| json!({ "optionId": id, "name": name, "kind": k })).collect::<Vec<_>>()
        });
        let chosen: Option<ApprovalOption> = match self.rpc() {
            Some(rpc) => match rpc.request("session/request_permission", params, None).await {
                Ok(v) => map_permission_outcome(&v),
                Err(_) => None,
            },
            None => None,
        };
        let _ = self.mgr.resolve_approval(&req.approval_id, chosen.unwrap_or(ApprovalOption::Deny));
    }
}

const MODES: [(&str, &str, &str); 4] = [
    ("agent", "Agent", "Autonomous coding with tools"),
    ("ask", "Ask", "Read-only Q&A"),
    ("plan", "Plan", "Research, then write a plan"),
    ("debug", "Debug", "Hypothesis-driven debugging"),
];

fn stop_reason(status: MessageStatus) -> String {
    match status { MessageStatus::Done => "end_turn".into(), MessageStatus::Cancelled => "cancelled".into(), MessageStatus::Error => "refusal".into(), MessageStatus::Streaming => "end_turn".into() }
}

fn tool_status_str(s: ToolStatus) -> &'static str {
    match s { ToolStatus::Pending => "pending", ToolStatus::Running | ToolStatus::AwaitingApproval => "in_progress", ToolStatus::Done => "completed", ToolStatus::Error => "failed", ToolStatus::Rejected => "failed", ToolStatus::Cancelled => "cancelled" }
}

/// One Caret tool record → ACP `tool_call` / `tool_call_update` payload. File edits carry whole-file
/// before/after diffs from the session's pending changes, so clients that render diff blocks (T3 included)
/// show exactly what changed on disk.
fn tool_update_json(call: &ToolCallRecord, create: bool) -> Value {
    let mut content: Vec<Value> = vec![];
    if let Some(out) = &call.output { if !out.is_empty() { content.push(json!({ "type": "content", "content": { "type": "text", "text": out } })); } }
    json!({
        "sessionUpdate": if create { "tool_call" } else { "tool_call_update" },
        "toolCallId": call.id,
        "title": call.display_name,
        "kind": call.raw_kind.clone().unwrap_or_else(|| call.name.clone()),
        "status": tool_status_str(call.status),
        "content": content,
        "locations": call.locations.clone().unwrap_or_default().iter().map(|l| json!({ "path": l.path, "line": l.line })).collect::<Vec<_>>(),
        "rawInput": call.input,
        "rawOutput": call.output,
    })
}

/// Diff content blocks for a completed tool call, from the session's recorded changes (whole-file before/after).
fn diff_blocks(shared: &Shared, tool_call_id: &str) -> Vec<Value> {
    let s = shared.handle.session.lock();
    let root = s.root();
    s.changes.iter().filter(|c| c.tool_call_id.as_deref() == Some(tool_call_id)).map(|c| {
        let abs = crate::paths::resolve(root.as_deref(), &c.path);
        json!({ "type": "diff", "path": abs.to_string_lossy(), "oldText": c.before.clone().unwrap_or_default(), "newText": c.after.clone().unwrap_or_default() })
    }).collect()
}

/// The ACP permission options offered for one Caret approval (optionId, name, ACP kind).
fn offered_options(req: &ApprovalRequest) -> Vec<(String, String, String)> {
    let has = |o: ApprovalOption| req.options.contains(&o);
    let mut out = vec![];
    if has(ApprovalOption::Allow) { out.push(("allow".into(), "Allow once".into(), "allow_once".into())); }
    if has(ApprovalOption::AllowSession) { out.push(("allow_session".into(), "Allow for this session".into(), "allow_once".into())); }
    if has(ApprovalOption::AllowAlways) { out.push(("allow_always".into(), "Always allow".into(), "allow_always".into())); }
    if has(ApprovalOption::Deny) { out.push(("deny".into(), "Deny".into(), "reject_once".into())); }
    if has(ApprovalOption::DenyAlways) { out.push(("deny_always".into(), "Always deny".into(), "reject_always".into())); }
    if out.is_empty() { out.push(("deny".into(), "Deny".into(), "reject_once".into())); }
    out
}

/// ACP permission outcome → Caret approval option. Unknown/cancelled answers deny (fail closed).
fn map_permission_outcome(v: &Value) -> Option<ApprovalOption> {
    let outcome = v.get("outcome")?;
    if outcome.get("outcome").and_then(|o| o.as_str()) != Some("selected") { return None; }
    match outcome.get("optionId").and_then(|o| o.as_str()) {
        Some("allow") => Some(ApprovalOption::Allow),
        Some("allow_session") => Some(ApprovalOption::AllowSession),
        Some("allow_always") => Some(ApprovalOption::AllowAlways),
        Some("deny_always") => Some(ApprovalOption::DenyAlways),
        Some("deny") => Some(ApprovalOption::Deny),
        _ => None,
    }
}

fn prompt_blocks(blocks: &[Value]) -> (String, Vec<ImageAttachment>) {
    let mut text = String::new();
    let mut images = vec![];
    for b in blocks {
        match b.get("type").and_then(|t| t.as_str()) {
            Some("text") => { if let Some(t) = b.get("text").and_then(|t| t.as_str()) { if !text.is_empty() { text.push('\n'); } text.push_str(t); } }
            Some("image") => images.push(ImageAttachment { id: new_id(), name: "image".into(), mime: b.get("mimeType").and_then(|m| m.as_str()).unwrap_or("image/png").into(), data_base64: b.get("data").and_then(|d| d.as_str()).unwrap_or("").into(), width: None, height: None }),
            Some("resource") => { if let Some(t) = b.pointer("/resource/text").and_then(|t| t.as_str()) { if !text.is_empty() { text.push('\n'); } text.push_str(t); } }
            Some("resource_link") => { let name = b.get("name").and_then(|n| n.as_str()).unwrap_or("resource"); let uri = b.get("uri").and_then(|u| u.as_str()).unwrap_or(""); if !text.is_empty() { text.push('\n'); } text.push_str(&format!("[{name}]({uri})")); }
            _ => {}
        }
    }
    (text, images)
}

impl Core {
    async fn create_session(&self, cwd: PathBuf) -> std::result::Result<Arc<Shared>, RpcError> {
        let cwd = cwd.canonicalize().unwrap_or(cwd);
        let settings = self.mgr.settings_for(Some(&cwd));
        let h = self.mgr.create_session(Some(cwd), Some(settings.agent.default_mode.clone()), None, None, false, None).await.map_err(|e| RpcError::internal(e.message.clone()))?;
        { let mut s = h.session.lock(); s.origin = Some(ORIGIN.into()); s.agent_id = Some("caret".into()); }
        self.mgr.persist_now(&h);
        Ok(self.register(h))
    }

    async fn run_prompt(&self, shared: Arc<Shared>, text: String, images: Vec<ImageAttachment>) -> std::result::Result<Value, RpcError> {
        let h = shared.handle.clone();
        let sid = h.id();
        let (mode, model_id) = { let s = h.session.lock(); (s.mode.clone(), s.model_id.clone()) };
        let req = SendMessageRequest { session_id: sid.clone(), text, images, mode, model_id, effort: shared.effort.lock().clone(), agent_id: Some("caret".into()), ..Default::default() };
        let mut rx = shared.done.subscribe();
        let _ = shared.done.send(None);
        let res = if h.is_running() { self.mgr.steer(req).await } else { self.mgr.submit(req).await };
        if let Err(e) = res { return Err(RpcError::internal(e.message.clone())); }
        // Diff blocks are attached by the forwarder on ToolUpdate; the prompt result itself is just the stop reason.
        let stop = loop {
            match rx.wait_for(|v| v.is_some()).await { Ok(v) => break (*v).clone().unwrap_or_else(|| "end_turn".into()), Err(_) => break "end_turn".to_string() }
        };
        Ok(json!({ "stopReason": stop }))
    }

    fn replay(&self, shared: &Shared) {
        let (sid, messages, todos) = { let s = shared.handle.session.lock(); (s.id.clone(), s.messages.clone(), s.todos.clone()) };
        for m in &messages {
            match m.role {
                MessageRole::User => { let t = m.text(); if !t.is_empty() { self.notify(&sid, json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": t } })); } }
                MessageRole::Assistant => {
                    for p in &m.parts {
                        match p {
                            MessagePart::Text { text } => self.notify(&sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })),
                            MessagePart::Thinking { text, .. } => self.notify(&sid, json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": text } })),
                            MessagePart::Tool { call } => {
                                self.notify(&sid, tool_update_json(call, true));
                                let mut upd = tool_update_json(call, false);
                                let diffs = diff_blocks(shared, &call.id);
                                if !diffs.is_empty() { upd["content"] = json!(diffs); }
                                self.notify(&sid, upd);
                            }
                            MessagePart::Error { message } => self.notify(&sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": message } })),
                            MessagePart::Summary { text } => self.notify(&sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } })),
                            _ => {}
                        }
                    }
                }
                MessageRole::System => {}
            }
        }
        if !todos.is_empty() { self.notify(&sid, json!({ "sessionUpdate": "plan", "entries": todos.iter().map(|t| json!({ "content": t.content, "priority": "medium", "status": t.status })).collect::<Vec<_>>() })); }
    }
}

#[async_trait::async_trait]
impl IncomingHandler for Core {
    async fn on_request(&self, method: &str, params: Value) -> std::result::Result<Value, RpcError> {
        match method {
            "initialize" => {
                let v = params.get("protocolVersion").and_then(|v| v.as_u64()).unwrap_or(1);
                let _ = v; // We speak ACP v1; clients that probe for v2 fall back when we answer 1.
                Ok(json!({
                    "protocolVersion": 1,
                    "agentCapabilities": { "loadSession": true, "promptCapabilities": { "image": true } },
                    "agentInfo": { "name": ACP_AGENT_NAME, "title": "Caret", "version": env!("CARGO_PKG_VERSION") },
                    "authMethods": []
                }))
            }
            "authenticate" => Ok(json!({})),
            "session/new" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or_else(|| RpcError::invalid_params("session/new requires cwd"))?;
                let shared = self.create_session(PathBuf::from(cwd)).await?;
                Ok(json!({ "sessionId": shared.handle.id(), "modes": self.modes_json(&shared.handle), "configOptions": serde_json::to_value(self.config_options(&shared)).unwrap_or(Value::Null) }))
            }
            "session/load" => {
                let sid = params.get("sessionId").and_then(|s| s.as_str()).ok_or_else(|| RpcError::invalid_params("session/load requires sessionId"))?;
                let shared = self.shared(sid)?;
                self.replay(&shared);
                Ok(json!({ "sessionId": sid, "modes": self.modes_json(&shared.handle), "configOptions": serde_json::to_value(self.config_options(&shared)).unwrap_or(Value::Null) }))
            }
            "session/prompt" => {
                let sid = params.get("sessionId").and_then(|s| s.as_str()).ok_or_else(|| RpcError::invalid_params("session/prompt requires sessionId"))?;
                let shared = self.shared(sid)?;
                let blocks = params.get("prompt").and_then(|p| p.as_array()).cloned().unwrap_or_default();
                let (text, images) = prompt_blocks(&blocks);
                self.run_prompt(shared, text, images).await
            }
            "session/cancel" => {
                if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) { self.mgr.stop(sid); }
                Ok(json!({}))
            }
            "session/set_mode" => {
                let sid = params.get("sessionId").and_then(|s| s.as_str()).ok_or_else(|| RpcError::invalid_params("session/set_mode requires sessionId"))?;
                let mode = params.get("modeId").and_then(|m| m.as_str()).ok_or_else(|| RpcError::invalid_params("session/set_mode requires modeId"))?;
                if !MODES.iter().any(|(id, _, _)| *id == mode) { return Err(RpcError::invalid_params(format!("unknown mode {mode}"))); }
                let shared = self.shared(sid)?;
                { let mut s = shared.handle.session.lock(); s.mode = mode.to_string(); s.touch(); }
                self.mgr.persist_now(&shared.handle);
                Ok(json!({}))
            }
            "session/set_config_option" => {
                let sid = params.get("sessionId").and_then(|s| s.as_str()).ok_or_else(|| RpcError::invalid_params("session/set_config_option requires sessionId"))?;
                let config_id = params.get("configId").and_then(|c| c.as_str()).ok_or_else(|| RpcError::invalid_params("session/set_config_option requires configId"))?;
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                let shared = self.shared(sid)?;
                let v = value.as_str().unwrap_or("").to_string();
                match config_id {
                    "model" => {
                        let mut s = shared.handle.session.lock();
                        s.model_id = if v == "auto" || v.is_empty() { None } else { Some(v.clone()) };
                        s.touch();
                    }
                    "effort" => *shared.effort.lock() = Some(v.clone()),
                    "permissionMode" | "permission" => {
                        let pm: PermissionMode = serde_json::from_value(value.clone()).map_err(|e| RpcError::invalid_params(format!("bad permission mode {v}: {e}")))?;
                        let settings = self.mgr.settings_for(shared.handle.session.lock().root().as_deref());
                        let clamped = crate::ai::agent::policy::clamp_permission_mode(pm, settings.agent.max_permission_mode);
                        let mut s = shared.handle.session.lock();
                        s.permission_mode = Some(clamped);
                        s.touch();
                    }
                    other => return Err(RpcError::invalid_params(format!("unknown config option {other}"))),
                }
                self.mgr.persist_now(&shared.handle);
                let opts = self.config_options(&shared);
                Ok(json!({ "configOptions": serde_json::to_value(&opts).unwrap_or(Value::Null) }))
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    async fn on_notification(&self, method: &str, params: Value) {
        // ACP clients may send `session/cancel` as a notification; requests are handled in on_request.
        if method == "session/cancel" {
            if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) { self.mgr.stop(sid); }
        }
    }
}

#[async_trait::async_trait]
impl IncomingHandler for AgentHost {
    async fn on_request(&self, method: &str, params: Value) -> std::result::Result<Value, RpcError> { self.core.on_request(method, params).await }
    async fn on_notification(&self, method: &str, params: Value) { self.core.on_notification(method, params).await }
}

/// AgentEvent doesn't carry its session id uniformly enough for pattern matching above; this extracts it.
trait SessionIdOf { fn session_id(&self) -> &str; }
impl SessionIdOf for AgentEvent {
    fn session_id(&self) -> &str {
        match self {
            AgentEvent::SessionStatus { session_id, .. } | AgentEvent::MessageStart { session_id, .. } | AgentEvent::TextDelta { session_id, .. }
            | AgentEvent::ThinkingDelta { session_id, .. } | AgentEvent::ToolStart { session_id, .. } | AgentEvent::ToolInputDelta { session_id, .. }
            | AgentEvent::ToolUpdate { session_id, .. } | AgentEvent::ApprovalRequest { session_id, .. } | AgentEvent::Question { session_id, .. }
            | AgentEvent::FileChange { session_id, .. } | AgentEvent::FileChangeStatus { session_id, .. } | AgentEvent::Checkpoint { session_id, .. }
            | AgentEvent::Todos { session_id, .. } | AgentEvent::Usage { session_id, .. } | AgentEvent::MessageEnd { session_id, .. }
            | AgentEvent::Title { session_id, .. } | AgentEvent::Queue { session_id, .. } | AgentEvent::Summary { session_id, .. }
            | AgentEvent::Plan { session_id, .. } | AgentEvent::SessionDeleted { session_id, .. } | AgentEvent::Error { session_id, .. }
            | AgentEvent::SessionReset { session_id } | AgentEvent::Verification { session_id, .. } | AgentEvent::Routed { session_id, .. }
            | AgentEvent::AgentStatus { session_id, .. } | AgentEvent::ReviewComments { session_id, .. } | AgentEvent::Steer { session_id, .. } => session_id,
            AgentEvent::SessionCreated { session } | AgentEvent::SessionUpdated { session } => &session.id,
        }
    }
}

/// Diagnostics for `caret acp --check` and Settings → Agents: where the binary is, which models it would offer.
pub fn check_info() -> Value {
    let settings = crate::core::settings::SettingsState::load().effective();
    let exe = std::env::current_exe().ok().map(|p| p.to_string_lossy().to_string());
    let models: Vec<Value> = settings.models.iter().filter(|m| m.enabled).map(|m| json!({ "id": m.id, "name": m.display_name, "model": m.model })).collect();
    json!({
        "agent": ACP_AGENT_NAME,
        "version": env!("CARGO_PKG_VERSION"),
        "binary": exe,
        "command": "acp",
        "caretHome": crate::paths::config_dir().to_string_lossy(),
        "defaultModel": settings.default_model().map(|m| m.id.clone()),
        "models": models,
        "protocolVersion": 1,
    })
}

/// Run the ACP agent on stdio until the client disconnects. Used by `caret acp` (see lib.rs CLI dispatch).
pub async fn run_stdio(mgr: Arc<AgentManager>) -> Result<()> {
    let host = AgentHost::new(mgr);
    let handler: Arc<dyn IncomingHandler> = host.clone();
    let log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(|line: String| eprintln!("[caret-acp] {line}"));
    let rpc = Rpc::start_rw(tokio::io::stdin(), tokio::io::stdout(), handler, log);
    *host.core.rpc.lock() = Some(rpc.clone());
    eprintln!("[caret-acp] ready (agent {ACP_AGENT_NAME} v{})", env!("CARGO_PKG_VERSION"));
    while !rpc.is_closed() { tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reason_mapping() {
        assert_eq!(stop_reason(MessageStatus::Done), "end_turn");
        assert_eq!(stop_reason(MessageStatus::Cancelled), "cancelled");
        assert_eq!(stop_reason(MessageStatus::Error), "refusal");
    }

    #[test]
    fn permission_outcome_mapping_fails_closed() {
        assert_eq!(map_permission_outcome(&json!({ "outcome": { "outcome": "selected", "optionId": "allow" } })), Some(ApprovalOption::Allow));
        assert_eq!(map_permission_outcome(&json!({ "outcome": { "outcome": "selected", "optionId": "allow_session" } })), Some(ApprovalOption::AllowSession));
        assert_eq!(map_permission_outcome(&json!({ "outcome": { "outcome": "selected", "optionId": "deny_always" } })), Some(ApprovalOption::DenyAlways));
        assert_eq!(map_permission_outcome(&json!({ "outcome": { "outcome": "cancelled" } })), None);
        assert_eq!(map_permission_outcome(&json!({ "outcome": { "outcome": "selected", "optionId": "bogus" } })), None);
        assert_eq!(map_permission_outcome(&Value::Null), None);
    }

    #[test]
    fn offered_options_mirror_caret_options() {
        let req = ApprovalRequest { approval_id: "a".into(), session_id: "s".into(), tool_call_id: "t".into(), kind: ApprovalKind::Command, title: "Run".into(), detail: "".into(), command: Some("rm -rf build".into()), cwd: None, options: vec![ApprovalOption::Allow, ApprovalOption::AllowSession, ApprovalOption::AllowAlways, ApprovalOption::Deny, ApprovalOption::DenyAlways], allow_always_pattern: None, classification: None, risk_tier: None, sandboxed: None, agent_id: None, permission_mode: None };
        let opts = offered_options(&req);
        assert_eq!(opts.iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), vec!["allow", "allow_session", "allow_always", "deny", "deny_always"]);
        assert_eq!(opts[0].2, "allow_once"); assert_eq!(opts[3].2, "reject_once");
    }

    #[test]
    fn prompt_blocks_extract_text_images_resources() {
        let (text, images) = prompt_blocks(&[
            json!({ "type": "text", "text": "hello" }),
            json!({ "type": "image", "mimeType": "image/png", "data": "AA==" }),
            json!({ "type": "resource_link", "name": "f.rs", "uri": "file:///tmp/f.rs" }),
            json!({ "type": "resource", "resource": { "text": "ctx" } }),
        ]);
        assert!(text.contains("hello") && text.contains("f.rs") && text.contains("ctx"));
        assert_eq!(images.len(), 1); assert_eq!(images[0].mime, "image/png");
    }

    // ── end-to-end over an in-memory duplex: scripted LLM → headless AgentManager → ACP client ──

    struct SeqProvider { calls: std::sync::atomic::AtomicUsize }
    #[async_trait::async_trait]
    impl crate::ai::llm::LlmProvider for SeqProvider {
        async fn stream(&self, req: &crate::ai::llm::LlmRequest, tx: tokio::sync::mpsc::Sender<crate::ai::llm::LlmEvent>, _cancel: tokio_util::sync::CancellationToken) -> crate::error::Result<()> {
            use crate::ai::llm::{LlmEvent, StopReason};
            // Title generation (purpose "title", no tools) must not consume scripted agent turns.
            if req.purpose == "title" || req.tools.is_empty() {
                let _ = tx.send(LlmEvent::MessageStart { model: req.model.model.clone() }).await;
                let _ = tx.send(LlmEvent::TextDelta { index: 0, text: "Test Title".into() }).await;
                let _ = tx.send(LlmEvent::Stop { reason: StopReason::EndTurn, detail: None }).await;
                return Ok(());
            }
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let _ = tx.send(LlmEvent::MessageStart { model: req.model.model.clone() }).await;
            match n {
                1 => { let _ = tx.send(LlmEvent::TextDelta { index: 0, text: "pong".into() }).await; let _ = tx.send(LlmEvent::Stop { reason: StopReason::EndTurn, detail: None }).await; }
                2 | 4 => {
                    let _ = tx.send(LlmEvent::ToolUseStart { index: 0, id: format!("call-{n}"), name: "run_terminal_cmd".into() }).await;
                    let _ = tx.send(LlmEvent::ToolInputDelta { index: 0, partial_json: r#"{"command":"rm -rf build"}"#.into() }).await;
                    let _ = tx.send(LlmEvent::BlockStop { index: 0 }).await;
                    let _ = tx.send(LlmEvent::Stop { reason: StopReason::ToolUse, detail: None }).await;
                }
                _ => { let _ = tx.send(LlmEvent::TextDelta { index: 0, text: format!("done-{n}") }).await; let _ = tx.send(LlmEvent::Stop { reason: StopReason::EndTurn, detail: None }).await; }
            }
            Ok(())
        }
        async fn list_models(&self) -> crate::error::Result<Vec<String>> { Ok(vec![]) }
        async fn embed(&self, _m: &str, _i: &[String]) -> crate::error::Result<Vec<Vec<f32>>> { Ok(vec![]) }
        fn name(&self) -> &'static str { "seq" }
    }

    struct ClientHandler { updates: tokio::sync::mpsc::UnboundedSender<Value>, answer: Arc<Mutex<String>> }
    #[async_trait::async_trait]
    impl IncomingHandler for ClientHandler {
        async fn on_request(&self, method: &str, params: Value) -> std::result::Result<Value, RpcError> {
            if method == "session/request_permission" {
                let _ = self.updates.send(json!({ "_permission": params }));
                return Ok(json!({ "outcome": { "outcome": "selected", "optionId": *self.answer.lock() } }));
            }
            Err(RpcError::method_not_found(method))
        }
        async fn on_notification(&self, _method: &str, params: Value) {
            if let Some(u) = params.get("update") { let _ = self.updates.send(u.clone()); }
        }
    }

    async fn collect_until(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Value>, seen: &mut Vec<Value>, pred: impl Fn(&Value) -> bool) -> bool {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if seen.iter().any(&pred) { return true; }
            match tokio::time::timeout_at(deadline, rx.recv()).await { Ok(Some(u)) => seen.push(u), _ => return seen.iter().any(&pred) }
        }
    }
    fn is_chunk(v: &Value, needle: &str) -> bool { v.get("content").and_then(|c| c.get("text")).and_then(|t| t.as_str()).map(|t| t.contains(needle)).unwrap_or(false) }

    #[tokio::test]
    async fn acp_agent_end_to_end_text_approval_allow_deny_and_load() {
        let ws = crate::ai::agent::testutil::temp_workspace();
        const MODEL: &str = "claude-fable-5-1"; // catalog id no other test resolves through TEST_PROVIDERS
        { let mut m = crate::ai::llm::TEST_PROVIDERS.lock(); m.get_or_insert_with(Default::default).insert(MODEL.into(), Arc::new(SeqProvider { calls: Default::default() })); }

        let mgr = Arc::new(AgentManager::new());
        let host = AgentHost::new(mgr.clone());
        let (agent_side, client_side) = tokio::io::duplex(1 << 20);
        let (a_rd, a_wr) = tokio::io::split(agent_side);
        let (c_rd, c_wr) = tokio::io::split(client_side);
        let handler: Arc<dyn IncomingHandler> = host.clone();
        let log: Arc<dyn Fn(String) + Send + Sync> = Arc::new(|_| {});
        let agent_rpc = Rpc::start_rw(a_rd, a_wr, handler, log.clone());
        *host.core.rpc.lock() = Some(agent_rpc);

        let (upd_tx, mut upd_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let answer = Arc::new(Mutex::new("allow".to_string()));
        let client_rpc = Rpc::start_rw(c_rd, c_wr, Arc::new(ClientHandler { updates: upd_tx, answer: answer.clone() }), log);
        let mut seen: Vec<Value> = vec![];

        let init = client_rpc.request("initialize", json!({ "protocolVersion": 1, "clientCapabilities": {}, "clientInfo": { "name": "test" } }), Some(std::time::Duration::from_secs(10))).await.unwrap();
        assert_eq!(init["protocolVersion"], 1);
        assert_eq!(init["agentInfo"]["name"], "caret");
        assert_eq!(init["agentCapabilities"]["loadSession"], true);

        let new = client_rpc.request("session/new", json!({ "cwd": ws.path().to_string_lossy(), "mcpServers": [] }), Some(std::time::Duration::from_secs(10))).await.unwrap();
        let sid = new["sessionId"].as_str().expect("sessionId").to_string();
        let model_opt = new["configOptions"].as_array().and_then(|a| a.iter().find(|o| o["id"] == "model")).expect("model option");
        assert!(model_opt["options"].as_array().is_some_and(|os| os.iter().any(|o| o["value"] == MODEL)), "configured models advertised: {model_opt}");

        for (cid, val) in [("model", MODEL), ("permissionMode", "supervised")] {
            let r = client_rpc.request("session/set_config_option", json!({ "sessionId": sid, "configId": cid, "value": val }), Some(std::time::Duration::from_secs(10))).await.unwrap();
            assert!(r["configOptions"].is_array(), "set_config_option {cid} returns options: {r}");
        }

        // 1) plain text turn streams back as agent_message_chunk
        let p = client_rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "ping" }] }), Some(std::time::Duration::from_secs(60))).await.unwrap();
        assert_eq!(p["stopReason"], "end_turn");
        assert!(collect_until(&mut upd_rx, &mut seen, |v| is_chunk(v, "pong")).await, "pong chunk streamed: {seen:?}");

        // 2) destructive command asks permission (answered on the ACP client); Allow runs it
        std::fs::create_dir_all(ws.path().join("build")).unwrap();
        std::fs::write(ws.path().join("build/keep.txt"), "x").unwrap();
        *answer.lock() = "allow".into();
        let p = client_rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "clean" }] }), Some(std::time::Duration::from_secs(60))).await.unwrap();
        assert_eq!(p["stopReason"], "end_turn");
        assert!(collect_until(&mut upd_rx, &mut seen, |v| is_chunk(v, "done-3")).await, "turn completed after tool: {seen:?}");
        assert!(seen.iter().any(|v| v.get("_permission").is_some_and(|p| p["options"].as_array().is_some_and(|os| os.iter().any(|o| o["optionId"] == "allow")))), "permission request carried options: {seen:?}");
        assert!(!ws.path().join("build/keep.txt").exists(), "allowed rm -rf build actually ran");

        // 3) Deny: command does not run
        std::fs::create_dir_all(ws.path().join("build")).unwrap();
        std::fs::write(ws.path().join("build/keep.txt"), "x").unwrap();
        *answer.lock() = "deny".into();
        let p = client_rpc.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": "clean again" }] }), Some(std::time::Duration::from_secs(60))).await.unwrap();
        assert_eq!(p["stopReason"], "end_turn");
        assert!(collect_until(&mut upd_rx, &mut seen, |v| is_chunk(v, "done-5")).await, "turn completed after denial: {seen:?}");
        assert!(ws.path().join("build/keep.txt").exists(), "denied rm -rf build did not run");

        // 4) session/load replays history
        seen.clear();
        let loaded = client_rpc.request("session/load", json!({ "sessionId": sid, "cwd": ws.path().to_string_lossy(), "mcpServers": [] }), Some(std::time::Duration::from_secs(10))).await.unwrap();
        assert_eq!(loaded["sessionId"], sid);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        while let Ok(u) = upd_rx.try_recv() { seen.push(u); }
        assert!(seen.iter().any(|v| v["sessionUpdate"] == "user_message_chunk" && is_chunk(v, "ping")), "load replays user chunks: {seen:?}");
        assert!(seen.iter().any(|v| v["sessionUpdate"] == "agent_message_chunk" && is_chunk(v, "pong")), "load replays agent chunks: {seen:?}");
        assert!(seen.iter().any(|v| v["sessionUpdate"] == "tool_call"), "load replays tool calls: {seen:?}");

        // 5) the session is a normal Caret session on disk, marked as ACP-born
        let stored = mgr.handle(&sid).unwrap().session.lock().clone();
        assert_eq!(stored.origin.as_deref(), Some(ORIGIN));
        assert_eq!(stored.agent_id.as_deref(), Some("caret"));
        assert!(!stored.messages.is_empty());
    }
}
