//! T3 Code bridge (docs/T3.md). Two directions:
//!
//! * **Caret inside T3** — `caret acp` (see `acp::agent`) lets a T3 server spawn Caret's built-in agent as a
//!   provider, so those threads appear in T3's desktop/web/iPhone apps. That side needs no code here beyond
//!   reporting the binary path (`t3_status`).
//! * **T3 inside Caret** — this module connects Caret to a T3 server environment: it stores the scoped MCP
//!   token, writes the `t3` MCP server into the user's MCP config (so Caret's agent can launch/message T3
//!   threads with `t3_thread_*` tools), probes a local `t3` CLI, and hands a desktop thread off to T3 via
//!   `t3 thread start` with the budgeted conversation history as the first prompt.
use crate::ai::agent::handoff;
use crate::ai::agent::manager::AgentManager;
use crate::ai::agent::session::*;
use crate::core::settings::SettingsState;
use crate::error::{CaretError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::State;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct T3Status {
    /// A `t3` CLI was found on the (augmented) PATH or configured explicitly.
    pub installed: bool,
    pub binary: Option<String>,
    /// `t3 status --json` succeeded (a local server answered).
    pub running: bool,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub status: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub mcp_url: Option<String>,
    pub has_token: bool,
    /// What to register in T3 as a Local ACP command so Caret threads appear in T3's apps.
    pub caret_binary: Option<String>,
    pub caret_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct T3ConnectResult { pub name: String, pub url: String, pub snippet: String }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct T3HandoffResult { pub thread_id: String, pub session_id: String }

/// Stored in the user MCP config; resolved only when the T3 HTTP connection starts.
pub(crate) const T3_TOKEN_HEADER: &str = "Bearer ${caret:t3-token}";

fn resolve_binary(settings: &crate::core::settings::Settings) -> Option<PathBuf> {
    if let Some(p) = settings.t3.binary_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(crate::mcp::config::expand(p, None)));
    }
    crate::acp::process::resolve_command("t3")
}

async fn run_t3(bin: &Path, args: &[&str], cwd: &Path, timeout_secs: u64) -> Result<String> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args).current_dir(cwd).env("PATH", crate::acp::process::augmented_path()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await.map_err(|_| CaretError::provider(format!("`t3 {}` timed out after {timeout_secs}s", args.join(" "))))?.map_err(|e| CaretError::io(format!("run {}: {e}", bin.display())))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() { return Ok(stdout); }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail: String = stderr.chars().rev().take(600).collect::<String>().chars().rev().collect();
    let head: String = stdout.chars().take(300).collect();
    Err(CaretError::provider(format!("`t3 {}` failed: {}{}", args.iter().take(2).copied().collect::<Vec<_>>().join(" "), head, tail)))
}

/// Normalise a T3 MCP endpoint: trim, and append `/mcp` when a bare host/URL is pasted.
pub fn normalize_mcp_url(u: &str) -> Result<String> {
    let u = u.trim().trim_end_matches('/');
    if !(u.starts_with("http://") || u.starts_with("https://")) { return Err(CaretError::invalid("T3 MCP URL must start with http:// or https://")); }
    if u.ends_with("/mcp") { Ok(u.to_string()) } else { Ok(format!("{u}/mcp")) }
}

/// Whether a `t3 status --json` payload means a server is actually running. The command exits 0 with just
/// install/connect facts when nothing is serving (verified against t3 v0.1.16), so success alone is not enough:
/// a running server shows `service.installed == true` (the background service) or an explicit server/running flag.
pub fn status_is_running(v: &Value) -> bool {
    let truthy = |x: Option<&Value>| x.and_then(|x| x.as_bool()).unwrap_or(false);
    truthy(v.get("running"))
        || truthy(v.get("server").and_then(|s| s.get("running")))
        || truthy(v.get("service").and_then(|s| s.get("installed")))
}

