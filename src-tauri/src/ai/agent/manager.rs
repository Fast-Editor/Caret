//! AgentManager: owns live sessions, the UI event channel, approvals/questions, queueing,
//! pending changes, checkpoints and subagent execution.
use crate::ai::agent::checkpoints;
use crate::ai::agent::modes::{ModeSpec, ToolFilter};
use crate::ai::agent::session::*;
use crate::ai::agent::subagents;
use crate::ai::agent::tools::{search_tools, ToolContext, ToolRegistry};
use crate::core::sessions::{workspace_key, SessionStore};
use crate::core::settings::{Settings, SettingsState};
use crate::core::workspace::WorkspaceState;
use crate::error::{CaretError, Result};
use dashmap::DashMap;
use once_cell::sync::OnceCell;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub const MAX_LOADED_SESSIONS: usize = 8;
pub const MAX_CHANGE_CONTENT: usize = 2 * 1024 * 1024;

pub struct SessionHandle {
    pub session: Mutex<Session>,
    pub cancel: Mutex<CancellationToken>,
    pub running: AtomicBool,
    pub last_used: Mutex<Instant>,
    /// Messages steered into the running turn; the runner drains them at the top of each round. Transient (a turn
    /// does not survive a restart, so neither does its steer buffer); anything left when the turn ends is queued.
    pub steer: Mutex<Vec<QueuedMessage>>,
}
impl SessionHandle {
    pub fn new(s: Session) -> Arc<Self> { Arc::new(Self { session: Mutex::new(s), cancel: Mutex::new(CancellationToken::new()), running: AtomicBool::new(false), last_used: Mutex::new(Instant::now()), steer: Mutex::new(vec![]) }) }
    pub fn id(&self) -> String { self.session.lock().id.clone() }
    pub fn is_running(&self) -> bool { self.running.load(Ordering::SeqCst) }
    pub fn touch(&self) { *self.last_used.lock() = Instant::now(); }
    pub fn token(&self) -> CancellationToken { self.cancel.lock().clone() }
    pub fn reset_token(&self) -> CancellationToken { let t = CancellationToken::new(); *self.cancel.lock() = t.clone(); t }
}

pub struct AgentManager {
    app: OnceCell<AppHandle>,
    sessions: DashMap<String, Arc<SessionHandle>>,
    /// UI event channels keyed by client id (the desktop webview, each remote browser page). A client that
    /// re-subscribes replaces its own channel; a channel whose webview is gone is dropped on the first failed send.
    channels: RwLock<HashMap<String, Channel<AgentEvent>>>,
    /// In-process fan-out of every `AgentEvent` (orchestrator MCP server, tests). Lagging receivers skip events.
    events: tokio::sync::broadcast::Sender<AgentEvent>,
    approvals: DashMap<String, oneshot::Sender<ApprovalOption>>,
    questions: DashMap<String, oneshot::Sender<String>>,
    pub store: SessionStore,
    pub registry: ToolRegistry,
    file_cache: Mutex<Option<(PathBuf, Instant, Arc<Vec<String>>)>>,
    /// Workspace root used when no AppHandle is attached (tests / headless).
    fallback_root: Mutex<Option<PathBuf>>,
    #[cfg(test)] pub test_events: Mutex<Vec<AgentEvent>>,
}

impl Default for AgentManager { fn default() -> Self { Self::new() } }

