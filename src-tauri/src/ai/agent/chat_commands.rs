//! Tauri commands for the chat/agent surface (`api.chat.*` in src/lib/api.ts).
use crate::ai::agent::context::{self, ContextEnv};
use crate::ai::agent::manager::AgentManager;
use crate::ai::agent::modes;
use crate::ai::agent::session::*;
use crate::ai::agent::{plans, runner};
use crate::core::sessions::SessionStore;
use crate::core::settings::SettingsState;
use crate::core::workspace::WorkspaceState;
use crate::error::{CaretError, Result};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};

type Mgr<'a> = State<'a, Arc<AgentManager>>;
/// Commands that depend on the workspace take the calling `window` and read its root through this.
type Ws<'a> = State<'a, WorkspaceState>;

#[tauri::command]
pub fn chat_subscribe(mgr: Mgr<'_>, on_event: Channel<AgentEvent>, client: Option<String>) -> Result<()> { mgr.subscribe(client.as_deref().unwrap_or("default"), on_event); Ok(()) }

#[tauri::command(async)]
pub fn chat_list_sessions(ws: Ws<'_>, window: tauri::Window, mgr: Mgr<'_>, include_archived: Option<bool>) -> Result<Vec<SessionSummary>> { Ok(mgr.list_sessions_for(ws.root_for(window.label()).as_deref(), include_archived.unwrap_or(false))) }

#[tauri::command]
pub async fn chat_create_session(app: AppHandle, ws: Ws<'_>, window: tauri::Window, mgr: Mgr<'_>, mode: Option<String>, model_id: Option<String>, title: Option<String>, use_worktree: Option<bool>, agent_id: Option<String>) -> Result<ChatSessionView> {
    // The thread belongs to the calling window's folder; a window without a folder gets a folderless ("global") thread.
    let root = ws.root_for(window.label());
    let h = mgr.create_session(root.clone(), mode, model_id, title, use_worktree.unwrap_or(false), None).await?;
    // External (ACP) agent binding: explicit choice wins, else the configured default agent.
    let default_agent = app.state::<SettingsState>().effective_for(root.as_deref()).acp.default_agent_id.clone();
    let agent = agent_id.filter(|a| !a.is_empty()).unwrap_or(default_agent);
    if agent != "caret" { { let mut s = h.session.lock(); s.agent_id = Some(agent); } mgr.persist(&h); mgr.emit(AgentEvent::SessionReset { session_id: h.id() }); }
    let v = h.session.lock().view(); Ok(v)
}

#[tauri::command(async)]
pub fn chat_get_session(mgr: Mgr<'_>, session_id: String) -> Result<ChatSessionView> { let h = mgr.handle(&session_id)?; let v = h.session.lock().view(); Ok(v) }

#[tauri::command]
pub async fn chat_delete_session(mgr: Mgr<'_>, session_id: String) -> Result<()> { mgr.delete_session(&session_id).await }

#[tauri::command]
pub fn chat_rename_session(mgr: Mgr<'_>, session_id: String, title: String) -> Result<()> {
    let h = mgr.handle(&session_id)?;
    { let mut s = h.session.lock(); s.title = title.clone(); s.title_generated = true; s.touch(); }
    mgr.emit(AgentEvent::Title { session_id, title }); mgr.persist_now(&h); Ok(())
}

#[tauri::command]
pub fn chat_duplicate_session(mgr: Mgr<'_>, session_id: String) -> Result<ChatSessionView> {
    let h = mgr.handle(&session_id)?;
    let mut s = h.session.lock().clone();
    s.id = new_id(); s.title = format!("{} (copy)", s.title); s.created_at = now_ms(); s.updated_at = now_ms(); s.status = SessionStatus::Idle; s.queued.clear(); s.worktree_path = None; s.branch = None; s.cwd = s.workspace_root.clone(); s.checkpoints.clear(); s.transcript_marks.clear(); s.changes.clear(); s.pinned = false; s.origin = None;
    let nh = crate::ai::agent::manager::SessionHandle::new(s);
    let v = nh.session.lock().view();
    mgr.persist_now(&nh);
    mgr.emit(AgentEvent::SessionCreated { session: nh.session.lock().summary_view() });
    Ok(v)
}

#[tauri::command]
pub fn chat_pin_session(mgr: Mgr<'_>, session_id: String, pinned: bool) -> Result<()> { mgr.set_pinned(&session_id, pinned).map(|_| ()) }
#[tauri::command]
pub fn chat_archive_session(mgr: Mgr<'_>, session_id: String, archived: bool) -> Result<()> { mgr.set_archived(&session_id, archived).map(|_| ()) }

#[tauri::command(async)]
pub fn chat_export_session(mgr: Mgr<'_>, session_id: String, format: String) -> Result<String> {
    let h = mgr.handle(&session_id)?; let s = h.session.lock();
    Ok(match format.as_str() { "json" => serde_json::to_string_pretty(&s.view())?, _ => SessionStore::export_markdown(&s) })
}

#[tauri::command]
pub async fn chat_send(app: AppHandle, mgr: Mgr<'_>, req: SendMessageRequest) -> Result<()> {
    if req.session_id.is_empty() { return Err(CaretError::invalid("sessionId is required")); }
    dispatch(&app, &mgr, req).await
}

/// Hand a message to whoever drives the thread: the external ACP agent the session (or this request) is bound to,
/// otherwise Caret's own agent. Every path that (re)sends a user message goes through here, so an edited message in a
/// Claude Code thread stays with Claude Code instead of silently falling back to the built-in agent and default model.
async fn dispatch(app: &AppHandle, mgr: &Mgr<'_>, req: SendMessageRequest) -> Result<()> {
    let h = mgr.handle(&req.session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    let agent = {
        let mut s = h.session.lock();
        if let Some(a) = req.agent_id.as_deref().filter(|a| !a.is_empty()) { let next = if a == "caret" { None } else { Some(a.to_string()) }; if s.agent_id != next { s.agent_id = next; } }
        s.agent_id.clone()
    };
    if agent.as_deref().map(|a| a != "caret").unwrap_or(false) {
        let st = app.state::<crate::acp::AcpState>();
        return crate::acp::bridge::submit(st.inner.clone(), mgr.inner().clone(), Some(app.clone()), req).await;
    }
    mgr.inner().submit(req).await
}

#[tauri::command]
pub fn chat_stop(app: AppHandle, mgr: Mgr<'_>, session_id: String) -> Result<()> { crate::acp::bridge::stop(&app.state::<crate::acp::AcpState>().inner, &session_id); mgr.stop(&session_id); Ok(()) }

#[tauri::command]
pub fn chat_approve(mgr: Mgr<'_>, approval_id: String, option: ApprovalOption) -> Result<()> {
    tracing::info!(approval_id = %approval_id, option = ?option, "approval resolved by UI");
    mgr.resolve_approval(&approval_id, option)
}

#[tauri::command]
pub fn chat_answer_question(mgr: Mgr<'_>, question_id: String, answer: String) -> Result<()> { mgr.resolve_question(&question_id, answer) }

#[tauri::command]
pub fn chat_queue_remove(mgr: Mgr<'_>, session_id: String, queued_id: String) -> Result<()> {
    let h = mgr.handle(&session_id)?;
    let q = { let mut s = h.session.lock(); s.queued.retain(|q| q.id != queued_id); s.queued.clone() };
    mgr.emit(AgentEvent::Queue { session_id, queued: q }); mgr.persist(&h); Ok(())
}

#[tauri::command]
pub async fn chat_queue_send_now(mgr: Mgr<'_>, session_id: String, queued_id: String) -> Result<()> {
    let h = mgr.handle(&session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    let item = { let mut s = h.session.lock(); let idx = s.queued.iter().position(|q| q.id == queued_id).ok_or_else(|| CaretError::not_found("queued message"))?; let it = s.queued.remove(idx); s.queued.insert(0, it.clone()); it };
    let q = h.session.lock().queued.clone();
    mgr.emit(AgentEvent::Queue { session_id: session_id.clone(), queued: q });
    if h.is_running() { mgr.stop(&session_id); } // current turn cancels; the queue drains next
    else { let req = { let mut s = h.session.lock(); s.queued.retain(|q| q.id != queued_id); item.into_request(&s) }; mgr.inner().submit(req).await?; }
    Ok(())
}

#[tauri::command]
pub fn chat_accept_changes(mgr: Mgr<'_>, session_id: String, change_ids: Option<Vec<String>>) -> Result<()> { mgr.accept_changes(&session_id, change_ids) }
#[tauri::command]
pub fn chat_reject_changes(mgr: Mgr<'_>, session_id: String, change_ids: Option<Vec<String>>) -> Result<()> { mgr.reject_changes(&session_id, change_ids) }

#[tauri::command(async)]
pub fn chat_pending_changes(mgr: Mgr<'_>, session_id: String) -> Result<Vec<PendingChange>> {
    let h = mgr.handle(&session_id)?; let s = h.session.lock();
    Ok(s.changes.iter().filter(|c| c.status == ChangeStatus::Pending).cloned().collect())
}

#[tauri::command]
pub fn chat_change_diff(mgr: Mgr<'_>, change_id: String) -> Result<PendingChange> { mgr.find_change(&change_id).ok_or_else(|| CaretError::not_found(format!("change {change_id}"))) }

#[tauri::command(async)]
pub fn chat_checkpoints(mgr: Mgr<'_>, session_id: String) -> Result<Vec<Checkpoint>> { let h = mgr.handle(&session_id)?; let v = h.session.lock().checkpoints.clone(); Ok(v) }

#[tauri::command]
pub fn chat_restore_checkpoint(mgr: Mgr<'_>, session_id: String, checkpoint_id: String) -> Result<Vec<String>> { mgr.restore_checkpoint(&session_id, &checkpoint_id) }

#[tauri::command]
pub fn chat_set_todos(mgr: Mgr<'_>, session_id: String, todos: Vec<TodoItem>) -> Result<()> { mgr.handle(&session_id)?; mgr.update_todos(&session_id, todos, false); Ok(()) }

#[tauri::command]
pub async fn chat_summarize(app: AppHandle, mgr: Mgr<'_>, session_id: String) -> Result<()> {
    let h = mgr.handle(&session_id)?;
    if h.is_running() { return Err(CaretError::invalid("Wait for the agent to finish before summarizing")); }
    let settings = mgr.settings();
    let model_id = h.session.lock().model_id.clone();
    let resolved = crate::ai::llm::resolve_model(&settings, &app.state::<SettingsState>(), model_id.as_deref())?;
    runner::compact_now(&mgr, &h, &resolved, &h.token()).await?;
    mgr.set_status(&h, SessionStatus::Idle);
    Ok(())
}

#[tauri::command]
pub fn chat_set_mode(mgr: Mgr<'_>, session_id: String, mode: String) -> Result<()> { let h = mgr.handle(&session_id)?; { h.session.lock().mode = mode; } mgr.persist(&h); Ok(()) }
#[tauri::command]
pub fn chat_set_model(mgr: Mgr<'_>, session_id: String, model_id: String) -> Result<()> { let h = mgr.handle(&session_id)?; { h.session.lock().model_id = if model_id.is_empty() || model_id == "auto" { None } else { Some(model_id) }; } mgr.persist(&h); Ok(()) }

/// Truncate the session back to (and including) a message and return the user text of that turn, if any.
fn truncate_to(h: &crate::ai::agent::manager::SessionHandle, message_id: &str, include: bool) -> Result<Option<(String, Vec<ContextItem>, Vec<ImageAttachment>, String)>> {
    let mut s = h.session.lock();
    let idx = s.messages.iter().position(|m| m.id == message_id).ok_or_else(|| CaretError::not_found("message"))?;
    // Find the user message that started this turn.
    let turn_id = s.messages[idx].turn_id.clone();
    let user_idx = s.messages[..=idx].iter().rposition(|m| m.role == MessageRole::User && m.turn_id == turn_id).unwrap_or(idx);
    let um = s.messages[user_idx].clone();
    let cut = if include { user_idx } else { idx };
    let text = um.text();
    let ctx: Vec<ContextItem> = um.parts.iter().find_map(|p| if let MessagePart::Context { items } = p { Some(items.clone()) } else { None }).unwrap_or_default();
    let images: Vec<ImageAttachment> = um.parts.iter().filter_map(|p| if let MessagePart::Image { image } = p { Some(image.clone()) } else { None }).collect();
    let mode = um.mode.clone().unwrap_or_else(|| s.mode.clone());
    if let Some(t) = &turn_id { if let Some((_, len)) = s.transcript_marks.iter().find(|(x, _)| x == t).cloned() { s.transcript.truncate(len); } s.transcript_marks.retain(|(x, _)| x != t); s.checkpoints.retain(|c| &c.id != t); s.changes.retain(|c| c.turn_id.as_ref() != Some(t)); }
    s.messages.truncate(cut);
    s.context_tokens = s.estimate_context_tokens();
    let _ = cut;
    Ok(Some((text, ctx, images, mode)))
}

#[tauri::command]
pub async fn chat_regenerate(mgr: Mgr<'_>, session_id: String, message_id: String) -> Result<()> {
    let h = mgr.handle(&session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    if h.is_running() { return Err(CaretError::invalid("Stop the agent first")); }
    let Some((text, context, images, mode)) = truncate_to(&h, &message_id, true)? else { return Ok(()) };
    mgr.persist_now(&h); mgr.emit(AgentEvent::SessionReset { session_id: session_id.clone() });
    mgr.inner().submit(SendMessageRequest { session_id, text, context, images, mode, ..Default::default() }).await
}

#[tauri::command]
pub async fn chat_edit_message(app: AppHandle, mgr: Mgr<'_>, session_id: String, message_id: String, text: String) -> Result<()> {
    let h = mgr.handle(&session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    if h.is_running() { return Err(CaretError::invalid("Stop the agent first")); }
    let Some((_, context, images, mode)) = truncate_to(&h, &message_id, true)? else { return Ok(()) };
    // Resend with what the thread was using: its model (not the settings default) and, via `dispatch`, its agent.
    let model_id = h.session.lock().model_id.clone();
    mgr.persist_now(&h); mgr.emit(AgentEvent::SessionReset { session_id: session_id.clone() });
    dispatch(&app, &mgr, SendMessageRequest { session_id, text, context, images, mode, model_id, ..Default::default() }).await
}

#[tauri::command(async)]
pub fn chat_list_modes(mgr: Mgr<'_>) -> Result<Vec<ModeView>> {
    let settings = mgr.settings();
    Ok(modes::all_modes(&settings).into_iter().map(|m| ModeView { id: m.id, name: m.name, description: m.description, icon: m.icon, builtin: m.builtin, tools: match m.tools { modes::ToolFilter::All => Value::String("all".into()), modes::ToolFilter::Readonly => Value::String("readonly".into()), modes::ToolFilter::Only { names } => Value::Array(names.into_iter().map(Value::String).collect()) } }).collect())
}

/// Context environment for the calling window's folder (`root`).
fn env_for<'a>(app: &'a AppHandle, root: Option<PathBuf>, mgr: &'a AgentManager, settings: &'a crate::core::settings::Settings, files: Arc<Vec<String>>) -> ContextEnv<'a> {
    let cwd = root.clone().unwrap_or_else(crate::paths::home_dir);
    ContextEnv { app: Some(app), ws_key: AgentManager::ws_key_for(root.as_deref()), root, cwd, settings, store: &mgr.store, files }
}

#[tauri::command]
pub async fn chat_context_preview(app: AppHandle, ws: Ws<'_>, window: tauri::Window, mgr: Mgr<'_>, items: Vec<ContextItem>) -> Result<ContextPreview> {
    let root = ws.root_for(window.label());
    let settings = mgr.settings_for(root.as_deref());
    let files = match &root { Some(r) => mgr.file_list(r).await, None => Arc::new(vec![]) }; // no folder open → nothing to enumerate
    let env = env_for(&app, root, &mgr, &settings, files);
    Ok(context::preview(&env, &items).await)
}

#[tauri::command]
pub async fn chat_mention_candidates(app: AppHandle, ws: Ws<'_>, window: tauri::Window, mgr: Mgr<'_>, kind: String, query: String, limit: Option<usize>) -> Result<Vec<ContextItem>> {
    let root = ws.root_for(window.label());
    let settings = mgr.settings_for(root.as_deref());
    let files = match &root { Some(r) => mgr.file_list(r).await, None => Arc::new(vec![]) };
    let env = env_for(&app, root, &mgr, &settings, files);
    Ok(context::mention_candidates(&env, &kind, &query, limit.unwrap_or(30)).await)
}

#[tauri::command]
pub async fn chat_tool_catalog(mgr: Mgr<'_>) -> Result<Vec<ToolCatalogEntry>> {
    let mut v = mgr.registry.catalog();
    for t in crate::ai::agent::tools::dynamic::browser_tools() { v.push(ToolCatalogEntry { name: t.name().into(), display_name: t.display_name().into(), description: t.description(), group: t.group().into(), readonly: false }); }
    for t in crate::ai::agent::tools::dynamic::mcp_tools(mgr.workspace_root().as_deref()).await { v.push(ToolCatalogEntry { name: t.name().into(), display_name: t.display_name().into(), description: t.description(), group: "mcp".into(), readonly: false }); }
    Ok(v)
}

/// Used by `plans_build`: start an agent session that implements a plan file; `root` is the calling window's folder
/// (a new session is rooted there). Returns the session id.
pub async fn start_plan_build(app: &AppHandle, root: Option<PathBuf>, plan_path: &str, session_id: Option<String>, model_id: Option<String>, use_worktree: bool) -> Result<String> {
    let mgr = app.state::<Arc<AgentManager>>().inner().clone();
    let content = plans::read(plan_path).unwrap_or_default();
    let title = content.lines().find(|l| l.starts_with("# ")).map(|l| l.trim_start_matches("# ").to_string()).unwrap_or_else(|| "Build plan".into());
    let h = match session_id { Some(id) => mgr.handle(&id)?, None => mgr.create_session(root, Some("agent".into()), model_id, Some(format!("Build: {title}")), use_worktree, None).await? };
    let _ = plans::set_status(plan_path, "building");
    let sid = h.id();
    mgr.submit(SendMessageRequest { session_id: sid.clone(), text: format!("Implement the following plan completely. Work through the steps in order, verify as you go, and report what was done.\n\nPlan file: {plan_path}\n\n{content}"), mode: "agent".into(), context: vec![ContextItem { id: format!("plan:{plan_path}"), kind: "plan".into(), label: title, path: Some(plan_path.to_string()), ..Default::default() }], ..Default::default() }).await?;
    Ok(sid)
}

// ───────────────────────── steer / editable queue ─────────────────────────

/// Steer: inject a message into the running turn instead of waiting for it to finish.
/// Built-in agent: buffered on the handle and drained by the runner before its next model round. External (ACP)
/// agents have no mid-turn injection, so steer falls back to "send now": front of the queue plus cancel the current
/// turn. Idle sessions behave exactly like `chat_send`.
#[tauri::command]
pub async fn chat_steer(app: AppHandle, mgr: Mgr<'_>, req: SendMessageRequest) -> Result<()> {
    if req.session_id.is_empty() { return Err(CaretError::invalid("sessionId is required")); }
    let h = mgr.handle(&req.session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    let agent = {
        let mut s = h.session.lock();
        if let Some(a) = req.agent_id.as_deref().filter(|a| !a.is_empty()) { let next = if a == "caret" { None } else { Some(a.to_string()) }; if s.agent_id != next { s.agent_id = next; } }
        s.agent_id.clone()
    };
    if agent.filter(|a| a != "caret").is_some() {
        let st = app.state::<crate::acp::AcpState>();
        if h.is_running() {
            let session_id = req.session_id.clone();
            let queued = { let mut s = h.session.lock(); s.queued.insert(0, QueuedMessage::from_request(req)); s.queued.clone() };
            mgr.emit(AgentEvent::Queue { session_id: session_id.clone(), queued });
            mgr.persist(&h);
            crate::acp::bridge::stop(&st.inner, &session_id); mgr.stop(&session_id); // the queue drains as soon as the turn cancels
            return Ok(());
        }
        return crate::acp::bridge::submit(st.inner.clone(), mgr.inner().clone(), Some(app.clone()), req).await;
    }
    mgr.inner().steer(req).await
}

/// Edit a queued message in place (text and, optionally, its context). The stored request is updated too so the
/// item still runs with the model/thinking/agent it was submitted with.
#[tauri::command]
pub fn chat_queue_update(mgr: Mgr<'_>, session_id: String, queued_id: String, text: String, context: Option<Vec<ContextItem>>) -> Result<()> { mgr.queue_update(&session_id, &queued_id, text, context).map(|_| ()) }

/// Move a queued message to `index` (clamped to the queue bounds); the queue drains in order.
#[tauri::command]
pub fn chat_queue_move(mgr: Mgr<'_>, session_id: String, queued_id: String, index: usize) -> Result<()> { mgr.queue_move(&session_id, &queued_id, index).map(|_| ()) }
// ───────── thread lifecycle, title regeneration, message search (docs/THREADS.md) ─────────
/// Snooze until `until` (unix ms); `None` or a past time un-snoozes. Emits `session-updated`.
#[tauri::command]
pub fn chat_snooze_session(mgr: Mgr<'_>, session_id: String, until: Option<u64>) -> Result<SessionSummary> { mgr.set_snoozed(&session_id, until) }

#[tauri::command]
pub fn chat_settle_session(mgr: Mgr<'_>, session_id: String, settled: bool) -> Result<SessionSummary> { mgr.set_settled(&session_id, settled) }

/// Summaries from every workspace's session store (summaries carry `workspaceRoot`).
#[tauri::command(async)]
pub fn chat_list_sessions_all(mgr: Mgr<'_>, include_archived: Option<bool>) -> Result<Vec<SessionSummary>> { Ok(mgr.list_sessions_all(include_archived.unwrap_or(false))) }

/// Re-run title generation; the `title` event updates the UI. Needs at least one assistant reply.
#[tauri::command]
pub async fn chat_regenerate_title(app: AppHandle, mgr: Mgr<'_>, session_id: String) -> Result<String> {
    let h = mgr.handle(&session_id)?;
    let model_id = {
        let mut s = h.session.lock();
        if !s.messages.iter().any(|m| m.role == MessageRole::Assistant) { return Err(CaretError::invalid("Send a message and wait for a reply before regenerating the title")); }
        s.title_generated = false;
        s.model_id.clone()
    };
    let settings = mgr.settings();
    let resolved = crate::ai::llm::resolve_model(&settings, &app.state::<SettingsState>(), model_id.as_deref())?;
    runner::generate_title(mgr.inner().clone(), h, resolved).await
}

/// Case-insensitive substring search over message text in session files (this workspace or all), newest first.
#[tauri::command(async)]
pub fn chat_search_messages(ws: Ws<'_>, window: tauri::Window, mgr: Mgr<'_>, query: String, include_archived: Option<bool>, all_workspaces: Option<bool>, limit: Option<usize>) -> Result<Vec<MessageSearchHit>> {
    let keys = if all_workspaces.unwrap_or(false) { crate::core::sessions::all_workspace_keys() } else { vec![AgentManager::ws_key_for(ws.root_for(window.label()).as_deref())] };
    Ok(mgr.store.search_messages(&keys, &query, include_archived.unwrap_or(false), limit.unwrap_or(50).min(500)))
}

// ───────── forks, provider handoff and multi-model fan-out (logic in agent/handoff.rs) ─────────

/// Clone a session; with `message_id` the fork keeps history up to and including that message.
#[tauri::command(async)]
pub fn chat_fork_session(mgr: Mgr<'_>, session_id: String, message_id: Option<String>) -> Result<ChatSessionView> {
    let h = mgr.handle(&session_id)?;
    let budget = mgr.settings().chat.handoff_budget_tokens as usize;
    let nh = crate::ai::agent::handoff::fork_session(&mgr, &h, message_id.as_deref().filter(|m| !m.is_empty()), budget)?;
    let v = nh.session.lock().view(); Ok(v)
}

/// Move an idle thread to another agent (`caret` or an ACP agent id) and/or model, transferring the conversation
/// within `chat.handoffBudgetTokens`. Leaves a muted system note and emits `SessionReset`.
#[tauri::command]
pub async fn chat_handoff_session(app: AppHandle, mgr: Mgr<'_>, session_id: String, agent_id: Option<String>, model_id: Option<String>) -> Result<ChatSessionView> {
    let h = mgr.handle(&session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    let settings = mgr.settings();
    let secrets = app.state::<SettingsState>();
    let resolve = |m: Option<&str>| crate::ai::llm::resolve_model(&settings, &secrets, m);
    let previous_agent = { let s = h.session.lock(); s.agent_id.clone().filter(|a| a != "caret") };
    crate::ai::agent::handoff::handoff_session(&mgr, &h, agent_id.as_deref(), model_id.as_deref(), &settings, &resolve).await?;
    // Leaving an external agent: drop its live session so a later return starts fresh with the transferred history.
    let now_agent = { let s = h.session.lock(); s.agent_id.clone().filter(|a| a != "caret") };
    if previous_agent.is_some() && previous_agent != now_agent {
        let st = app.state::<crate::acp::AcpState>();
        crate::acp::bridge::stop(&st.inner, &session_id);
        st.inner.links.remove(&session_id);
    }
    let v = h.session.lock().view(); Ok(v)
}

// ───────────────────────── permission modes ─────────────────────────

/// Per-thread permission mode override (`None` = back to the settings default). Live external-agent sessions get
/// the mapped mode pushed immediately.
#[tauri::command]
pub async fn chat_set_permission_mode(app: AppHandle, mgr: Mgr<'_>, session_id: String, mode: Option<crate::ai::agent::policy::PermissionMode>) -> Result<ChatSessionView> {
    let h = mgr.handle(&session_id)?;
    { let mut s = h.session.lock(); s.permission_mode = mode; s.touch(); }
    mgr.persist_now(&h);
    let settings = mgr.settings();
    let eff = { let s = h.session.lock(); crate::ai::agent::policy::effective_permission_mode(&settings, &s) };
    let st = app.state::<crate::acp::AcpState>();
    if let Some(link) = st.inner.links.get(&session_id).map(|l| l.clone()) {
        if let Some(conn) = st.inner.conns.get(&link.conn_key).map(|c| c.clone()).filter(|c| c.alive()) {
            if crate::acp::bridge::apply_permission_mode(&st.inner, &link, &conn, eff).await {
                let status = crate::acp::bridge::status_for_link(&conn, &link);
                mgr.emit(AgentEvent::AgentStatus { session_id: session_id.clone(), agent_id: link.agent_id.clone(), status });
            }
        }
    }
    let v = h.session.lock().view(); Ok(v)
}

/// Send one prompt to several models at once: one session per model (forks of `session_id` when it has messages),
/// all sharing a `fan_out_group`. Returns the session ids in `model_ids` order.
#[tauri::command]
pub async fn chat_fan_out(ws: Ws<'_>, window: tauri::Window, mgr: Mgr<'_>, session_id: Option<String>, text: String, model_ids: Vec<String>, use_worktree: Option<bool>, mode: Option<String>, context: Option<Vec<ContextItem>>, images: Option<Vec<ImageAttachment>>, thinking: Option<String>, effort: Option<String>) -> Result<Vec<String>> {
    let root = ws.root_for(window.label()); // fresh (non-forked) sessions are rooted in the calling window's folder
    let settings = mgr.settings_for(root.as_deref());
    let req = crate::ai::agent::handoff::FanOutRequest { root, session_id: session_id.filter(|s| !s.is_empty()), text, model_ids, use_worktree: use_worktree.unwrap_or(false), mode, context: context.unwrap_or_default(), images: images.unwrap_or_default(), thinking, effort };
    crate::ai::agent::handoff::fan_out(mgr.inner(), &settings, req).await
}

// ───────────────────────── worktree policies ─────────────────────────

#[tauri::command]
pub async fn chat_worktree_status(mgr: Mgr<'_>, session_id: String) -> Result<crate::ai::agent::worktrees::WorktreeStatus> { crate::ai::agent::worktrees::status_for_session(mgr.inner(), &session_id).await }

#[tauri::command]
pub async fn chat_worktree_cleanup_preview(mgr: Mgr<'_>) -> Result<Vec<crate::ai::agent::worktrees::WorktreeCleanupCandidate>> { crate::ai::agent::worktrees::cleanup_preview(mgr.inner(), mgr.workspace_root().as_deref()).await }

#[tauri::command]
pub async fn chat_worktree_cleanup(mgr: Mgr<'_>, session_ids: Vec<String>) -> Result<crate::ai::agent::worktrees::WorktreeCleanupReport> { crate::ai::agent::worktrees::cleanup(mgr.inner(), session_ids).await }

// ───────────────────────── scratch threads ─────────────────────────

#[tauri::command]
pub async fn chat_create_scratch_session(mgr: Mgr<'_>, mode: Option<String>, model_id: Option<String>, title: Option<String>, agent_id: Option<String>) -> Result<ChatSessionView> {
    let h = crate::ai::agent::scratch::create_scratch_session(mgr.inner(), mode, model_id, title, agent_id).await?;
    let v = h.session.lock().view(); Ok(v)
}

#[tauri::command]
pub async fn chat_promote_scratch(mgr: Mgr<'_>, session_id: String, target_dir: String) -> Result<ChatSessionView> {
    let h = crate::ai::agent::scratch::promote_scratch(mgr.inner(), &session_id, &target_dir).await?;
    let v = h.session.lock().view(); Ok(v)
}
