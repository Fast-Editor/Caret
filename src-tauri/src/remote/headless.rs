//! Headless `caret serve --headless`: the remote server with **no desktop webview**.
//!
//! Instead of relaying invokes to the desktop executor (`remoteExecutor.ts`), the hub dispatches them to a
//! [`DirectExecutor`] in this process ([`HeadlessExecutor`]) which runs the same core logic directly against
//! `SettingsState`, `AgentManager`, the fs/git sync helpers and the session store. The process needs no window,
//! no WebKit and no Tauri runtime, so it can run under launchd/systemd or over SSH on a headless host.
//!
//! Scope (v1, deliberately honest): app/settings/workspace/fs/git/chat commands, PR create/view/watch, and the
//! `plugin:event|listen` surface for the events this process emits (settings/git/fs/workspace changed).
//! Everything that fundamentally needs the desktop app — terminals (PTY state lives in the GUI process),
//! LSP, the codebase index, MCP servers, the browser tool, debugger, external (ACP) agents, usage ledger and
//! window/dialog commands — answers with a `not_available_headless` error instead of silently failing. Run the
//! GUI with `caret serve` (hidden window allowed) when you need those.
//!
//! One workspace root serves every client (like the window-relayed mode, where all browsers share the desktop's
//! folder). Pairing/tokens are the same `pairing.rs`/`devices.json` machinery as the GUI server.
use super::pairing::{DeviceStore, Pairing};
use super::relay::{DirectExecutor, Hub};
use super::server::{AssetSource, Deps, RemoteServer};
use super::{ServeArgs, RemoteStatus};
use crate::ai::agent::context::{self, ContextEnv};
use crate::ai::agent::manager::AgentManager;
use crate::ai::agent::modes::{self, ToolFilter};
use crate::ai::agent::session::*;
use crate::core::fs::{decode_bytes, fuzzy_match, mtime_ms, read_dir_impl, write_atomic, FileContent, FileKind, FileStat, ImageData, QuickOpenResult, WriteResult};
use crate::core::git::{self, PrWatchState};
use crate::core::settings::SettingsState;
use crate::core::workspace::{info_for, load_recent, save_recent, touch_recent};
use crate::error::{CaretError, Result};
use crate::events;
use dashmap::DashMap;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const NET_TIMEOUT: Duration = Duration::from_secs(120);
const BLOCKED: &[&str] = &["remote_executor_secret", "remote_revoke_device", "remote_pairing_code", "remote_set_enabled", "remote_restart"];

fn not_available(cmd: &str) -> CaretError {
    CaretError::new("not_available_headless", format!("`{cmd}` needs the desktop app and is not available in headless `caret serve` (see docs/REMOTE.md)"))
}
fn arg_req<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T> {
    args.get(key).cloned().ok_or_else(|| CaretError::invalid(format!("missing arg {key}"))).and_then(|v| serde_json::from_value(v).map_err(|e| CaretError::invalid(format!("bad arg {key}: {e}"))))
}
fn arg_opt<T: DeserializeOwned>(args: &Value, key: &str) -> Option<T> {
    args.get(key).and_then(|v| if v.is_null() { None } else { serde_json::from_value(v.clone()).ok() })
}
fn arg_str(args: &Value, key: &str) -> String { args.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string() }
fn ok<T: serde::Serialize>(v: T) -> Result<Value> { Ok(serde_json::to_value(v)?) }
fn null() -> Result<Value> { Ok(Value::Null) }

/// Parse a `"__CHANNEL__:<id>"` placeholder (what the shim puts in invoke args for a Tauri Channel).
pub fn parse_channel(v: Option<&Value>) -> Option<u64> {
    v.and_then(|v| v.as_str()).and_then(|s| s.strip_prefix("__CHANNEL__:")).and_then(|n| n.parse().ok())
}

struct Listener { client: u64, event: String, handler: u64 }

#[derive(Clone)]
pub struct HeadlessExecutor {
    settings: Arc<SettingsState>,
    mgr: Arc<AgentManager>,
    devices: Arc<DeviceStore>,
    watches: Arc<PrWatchState>,
    root: Arc<Mutex<Option<PathBuf>>>,
    listeners: Arc<DashMap<u64, Listener>>,
    next_listener: Arc<AtomicU64>,
    addr: Arc<Mutex<(String, u16)>>,
}

impl HeadlessExecutor {
    pub fn new(mgr: Arc<AgentManager>, settings: Arc<SettingsState>, devices: Arc<DeviceStore>) -> Arc<Self> {
        Arc::new(Self {
            settings, mgr, devices,
            watches: Arc::new(PrWatchState::default()),
            root: Arc::new(Mutex::new(None)),
            listeners: Arc::new(DashMap::new()),
            next_listener: Arc::new(AtomicU64::new(1)),
            addr: Arc::new(Mutex::new(("127.0.0.1".into(), 17430))),
        })
    }
    pub fn set_addr(&self, host: String, port: u16) { *self.addr.lock() = (host, port); }
    pub fn set_root(&self, root: Option<PathBuf>) {
        *self.root.lock() = root.clone();
        self.settings.set_workspace(root.as_deref());
        self.mgr.set_fallback_root(root);
    }
    fn root(&self) -> Option<PathBuf> { self.root.lock().clone() }
    fn require_root(&self) -> Result<PathBuf> { self.root().ok_or_else(CaretError::no_workspace) }
    fn resolve(&self, path: &str) -> PathBuf { crate::paths::resolve(self.root().as_deref(), path) }

    fn notify_event(&self, hub: &Hub, event: &str, payload: Value) {
        let matching: Vec<(u64, u64, u64)> = self.listeners.iter().filter(|e| e.value().event == event).map(|e| (*e.key(), e.value().client, e.value().handler)).collect();
        for (id, client, handler) in matching {
            let frame = json!({ "t": "cb", "callback": handler, "payload": { "event": event, "id": id, "payload": payload } });
            if !hub.send_frame(client, frame) { self.listeners.remove(&id); }
        }
    }
    fn git_changed(&self, hub: &Hub) { self.notify_event(hub, events::GIT_CHANGED, Value::Null); }
    fn fs_changed(&self, hub: &Hub, path: &str) { self.notify_event(hub, events::FS_CHANGED, json!({ "path": path })); }