/// Extract a thread id from `t3 thread start` output (JSON or a bare id line).
pub fn parse_thread_id(stdout: &str) -> Option<String> {
    fn find(v: &Value) -> Option<String> {
        match v {
            Value::Object(m) => {
                for k in ["threadId", "thread_id", "id"] { if let Some(s) = m.get(k).and_then(|x| x.as_str()).filter(|s| !s.is_empty()) { return Some(s.to_string()); } }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let t = stdout.trim();
    if t.is_empty() { return None; }
    if let Ok(v) = serde_json::from_str::<Value>(t) { if let Some(id) = find(&v) { return Some(id); } }
    // Last whitespace-free token on the last non-empty line (the plain-text id form).
    t.lines().rev().find(|l| !l.trim().is_empty()).and_then(|l| l.split_whitespace().last()).filter(|s| s.len() >= 4).map(|s| s.to_string())
}

#[tauri::command]
pub async fn t3_status(settings: State<'_, SettingsState>) -> Result<T3Status> {
    let eff = settings.effective();
    let binary = resolve_binary(&eff);
    let mut st = T3Status {
        installed: binary.is_some(),
        binary: binary.as_ref().map(|b| b.to_string_lossy().to_string()),
        running: false,
        detail: String::new(),
        status: None,
        mcp_url: eff.t3.mcp_url.clone(),
        has_token: settings.secret(&eff.t3.token_ref).is_some(),
        caret_binary: std::env::current_exe().ok().map(|p| p.to_string_lossy().to_string()),
        caret_command: "acp".into(),
    };
    match &binary {
        Some(bin) => {
            match run_t3(bin, &["status", "--json"], &crate::paths::home_dir(), 8).await {
                Ok(out) => {
                    st.status = serde_json::from_str(&out).ok();
                    st.running = st.status.as_ref().map(status_is_running).unwrap_or(false);
                    st.detail = if st.running { "T3 server reachable on this machine".into() } else { "t3 CLI found, but no T3 server is running yet (start one with `t3 up` or `t3 serve`)".into() };
                }
                Err(e) => { st.detail = format!("Found {} but `t3 status --json` failed: {}", bin.display(), e.message); }
            }
        }
        None => { st.detail = "No `t3` CLI found. Install T3 Code (https://t3.codes) or set its path in Settings → MCP → T3 Code.".into(); }
    }
    Ok(st)
}

/// Store the scoped T3 MCP token (`t3 auth session issue --scope …` on the T3 host) in secrets.json.
#[tauri::command]
pub async fn t3_set_token(settings: State<'_, SettingsState>, mcp: State<'_, crate::mcp::manager::McpManager>, token: String) -> Result<()> {
    let eff = settings.effective();
    let token = token.trim();
    settings.set_secret(&eff.t3.token_ref, token)?;
    // The MCP client reads its Authorization header from mcp.json. Keep that copy in sync when a
    // connected user replaces or removes the token, without connecting a server they have not set up yet.
    if let Some(existing) = crate::mcp::config::load_user(false).into_iter().find(|s| s.id == "user:t3") {
        if let Some(url) = existing.url.as_deref().or(eff.t3.mcp_url.as_deref()) {
            let next = t3_mcp_config(url, !token.is_empty());
            let same_connection_config = existing.url == next.url && existing.headers == next.headers;
            save_t3_mcp_server(url, !token.is_empty())?;
            mcp.inner.reload_user().await;
            // A rotated token keeps the same config placeholder, so reconcile alone cannot see it changed.
            if same_connection_config { mcp.inner.restart(None, "user:t3").await?; }
        }
    }
    Ok(())
}

fn t3_mcp_config(url: &str, has_token: bool) -> crate::mcp::config::McpServerConfig {
    let headers = has_token.then(|| BTreeMap::from([("Authorization".to_string(), T3_TOKEN_HEADER.to_string())]));
    crate::mcp::config::McpServerConfig {
        id: "user:t3".into(), name: "t3".into(), transport: crate::mcp::config::McpTransport::Http,
        command: None, args: None, env: None, url: Some(url.to_string()),
        headers, enabled: true, cwd: None, source: "user".into(), disabled_tools: None,
    }
}

fn save_t3_mcp_server(url: &str, has_token: bool) -> Result<()> {
    crate::mcp::config::save_server("user", None, &t3_mcp_config(url, has_token))?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(crate::paths::config_dir().join("mcp.json"), std::fs::Permissions::from_mode(0o600))?; }
    Ok(())
}

fn public_mcp_snippet(url: &str, has_token: bool) -> String {
    let mut server = json!({ "url": url });
    if has_token { server["headers"] = json!({ "Authorization": "Bearer <your-scoped-token>" }); }
    serde_json::to_string_pretty(&json!({ "mcpServers": { "t3": server } })).unwrap_or_default()
}

/// Point Caret's MCP client at a T3 server: remember the URL in settings and upsert the `t3` server
/// (streamable HTTP, Bearer header when a token is stored) in the user MCP config. Returns the snippet
/// to paste into other clients as well.
#[tauri::command]
pub async fn t3_connect_mcp(settings: State<'_, SettingsState>, mcp: State<'_, crate::mcp::manager::McpManager>, url: String) -> Result<T3ConnectResult> {
    let url = normalize_mcp_url(&url)?;
    let eff = settings.effective();
    let token = settings.secret(&eff.t3.token_ref);
    settings.patch(&json!({ "t3": { "enabled": true, "mcpUrl": url } }), "user")?;
    save_t3_mcp_server(&url, token.is_some())?;
    mcp.inner.reload_user().await;
    let snippet = public_mcp_snippet(&url, token.is_some());
    Ok(T3ConnectResult { name: "t3".into(), url, snippet })
}

/// Hand a desktop thread off to T3 Code: start a T3 thread (provider `caret` by default — the ACP provider
/// registered in T3, see docs/T3.md) whose first prompt is the budgeted conversation history, then mark the
/// local thread read-only with a divider naming the T3 thread. The T3 thread is reachable from T3's
/// desktop/web/iPhone apps; the local thread stops so the two never run the same turn twice.
#[tauri::command]
pub async fn t3_handoff_thread(mgr: State<'_, Arc<AgentManager>>, settings: State<'_, SettingsState>, session_id: String, provider_id: Option<String>) -> Result<T3HandoffResult> {
    let h = mgr.handle(&session_id)?;
    AgentManager::ensure_writable_session(&h)?;
    if h.is_running() { return Err(CaretError::invalid("Stop the running turn before handing this thread off to T3 Code")); }
    let eff = settings.effective();
    let bin = resolve_binary(&eff).ok_or_else(|| CaretError::config("No `t3` CLI found. Install T3 Code or set its path in Settings → MCP → T3 Code"))?;
    let (cwd, prompt) = {
        let s = h.session.lock();
        let plan = handoff::plan_handoff(&s.messages, eff.chat.handoff_budget_tokens.max(1000) as usize);
        let history = handoff::history_block(&plan, s.summary.as_deref()).unwrap_or_default();
        let cwd = s.cwd_path();
        let prompt = format!("{history}\n\nContinue this conversation from where it left off, working in this folder. The previous thread in Caret is now read-only.")
            .trim().to_string();
        (cwd, if prompt.is_empty() { "Continue.".into() } else { prompt })
    };
    // `t3 thread start --provider` takes a T3 provider *instance id* and must come with `--model`; without it T3 uses
    // the project's default model, which is the right default for a handoff out of Caret.
    let clean = |s: Option<&str>| s.map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
    let provider = clean(provider_id.as_deref()).or_else(|| clean(eff.t3.handoff_provider.as_deref()));
    let model = clean(eff.t3.handoff_model.as_deref());
    let (Some(provider), Some(model)) = (provider, model) else {
        return Err(CaretError::config("Set a handoff provider and model first: Settings → MCP → T3 Code → Handoff provider / Handoff model (e.g. claudeAgent_build_agent and claude-sonnet-5-5). `t3 thread start` needs both because the T3 project has no default model."));
    };
    // Hold the Caret thread while the CLI starts the remote one. Otherwise it can receive a new
    // local turn during a slow network call, before the final T3 thread id is known.
    let previous_origin = {
        let mut s = h.session.lock();
        if s.origin.as_deref().is_some_and(|o| o.starts_with("t3:")) { return Err(CaretError::invalid("This thread is already being handed off to T3 Code")); }
        if h.is_running() { return Err(CaretError::invalid("The agent started while preparing the handoff; stop it and try again")); }
        s.origin.replace("t3:pending".into())
    };
    mgr.emit(AgentEvent::SessionReset { session_id: session_id.clone() });
    let cwd_s = cwd.to_string_lossy().to_string();
    let mut args: Vec<&str> = vec!["thread", "start", &cwd_s, &prompt];
    args.extend(["--provider", provider.as_str(), "--model", model.as_str()]);
    args.push("--json");
    let started = run_t3(&bin, &args, &cwd, 180).await
        .and_then(|stdout| parse_thread_id(&stdout).ok_or_else(|| CaretError::provider(format!("could not read the T3 thread id from: {}", stdout.chars().take(300).collect::<String>()))));
    let thread_id = match started {
        Ok(id) => id,
        Err(e) => {
            h.session.lock().origin = previous_origin;
            mgr.emit(AgentEvent::SessionReset { session_id: session_id.clone() });
            return Err(e);
        }
    };
    {
        let mut s = h.session.lock();
        s.origin = Some(format!("t3:{thread_id}"));
        let mut note = ChatMessage::new(MessageRole::System);
        note.parts.push(MessagePart::Text { text: format!("Handed off to T3 Code thread {thread_id}. This thread is read-only now — continue in T3 (desktop, web or iPhone).") });
        s.messages.push(note);
        s.touch();
    }
    mgr.persist_now(&h);
    mgr.emit(AgentEvent::SessionUpdated { session: h.session.lock().summary_view() });
    mgr.emit(AgentEvent::SessionReset { session_id: session_id.clone() });
    Ok(T3HandoffResult { thread_id, session_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_token_rotation_and_public_snippet() {
        let url = "https://host.example/mcp";
        let stored = t3_mcp_config(url, true);
        assert_eq!(stored.headers.as_ref().unwrap().get("Authorization").unwrap(), T3_TOKEN_HEADER);
        assert!(t3_mcp_config(url, false).headers.is_none());
        let snippet = public_mcp_snippet(url, true);
        assert!(snippet.contains("<your-scoped-token>"));
        assert!(!snippet.contains(T3_TOKEN_HEADER));
    }

    #[test]
    fn mcp_url_normalization() {
        assert_eq!(normalize_mcp_url("https://host.example").unwrap(), "https://host.example/mcp");
        assert_eq!(normalize_mcp_url("https://host.example/").unwrap(), "https://host.example/mcp");
        assert_eq!(normalize_mcp_url("https://host.example/mcp").unwrap(), "https://host.example/mcp");
        assert!(normalize_mcp_url("host.example").is_err());
    }

    #[test]
    fn status_running_detection() {
        // Real `t3 status --json` (v0.1.16) with no server running: exit 0, service.installed false.
        let idle: Value = serde_json::json!({ "service": { "supported": true, "installed": false, "installedVersion": null }, "connect": { "enabled": true }, "lan": { "enabled": false } });
        assert!(!status_is_running(&idle));
        let running: Value = serde_json::json!({ "service": { "installed": true } });
        assert!(status_is_running(&running));
        assert!(status_is_running(&serde_json::json!({ "running": true })));
        assert!(!status_is_running(&Value::Null));
    }

    #[test]
    fn thread_id_parsing() {
        assert_eq!(parse_thread_id("{\"threadId\":\"abc-123\"}").unwrap(), "abc-123");
        assert_eq!(parse_thread_id("{\"thread\":{\"id\":\"x1\"}}").unwrap(), "x1");
        assert_eq!(parse_thread_id("started thread-42\n").unwrap(), "thread-42");
        assert_eq!(parse_thread_id("  \n"), None);
    }
}