impl AgentManager {
    pub fn new() -> Self {
        let (events, _) = tokio::sync::broadcast::channel(1024);
        Self { app: OnceCell::new(), sessions: DashMap::new(), channels: RwLock::new(HashMap::new()), events, approvals: DashMap::new(), questions: DashMap::new(), store: SessionStore::default(), registry: ToolRegistry::builtin(), file_cache: Mutex::new(None), fallback_root: Mutex::new(None), #[cfg(test)] test_events: Mutex::new(vec![]) }
    }
    pub fn attach(&self, app: AppHandle) { let _ = self.app.set(app); }
    pub fn app(&self) -> AppHandle { self.app.get().expect("AgentManager not attached").clone() }
    pub fn app_opt(&self) -> Option<AppHandle> { self.app.get().cloned() }
    /// Headless mode (no Tauri app): set the workspace root explicitly.
    pub fn set_fallback_root(&self, root: Option<PathBuf>) { *self.fallback_root.lock() = root; }
    /// Settings of the focused window's scope. Prefer `settings_for(root)` whenever a root is known (a session's, a
    /// window's): it does not change under a running turn when the user focuses another window.
    pub fn settings(&self) -> Arc<Settings> { Arc::new(self.app_opt().map(|a| a.state::<SettingsState>().effective()).unwrap_or_else(|| SettingsState::load().effective())) }
    /// Effective settings for `root` (user + that folder's `.caret/settings.json`), independent of window focus.
    pub fn settings_for(&self, root: Option<&Path>) -> Arc<Settings> { Arc::new(self.app_opt().map(|a| a.state::<SettingsState>().effective_for(root)).unwrap_or_else(|| SettingsState::load().effective_for(root))) }
    /// The focused window's root (headless: the fallback root). Only for callers that have neither a window nor a
    /// session to take the root from: the orchestrator MCP server and the ACP status probes (external clients act on
    /// the focused window) and the worktree auto-cleanup. Commands take `window`; a run uses its session's root.
    pub fn workspace_root(&self) -> Option<PathBuf> { match self.app_opt() { Some(a) => a.state::<WorkspaceState>().root(), None => self.fallback_root.lock().clone() } }
    /// Session-store key for a root: its workspace hash, or `"global"` for none (folderless and scratch threads).
    pub fn ws_key_for(root: Option<&Path>) -> String { workspace_key(root) }
    /// Scratch threads always live under the "global" key so they are reachable from any (or no) workspace.
    pub fn ws_key_of(&self, s: &Session) -> String { if s.scratch { "global".into() } else { Self::ws_key_for(s.root().as_deref()) } }

    // ───────── events ─────────
    pub fn subscribe(&self, client: &str, ch: Channel<AgentEvent>) { self.channels.write().insert(client.to_string(), ch); }
    /// Subscribe to every event the manager emits (independent of the UI channel).
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<AgentEvent> { self.events.subscribe() }
    pub fn emit(&self, ev: AgentEvent) {
        #[cfg(test)] { self.test_events.lock().push(ev.clone()); }
        if self.events.receiver_count() > 0 { let _ = self.events.send(ev.clone()); }
        let dead: Vec<String> = { let chans = self.channels.read(); chans.iter().filter_map(|(id, ch)| ch.send(ev.clone()).err().map(|e| { tracing::debug!(client = %id, error = %e, "agent event send failed; dropping subscriber"); id.clone() })).collect() };
        if !dead.is_empty() { let mut chans = self.channels.write(); for id in dead { chans.remove(&id); } }
    }
    pub fn set_status(&self, h: &SessionHandle, status: SessionStatus) {
        let id = { let mut s = h.session.lock(); if s.status == status { return; } s.status = status; s.id.clone() };
        self.emit(AgentEvent::SessionStatus { session_id: id, status });
    }

    // ───────── sessions ─────────
    pub fn get_loaded(&self, id: &str) -> Option<Arc<SessionHandle>> { self.sessions.get(id).map(|h| { h.touch(); h.clone() }) }
    pub fn handle(&self, id: &str) -> Result<Arc<SessionHandle>> {
        if let Some(h) = self.get_loaded(id) { return Ok(h); }
        let key = self.locate_key(id, None)?;
        let s = self.store.load(&key, id)?;
        let h = SessionHandle::new(s);
        self.sessions.insert(id.to_string(), h.clone());
        self.evict_idle();
        Ok(h)
    }
    fn evict_idle(&self) {
        if self.sessions.len() <= MAX_LOADED_SESSIONS { return; }
        let mut idle: Vec<(Instant, String)> = self.sessions.iter().filter(|e| !e.value().is_running()).map(|e| (*e.value().last_used.lock(), e.key().clone())).collect();
        idle.sort();
        for (_, id) in idle.into_iter().take(self.sessions.len().saturating_sub(MAX_LOADED_SESSIONS)) {
            if let Some((_, h)) = self.sessions.remove(&id) { let s = h.session.lock(); let _ = self.store.save_now(&self.ws_key_of(&s), &s); }
        }
    }
    /// Register a session handle built elsewhere (forks, fan-out) so it is live immediately; persists and evicts idle handles.
    /// Register a session built elsewhere (fork, fan-out, scratch), persist it and announce it (`SessionCreated`).
    pub fn adopt(&self, h: Arc<SessionHandle>) -> Arc<SessionHandle> {
        self.sessions.insert(h.id(), h.clone());
        self.persist_now(&h);
        self.emit(AgentEvent::SessionCreated { session: h.session.lock().summary_view() });
        self.evict_idle();
        h
    }
    pub fn persist(&self, h: &SessionHandle) { let s = h.session.lock(); self.store.save(&self.ws_key_of(&s), &s); }
    /// Register a session built elsewhere (scratch threads): persist, announce, keep the loaded set bounded.
    pub fn persist_now(&self, h: &SessionHandle) { let s = h.session.lock(); let _ = self.store.save_now(&self.ws_key_of(&s), &s); }
    /// Record the latest verification report for a session (verify engine) and refresh listeners.
    pub fn set_last_verification(&self, session_id: &str, report_id: &str) {
        if let Some(h) = self.get_loaded(session_id) {
            { let mut s = h.session.lock(); s.last_verification_id = Some(report_id.to_string()); s.touch(); }
            self.persist(&h); // the verify Emitter follows with AgentEvent::Verification carrying the report
        }
    }

    /// Create a session rooted at `root`, which the caller chooses: the calling window's folder for commands (a
    /// window without a folder passes `None` and gets a folderless thread under the "global" key), the parent's root
    /// for subagents. The session's `workspace_root` is the source of truth for the whole run.
    pub async fn create_session(&self, root: Option<PathBuf>, mode: Option<String>, model_id: Option<String>, title: Option<String>, use_worktree: bool, parent: Option<(&str, bool)>) -> Result<Arc<SessionHandle>> {
        let settings = self.settings_for(root.as_deref());
        let mut s = Session::default();
        s.mode = mode.unwrap_or_else(|| settings.agent.default_mode.clone());
        // "Auto" (None/"auto") stays unresolved on the session so every turn can route through the Auto router or the
        // current default; an explicit pick is pinned. (Previously the default id was baked in at creation time.)
        s.model_id = model_id.filter(|m| !m.is_empty() && m != "auto");
        if let Some(t) = title { s.title = t; s.title_generated = true; }
        s.workspace_root = root.as_ref().map(|r| r.to_string_lossy().to_string()).unwrap_or_default();
        s.cwd = s.workspace_root.clone();
        if let Some((pid, _)) = parent { s.parent_session_id = Some(pid.to_string()); s.is_subagent = true; }
        if use_worktree {
            let root = root.clone().ok_or_else(CaretError::no_workspace)?;
            let model = s.model_id.clone().or_else(|| settings.default_model().map(|m| m.id.clone()));
            let (path, branch, base) = create_worktree(&root, &settings.worktrees, &s.title, &s.id, model.as_deref()).await?;
            s.worktree_path = Some(path.to_string_lossy().to_string()); s.branch = Some(branch); s.worktree_base = base; s.cwd = path.to_string_lossy().to_string();
        }
        let h = SessionHandle::new(s);
        let id = h.id();
        self.sessions.insert(id.clone(), h.clone());
        self.persist_now(&h);
        self.emit(AgentEvent::SessionCreated { session: h.session.lock().summary_view() });
        self.evict_idle();
        Ok(h)
    }

    /// Sessions of the workspace `root` (`None`: folderless threads) plus scratch threads, which are listed everywhere.
    pub fn list_sessions_for(&self, root: Option<&Path>, include_archived: bool) -> Vec<SessionSummary> {
        let key = Self::ws_key_for(root);
        let mut list = self.store.read_index(&key);
        // Scratch threads are workspace-independent: list them everywhere.
        if key != "global" { list.extend(self.store.read_index("global").into_iter().filter(|s| s.scratch == Some(true))); }
        self.merge_loaded(&mut list, &key);
        self.apply_lifecycle(&mut list, self.settings_for(root).chat.auto_settle_days);
        Self::finish_list(list, include_archived)
    }
    /// `list_sessions_for` the focused window's root. Compatibility for callers without a window (worktree cleanup,
    /// orchestrator MCP); `chat_list_sessions` uses the calling window's root.
    pub fn list_sessions(&self, include_archived: bool) -> Vec<SessionSummary> { self.list_sessions_for(self.workspace_root().as_deref(), include_archived) }
    /// Summaries from every workspace's session store ("group by project"); each summary carries `workspace_root`.
    pub fn list_sessions_all(&self, include_archived: bool) -> Vec<SessionSummary> {
        let days = self.settings().chat.auto_settle_days;
        let mut all = vec![];
        for key in crate::core::sessions::all_workspace_keys() {
            let mut list = self.store.read_index(&key);
            self.merge_loaded(&mut list, &key);
            self.apply_lifecycle(&mut list, days);
            all.extend(list);
        }
        Self::finish_list(all, include_archived)
    }
    fn merge_loaded(&self, list: &mut Vec<SessionSummary>, key: &str) {
        for e in self.sessions.iter() {
            let s = e.value().session.lock();
            if self.ws_key_of(&s) != key && !s.scratch { continue; }
            let sv = s.summary_view();
            if let Some(x) = list.iter_mut().find(|x| x.id == sv.id) { *x = sv; } else { list.push(sv); }
        }
    }
    fn finish_list(mut list: Vec<SessionSummary>, include_archived: bool) -> Vec<SessionSummary> {
        list.retain(|s| include_archived || s.archived != Some(true));
        list.sort_by(|a, b| b.pinned.unwrap_or(false).cmp(&a.pinned.unwrap_or(false)).then(b.updated_at.cmp(&a.updated_at)));
        list
    }

    // ───────── thread lifecycle (docs/THREADS.md) ─────────
    /// Listing-time maintenance: wake threads whose snooze expired and, when `auto_settle_days > 0`, settle idle,
    /// unpinned, unarchived, unsnoozed threads older than that. Changes are persisted and announced with `SessionUpdated`.
    pub fn apply_lifecycle(&self, list: &mut [SessionSummary], auto_settle_days: u32) {
        let now = now_ms();
        let settle_before = if auto_settle_days > 0 { now.saturating_sub(auto_settle_days as u64 * 86_400_000) } else { 0 };
        for sv in list.iter_mut() {
            let wake = sv.snoozed_until.map(|t| t <= now).unwrap_or(false);
            let settle = settle_before > 0 && !sv.settled && !sv.pinned.unwrap_or(false) && sv.archived != Some(true) && sv.snoozed_until.is_none() && sv.status == SessionStatus::Idle && sv.updated_at < settle_before;
            if !wake && !settle { continue; }
            match self.mutate_session(&sv.id, Some(&sv.workspace_root), |s| { if wake { s.snoozed_until = None; } if settle { s.settled = true; } }) {
                Ok(fresh) => *sv = fresh,
                Err(e) => tracing::warn!(error=%e, id=%sv.id, "lifecycle update failed"),
            }
        }
    }
    /// Apply `f` to a session (loaded, or on disk in this or another workspace), persist immediately and emit `SessionUpdated`.
    pub fn mutate_session(&self, id: &str, root: Option<&str>, f: impl FnOnce(&mut Session)) -> Result<SessionSummary> {
        if let Some(h) = self.get_loaded(id) {
            let sv = { let mut s = h.session.lock(); f(&mut s); s.summary_view() };
            self.persist_now(&h);
            self.emit(AgentEvent::SessionUpdated { session: sv.clone() });
            return Ok(sv);
        }
        let key = self.locate_key(id, root)?;
        let mut s = self.store.load(&key, id)?;
        f(&mut s);
        self.store.save_now(&self.ws_key_of(&s), &s)?;
        let sv = s.summary_view();
        self.emit(AgentEvent::SessionUpdated { session: sv.clone() });
        Ok(sv)
    }
    /// Workspace key holding `<id>.json`: the hinted root, then global (scratch and folderless threads), then every
    /// store. Session ids are unique across workspaces, so the answer never depends on which window is focused.
    fn locate_key(&self, id: &str, root: Option<&str>) -> Result<String> {
        if let Some(r) = root.filter(|r| !r.is_empty()) { let k = workspace_key(Some(Path::new(r))); if self.store.exists(&k, id) { return Ok(k); } }
        if self.store.exists("global", id) { return Ok("global".into()); }
        self.store.find_workspace_key(id).ok_or_else(|| CaretError::not_found(format!("session {id}")))
    }
    pub fn set_pinned(&self, id: &str, pinned: bool) -> Result<SessionSummary> { self.mutate_session(id, None, |s| { s.pinned = pinned; s.pinned_at = if pinned { Some(now_ms()) } else { None }; }) }
    pub fn set_archived(&self, id: &str, archived: bool) -> Result<SessionSummary> { self.mutate_session(id, None, |s| { s.archived = archived; s.archived_at = if archived { Some(now_ms()) } else { None }; }) }
    /// `None` (or a time in the past) un-snoozes.
    pub fn set_snoozed(&self, id: &str, until: Option<u64>) -> Result<SessionSummary> { let now = now_ms(); self.mutate_session(id, None, |s| { s.snoozed_until = until.filter(|t| *t > now); }) }
    pub fn set_settled(&self, id: &str, settled: bool) -> Result<SessionSummary> { self.mutate_session(id, None, |s| { s.settled = settled; }) }

    pub async fn delete_session(&self, id: &str) -> Result<()> {
        self.stop(id);
        let (worktree, branch, root, ws_key, scratch_dir) = match self.handle(id) {
            Ok(h) => { let s = h.session.lock(); (s.worktree_path.clone(), s.branch.clone(), s.root(), self.ws_key_of(&s), if s.scratch { Some(PathBuf::from(&s.workspace_root)) } else { None }) }
            // In no store at all: nothing on disk to remove; still tell the UI so a stale entry disappears.
            Err(_) => { self.sessions.remove(id); self.emit(AgentEvent::SessionDeleted { session_id: id.to_string() }); return Ok(()); }
        };
        if let (Some(wt), Some(root)) = (worktree, root) {
            let _ = tokio::process::Command::new("git").args(["worktree", "remove", "--force", &wt]).current_dir(&root).output().await;
            // Branch follows the worktree when the policy says so; `-d` keeps branches with unmerged commits.
            if let Some(b) = branch { if self.settings_for(Some(&root)).worktrees.delete_branch_with_worktree { let _ = tokio::process::Command::new("git").args(["branch", "-d", &b]).current_dir(&root).output().await; } }
        }
        // A deleted scratch thread takes its throwaway repository with it.
        if let Some(dir) = scratch_dir { if dir.starts_with(crate::ai::agent::scratch::scratch_root()) { let _ = std::fs::remove_dir_all(&dir); } }
        self.sessions.remove(id);
        self.store.delete(&ws_key, id)?;
        checkpoints::remove_session(&ws_key, id);
        self.emit(AgentEvent::SessionDeleted { session_id: id.to_string() });
        Ok(())
    }

    // ───────── run / queue / stop ─────────
    /// A handed-off thread is a historical record in Caret; new turns belong in T3.
    pub fn ensure_writable_session(h: &SessionHandle) -> Result<()> {
        if h.session.lock().origin.as_deref().is_some_and(|o| o.starts_with("t3:")) {
            return Err(CaretError::invalid("This thread was handed off to T3 Code. Continue it there or fork it in Caret."));
        }
        Ok(())
    }

    pub async fn submit(self: &Arc<Self>, req: SendMessageRequest) -> Result<()> {
        let h = self.handle(&req.session_id)?;
        Self::ensure_writable_session(&h)?;
        // New activity wakes a snoozed thread and re-opens a settled one.
        let woke = { let mut s = h.session.lock(); let w = s.snoozed_until.is_some() || s.settled; s.snoozed_until = None; s.settled = false; w };
        if woke { let sv = h.session.lock().summary_view(); self.emit(AgentEvent::SessionUpdated { session: sv }); }
        if h.is_running() {
            let q = QueuedMessage::from_request(req);
            let queued = { let mut s = h.session.lock(); s.queued.push(q); s.queued.clone() };
            self.emit(AgentEvent::Queue { session_id: h.id(), queued });
            self.persist(&h);
            return Ok(());
        }
        self.spawn_drive(h, req, None);
        Ok(())
    }
    /// Steer: hand a message to the running turn so the runner injects it before its next model round (instead of
    /// waiting for the turn to finish like `submit`). Not running: identical to `submit`.
    pub async fn steer(self: &Arc<Self>, req: SendMessageRequest) -> Result<()> {
        let h = self.handle(&req.session_id)?;
        Self::ensure_writable_session(&h)?;
        if h.is_running() {
            let pending = { let mut st = h.steer.lock(); st.push(QueuedMessage::from_request(req)); st.clone() };
            self.emit(AgentEvent::Steer { session_id: h.id(), pending });
            return Ok(());
        }
        self.spawn_drive(h, req, None);
        Ok(())
    }
    pub fn steer_pending(&self, h: &SessionHandle) -> bool { !h.steer.lock().is_empty() }
    /// Take every pending steer message (oldest first) and tell the UI the buffer is empty.
    pub fn take_steer(&self, h: &SessionHandle) -> Vec<QueuedMessage> {
        let items: Vec<QueuedMessage> = std::mem::take(&mut *h.steer.lock());
        if !items.is_empty() { self.emit(AgentEvent::Steer { session_id: h.id(), pending: vec![] }); }
        items
    }
    pub fn spawn_drive(self: &Arc<Self>, h: Arc<SessionHandle>, req: SendMessageRequest, mode_override: Option<ModeSpec>) {
        h.running.store(true, Ordering::SeqCst);
        let mgr = self.clone();
        tauri::async_runtime::spawn(async move {
            let mut next = Some(req);
            while let Some(r) = next.take() {
                let cancel = h.reset_token();
                if let Err(e) = crate::ai::agent::runner::run_turn(mgr.clone(), h.clone(), r, mode_override.clone(), cancel).await { tracing::warn!(error=%e, "turn failed"); }
                // Steer messages that arrived after the runner's last drain (or while the turn was failing) run next.
                let leftover = mgr.take_steer(&h);
                if !leftover.is_empty() { let mut s = h.session.lock(); for (i, q) in leftover.into_iter().enumerate() { s.queued.insert(i, q); } }
                // Dequeue next message unless cancelled explicitly with an empty queue.
                let q = { let mut s = h.session.lock(); if s.queued.is_empty() { None } else { Some(s.queued.remove(0)) } };
                if let Some(q) = q {
                    mgr.emit(AgentEvent::Queue { session_id: h.id(), queued: h.session.lock().queued.clone() });
                    next = Some({ let s = h.session.lock(); q.into_request(&s) });
                }
            }
            h.running.store(false, Ordering::SeqCst);
            mgr.set_status(&h, SessionStatus::Idle);
            mgr.persist_now(&h);
        });
    }
    pub fn stop(&self, id: &str) {
        if let Some(h) = self.get_loaded(id) { h.token().cancel(); }
        // Drop pending waiters for this session so the turn unblocks.
        self.approvals.retain(|_, _| true);
    }
    /// Edit a queued message in place (text and, optionally, context); the stored request is kept in sync so the item
    /// still runs with the model/thinking/agent it was submitted with.
    pub fn queue_update(&self, session_id: &str, queued_id: &str, text: String, context: Option<Vec<ContextItem>>) -> Result<Vec<QueuedMessage>> {
        let h = self.handle(session_id)?;
        let queued = {
            let mut s = h.session.lock();
            let item = s.queued.iter_mut().find(|q| q.id == queued_id).ok_or_else(|| CaretError::not_found("queued message"))?;
            item.text = text.clone();
            if let Some(c) = &context { item.context = c.clone(); }
            if let Some(r) = item.request.as_mut() { r.text = text; if let Some(c) = context { r.context = c; } }
            s.touch(); s.queued.clone()
        };
        self.emit(AgentEvent::Queue { session_id: session_id.to_string(), queued: queued.clone() }); self.persist(&h);
        Ok(queued)
    }
    /// Move a queued message to `index` (clamped); the queue drains in order.
    pub fn queue_move(&self, session_id: &str, queued_id: &str, index: usize) -> Result<Vec<QueuedMessage>> {
        let h = self.handle(session_id)?;
        let queued = {
            let mut s = h.session.lock();
            let from = s.queued.iter().position(|q| q.id == queued_id).ok_or_else(|| CaretError::not_found("queued message"))?;
            let item = s.queued.remove(from);
            let to = index.min(s.queued.len());
            s.queued.insert(to, item);
            s.touch(); s.queued.clone()
        };
        self.emit(AgentEvent::Queue { session_id: session_id.to_string(), queued: queued.clone() }); self.persist(&h);
        Ok(queued)
    }

    // ───────── approvals / questions ─────────
    pub async fn request_approval(&self, h: &SessionHandle, message_id: &str, req: ApprovalRequest, cancel: &CancellationToken) -> Result<ApprovalOption> {
        let (tx, rx) = oneshot::channel();
        self.approvals.insert(req.approval_id.clone(), tx);
        { let mut s = h.session.lock(); if let Some(call) = s.find_tool_mut(message_id, &req.tool_call_id) { call.status = ToolStatus::AwaitingApproval; call.approval = Some(req.clone()); let c = call.clone(); let sid = s.id.clone(); drop(s); self.emit(AgentEvent::ToolUpdate { session_id: sid, message_id: message_id.to_string(), call: c }); } }
        self.set_status(h, SessionStatus::AwaitingApproval);
        self.emit(AgentEvent::ApprovalRequest { session_id: h.id(), request: req.clone() });
        self.persist(h);
        let res = tokio::select! { r = rx => r.map_err(|_| CaretError::cancelled()), _ = cancel.cancelled() => { self.approvals.remove(&req.approval_id); Err(CaretError::cancelled()) } };
        self.set_status(h, SessionStatus::Running);
        res
    }
    pub fn resolve_approval(&self, approval_id: &str, option: ApprovalOption) -> Result<()> {
        let (_, tx) = self.approvals.remove(approval_id).ok_or_else(|| CaretError::not_found(format!("approval {approval_id}")))?;
        tx.send(option).map_err(|_| CaretError::internal("approval receiver dropped"))
    }
    pub async fn ask_question(&self, session_id: &str, message_id: &str, q: AgentQuestion, cancel: &CancellationToken) -> Result<String> {
        let h = self.handle(session_id)?;
        let (tx, rx) = oneshot::channel();
        self.questions.insert(q.question_id.clone(), tx);
        { let mut s = h.session.lock(); if let Some(m) = s.message_mut(message_id) { m.parts.push(MessagePart::Question { question: q.clone(), answer: None }); } }
        self.set_status(&h, SessionStatus::AwaitingInput);
        self.emit(AgentEvent::Question { session_id: session_id.to_string(), message_id: message_id.to_string(), question: q.clone() });
        self.persist(&h);
        let res = tokio::select! { r = rx => r.map_err(|_| CaretError::cancelled()), _ = cancel.cancelled() => { self.questions.remove(&q.question_id); Err(CaretError::cancelled()) } };
        if let Ok(ans) = &res { let mut s = h.session.lock(); if let Some(m) = s.message_mut(message_id) { for p in &mut m.parts { if let MessagePart::Question { question, answer } = p { if question.question_id == q.question_id { *answer = Some(ans.clone()); } } } } }
        self.set_status(&h, SessionStatus::Running);
        res
    }
    pub fn resolve_question(&self, question_id: &str, answer: String) -> Result<()> {
        let (_, tx) = self.questions.remove(question_id).ok_or_else(|| CaretError::not_found(format!("question {question_id}")))?;
        tx.send(answer).map_err(|_| CaretError::internal("question receiver dropped"))
    }

    // ───────── changes / checkpoints / todos / plans ─────────
    pub fn snapshot_before_write(&self, session_id: &str, turn_id: &str, abs: &Path, current: Option<&str>) {
        let Some(h) = self.get_loaded(session_id) else { return };
        let ws_key = { let s = h.session.lock(); self.ws_key_of(&s) };
        match checkpoints::snapshot(&ws_key, session_id, turn_id, abs, current) {
            Ok(true) => { let mut s = h.session.lock(); if let Some(cp) = s.checkpoints.iter_mut().find(|c| c.id == turn_id) { cp.files.push(abs.to_string_lossy().to_string()); } }
            Ok(false) => {}
            Err(e) => tracing::warn!(error=%e, "checkpoint snapshot failed"),
        }
    }
    pub fn add_change(&self, session_id: &str, mut change: PendingChange) -> FileChangeSummary {
        if change.before.as_ref().map(|b| b.len() > MAX_CHANGE_CONTENT).unwrap_or(false) { change.before = None; }
        if change.after.as_ref().map(|a| a.len() > MAX_CHANGE_CONTENT).unwrap_or(false) { change.after = None; }
        let summary = change.summary();
        let diff = if change.diff.len() < 200_000 { Some(change.diff.clone()) } else { None };
        if let Some(h) = self.get_loaded(session_id) { { let mut s = h.session.lock(); s.changes.push(change); s.touch(); } self.persist(&h); }
        self.emit(AgentEvent::FileChange { session_id: session_id.to_string(), change: summary.clone(), diff });
        summary
    }
    pub fn change_diff(&self, change_id: &str) -> Option<String> {
        for e in self.sessions.iter() { let s = e.value().session.lock(); if let Some(c) = s.changes.iter().find(|c| c.change_id == change_id) { return Some(c.diff.clone()); } }
        None
    }
    pub fn find_change(&self, change_id: &str) -> Option<PendingChange> {
        for e in self.sessions.iter() { let s = e.value().session.lock(); if let Some(c) = s.changes.iter().find(|c| c.change_id == change_id) { return Some(c.clone()); } }
        None
    }
    /// Accept (keep) pending changes. With auto-apply disabled, accepting writes `after` to disk.
    pub fn accept_changes(&self, session_id: &str, ids: Option<Vec<String>>) -> Result<()> {
        let h = self.handle(session_id)?;
        let auto = { let s = h.session.lock(); self.settings_for(s.root().as_deref()).agent.auto_apply_edits };
        let mut done = vec![];
        { let mut s = h.session.lock(); let cwd = s.cwd_path();
          let targets: Vec<usize> = s.changes.iter().enumerate().filter(|(_, c)| c.status == ChangeStatus::Pending && ids.as_ref().map(|v| v.contains(&c.change_id)).unwrap_or(true)).map(|(i, _)| i).collect();
          for i in targets {
              let c = &mut s.changes[i];
              if !auto { let abs = crate::paths::resolve(Some(&cwd), &c.path); match c.kind { ChangeKind::Delete => { let _ = std::fs::remove_file(&abs); } _ => { if let Some(a) = &c.after { if let Some(p) = abs.parent() { let _ = std::fs::create_dir_all(p); } let _ = std::fs::write(&abs, a); } } } }
              c.status = ChangeStatus::Accepted; c.before = None; c.after = None; done.push(c.change_id.clone());
          }
          s.touch(); }
        self.emit(AgentEvent::FileChangeStatus { session_id: session_id.to_string(), change_ids: done, status: ChangeStatus::Accepted });
        self.persist(&h);
        Ok(())
    }
    /// Reject pending changes: restores the pre-change content (earliest pending change per path wins).
    pub fn reject_changes(&self, session_id: &str, ids: Option<Vec<String>>) -> Result<()> {
        let h = self.handle(session_id)?;
        let auto = { let s = h.session.lock(); self.settings_for(s.root().as_deref()).agent.auto_apply_edits };
        let mut done = vec![];
        { let mut s = h.session.lock(); let cwd = s.cwd_path();
          let targets: Vec<usize> = s.changes.iter().enumerate().filter(|(_, c)| c.status == ChangeStatus::Pending && ids.as_ref().map(|v| v.contains(&c.change_id)).unwrap_or(true)).map(|(i, _)| i).collect();
          let mut restored_paths: std::collections::HashSet<String> = Default::default();
          for i in targets {
              let (path, kind, before, old_path) = { let c = &s.changes[i]; (c.path.clone(), c.kind, c.before.clone(), c.old_path.clone()) };
              if auto && restored_paths.insert(path.clone()) {
                  // earliest pending change for this path determines the restore content
                  let earliest = s.changes.iter().find(|c| c.path == path && c.status == ChangeStatus::Pending).map(|c| (c.kind, c.before.clone(), c.old_path.clone())).unwrap_or((kind, before, old_path));
                  let abs = crate::paths::resolve(Some(&cwd), &path);
                  match earliest { (ChangeKind::Create, _, _) => { let _ = std::fs::remove_file(&abs); }
                      (ChangeKind::Rename, b, Some(op)) => { let oa = crate::paths::resolve(Some(&cwd), &op); let _ = std::fs::rename(&abs, &oa).or_else(|_| b.map(|b| std::fs::write(&oa, b)).unwrap_or(Ok(()))); }
                      (_, Some(b), _) => { if let Some(p) = abs.parent() { let _ = std::fs::create_dir_all(p); } let _ = std::fs::write(&abs, b); }
                      _ => {} }
              }
              let c = &mut s.changes[i]; c.status = ChangeStatus::Rejected; c.before = None; c.after = None; done.push(c.change_id.clone());
          }
          s.touch(); }
        self.emit(AgentEvent::FileChangeStatus { session_id: session_id.to_string(), change_ids: done, status: ChangeStatus::Rejected });
        self.persist(&h);
        Ok(())
    }
    pub fn restore_checkpoint(&self, session_id: &str, checkpoint_id: &str) -> Result<Vec<String>> {
        let h = self.handle(session_id)?;
        if h.is_running() { return Err(CaretError::invalid("Stop the agent before restoring a checkpoint")); }
        let mut restored = vec![];
        { let mut s = h.session.lock(); let ws_key = self.ws_key_of(&s);
          let Some(idx) = s.checkpoints.iter().position(|c| c.id == checkpoint_id) else { return Err(CaretError::not_found(format!("checkpoint {checkpoint_id}"))) };
          let to_undo: Vec<Checkpoint> = s.checkpoints[idx..].iter().rev().cloned().collect();
          for cp in &to_undo { restored.extend(checkpoints::restore_turn(&ws_key, session_id, &cp.id)?); }
          let target = s.checkpoints[idx].clone();
          if let Some(mi) = s.messages.iter().position(|m| m.id == target.message_id) { s.messages.truncate(mi); }
          if let Some((_, len)) = s.transcript_marks.iter().find(|(t, _)| t == &target.id).cloned() { s.transcript.truncate(len); }
          let removed: std::collections::HashSet<String> = to_undo.iter().map(|c| c.id.clone()).collect();
          s.changes.retain(|c| c.turn_id.as_ref().map(|t| !removed.contains(t)).unwrap_or(true));
          s.transcript_marks.retain(|(t, _)| !removed.contains(t));
          s.checkpoints.truncate(idx);
          s.context_tokens = s.estimate_context_tokens();
          s.touch(); }
        self.persist_now(&h);
        self.emit(AgentEvent::SessionReset { session_id: session_id.to_string() });
        Ok(restored)
    }
    pub fn update_todos(&self, session_id: &str, items: Vec<TodoItem>, merge: bool) -> Vec<TodoItem> {
        let Some(h) = self.get_loaded(session_id) else { return items };
        let todos = { let mut s = h.session.lock(); if merge { for it in items { if let Some(e) = s.todos.iter_mut().find(|t| t.id == it.id) { *e = it; } else { s.todos.push(it); } } } else { s.todos = items; } s.touch(); s.todos.clone() };
        self.emit(AgentEvent::Todos { session_id: session_id.to_string(), todos: todos.clone() });
        self.persist(&h);
        todos
    }
    pub fn emit_plan(&self, session_id: &str, message_id: &str, path: &str, title: &str) {
        if let Some(h) = self.get_loaded(session_id) { let mut s = h.session.lock(); if let Some(m) = s.message_mut(message_id) { m.parts.push(MessagePart::Plan { path: path.to_string(), title: title.to_string() }); } }
        self.emit(AgentEvent::Plan { session_id: session_id.to_string(), path: path.to_string(), title: title.to_string() });
    }

    // ───────── file list cache ─────────
    pub async fn file_list(&self, cwd: &Path) -> Arc<Vec<String>> {
        // No workspace → cwd is the home dir: never walk it (privacy prompts + seconds of IO); offer no files instead.
        if crate::paths::is_broad_root(cwd) { return Arc::new(vec![]); }
        if let Some((p, t, v)) = self.file_cache.lock().as_ref() { if p == cwd && t.elapsed() < std::time::Duration::from_secs(15) { return v.clone(); } }
        let root = cwd.to_path_buf();
        let list = tokio::task::spawn_blocking(move || search_tools::list_files(&root, 30_000)).await.unwrap_or_default();
        let v = Arc::new(list);
        *self.file_cache.lock() = Some((cwd.to_path_buf(), Instant::now(), v.clone()));
        v
    }
    pub fn invalidate_file_cache(&self) { *self.file_cache.lock() = None; }

    // ───────── subagents ─────────
    pub async fn run_subagent(self: Arc<Self>, ctx: &ToolContext, description: &str, prompt: &str, name: Option<&str>, readonly: Option<bool>) -> Result<(String, String)> {
        let def = name.and_then(|n| subagents::get(ctx.root.as_deref(), n));
        if name.is_some() && def.is_none() { return Err(CaretError::not_found(format!("subagent '{}'", name.unwrap_or("")))); }
        let readonly = readonly.unwrap_or(def.as_ref().map(|d| d.readonly).unwrap_or(true));
        let tools = match &def { Some(d) if d.info.tools.as_ref().map(|t| !t.is_empty()).unwrap_or(false) => ToolFilter::Only { names: d.info.tools.clone().unwrap_or_default() }, _ if readonly => ToolFilter::Readonly, _ => ToolFilter::All };
        let instructions = def.as_ref().map(|d| d.system_prompt.clone()).unwrap_or_else(|| "You are a focused worker subagent. Complete exactly the delegated task using the tools available, then reply with a concise, information-dense report (findings with file paths and line numbers, what you changed, anything the parent agent must know). You cannot ask the user questions.".into());
        let mode = ModeSpec { id: "subagent".into(), name: def.as_ref().map(|d| d.info.name.clone()).unwrap_or_else(|| "Subagent".into()), description: description.into(), icon: None, instructions, tools, builtin: true, auto_run: None, model_id: def.as_ref().and_then(|d| d.info.model_id.clone()).or_else(|| ctx.settings.agent.subagent_model_id.clone()) };
        let child = self.create_session(ctx.root.clone(), Some("agent".into()), mode.model_id.clone().or_else(|| ctx.manager.get_loaded(&ctx.session_id).and_then(|h| h.session.lock().model_id.clone())), Some(format!("↳ {description}")), false, Some((&ctx.session_id, true))).await?;
        { let mut s = child.session.lock(); s.cwd = ctx.cwd.to_string_lossy().to_string(); }
        child.running.store(true, Ordering::SeqCst);
        let token = ctx.cancel.child_token();
        *child.cancel.lock() = token.clone();
        let req = SendMessageRequest { session_id: child.id(), text: prompt.to_string(), mode: "agent".into(), ..Default::default() };
        let res = crate::ai::agent::runner::run_turn(self.clone(), child.clone(), req, Some(mode), token).await;
        child.running.store(false, Ordering::SeqCst);
        self.set_status(&child, SessionStatus::Idle);
        self.persist_now(&child);
        let text = res?;
        Ok((child.id(), if text.trim().is_empty() { "(subagent produced no final text)".into() } else { text }))
    }
}

pub fn slugify(s: &str) -> String {
    let mut out: String = s.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while out.contains("--") { out = out.replace("--", "-"); }
    out.trim_matches('-').chars().take(32).collect()
}

#[cfg(test)]
mod handoff_guard_tests {
    use super::*;