    async fn dispatch(&self, hub: &Hub, client: u64, cmd: &str, args: &Value) -> Result<Value> {
        if BLOCKED.contains(&cmd) {
            return Err(CaretError::denied(format!("{cmd} is not available in a remote session")));
        }
        match cmd {
            // ── app ──
            "app_info" => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"), "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                "configDir": crate::paths::config_dir().to_string_lossy(), "dataDir": crate::paths::config_dir().to_string_lossy(),
                "webview": "headless", "debug": cfg!(debug_assertions), "homeDir": crate::paths::home_dir().to_string_lossy(),
            })),
            "remote_is_serving" => Ok(json!(true)),
            "remote_status" => {
                let (host, port) = self.addr.lock().clone();
                ok(RemoteStatus { enabled: true, running: true, serving: true, host: host.clone(), port, urls: super::server::urls_for(&host, port), devices: self.devices.list(), executor_connected: true, clients: hub.client_count(), error: None })
            }
            // ── settings ──
            "settings_get" => ok(self.settings.scopes()),
            "settings_update" => {
                let patch: Value = arg_req(args, "patch")?;
                let s = self.settings.patch(&patch, arg_str(args, "scope").as_str()).or_else(|_| self.settings.patch(&patch, "user"))?;
                self.notify_event(hub, events::SETTINGS_CHANGED, serde_json::to_value(&s).unwrap_or(Value::Null));
                ok(s)
            }
            "settings_reset" => {
                let scope = arg_str(args, "scope");
                let s = self.settings.reset(if scope.is_empty() { "user" } else { &scope })?;
                self.notify_event(hub, events::SETTINGS_CHANGED, serde_json::to_value(&s).unwrap_or(Value::Null));
                ok(s)
            }
            "settings_set_secret" => { self.settings.set_secret(&arg_str(args, "id"), &arg_str(args, "value"))?; null() }
            "settings_delete_secret" => { self.settings.set_secret(&arg_str(args, "id"), "")?; null() }
            "settings_list_secrets" => ok(self.settings.list_secrets()),
            "settings_import_env_keys" => ok(self.settings.import_env_keys()?),
            "settings_path" => {
                let scope = arg_str(args, "scope");
                let p = match scope.as_str() {
                    "workspace" => {
                        let r = self.require_root()?;
                        let p = r.join(".caret/settings.json");
                        if !p.exists() { if let Some(d) = p.parent() { std::fs::create_dir_all(d)?; } std::fs::write(&p, "{}\n")?; }
                        p
                    }
                    "keybindings" => crate::paths::config_dir().join("keybindings.json"),
                    _ => crate::paths::config_dir().join("settings.json"),
                };
                ok(p.to_string_lossy().to_string())
            }
            // ── workspace ──
            "workspace_open" => {
                let path = arg_str(args, "path");
                let root = std::fs::canonicalize(&path).map_err(|_| CaretError::not_found(format!("Folder {path}")))?;
                if !root.is_dir() { return Err(CaretError::invalid(format!("{} is not a directory", root.display()))); }
                self.set_root(Some(root.clone()));
                touch_recent(&root);
                let info = info_for(&root);
                self.notify_event(hub, events::WORKSPACE_CHANGED, serde_json::to_value(&info).unwrap_or(Value::Null));
                ok(info)
            }
            "workspace_current" => ok(self.root().map(|r| info_for(&r))),
            "workspace_close" => { self.set_root(None); null() }
            "workspace_recent" => ok(load_recent()),
            "workspace_remove_recent" => {
                let path = arg_str(args, "path");
                let mut v = load_recent(); v.retain(|r| r.path != path); save_recent(&v); null()
            }
            "workspace_ensure_project_dir" => {
                let root = self.require_root()?;
                let dir = root.join(".caret");
                std::fs::create_dir_all(dir.join("rules"))?;
                ok(dir.to_string_lossy().to_string())
            }
            // ── events (plugin:event|listen/unlisten from the shim) ──
            "plugin:event|listen" => {
                let event = arg_str(args, "event");
                let handler = args.get("handler").and_then(|v| v.as_u64()).ok_or_else(|| CaretError::invalid("listen needs event and handler"))?;
                if event.is_empty() { return Err(CaretError::invalid("listen needs event and handler")); }
                let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
                self.listeners.insert(id, Listener { client, event, handler });
                ok(id)
            }
            "plugin:event|unlisten" => {
                if let Some(id) = args.get("eventId").and_then(|v| v.as_u64()) { self.listeners.remove(&id); }
                null()
            }
            _ if cmd.starts_with("fs_") => self.dispatch_fs(hub, cmd, args).await,
            _ if cmd.starts_with("git_") => self.dispatch_git(hub, cmd, args).await,
            _ if cmd.starts_with("chat_") => self.dispatch_chat(hub, client, cmd, args).await,
            _ => Err(not_available(cmd)),
        }
    }

    async fn dispatch_fs(&self, hub: &Hub, cmd: &str, args: &Value) -> Result<Value> {
        let root = self.root();
        match cmd {
            "fs_read_dir" => {
                let dir = self.resolve(&arg_str(args, "path"));
                let global = self.settings.effective().general.global_ignore;
                let show_hidden = arg_opt::<bool>(args, "showHidden").unwrap_or(true);
                git::blocking(move || read_dir_impl(&dir, root.as_deref(), &global, show_hidden)).await.and_then(ok)
            }
            "fs_read_file" => {
                let p = self.resolve(&arg_str(args, "path"));
                let cap = arg_opt::<u64>(args, "maxBytes").unwrap_or(20 * 1024 * 1024);
                git::blocking(move || {
                    let md = std::fs::metadata(&p)?;
                    if md.is_dir() { return Err(CaretError::invalid(format!("{} is a directory", p.display()))); }
                    let size = md.len();
                    let mut buf = Vec::with_capacity(size.min(cap) as usize);
                    std::fs::File::open(&p)?.take(size.min(cap)).read_to_end(&mut buf)?;
                    let (content, encoding, is_binary) = decode_bytes(&buf);
                    let line_ending = detect_line_ending(&content);
                    Ok(FileContent { path: p.to_string_lossy().to_string(), content, encoding, size, mtime: mtime_ms(&md), truncated: size > cap, is_binary, line_ending, readonly: md.permissions().readonly() })
                }).await.and_then(ok)
            }
            "fs_write_file" => {
                let p = self.resolve(&arg_str(args, "path"));
                let content = arg_str(args, "content");
                let create_dirs = arg_opt::<bool>(args, "createDirs").unwrap_or(true);
                let line_ending = arg_str(args, "lineEnding");
                let r = git::blocking(move || {
                    if create_dirs { if let Some(parent) = p.parent() { std::fs::create_dir_all(parent)?; } }
                    let bytes: Vec<u8> = match line_ending.as_str() {
                        "crlf" => content.replace("\r\n", "\n").replace('\n', "\r\n").into_bytes(),
                        "lf" => content.replace("\r\n", "\n").into_bytes(),
                        _ => content.into_bytes(),
                    };
                    write_atomic(&p, &bytes)?;
                    let md = std::fs::metadata(&p)?;
                    Ok(WriteResult { path: p.to_string_lossy().to_string(), mtime: mtime_ms(&md), size: md.len() })
                }).await?;
                self.fs_changed(hub, &r.path);
                ok(r)
            }
            "fs_stat" => {
                let p = self.resolve(&arg_str(args, "path"));
                let p = std::fs::canonicalize(&p).unwrap_or(p);
                match std::fs::metadata(&p) {
                    Ok(md) => ok(FileStat { path: p.to_string_lossy().to_string(), kind: kind_of(&md), size: md.len(), mtime: mtime_ms(&md), readonly: md.permissions().readonly(), exists: true }),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => ok(FileStat { path: p.to_string_lossy().to_string(), kind: FileKind::Other, size: 0, mtime: 0, readonly: false, exists: false }),
                    Err(e) => Err(e.into()),
                }
            }
            "fs_exists" => Ok(json!(self.resolve(&arg_str(args, "path")).exists())),
            "fs_create" => {
                let p = self.resolve(&arg_str(args, "path"));
                if arg_str(args, "kind") == "dir" { std::fs::create_dir_all(&p)?; }
                else {
                    if let Some(parent) = p.parent() { std::fs::create_dir_all(parent)?; }
                    std::fs::OpenOptions::new().write(true).create_new(true).open(&p).map_err(|e| if e.kind() == std::io::ErrorKind::AlreadyExists { CaretError::new("already_exists", format!("{} already exists", p.display())) } else { CaretError::from(e) })?;
                }
                self.fs_changed(hub, &p.to_string_lossy());
                null()
            }
            "fs_rename" => {
                let f = self.resolve(&arg_str(args, "from"));
                let t = self.resolve(&arg_str(args, "to"));
                if t.exists() && f != t { return Err(CaretError::new("already_exists", format!("{} already exists", t.display()))); }
                if let Some(parent) = t.parent() { std::fs::create_dir_all(parent)?; }
                std::fs::rename(&f, &t)?;
                self.fs_changed(hub, &t.to_string_lossy());
                null()
            }
            "fs_delete" => {
                let paths: Vec<PathBuf> = arg_req::<Vec<String>>(args, "paths")?.iter().map(|p| self.resolve(p)).collect();
                let notify_paths = paths.clone();
                let use_trash = arg_opt::<bool>(args, "trash").unwrap_or(true);
                git::blocking(move || {
                    if use_trash {
                        if let Err(e) = trash::delete_all(&paths) {
                            tracing::warn!(error = %e, "trash failed; falling back to permanent delete");
                            for p in &paths { remove_permanently(p)?; }
                        }
                    } else { for p in &paths { remove_permanently(p)?; } }
                    Ok(())
                }).await?;
                for p in &notify_paths { self.fs_changed(hub, &p.to_string_lossy()); }
                null()
            }
            "fs_copy" | "fs_move" => {
                let f = self.resolve(&arg_str(args, "from"));
                let t = self.resolve(&arg_str(args, "to"));
                if t.exists() { return Err(CaretError::new("already_exists", format!("{} already exists", t.display()))); }
                let is_move = cmd == "fs_move";
                let t_string = t.to_string_lossy().to_string();
                git::blocking(move || {
                    if is_move {
                        if let Some(parent) = t.parent() { std::fs::create_dir_all(parent)?; }
                        if std::fs::rename(&f, &t).is_err() { copy_recursive(&f, &t)?; remove_permanently(&f)?; }
                    } else { copy_recursive(&f, &t)?; }
                    Ok(())
                }).await?;
                self.fs_changed(hub, &t_string);
                null()
            }
            "fs_read_image" => {
                let p = self.resolve(&arg_str(args, "path"));
                git::blocking(move || {
                    let md = std::fs::metadata(&p)?;
                    if md.len() > 50 * 1024 * 1024 { return Err(CaretError::invalid("image larger than 50 MiB")); }
                    let bytes = std::fs::read(&p)?;
                    let mime = mime_guess::from_path(&p).first_or_octet_stream().essence_str().to_string();
                    Ok(ImageData { data_base64: { use base64::Engine as _; base64::engine::general_purpose::STANDARD.encode(bytes) }, mime })
                }).await.and_then(ok)
            }
            "fs_list_files" => {
                let root = self.require_root()?;
                let limit = arg_opt::<usize>(args, "limit");
                let files = self.mgr.file_list(&root).await;
                let out: Vec<String> = limit.map(|l| files.iter().take(l).cloned().collect()).unwrap_or_else(|| files.as_ref().clone());
                ok(out)
            }
            "fs_quick_open" => {
                let root = self.require_root()?;
                let query: Vec<char> = arg_str(args, "query").to_lowercase().chars().collect();
                let limit = arg_opt::<usize>(args, "limit").unwrap_or(50);
                let files = self.mgr.file_list(&root).await;
                let mut scored: Vec<QuickOpenResult> = files.iter().filter_map(|rel| {
                    let cand: Vec<char> = rel.to_lowercase().chars().collect();
                    let (score, indices) = fuzzy_match(&query, rel, &cand)?;
                    Some(QuickOpenResult { path: root.join(rel).to_string_lossy().to_string(), rel_path: rel.clone(), score, indices: Some(indices), ignored: false })
                }).collect();
                scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.rel_path.len().cmp(&b.rel_path.len())));
                scored.truncate(limit);
                ok(scored)
            }
            "fs_index_status" => Ok(json!({ "ready": false, "entries": 0, "partial": true })),
            _ => Err(not_available(cmd)),
        }
    }

    async fn dispatch_git(&self, hub: &Hub, cmd: &str, args: &Value) -> Result<Value> {
        let root = self.require_root()?;
        let changed = |exec: &Self, hub: &Hub| exec.git_changed(hub);
        match cmd {
            "git_status" => git::blocking(move || git::status_sync(&root)).await.and_then(ok),
            "git_diff" => {
                let path = arg_opt::<String>(args, "path");
                let staged = arg_opt::<bool>(args, "staged").unwrap_or(false);
                let base = arg_opt::<String>(args, "base");
                git::blocking(move || git::diff_sync(&root, path.as_deref(), staged, base.as_deref())).await.and_then(|s| ok(s))
            }
            "git_diff_stat" => {
                let base = arg_opt::<String>(args, "base");
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let mut opts = git2::DiffOptions::new();
                    opts.include_untracked(true).recurse_untracked_dirs(true).show_untracked_content(true);
                    let tree = match base.as_deref() { Some(b) => Some(repo.revparse_single(b)?.peel_to_tree()?), None => git::head_commit(&repo).and_then(|c| c.tree().ok()) };
                    let diff = repo.diff_tree_to_workdir_with_index(tree.as_ref(), Some(&mut opts))?;
                    let s = diff.stats()?;
                    Ok(git::GitDiffStat { files: s.files_changed(), additions: s.insertions(), deletions: s.deletions() })
                }).await.and_then(ok)
            }
            "git_stage" => { let p: Vec<String> = arg_req(args, "paths")?; git::blocking(move || git::stage_sync(&root, &p)).await?; changed(self, hub); null() }
            "git_unstage" => { let p: Vec<String> = arg_req(args, "paths")?; git::blocking(move || git::unstage_sync(&root, Some(&p))).await?; changed(self, hub); null() }
            "git_stage_all" => { git::blocking(move || git::stage_sync(&root, &[".".to_string()])).await?; changed(self, hub); null() }
            "git_unstage_all" => { git::blocking(move || git::unstage_sync(&root, None)).await?; changed(self, hub); null() }
            "git_discard" => {
                let paths: Vec<String> = arg_req(args, "paths")?;
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let wd = git::workdir(&repo);
                    let st = git::status_sync(&root)?;
                    let untracked: std::collections::HashSet<String> = st.untracked.iter().map(|c| c.path.clone()).collect();
                    for p in &paths {
                        let r = git::rel(&repo, p);
                        let a = wd.join(&r);
                        if untracked.contains(&a.to_string_lossy().to_string()) || untracked.contains(p) {
                            if a.is_dir() { std::fs::remove_dir_all(&a)?; } else if a.exists() { std::fs::remove_file(&a)?; }
                        } else {
                            let mut cb = git2::build::CheckoutBuilder::new();
                            cb.force().remove_untracked(false).path(&r);
                            repo.checkout_index(None, Some(&mut cb))?;
                        }
                    }
                    Ok(())
                }).await?;
                changed(self, hub); null()
            }
            "git_commit" => {
                let msg = arg_str(args, "message");
                let amend = arg_opt::<bool>(args, "amend").unwrap_or(false);
                let signoff = arg_opt::<bool>(args, "signoff").unwrap_or(false);
                let sha = git::blocking(move || git::commit_sync(&root, &msg, amend, signoff)).await?;
                changed(self, hub); ok(sha)
            }
            "git_log" => {
                let limit = arg_opt::<usize>(args, "limit"); let skip = arg_opt::<usize>(args, "skip");
                let path = arg_opt::<String>(args, "path"); let rev = arg_opt::<String>(args, "rev");
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let mut walk = repo.revwalk()?;
                    walk.set_sorting(git2::Sort::TIME | git2::Sort::TOPOLOGICAL)?;
                    match rev.as_deref() { Some(r) if !r.is_empty() => { let o = repo.revparse_single(r)?; walk.push(o.id())?; } _ => { if walk.push_head().is_err() { return Ok(vec![]); } } }
                    let decos = git::ref_decorations(&repo);
                    let limit = limit.unwrap_or(50).min(5000); let skip = skip.unwrap_or(0);
                    let rel_path = path.as_deref().map(|p| git::rel(&repo, p));
                    let mut out = Vec::with_capacity(limit);
                    let mut seen = 0usize; let mut scanned = 0usize;
                    for oid in walk.flatten() {
                        scanned += 1; if scanned > 200_000 { break; }
                        let Ok(c) = repo.find_commit(oid) else { continue };
                        if let Some(rp) = &rel_path { if !git::touches_path(&repo, &c, rp) { continue; } }
                        if seen < skip { seen += 1; continue; }
                        out.push(git::to_commit(&c, &decos));
                        if out.len() >= limit { break; }
                    }
                    Ok(out)
                }).await.and_then(ok)
            }
            "git_commit_files" => {
                let sha = arg_str(args, "sha");
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let commit = repo.revparse_single(&sha)?.peel_to_commit()?;
                    let tree = commit.tree()?;
                    let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
                    let mut diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
                    let _ = diff.find_similar(None);
                    let mut files: Vec<git::GitCommitFile> = vec![];
                    for d in diff.deltas() {
                        let p = d.new_file().path().or(d.old_file().path()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
                        files.push(git::GitCommitFile { path: git::abs(&repo, Path::new(&p)), status: git::delta_status(d.status()), additions: 0, deletions: 0 });
                    }
                    let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
                    diff.print(git2::DiffFormat::Patch, |d, _, l| {
                        let p = d.new_file().path().or(d.old_file().path()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
                        let e = counts.entry(p).or_insert((0, 0));
                        match l.origin() { '+' => e.0 += 1, '-' => e.1 += 1, _ => {} }
                        true
                    })?;
                    let wd = git::workdir(&repo);
                    for f in &mut files { let relp = Path::new(&f.path).strip_prefix(&wd).map(|p| p.to_string_lossy().to_string()).unwrap_or_default(); if let Some((a, d)) = counts.get(&relp) { f.additions = *a; f.deletions = *d; } }
                    Ok(files)
                }).await.and_then(ok)
            }
            "git_show_file" => {
                let path = arg_str(args, "path"); let rev = arg_str(args, "rev");
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let r = git::rel(&repo, &path);
                    if rev == ":0" || rev.eq_ignore_ascii_case("INDEX") || rev == ":" {
                        let index = repo.index()?;
                        let entry = index.get_path(&r, 0).ok_or_else(|| CaretError::not_found(format!("{} in index", r.display())))?;
                        let blob = repo.find_blob(entry.id)?;
                        if blob.is_binary() { return Err(CaretError::invalid("binary file")); }
                        return Ok(String::from_utf8_lossy(blob.content()).to_string());
                    }
                    let spec = format!("{}:{}", if rev.is_empty() { "HEAD" } else { rev.as_str() }, r.to_string_lossy());
                    let obj = repo.revparse_single(&spec).map_err(|_| CaretError::not_found(format!("{spec}")))?;
                    let blob = obj.peel_to_blob()?;
                    if blob.is_binary() { return Err(CaretError::invalid("binary file")); }
                    Ok(String::from_utf8_lossy(blob.content()).to_string())
                }).await.and_then(ok)
            }
            "git_blame" => {
                let path = arg_str(args, "path");
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let r = git::rel(&repo, &path);
                    let absp = git::workdir(&repo).join(&r);
                    let mut opts = git2::BlameOptions::new();
                    let base = repo.blame_file(&r, Some(&mut opts))?;
                    let content = std::fs::read(&absp)?;
                    let blame = base.blame_buffer(&content)?;
                    let mut cache: HashMap<git2::Oid, (String, i64, String)> = HashMap::new();
                    let mut out = vec![];
                    for h in blame.iter() {
                        let oid = h.final_commit_id();
                        let unc = oid.is_zero();
                        let (author, time, summary) = if unc { ("You".to_string(), 0, "Uncommitted changes".to_string()) } else {
                            cache.entry(oid).or_insert_with(|| {
                                let c = repo.find_commit(oid).ok();
                                (c.as_ref().and_then(|c| c.author().name().ok().map(String::from)).unwrap_or_default(), c.as_ref().map(|c| c.time().seconds()).unwrap_or(0), c.as_ref().and_then(|c| c.summary().ok().flatten().map(String::from)).unwrap_or_default())
                            }).clone()
                        };
                        let start = h.final_start_line();
                        for i in 0..h.lines_in_hunk() {
                            out.push(git::GitBlameLine { line: (start + i) as u32, sha: oid.to_string(), short_sha: if unc { "0000000".into() } else { oid.to_string()[..7].to_string() }, author: author.clone(), time, summary: summary.clone(), is_uncommitted: unc });
                        }
                    }
                    out.sort_by_key(|l| l.line);
                    Ok(out)
                }).await.and_then(ok)
            }
            "git_branches" => git::blocking(move || {
                let repo = git::open(&root)?;
                let mut out = vec![];
                for (b, t) in repo.branches(None)?.flatten() {
                    let Some(name) = b.name().ok().flatten().map(String::from) else { continue };
                    let is_remote = t == git2::BranchType::Remote;
                    if is_remote && name.ends_with("/HEAD") { continue; }
                    let commit = b.get().peel_to_commit().ok();
                    let sha = commit.as_ref().map(|c| c.id().to_string()).unwrap_or_default();
                    let upstream = if is_remote { None } else { b.upstream().ok().and_then(|u| u.name().ok().flatten().map(String::from)) };
                    out.push(git::GitBranch { name, is_current: b.is_head(), is_remote, upstream, sha, last_commit_time: commit.map(|c| c.time().seconds()) });
                }
                out.sort_by(|a, b| b.is_current.cmp(&a.is_current).then(a.is_remote.cmp(&b.is_remote)).then(b.last_commit_time.cmp(&a.last_commit_time)));
                Ok(out)
            }).await.and_then(ok),
            "git_checkout" => {
                let r = arg_str(args, "ref"); let create = arg_opt::<bool>(args, "create").unwrap_or(false);
                git::blocking(move || git::checkout_sync(&root, &r, create)).await?;
                changed(self, hub); null()
            }
            "git_create_branch" => {
                let name = arg_str(args, "name"); let checkout = arg_opt::<bool>(args, "checkout").unwrap_or(true);
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let head = git::head_commit(&repo).ok_or_else(|| CaretError::invalid("Repository has no commits yet"))?;
                    repo.branch(&name, &head, false)?;
                    if checkout { repo.set_head(&format!("refs/heads/{name}"))?; }
                    Ok(())
                }).await?;
                changed(self, hub); null()
            }
            "git_delete_branch" => {
                let name = arg_str(args, "name"); let force = arg_opt::<bool>(args, "force").unwrap_or(false);
                git::blocking(move || {
                    let repo = git::open(&root)?;
                    let mut b = repo.find_branch(&name, git2::BranchType::Local).map_err(|_| CaretError::not_found(format!("branch {name}")))?;
                    if b.is_head() { return Err(CaretError::invalid("Cannot delete the current branch")); }
                    if !force {
                        if let (Some(bo), Some(ho)) = (b.get().target(), repo.head().ok().and_then(|h| h.target())) {
                            if let Ok((ahead, _)) = repo.graph_ahead_behind(bo, ho) { if ahead > 0 { return Err(CaretError::new("unmerged", format!("Branch '{name}' is not fully merged ({ahead} commits). Force delete to discard them."))); } }
                        }
                    }
                    b.delete()?;
                    Ok(())
                }).await?;
                changed(self, hub); null()
            }
            "git_remotes" => git::blocking(move || { let repo = git::open(&root)?; let names = repo.remotes()?; Ok(names.iter().flatten().flatten().filter_map(|n| repo.find_remote(n).ok().map(|r| git::GitRemote { name: n.to_string(), url: r.url().unwrap_or("").to_string() })).collect::<Vec<_>>()) }).await.and_then(ok),
            "git_default_branch" => git::blocking(move || {
                let repo = git::open(&root)?;
                if let Ok(r) = repo.find_reference("refs/remotes/origin/HEAD") { if let Some(t) = r.symbolic_target().ok().flatten() { return Ok(t.strip_prefix("refs/remotes/origin/").map(String::from)); } }
                for c in ["main", "master", "develop", "trunk"] { if repo.find_branch(c, git2::BranchType::Local).is_ok() { return Ok(Some(c.to_string())); } }
                Ok(None)
            }).await.and_then(|v| ok(v)),
            "git_init" => { git::blocking(move || { git2::Repository::init(&root)?; Ok(()) }).await?; changed(self, hub); null() }
            "git_push" => {
                let mut a: Vec<String> = vec!["push".into()];
                if arg_opt::<bool>(args, "force").unwrap_or(false) { a.push("--force-with-lease".into()); }
                let set_upstream = arg_opt::<bool>(args, "setUpstream").unwrap_or(false);
                if set_upstream { a.push("-u".into()); }
                if let Some(r) = arg_opt::<String>(args, "remote").filter(|r| !r.is_empty()) { a.push(r); if let Some(b) = arg_opt::<String>(args, "branch").filter(|b| !b.is_empty()) { a.push(b); } }
                else if set_upstream { a.push("origin".into()); if let Some(b) = arg_opt::<String>(args, "branch").filter(|b| !b.is_empty()) { a.push(b); } else if let Some(cur) = git::status_sync(&root).ok().and_then(|s| s.branch) { a.push(cur); } }
                let r = git::run_git(&root, &a.iter().map(String::as_str).collect::<Vec<_>>(), NET_TIMEOUT).await?;
                changed(self, hub); ok(r)
            }
            "git_pull" => {
                let a: Vec<&str> = if arg_opt::<bool>(args, "rebase").unwrap_or(false) { vec!["pull", "--rebase"] } else { vec!["pull"] };
                let r = git::run_git(&root, &a, NET_TIMEOUT).await?;
                changed(self, hub); ok(r)
            }
            "git_fetch" => { let r = git::run_git(&root, &["fetch", "--all", "--prune"], NET_TIMEOUT).await?; changed(self, hub); ok(r) }
            "git_stash" => {
                let mut a: Vec<String> = vec!["stash".into(), "push".into(), "--include-untracked".into()];
                if let Some(m) = arg_opt::<String>(args, "message").filter(|m| !m.is_empty()) { a.push("-m".into()); a.push(m); }
                let r = git::run_git(&root, &a.iter().map(String::as_str).collect::<Vec<_>>(), NET_TIMEOUT).await?;
                changed(self, hub); ok(r)
            }
            "git_stash_pop" => { let r = git::run_git(&root, &["stash", "pop"], NET_TIMEOUT).await?; changed(self, hub); ok(r) }
            "git_worktrees" => {
                let r = git::run_git(&root, &["worktree", "list", "--porcelain"], Duration::from_secs(20)).await?;
                if !r.ok { return Err(CaretError::new("git", r.output)); }
                ok(git::parse_worktrees(&r.output))
            }
            "git_worktree_add" => {
                let target = self.resolve(&arg_str(args, "path"));
                let branch = arg_str(args, "branch");
                let create_branch = arg_opt::<bool>(args, "createBranch").unwrap_or(true);
                if let Some(parent) = target.parent() { std::fs::create_dir_all(parent)?; }
                let t = target.to_string_lossy().to_string();
                let a: Vec<&str> = if create_branch { vec!["worktree", "add", "-b", &branch, &t] } else { vec!["worktree", "add", &t, &branch] };
                let r = git::run_git(&root, &a, Duration::from_secs(60)).await?;
                if !r.ok { return Err(CaretError::new("git", r.output)); }
                changed(self, hub);
                let list = git::run_git(&root, &["worktree", "list", "--porcelain"], Duration::from_secs(20)).await?;
                let canon = std::fs::canonicalize(&target).unwrap_or(target.clone());
                ok(git::parse_worktrees(&list.output).into_iter().find(|w| Path::new(&w.path) == canon || Path::new(&w.path) == target).unwrap_or(git::GitWorktree { path: t, branch: Some(branch), head: String::new(), is_main: false, is_locked: false }))
            }
            "git_worktree_remove" => {
                let target = self.resolve(&arg_str(args, "path")).to_string_lossy().to_string();
                let mut a: Vec<&str> = vec!["worktree", "remove"];
                if arg_opt::<bool>(args, "force").unwrap_or(false) { a.push("--force"); }
                a.push(&target);
                let r = git::run_git(&root, &a, Duration::from_secs(60)).await?;
                if !r.ok { return Err(CaretError::new("git", r.output)); }
                let _ = git::run_git(&root, &["worktree", "prune"], Duration::from_secs(20)).await;
                changed(self, hub); null()
            }
            "git_create_pr" => {
                let title = arg_str(args, "title");
                if title.trim().is_empty() { return Err(CaretError::invalid("A pull request title is required")); }
                let status = git::status_sync(&root)?;
                let Some(branch) = status.branch.clone().filter(|b| !b.is_empty()) else { return Err(CaretError::invalid("Detached HEAD: check out a branch before creating a pull request")) };
                if status.upstream.is_none() {
                    let push = git::run_git(&root, &["push", "-u", "origin", &branch], NET_TIMEOUT).await?;
                    if !push.ok { return ok(git::GitPrCreateResult { ok: false, url: None, output: push.output, command: push.command, existing: false }); }
                }
                let body = arg_str(args, "body");
                let draft = arg_opt::<bool>(args, "draft").unwrap_or(false);
                let base = arg_str(args, "base");
                let a = git::pr_create_args(&title, &body, draft, if base.is_empty() { None } else { Some(base.as_str()) });
                let r = git::run_gh(&root, &a.iter().map(String::as_str).collect::<Vec<_>>(), NET_TIMEOUT).await?;
                let url = git::parse_pr_url(&r.output);
                let existing = !r.ok && url.is_some();
                changed(self, hub);
                ok(git::GitPrCreateResult { ok: r.ok || existing, url, output: r.output, command: r.command, existing })
            }
            "git_pr_view" => {
                match git::fetch_pr_snapshot(&root).await? {
                    Some(s) => ok(git::GitPrInfo { number: s.number, title: s.title, url: s.url, state: Some(s.state), is_draft: s.is_draft, head_ref_name: None, review_decision: if s.review_decision.is_empty() { None } else { Some(s.review_decision) }, mergeable: if s.mergeable.is_empty() { None } else { Some(s.mergeable) } }),
                    None => Ok(Value::Null),
                }
            }
            "git_pr_watch_start" => {
                let sid = arg_str(args, "sessionId");
                let info = git::pr_watch_start_in(self.mgr.clone(), self.watches.clone(), root, sid, arg_opt::<u64>(args, "intervalSecs")).await?;
                ok(info)
            }
            "git_pr_watch_stop" => Ok(json!(self.watches.stop_watch(&arg_str(args, "sessionId")))),
            "git_pr_watch_list" => ok(self.watches.list_watches()),
            _ => Err(not_available(cmd)),
        }
    }

    async fn dispatch_chat(&self, hub: &Hub, client: u64, cmd: &str, args: &Value) -> Result<Value> {
        let mgr = &self.mgr;
        let sid = || arg_str(args, "sessionId");
        match cmd {
            "chat_subscribe" => {
                let cbid = parse_channel(args.get("onEvent")).ok_or_else(|| CaretError::invalid("chat_subscribe needs an onEvent channel"))?;
                let mut rx = mgr.subscribe_events();
                let hub = hub.arc().ok_or_else(|| CaretError::internal("hub not linked"))?;
                tokio::spawn(async move {
                    let mut idx: u64 = 0;
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                let payload = json!({ "index": idx, "message": serde_json::to_value(&ev).unwrap_or(Value::Null) });
                                idx += 1;
                                if !hub.send_frame(client, json!({ "t": "cb", "callback": cbid, "payload": payload })) { break; }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                });
                null()
            }
            "chat_list_sessions" => ok(mgr.list_sessions_for(self.root().as_deref(), arg_opt::<bool>(args, "includeArchived").unwrap_or(false))),
            "chat_list_sessions_all" => ok(mgr.list_sessions_all(arg_opt::<bool>(args, "includeArchived").unwrap_or(false))),
            "chat_create_session" => {
                let root = self.root();
                let settings = mgr.settings_for(root.as_deref());
                let agent = arg_opt::<String>(args, "agentId").filter(|a| !a.is_empty()).unwrap_or_else(|| settings.acp.default_agent_id.clone());
                if agent != "caret" { return Err(CaretError::new("not_available_headless", format!("external agent `{agent}` needs the desktop app; headless serve runs Caret's built-in agent only"))); }
                let h = mgr.create_session(root, arg_opt(args, "mode"), arg_opt(args, "modelId"), arg_opt(args, "title"), arg_opt::<bool>(args, "useWorktree").unwrap_or(false), None).await?;
                let v = h.session.lock().view(); ok(v)
            }
            "chat_get_session" => { let h = mgr.handle(&sid())?; let v = h.session.lock().view(); ok(v) }
            "chat_delete_session" => { mgr.delete_session(&sid()).await?; null() }
            "chat_rename_session" => {
                let h = mgr.handle(&sid())?;
                let title = arg_str(args, "title");
                { let mut s = h.session.lock(); s.title = title.clone(); s.title_generated = true; s.touch(); }
                mgr.emit(AgentEvent::Title { session_id: sid(), title }); mgr.persist_now(&h); null()
            }
            "chat_duplicate_session" => {
                let h = mgr.handle(&sid())?;
                let mut s = h.session.lock().clone();
                s.id = new_id(); s.title = format!("{} (copy)", s.title); s.created_at = now_ms(); s.updated_at = now_ms(); s.status = SessionStatus::Idle; s.queued.clear(); s.worktree_path = None; s.branch = None; s.cwd = s.workspace_root.clone(); s.checkpoints.clear(); s.transcript_marks.clear(); s.changes.clear(); s.pinned = false; s.origin = None;
                let nh = crate::ai::agent::manager::SessionHandle::new(s);
                let v = nh.session.lock().view();
                mgr.persist_now(&nh);
                mgr.emit(AgentEvent::SessionCreated { session: nh.session.lock().summary_view() });
                ok(v)
            }
            "chat_pin_session" => { mgr.set_pinned(&sid(), arg_opt::<bool>(args, "pinned").unwrap_or(false))?; null() }
            "chat_archive_session" => { mgr.set_archived(&sid(), arg_opt::<bool>(args, "archived").unwrap_or(false))?; null() }
            "chat_snooze_session" => ok(mgr.set_snoozed(&sid(), arg_opt::<u64>(args, "until"))?),
            "chat_settle_session" => ok(mgr.set_settled(&sid(), arg_opt::<bool>(args, "settled").unwrap_or(false))?),
            "chat_export_session" => {
                let h = mgr.handle(&sid())?; let s = h.session.lock();
                let format = arg_str(args, "format");
                ok(match format.as_str() { "json" => serde_json::to_string_pretty(&s.view())?, _ => crate::core::sessions::SessionStore::export_markdown(&s) })
            }
            "chat_send" => { let req: SendMessageRequest = arg_req(args, "req")?; self.ensure_builtin(&req)?; mgr.submit(req).await?; null() }
            "chat_steer" => { let req: SendMessageRequest = arg_req(args, "req")?; self.ensure_builtin(&req)?; mgr.steer(req).await?; null() }
            "chat_stop" => { mgr.stop(&sid()); null() }
            "chat_approve" => { let option: ApprovalOption = arg_req(args, "option")?; mgr.resolve_approval(&arg_str(args, "approvalId"), option)?; null() }
            "chat_answer_question" => { mgr.resolve_question(&arg_str(args, "questionId"), arg_str(args, "answer"))?; null() }
            "chat_queue_remove" => {
                let h = mgr.handle(&sid())?;
                let q = { let mut s = h.session.lock(); let qid = arg_str(args, "queuedId"); s.queued.retain(|q| q.id != qid); s.queued.clone() };
                mgr.emit(AgentEvent::Queue { session_id: sid(), queued: q }); mgr.persist(&h); null()
            }
            "chat_queue_send_now" => {
                let h = mgr.handle(&sid())?;
                AgentManager::ensure_writable_session(&h)?;
                let qid = arg_str(args, "queuedId");
                let item = { let mut s = h.session.lock(); let idx = s.queued.iter().position(|q| q.id == qid).ok_or_else(|| CaretError::not_found("queued message"))?; let it = s.queued.remove(idx); s.queued.insert(0, it.clone()); it };
                let q = h.session.lock().queued.clone();
                mgr.emit(AgentEvent::Queue { session_id: sid(), queued: q });
                if h.is_running() { mgr.stop(&sid()); }
                else { let req = { let mut s = h.session.lock(); s.queued.retain(|q| q.id != qid); item.into_request(&s) }; mgr.submit(req).await?; }
                null()
            }
            "chat_queue_update" => { mgr.queue_update(&sid(), &arg_str(args, "queuedId"), arg_str(args, "text"), arg_opt(args, "context"))?; null() }
            "chat_queue_move" => { mgr.queue_move(&sid(), &arg_str(args, "queuedId"), arg_req::<usize>(args, "index")?)?; null() }
            "chat_accept_changes" => { mgr.accept_changes(&sid(), arg_opt(args, "changeIds"))?; null() }
            "chat_reject_changes" => { mgr.reject_changes(&sid(), arg_opt(args, "changeIds"))?; null() }
            "chat_pending_changes" => { let h = mgr.handle(&sid())?; let s = h.session.lock(); ok(s.changes.iter().filter(|c| c.status == ChangeStatus::Pending).cloned().collect::<Vec<_>>()) }
            "chat_change_diff" => { let c = mgr.find_change(&arg_str(args, "changeId")).ok_or_else(|| CaretError::not_found(format!("change {}", arg_str(args, "changeId"))))?; ok(c) }
            "chat_checkpoints" => { let h = mgr.handle(&sid())?; let v = h.session.lock().checkpoints.clone(); ok(v) }
            "chat_restore_checkpoint" => ok(mgr.restore_checkpoint(&sid(), &arg_str(args, "checkpointId"))?),
            "chat_set_todos" => { let todos: Vec<TodoItem> = arg_req(args, "todos")?; mgr.handle(&sid())?; mgr.update_todos(&sid(), todos, false); null() }
            "chat_summarize" => {
                let h = mgr.handle(&sid())?;
                if h.is_running() { return Err(CaretError::invalid("Wait for the agent to finish before summarizing")); }
                let settings = mgr.settings();
                let model_id = h.session.lock().model_id.clone();
                let resolved = crate::ai::llm::resolve_model(&settings, &self.settings, model_id.as_deref())?;
                crate::ai::agent::runner::compact_now(mgr, &h, &resolved, &h.token()).await?;
                mgr.set_status(&h, SessionStatus::Idle);
                null()
            }
            "chat_set_mode" => { let h = mgr.handle(&sid())?; { h.session.lock().mode = arg_str(args, "mode"); } mgr.persist(&h); null() }
            "chat_set_model" => {
                let h = mgr.handle(&sid())?;
                let m = arg_str(args, "modelId");
                { h.session.lock().model_id = if m.is_empty() || m == "auto" { None } else { Some(m) }; }
                mgr.persist(&h); null()
            }
            "chat_set_permission_mode" => {
                let mode: Option<crate::ai::agent::policy::PermissionMode> = match args.get("mode") { None | Some(Value::Null) => None, Some(v) => Some(serde_json::from_value(v.clone())?) };
                let h = mgr.handle(&sid())?;
                { let mut s = h.session.lock(); s.permission_mode = mode; s.touch(); }
                mgr.persist_now(&h);
                let v = h.session.lock().view(); ok(v)
            }
            "chat_list_modes" => {
                let settings = mgr.settings();
                ok(modes::all_modes(&settings).into_iter().map(|m| ModeView { id: m.id, name: m.name, description: m.description, icon: m.icon, builtin: m.builtin, tools: match m.tools { ToolFilter::All => Value::String("all".into()), ToolFilter::Readonly => Value::String("readonly".into()), ToolFilter::Only { names } => Value::Array(names.into_iter().map(Value::String).collect()) } }).collect::<Vec<_>>())
            }
            "chat_tool_catalog" => {
                let mut v = mgr.registry.catalog();
                for t in crate::ai::agent::tools::dynamic::browser_tools() { v.push(ToolCatalogEntry { name: t.name().into(), display_name: t.display_name().into(), description: t.description(), group: t.group().into(), readonly: false }); }
                for t in crate::ai::agent::tools::dynamic::mcp_tools(mgr.workspace_root().as_deref()).await { v.push(ToolCatalogEntry { name: t.name().into(), display_name: t.display_name().into(), description: t.description(), group: "mcp".into(), readonly: false }); }
                ok(v)
            }
            "chat_context_preview" => {
                let items: Vec<ContextItem> = arg_req(args, "items")?;
                let root = self.root();
                let settings = mgr.settings_for(root.as_deref());
                let files = match &root { Some(r) => mgr.file_list(r).await, None => Arc::new(vec![]) };
                let env = self.env_for(root.clone(), &settings, files);
                ok(context::preview(&env, &items).await)
            }
            "chat_mention_candidates" => {
                let root = self.root();
                let settings = mgr.settings_for(root.as_deref());
                let files = match &root { Some(r) => mgr.file_list(r).await, None => Arc::new(vec![]) };
                let env = self.env_for(root.clone(), &settings, files);
                ok(context::mention_candidates(&env, &arg_str(args, "kind"), &arg_str(args, "query"), arg_opt::<usize>(args, "limit").unwrap_or(30)).await)
            }
            "chat_search_messages" => {
                let keys = if arg_opt::<bool>(args, "allWorkspaces").unwrap_or(false) { crate::core::sessions::all_workspace_keys() } else { vec![AgentManager::ws_key_for(self.root().as_deref())] };
                ok(mgr.store.search_messages(&keys, &arg_str(args, "query"), arg_opt::<bool>(args, "includeArchived").unwrap_or(false), arg_opt::<usize>(args, "limit").unwrap_or(50).min(500)))
            }
            "chat_regenerate_title" => {
                let h = mgr.handle(&sid())?;
                let model_id = { let mut s = h.session.lock(); if !s.messages.iter().any(|m| m.role == MessageRole::Assistant) { return Err(CaretError::invalid("Send a message and wait for a reply before regenerating the title")); } s.title_generated = false; s.model_id.clone() };
                let settings = mgr.settings();
                let resolved = crate::ai::llm::resolve_model(&settings, &self.settings, model_id.as_deref())?;
                ok(crate::ai::agent::runner::generate_title(mgr.clone(), h, resolved).await?)
            }
            "chat_fork_session" => {
                let h = mgr.handle(&sid())?;
                let budget = mgr.settings().chat.handoff_budget_tokens as usize;
                let nh = crate::ai::agent::handoff::fork_session(mgr, &h, arg_opt::<String>(args, "messageId").filter(|m| !m.is_empty()).as_deref(), budget)?;
                let v = nh.session.lock().view(); ok(v)
            }
            "chat_handoff_session" => {
                if let Some(a) = arg_opt::<String>(args, "agentId").filter(|a| !a.is_empty() && a != "caret") { return Err(not_available(&format!("chat_handoff_session to external agent `{a}`"))); }
                let h = mgr.handle(&sid())?;
                AgentManager::ensure_writable_session(&h)?;
                let settings = mgr.settings();
                let resolve = |m: Option<&str>| crate::ai::llm::resolve_model(&settings, &self.settings, m);
                crate::ai::agent::handoff::handoff_session(mgr, &h, arg_opt::<String>(args, "agentId").as_deref(), arg_opt::<String>(args, "modelId").as_deref(), &settings, &resolve).await?;
                let v = h.session.lock().view(); ok(v)
            }
            "chat_fan_out" => {
                let root = self.root();
                let settings = mgr.settings_for(root.as_deref());
                let req = crate::ai::agent::handoff::FanOutRequest {
                    root,
                    session_id: arg_opt::<String>(args, "sessionId").filter(|s| !s.is_empty()),
                    text: arg_str(args, "text"),
                    model_ids: arg_req(args, "modelIds")?,
                    use_worktree: arg_opt::<bool>(args, "useWorktree").unwrap_or(false),
                    mode: arg_opt(args, "mode"),
                    context: arg_opt(args, "context").unwrap_or_default(),
                    images: arg_opt(args, "images").unwrap_or_default(),
                    thinking: arg_opt(args, "thinking"),
                    effort: arg_opt(args, "effort"),
                };
                ok(crate::ai::agent::handoff::fan_out(mgr, &settings, req).await?)
            }
            "chat_worktree_status" => ok(crate::ai::agent::worktrees::status_for_session(mgr, &sid()).await?),
            "chat_worktree_cleanup_preview" => ok(crate::ai::agent::worktrees::cleanup_preview(mgr, self.root().as_deref()).await),
            "chat_worktree_cleanup" => ok(crate::ai::agent::worktrees::cleanup(mgr, arg_req::<Vec<String>>(args, "sessionIds")?).await),
            "chat_create_scratch_session" => {
                if let Some(a) = arg_opt::<String>(args, "agentId").filter(|a| !a.is_empty() && a != "caret") { return Err(not_available(&format!("chat_create_scratch_session with external agent `{a}`"))); }
                let h = crate::ai::agent::scratch::create_scratch_session(mgr, arg_opt(args, "mode"), arg_opt(args, "modelId"), arg_opt(args, "title"), arg_opt(args, "agentId")).await?;
                let v = h.session.lock().view(); ok(v)
            }
            "chat_promote_scratch" => {
                let h = crate::ai::agent::scratch::promote_scratch(mgr, &sid(), &arg_str(args, "targetDir")).await?;
                let v = h.session.lock().view(); ok(v)
            }
            "chat_regenerate" => {
                let h = mgr.handle(&sid())?;
                AgentManager::ensure_writable_session(&h)?;
                if h.is_running() { return Err(CaretError::invalid("Stop the agent first")); }
                let Some((text, context, images, mode)) = truncate_to(&h, &arg_str(args, "messageId"), true)? else { return Ok(Value::Null) };
                mgr.persist_now(&h); mgr.emit(AgentEvent::SessionReset { session_id: sid() });
                mgr.submit(SendMessageRequest { session_id: sid(), text, context, images, mode, ..Default::default() }).await?;
                null()
            }
            "chat_edit_message" => {
                let h = mgr.handle(&sid())?;
                AgentManager::ensure_writable_session(&h)?;
                if h.is_running() { return Err(CaretError::invalid("Stop the agent first")); }
                let Some((_, context, images, mode)) = truncate_to(&h, &arg_str(args, "messageId"), true)? else { return Ok(Value::Null) };
                let model_id = h.session.lock().model_id.clone();
                mgr.persist_now(&h); mgr.emit(AgentEvent::SessionReset { session_id: sid() });
                let req = SendMessageRequest { session_id: sid(), text: arg_str(args, "text"), context, images, mode, model_id, ..Default::default() };
                self.ensure_builtin(&req)?;
                mgr.submit(req).await?;
                null()
            }
            _ => Err(not_available(cmd)),
        }
    }

    fn env_for<'a>(&'a self, root: Option<PathBuf>, settings: &'a crate::core::settings::Settings, files: Arc<Vec<String>>) -> ContextEnv<'a> {
        let cwd = root.clone().unwrap_or_else(crate::paths::home_dir);
        ContextEnv { app: None, ws_key: AgentManager::ws_key_for(root.as_deref()), root, cwd, settings, store: &self.mgr.store, files }
    }

    /// External (ACP) agent binding needs the desktop process — refuse clearly instead of misrouting to the built-in agent.
    fn ensure_builtin(&self, req: &SendMessageRequest) -> Result<()> {
        let agent = req.agent_id.as_deref().filter(|a| !a.is_empty()).map(|a| a.to_string())
            .or_else(|| self.mgr.get_loaded(&req.session_id).and_then(|h| h.session.lock().agent_id.clone()));
        match agent.as_deref() {
            Some(a) if a != "caret" => Err(CaretError::new("not_available_headless", format!("external agent `{a}` needs the desktop app; headless serve runs Caret's built-in agent only"))),
            _ => Ok(()),
        }
    }
}

impl DirectExecutor for HeadlessExecutor {
    fn execute(&self, hub: Arc<Hub>, client: u64, cmd: &str, args: Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = (bool, Value)> + Send>> {
        let this = self.clone();
        let cmd = cmd.to_string();
        Box::pin(async move {
            match this.dispatch(&hub, client, &cmd, &args).await {
                Ok(v) => (true, v),
                Err(e) => (false, serde_json::to_value(&e).unwrap_or_else(|_| json!({ "code": e.code, "message": e.message }))),
            }
        })
    }
}

/// Truncate the session back to (and including) a message; mirrors `chat_commands::truncate_to`.
fn truncate_to(h: &crate::ai::agent::manager::SessionHandle, message_id: &str, include: bool) -> Result<Option<(String, Vec<ContextItem>, Vec<ImageAttachment>, String)>> {
    let mut s = h.session.lock();
    let idx = s.messages.iter().position(|m| m.id == message_id).ok_or_else(|| CaretError::not_found("message"))?;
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
    Ok(Some((text, ctx, images, mode)))
}

fn kind_of(md: &std::fs::Metadata) -> FileKind {
    let ft = md.file_type();
    if ft.is_dir() { FileKind::Dir } else if ft.is_file() { FileKind::File } else if ft.is_symlink() { FileKind::Symlink } else { FileKind::Other }
}
fn detect_line_ending(s: &str) -> &'static str {
    let mut crlf = 0usize; let mut lf = 0usize;
    let b = s.as_bytes();
    for (i, &c) in b.iter().enumerate() { if c == b'\n' { if i > 0 && b[i - 1] == b'\r' { crlf += 1 } else { lf += 1 } } }
    if crlf > 0 && lf > 0 { "mixed" } else if crlf > 0 { "crlf" } else { "lf" }
}
fn remove_permanently(p: &Path) -> Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(md) if md.is_dir() => Ok(std::fs::remove_dir_all(p)?),
        Ok(_) => Ok(std::fs::remove_file(p)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
fn copy_recursive(from: &Path, to: &Path) -> Result<()> {
    let md = std::fs::metadata(from)?;
    if md.is_dir() {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)? { let e = e?; copy_recursive(&e.path(), &to.join(e.file_name()))?; }
    } else { std::fs::copy(from, to)?; }
    Ok(())
}