    #[tokio::test]
    async fn handed_off_sessions_reject_submit_and_steer() {
        let ws = crate::ai::agent::testutil::temp_workspace();
        let mgr = Arc::new(AgentManager::new());
        let h = mgr.create_session(Some(ws.path().to_path_buf()), None, None, None, false, None).await.unwrap();
        assert!(AgentManager::ensure_writable_session(&h).is_ok());
        h.session.lock().origin = Some("t3-acp".into());
        assert!(AgentManager::ensure_writable_session(&h).is_ok());
        h.session.lock().origin = Some("t3:thread-123".into());
        let req = SendMessageRequest { session_id: h.id(), text: "one more turn".into(), mode: "agent".into(), ..Default::default() };
        assert!(mgr.submit(req.clone()).await.is_err());
        assert!(mgr.steer(req).await.is_err());
        assert!(!h.is_running());
        assert!(h.session.lock().messages.is_empty());
    }
}

/// Create a git worktree at `<worktrees.location>/<slug>` on a branch rendered from `worktrees.branchTemplate`.
/// Returns `(path, branch, base commit)`; the base lets cleanup tell "no commits" from "merged" later.
pub async fn create_worktree(root: &Path, cfg: &crate::core::settings::WorktreeSettings, title: &str, id: &str, model: Option<&str>) -> Result<(PathBuf, String, Option<String>)> {
    use crate::ai::agent::worktrees;
    let slug = worktrees::worktree_slug(title, id);
    let dir = worktrees::resolve_location(root, &cfg.location); std::fs::create_dir_all(&dir)?;
    // keep in-repo worktree folders out of git status
    if let Ok(rel) = dir.strip_prefix(root) {
        let rel = rel.to_string_lossy().trim_matches('/').to_string();
        if !rel.is_empty() {
            let exclude = root.join(".git").join("info").join("exclude");
            let line = format!("{rel}/");
            if let Ok(cur) = std::fs::read_to_string(&exclude) { if !cur.lines().any(|l| l.trim() == line) { let _ = std::fs::write(&exclude, format!("{cur}\n{line}\n")); } } else if root.join(".git").is_dir() { let _ = std::fs::create_dir_all(exclude.parent().unwrap()); let _ = std::fs::write(&exclude, format!("{line}\n")); }
        }
    }
    let path = dir.join(&slug);
    let mut branch = worktrees::render_branch_template(&cfg.branch_template, &slug, model, id, &worktrees::today());
    let mut out = worktree_add(root, &path, &branch).await?;
    if !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("already exists") {
        // Template without a unique placeholder (e.g. `{model}` alone): disambiguate with part of the id.
        branch = format!("{branch}-{}", &id[..4.min(id.len())]);
        out = worktree_add(root, &path, &branch).await?;
    }
    if !out.status.success() { return Err(CaretError::new("git", format!("git worktree add failed: {}", String::from_utf8_lossy(&out.stderr)))); }
    let base = tokio::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&path).output().await.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty());
    Ok((path, branch, base))
}

async fn worktree_add(root: &Path, path: &Path, branch: &str) -> Result<std::process::Output> {
    tokio::process::Command::new("git").args(["worktree", "add", "-b", branch, path.to_str().unwrap_or("")]).current_dir(root).output().await.map_err(|e| CaretError::io(format!("git: {e}")))
}