/// Frontend assets from a `dist/` directory on disk (headless has no embedded Tauri assets).
pub struct DiskAssets { pub dir: PathBuf }
impl AssetSource for DiskAssets {
    fn get(&self, path: &str) -> Option<(Vec<u8>, String)> {
        let rel = path.trim_start_matches('/');
        if rel.split('/').any(|c| c == "..") || rel.contains('\\') { return None; }
        let p = self.dir.join(if rel.is_empty() { "index.html" } else { rel });
        let bytes = std::fs::read(&p).ok()?;
        Some((bytes, mime_guess::from_path(&p).first_or_octet_stream().to_string()))
    }
}

/// Run headless `caret serve` until Ctrl-C. `rest` is the non-option argv (first dir = initial workspace).
pub async fn run_headless(args: ServeArgs, rest: Vec<String>) -> Result<()> {
    let settings = Arc::new(SettingsState::load());
    let eff = settings.effective().remote;
    let host = args.host.clone().unwrap_or_else(|| if eff.host.is_empty() { "127.0.0.1".into() } else { eff.host.clone() });
    let port = args.port.unwrap_or(eff.port);
    let mgr = Arc::new(AgentManager::new());
    let devices = Arc::new(DeviceStore::load(DeviceStore::default_path()));
    let executor = HeadlessExecutor::new(mgr.clone(), settings.clone(), devices.clone());
    executor.set_addr(host.clone(), port);
    if let Some(first) = rest.iter().find(|a| !a.starts_with('-')) {
        if let Ok(root) = std::fs::canonicalize(first) { if root.is_dir() { executor.set_root(Some(root)); } }
    }
    let hub = Hub::new();
    let pairing = Arc::new(Pairing::default());
    let dist = args.dist.clone()
        .or_else(|| std::env::var("CARET_REMOTE_DIST").ok())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("dist"));
    let deps = Deps {
        assets: Arc::new(DiskAssets { dir: dist }),
        pairing: pairing.clone(), devices, hub: hub.clone(),
        direct_executor: Some(executor.clone() as Arc<dyn DirectExecutor>),
        executor_secret: super::pairing::random_token(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        on_change: None,
    };
    let server = RemoteServer::start(&host, port, deps).await?;
    let urls = super::server::urls_for(&server.host, server.port);
    {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        if args.print_url {
            for u in &urls { let _ = writeln!(out, "{u}"); }
        } else {
            let code = pairing.generate();
            for u in &urls { let _ = writeln!(out, "Caret remote (headless): {u}  pairing code: {} (valid 5 min)", code.code); }
            let _ = writeln!(out, "Headless mode: no desktop window is running; terminals/LSP/MCP/external agents need the GUI `caret serve` (docs/REMOTE.md).");
        }
        let _ = out.flush();
    }
    tokio::signal::ctrl_c().await.map_err(|e| CaretError::io(e.to_string()))?;
    server.shutdown_and_wait().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::agent::testutil::temp_workspace;

    #[test]
    fn channel_placeholder_parsing() {
        assert_eq!(parse_channel(Some(&json!("__CHANNEL__:42"))), Some(42));
        assert_eq!(parse_channel(Some(&json!("nope"))), None);
        assert_eq!(parse_channel(None), None);
    }

    fn stub_executor(dir: &Path) -> (Arc<HeadlessExecutor>, Arc<Hub>, u64, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let settings = Arc::new(SettingsState::load());
        let mgr = Arc::new(AgentManager::new());
        let devices = Arc::new(DeviceStore::load(dir.join("devices.json")));
        let exec = HeadlessExecutor::new(mgr, settings, devices);
        exec.set_root(Some(dir.to_path_buf()));
        let hub = Hub::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let client = hub.add_client(tx, "test-device");
        (exec, hub, client, rx)
    }

    async fn invoke(executor: &Arc<HeadlessExecutor>, hub: &Arc<Hub>, client: u64, cmd: &str, args: Value) -> (bool, Value) {
        (executor.clone() as Arc<dyn DirectExecutor>).execute(hub.clone(), client, cmd, args).await
    }

    #[tokio::test]
    async fn headless_fs_and_settings_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let (exec, hub, client, _rx) = stub_executor(dir.path());
        let (ok, v) = invoke(&exec, &hub, client, "fs_read_file", json!({ "path": "a.txt" })).await;
        assert!(ok, "{v}"); assert_eq!(v["content"], "hello\n");
        let (ok, v) = invoke(&exec, &hub, client, "fs_exists", json!({ "path": "a.txt" })).await;
        assert!(ok && v == json!(true));
        let (ok, v) = invoke(&exec, &hub, client, "fs_write_file", json!({ "path": "sub/b.txt", "content": "world" })).await;
        assert!(ok, "{v}"); assert_eq!(std::fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(), "world");
        let (ok, v) = invoke(&exec, &hub, client, "settings_get", json!({})).await;
        assert!(ok, "{v}"); assert!(v["effective"]["providers"].is_array());
        let (ok, v) = invoke(&exec, &hub, client, "pty_spawn", json!({})).await;
        assert!(!ok && v["code"] == "not_available_headless", "{v}");
        let (ok, v) = invoke(&exec, &hub, client, "remote_executor_secret", json!({})).await;
        assert!(!ok && v["code"] == "denied", "{v}");
    }

    #[tokio::test]
    async fn headless_git_status_on_temp_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        { let mut c = repo.config().unwrap(); c.set_str("user.name", "T").unwrap(); c.set_str("user.email", "t@e.x").unwrap(); }
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        let mut index = repo.index().unwrap(); index.add_path(Path::new("a.txt")).unwrap(); index.write().unwrap();
        let sig = repo.signature().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[]).unwrap();
        let (exec, hub, client, _rx) = stub_executor(dir.path());
        let (ok, v) = invoke(&exec, &hub, client, "git_status", json!({})).await;
        assert!(ok, "{v}");
        assert_eq!(v["isRepo"], true);
        assert_eq!(v["branch"], "master");
    }

    struct OkProvider2;
    #[async_trait::async_trait]
    impl crate::ai::llm::LlmProvider for OkProvider2 {
        async fn stream(&self, req: &crate::ai::llm::LlmRequest, tx: tokio::sync::mpsc::Sender<crate::ai::llm::LlmEvent>, _c: tokio_util::sync::CancellationToken) -> crate::error::Result<()> {
            use crate::ai::llm::{LlmEvent, StopReason};
            let text = if req.purpose == "title" { "T" } else { "pong" };
            let _ = tx.send(LlmEvent::MessageStart { model: req.model.model.clone() }).await;
            let _ = tx.send(LlmEvent::TextDelta { index: 0, text: text.into() }).await;
            let _ = tx.send(LlmEvent::Stop { reason: StopReason::EndTurn, detail: None }).await;
            Ok(())
        }
        async fn list_models(&self) -> crate::error::Result<Vec<String>> { Ok(vec![]) }
        async fn embed(&self, _m: &str, _i: &[String]) -> crate::error::Result<Vec<Vec<f32>>> { Ok(vec![]) }
        fn name(&self) -> &'static str { "ok2" }
    }

    #[tokio::test]
    async fn headless_chat_create_send_and_subscribe_streams() {
        let ws = temp_workspace();
        { let mut m = crate::ai::llm::TEST_PROVIDERS.lock(); m.get_or_insert_with(Default::default).insert("gemini-2.5-pro".into(), Arc::new(OkProvider2)); }
        let (exec, hub, client, mut rx) = stub_executor(ws.path());
        let (ok, v) = invoke(&exec, &hub, client, "chat_create_session", json!({ "modelId": "gemini-2.5-pro" })).await;
        assert!(ok, "{v}");
        let sid = v["id"].as_str().unwrap().to_string();
        let (ok, v) = invoke(&exec, &hub, client, "chat_subscribe", json!({ "onEvent": "__CHANNEL__:9", "client": "test" })).await;
        assert!(ok, "{v}");
        let req = SendMessageRequest { session_id: sid.clone(), text: "ping".into(), mode: "agent".into(), model_id: Some("gemini-2.5-pro".into()), ..Default::default() };
        let (ok, v) = invoke(&exec, &hub, client, "chat_send", json!({ "req": serde_json::to_value(&req).unwrap() })).await;
        assert!(ok, "{v}");
        // streamed cb frames for the reply arrive on the client socket
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut found = false;
        while std::time::Instant::now() < deadline && !found {
            match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
                Ok(Some(frame)) => { let f: Value = serde_json::from_str(&frame).unwrap_or(Value::Null); if f["t"] == "cb" && f["payload"]["message"].to_string().contains("pong") { found = true; } }
                _ => {}
            }
        }
        assert!(found, "chat_subscribe streamed the pong delta as cb frames");
        let (ok, v) = invoke(&exec, &hub, client, "chat_list_sessions", json!({})).await;
        assert!(ok && v.as_array().is_some_and(|a| a.iter().any(|s| s["id"] == sid)), "{v}");
        { let mut m = crate::ai::llm::TEST_PROVIDERS.lock(); if let Some(map) = m.as_mut() { map.remove("gemini-2.5-pro"); } }
    }
}
