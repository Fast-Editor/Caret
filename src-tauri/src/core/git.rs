//! Git integration: libgit2 for local reads/writes, the `git` CLI for network/stash/worktree ops.
use crate::core::workspace::WorkspaceState;
use crate::error::{CaretError, Result};
use dashmap::DashMap;
use crate::events;
use git2::{BranchType, DiffFormat, DiffOptions, Oid, Repository, StatusOptions};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{AppHandle, Manager};

// ───────────────────────── types ─────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GitFileStatus { Modified, Added, Deleted, Renamed, Copied, Untracked, Ignored, Conflicted, Typechange }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitFileChange { pub path: String, #[serde(skip_serializing_if = "Option::is_none")] pub old_path: Option<String>, pub status: GitFileStatus, pub staged: bool }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitStatus {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub staged: Vec<GitFileChange>,
    pub unstaged: Vec<GitFileChange>,
    pub untracked: Vec<GitFileChange>,
    pub conflicted: Vec<GitFileChange>,
    pub is_detached: bool,
    pub head_sha: Option<String>,
    pub state: &'static str,
    pub stash_count: usize,
}
impl GitStatus {
    fn empty() -> Self { Self { is_repo: false, branch: None, upstream: None, ahead: 0, behind: 0, staged: vec![], unstaged: vec![], untracked: vec![], conflicted: vec![], is_detached: false, head_sha: None, state: "normal", stash_count: 0 } }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBranch { pub name: String, pub is_current: bool, pub is_remote: bool, #[serde(skip_serializing_if = "Option::is_none")] pub upstream: Option<String>, pub sha: String, #[serde(skip_serializing_if = "Option::is_none")] pub last_commit_time: Option<i64> }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommit { pub sha: String, pub short_sha: String, pub summary: String, pub body: String, pub author: String, pub email: String, pub time: i64, pub parents: Vec<String>, pub refs: Vec<String> }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitBlameLine { pub line: u32, pub sha: String, pub short_sha: String, pub author: String, pub time: i64, pub summary: String, pub is_uncommitted: bool }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitWorktree { pub path: String, pub branch: Option<String>, pub head: String, pub is_main: bool, pub is_locked: bool }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRemoteOpResult { pub ok: bool, pub output: String, pub command: String }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitDiffStat { pub files: usize, pub additions: usize, pub deletions: usize }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitFile { pub path: String, pub status: GitFileStatus, pub additions: usize, pub deletions: usize }

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitRemote { pub name: String, pub url: String }

// ───────────────────────── helpers ─────────────────────────

/// The calling window's repository root (every command takes `window`; two windows may show different repositories).
fn root_of(app: &AppHandle, label: &str) -> Result<PathBuf> { app.state::<WorkspaceState>().require_root_for(label) }

pub(crate) fn open(root: &Path) -> Result<Repository> {
    Repository::discover(root).map_err(|_| CaretError::new("not_a_repo", format!("{} is not inside a git repository", root.display())))
}
pub(crate) fn workdir(repo: &Repository) -> PathBuf { repo.workdir().map(Path::to_path_buf).unwrap_or_else(|| repo.path().to_path_buf()) }
pub(crate) fn rel(repo: &Repository, p: &str) -> PathBuf {
    let wd = workdir(repo);
    let pb = Path::new(p);
    if pb.is_absolute() { pb.strip_prefix(&wd).map(Path::to_path_buf).unwrap_or_else(|_| pb.to_path_buf()) } else { pb.to_path_buf() }
}
pub(crate) fn abs(repo: &Repository, p: &Path) -> String { workdir(repo).join(p).to_string_lossy().to_string() }

pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| CaretError::internal(e.to_string()))?
}
/// Tell the windows showing this window's repository (and Rust listeners) that git state changed.
fn changed(app: &AppHandle, label: &str) {
    match app.state::<WorkspaceState>().root_for(label) {
        Some(root) => events::emit_for_root(app, &root, events::GIT_CHANGED, serde_json::Value::Null),
        None => events::emit(app, events::GIT_CHANGED, serde_json::Value::Null),
    }
}

pub(crate) fn head_commit(repo: &Repository) -> Option<git2::Commit<'_>> { repo.head().ok().and_then(|h| h.peel_to_commit().ok()) }

fn signature(repo: &Repository) -> git2::Signature<'static> {
    repo.signature().or_else(|_| git2::Signature::now("Caret", "caret@localhost")).expect("static signature")
}

fn state_name(s: git2::RepositoryState) -> &'static str {
    use git2::RepositoryState::*;
    match s { Clean => "normal", Merge => "merge", Revert | RevertSequence => "revert", CherryPick | CherryPickSequence => "cherrypick", Bisect => "bisect", Rebase | RebaseInteractive | RebaseMerge | ApplyMailbox | ApplyMailboxOrRebase => "rebase" }
}

pub(crate) fn delta_status(d: git2::Delta) -> GitFileStatus {
    use git2::Delta::*;
    match d { Added => GitFileStatus::Added, Deleted => GitFileStatus::Deleted, Renamed => GitFileStatus::Renamed, Copied => GitFileStatus::Copied, Untracked => GitFileStatus::Untracked, Ignored => GitFileStatus::Ignored, Conflicted => GitFileStatus::Conflicted, Typechange => GitFileStatus::Typechange, _ => GitFileStatus::Modified }
}

// ───────────────────────── status ─────────────────────────

pub fn status_sync(root: &Path) -> Result<GitStatus> {
    let mut repo = match Repository::discover(root) { Ok(r) => r, Err(_) => return Ok(GitStatus::empty()) };
    let mut st = GitStatus { is_repo: true, ..GitStatus::empty() };
    st.state = state_name(repo.state());
    // HEAD / branch
    match repo.head() {
        Ok(h) => {
            st.head_sha = h.target().map(|o| o.to_string());
            if h.is_branch() { st.branch = h.shorthand().ok().map(String::from); } else { st.is_detached = true; st.branch = h.target().map(|o| o.to_string()[..7].to_string()); }
        }
        Err(_) => { // unborn
            if let Ok(r) = repo.find_reference("HEAD") { st.branch = r.symbolic_target().ok().flatten().and_then(|t| t.strip_prefix("refs/heads/")).map(String::from); }
        }
    }
    if let (Some(b), false) = (st.branch.clone(), st.is_detached) {
        if let Ok(local) = repo.find_branch(&b, BranchType::Local) {
            if let Ok(up) = local.upstream() {
                st.upstream = up.name().ok().flatten().map(String::from);
                if let (Some(l), Some(u)) = (local.get().target(), up.get().target()) { if let Ok((a, be)) = repo.graph_ahead_behind(l, u) { st.ahead = a; st.behind = be; } }
            }
        }
    }
    // file statuses
    let mut opts = StatusOptions::new();
    opts.include_untracked(true).recurse_untracked_dirs(true).include_ignored(false).renames_head_to_index(true).renames_index_to_workdir(true).exclude_submodules(true);
    let statuses = repo.statuses(Some(&mut opts))?;
    for e in statuses.iter() {
        let s = e.status();
        let path = e.path().ok().map(String::from).or_else(|| e.index_to_workdir().and_then(|d| d.new_file().path().map(|p| p.to_string_lossy().to_string()))).or_else(|| e.head_to_index().and_then(|d| d.new_file().path().map(|p| p.to_string_lossy().to_string()))).unwrap_or_default();
        let apath = abs(&repo, Path::new(&path));
        if s.is_conflicted() { st.conflicted.push(GitFileChange { path: apath, old_path: None, status: GitFileStatus::Conflicted, staged: false }); continue; }
        if s.intersects(git2::Status::INDEX_NEW | git2::Status::INDEX_MODIFIED | git2::Status::INDEX_DELETED | git2::Status::INDEX_RENAMED | git2::Status::INDEX_TYPECHANGE) {
            let status = if s.is_index_new() { GitFileStatus::Added } else if s.is_index_deleted() { GitFileStatus::Deleted } else if s.is_index_renamed() { GitFileStatus::Renamed } else if s.is_index_typechange() { GitFileStatus::Typechange } else { GitFileStatus::Modified };
            let old_path = if s.is_index_renamed() { e.head_to_index().and_then(|d| d.old_file().path().map(|p| abs(&repo, p))) } else { None };
            st.staged.push(GitFileChange { path: apath.clone(), old_path, status, staged: true });
        }
        if s.is_wt_new() { st.untracked.push(GitFileChange { path: apath, old_path: None, status: GitFileStatus::Untracked, staged: false }); }
        else if s.intersects(git2::Status::WT_MODIFIED | git2::Status::WT_DELETED | git2::Status::WT_RENAMED | git2::Status::WT_TYPECHANGE) {
            let status = if s.is_wt_deleted() { GitFileStatus::Deleted } else if s.is_wt_renamed() { GitFileStatus::Renamed } else if s.is_wt_typechange() { GitFileStatus::Typechange } else { GitFileStatus::Modified };
            let old_path = if s.is_wt_renamed() { e.index_to_workdir().and_then(|d| d.old_file().path().map(|p| abs(&repo, p))) } else { None };
            st.unstaged.push(GitFileChange { path: apath, old_path, status, staged: false });
        }
    }
    drop(statuses);
    let mut n = 0usize; let _ = repo.stash_foreach(|_, _, _| { n += 1; true }); st.stash_count = n;
    Ok(st)
}

#[tauri::command]
pub async fn git_status(app: AppHandle, window: tauri::Window) -> Result<GitStatus> {
    let root = match root_of(&app, window.label()) { Ok(r) => r, Err(_) => return Ok(GitStatus::empty()) };
    blocking(move || status_sync(&root)).await
}

// ───────────────────────── diff ─────────────────────────

const MAX_DIFF_BYTES: usize = 4 * 1024 * 1024;

fn diff_to_text(diff: &git2::Diff) -> Result<String> {
    let mut out = String::new();
    let mut truncated = false;
    diff.print(DiffFormat::Patch, |_, _, line| {
        if out.len() > MAX_DIFF_BYTES { truncated = true; return false; }
        match line.origin() { '+' | '-' | ' ' => out.push(line.origin()), _ => {} }
        out.push_str(&String::from_utf8_lossy(line.content()));
        true
    }).or_else(|e| if truncated { Ok(()) } else { Err(e) })?;
    if truncated { out.push_str("\n… diff truncated (4 MiB limit) …\n"); }
    Ok(out)
}

fn make_diff<'r>(repo: &'r Repository, path: Option<&str>, staged: bool, base: Option<&str>) -> Result<git2::Diff<'r>> {
    let mut opts = DiffOptions::new();
    opts.context_lines(3).include_untracked(true).recurse_untracked_dirs(true).show_untracked_content(true).include_typechange(true);
    if let Some(p) = path { opts.pathspec(rel(repo, p)); }
    let head_tree = head_commit(repo).and_then(|c| c.tree().ok());
    let diff = if let Some(b) = base {
        let tree = repo.revparse_single(b)?.peel_to_tree()?;
        repo.diff_tree_to_workdir_with_index(Some(&tree), Some(&mut opts))?
    } else if staged {
        let index = repo.index()?;
        repo.diff_tree_to_index(head_tree.as_ref(), Some(&index), Some(&mut opts))?
    } else {
        repo.diff_index_to_workdir(None, Some(&mut opts))?
    };
    Ok(diff)
}

pub fn diff_sync(root: &Path, path: Option<&str>, staged: bool, base: Option<&str>) -> Result<String> {
    let repo = open(root)?;
    let mut diff = make_diff(&repo, path, staged, base)?;
    let _ = diff.find_similar(None);
    diff_to_text(&diff)
}

#[tauri::command]
pub async fn git_diff(app: AppHandle, window: tauri::Window, path: Option<String>, staged: Option<bool>, base: Option<String>) -> Result<String> {
    let root = root_of(&app, window.label())?;
    blocking(move || diff_sync(&root, path.as_deref(), staged.unwrap_or(false), base.as_deref())).await
}

#[tauri::command]
pub async fn git_diff_stat(app: AppHandle, window: tauri::Window, base: Option<String>) -> Result<GitDiffStat> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let mut opts = DiffOptions::new();
        opts.include_untracked(true).recurse_untracked_dirs(true).show_untracked_content(true);
        let tree = match base.as_deref() { Some(b) => Some(repo.revparse_single(b)?.peel_to_tree()?), None => head_commit(&repo).and_then(|c| c.tree().ok()) };
        let diff = repo.diff_tree_to_workdir_with_index(tree.as_ref(), Some(&mut opts))?;
        let s = diff.stats()?;
        Ok(GitDiffStat { files: s.files_changed(), additions: s.insertions(), deletions: s.deletions() })
    }).await
}

// ───────────────────────── index ops ─────────────────────────

pub fn stage_sync(root: &Path, paths: &[String]) -> Result<()> {
    let repo = open(root)?;
    let mut index = repo.index()?;
    let wd = workdir(&repo);
    for p in paths {
        let r = rel(&repo, p);
        if wd.join(&r).exists() {
            if wd.join(&r).is_dir() { index.add_all([r.to_string_lossy().to_string() + "/**"], git2::IndexAddOption::DEFAULT, None)?; index.update_all([r.to_string_lossy().to_string()], None)?; }
            else { index.add_path(&r)?; }
        } else { let _ = index.remove_path(&r); }
    }
    index.write()?;
    Ok(())
}

pub fn unstage_sync(root: &Path, paths: Option<&[String]>) -> Result<()> {
    let repo = open(root)?;
    let head = head_commit(&repo).map(|c| c.into_object());
    let rels: Vec<PathBuf> = match paths {
        Some(ps) => ps.iter().map(|p| rel(&repo, p)).collect(),
        None => { let st = status_sync(root)?; st.staged.iter().map(|c| rel(&repo, &c.path)).chain(st.staged.iter().filter_map(|c| c.old_path.as_ref().map(|o| rel(&repo, o)))).collect() }
    };
    if rels.is_empty() { return Ok(()); }
    match head {
        Some(obj) => repo.reset_default(Some(&obj), rels.iter())?,
        None => { let mut index = repo.index()?; for r in &rels { let _ = index.remove_path(r); } index.write()?; }
    }
    Ok(())
}

#[tauri::command]
pub async fn git_stage(app: AppHandle, window: tauri::Window, paths: Vec<String>) -> Result<()> { let root = root_of(&app, window.label())?; blocking(move || stage_sync(&root, &paths)).await?; changed(&app, window.label()); Ok(()) }
#[tauri::command]
pub async fn git_unstage(app: AppHandle, window: tauri::Window, paths: Vec<String>) -> Result<()> { let root = root_of(&app, window.label())?; blocking(move || unstage_sync(&root, Some(&paths))).await?; changed(&app, window.label()); Ok(()) }
#[tauri::command]
pub async fn git_stage_all(app: AppHandle, window: tauri::Window) -> Result<()> {
    let root = root_of(&app, window.label())?;
    blocking(move || { let repo = open(&root)?; let mut index = repo.index()?; index.add_all(["*"], git2::IndexAddOption::DEFAULT, None)?; index.update_all(["*"], None)?; index.write()?; Ok(()) }).await?;
    changed(&app, window.label()); Ok(())
}
#[tauri::command]
pub async fn git_unstage_all(app: AppHandle, window: tauri::Window) -> Result<()> { let root = root_of(&app, window.label())?; blocking(move || unstage_sync(&root, None)).await?; changed(&app, window.label()); Ok(()) }

#[tauri::command]
pub async fn git_discard(app: AppHandle, window: tauri::Window, paths: Vec<String>) -> Result<()> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let wd = workdir(&repo);
        let st = status_sync(&root)?;
        let untracked: std::collections::HashSet<String> = st.untracked.iter().map(|c| c.path.clone()).collect();
        for p in &paths {
            let r = rel(&repo, p);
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
    changed(&app, window.label()); Ok(())
}

pub fn commit_sync(root: &Path, message: &str, amend: bool, signoff: bool) -> Result<String> {
    let repo = open(root)?;
    let sig = signature(&repo);
    let mut msg = message.trim_end().to_string();
    if signoff { msg.push_str(&format!("\n\nSigned-off-by: {} <{}>", sig.name().unwrap_or("Caret"), sig.email().unwrap_or("caret@localhost"))); }
    if msg.trim().is_empty() { return Err(CaretError::invalid("Commit message is empty")); }
    let mut index = repo.index()?;
    index.read(false)?;
    let tree_oid = index.write_tree()?;
    let tree = repo.find_tree(tree_oid)?;
    let head = head_commit(&repo);
    if amend {
        let h = head.ok_or_else(|| CaretError::invalid("Nothing to amend"))?;
        let oid = h.amend(Some("HEAD"), None, Some(&sig), None, Some(&msg), Some(&tree))?;
        return Ok(oid.to_string());
    }
    if let Some(h) = &head { if h.tree_id() == tree_oid { return Err(CaretError::invalid("No staged changes to commit")); } }
    let parents: Vec<&git2::Commit> = head.iter().collect();
    let oid = repo.commit(Some("HEAD"), &sig, &sig, &msg, &tree, &parents)?;
    Ok(oid.to_string())
}

#[tauri::command]
pub async fn git_commit(app: AppHandle, window: tauri::Window, message: String, amend: Option<bool>, signoff: Option<bool>) -> Result<String> {
    let root = root_of(&app, window.label())?;
    let sha = blocking(move || commit_sync(&root, &message, amend.unwrap_or(false), signoff.unwrap_or(false))).await?;
    changed(&app, window.label());
    Ok(sha)
}

// ───────────────────────── history ─────────────────────────

pub(crate) fn ref_decorations(repo: &Repository) -> HashMap<Oid, Vec<String>> {
    let mut m: HashMap<Oid, Vec<String>> = HashMap::new();
    if let Ok(refs) = repo.references() {
        for r in refs.flatten() {
            let Ok(name) = r.name() else { continue };
            let label = if let Some(b) = name.strip_prefix("refs/heads/") { b.to_string() } else if let Some(b) = name.strip_prefix("refs/remotes/") { if b.ends_with("/HEAD") { continue; } b.to_string() } else if let Some(t) = name.strip_prefix("refs/tags/") { format!("tag: {t}") } else { continue };
            let oid = r.target().or_else(|| r.peel_to_commit().ok().map(|c| c.id()));
            if let Some(o) = oid { m.entry(o).or_default().push(label); }
        }
    }
    if let Ok(h) = repo.head() { if let Some(o) = h.target() { m.entry(o).or_default().insert(0, if h.is_branch() { "HEAD".into() } else { "HEAD (detached)".into() }); } }
    m
}

pub(crate) fn to_commit(c: &git2::Commit, decos: &HashMap<Oid, Vec<String>>) -> GitCommit {
    let msg = c.message().unwrap_or("").to_string();
    let (summary, body) = match msg.split_once('\n') { Some((s, b)) => (s.trim().to_string(), b.trim().to_string()), None => (msg.trim().to_string(), String::new()) };
    GitCommit { sha: c.id().to_string(), short_sha: c.id().to_string()[..7].to_string(), summary, body, author: c.author().name().unwrap_or("").to_string(), email: c.author().email().unwrap_or("").to_string(), time: c.time().seconds(), parents: c.parent_ids().map(|o| o.to_string()).collect(), refs: decos.get(&c.id()).cloned().unwrap_or_default() }
}

pub(crate) fn touches_path(repo: &Repository, c: &git2::Commit, rel_path: &Path) -> bool {
    let cur = c.tree().ok().and_then(|t| t.get_path(rel_path).ok()).map(|e| e.id());
    if c.parent_count() == 0 { return cur.is_some(); }
    for p in c.parents() {
        let prev = p.tree().ok().and_then(|t| t.get_path(rel_path).ok()).map(|e| e.id());
        if prev != cur { return true; }
    }
    let _ = repo; false
}

#[tauri::command]
pub async fn git_log(app: AppHandle, window: tauri::Window, limit: Option<usize>, skip: Option<usize>, path: Option<String>, rev: Option<String>) -> Result<Vec<GitCommit>> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let mut walk = repo.revwalk()?;
        walk.set_sorting(git2::Sort::TIME | git2::Sort::TOPOLOGICAL)?;
        match rev.as_deref() { Some(r) if !r.is_empty() => { let o = repo.revparse_single(r)?; walk.push(o.id())?; } _ => { if walk.push_head().is_err() { return Ok(vec![]); } } }
        let decos = ref_decorations(&repo);
        let limit = limit.unwrap_or(50).min(5000); let skip = skip.unwrap_or(0);
        let rel_path = path.as_deref().map(|p| rel(&repo, p));
        let mut out = Vec::with_capacity(limit);
        let mut seen = 0usize; let mut scanned = 0usize;
        for oid in walk.flatten() {
            scanned += 1; if scanned > 200_000 { break; }
            let Ok(c) = repo.find_commit(oid) else { continue };
            if let Some(rp) = &rel_path { if !touches_path(&repo, &c, rp) { continue; } }
            if seen < skip { seen += 1; continue; }
            out.push(to_commit(&c, &decos));
            if out.len() >= limit { break; }
        }
        Ok(out)
    }).await
}

#[tauri::command]
pub async fn git_commit_files(app: AppHandle, window: tauri::Window, sha: String) -> Result<Vec<GitCommitFile>> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let commit = repo.revparse_single(&sha)?.peel_to_commit()?;
        let tree = commit.tree()?;
        let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
        let mut diff = repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)?;
        let _ = diff.find_similar(None);
        let mut files: Vec<GitCommitFile> = vec![];
        for d in diff.deltas() {
            let p = d.new_file().path().or(d.old_file().path()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            files.push(GitCommitFile { path: abs(&repo, Path::new(&p)), status: delta_status(d.status()), additions: 0, deletions: 0 });
        }
        let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
        diff.print(DiffFormat::Patch, |d, _, l| {
            let p = d.new_file().path().or(d.old_file().path()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
            let e = counts.entry(p).or_insert((0, 0));
            match l.origin() { '+' => e.0 += 1, '-' => e.1 += 1, _ => {} }
            true
        })?;
        let wd = workdir(&repo);
        for f in &mut files { let relp = Path::new(&f.path).strip_prefix(&wd).map(|p| p.to_string_lossy().to_string()).unwrap_or_default(); if let Some((a, d)) = counts.get(&relp) { f.additions = *a; f.deletions = *d; } }
        Ok(files)
    }).await
}

#[tauri::command]
pub async fn git_show_file(app: AppHandle, window: tauri::Window, path: String, rev: String) -> Result<String> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let r = rel(&repo, &path);
        if rev == ":0" || rev.eq_ignore_ascii_case("INDEX") || rev == ":" {
            // staged (index) content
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
    }).await
}

#[tauri::command]
pub async fn git_blame(app: AppHandle, window: tauri::Window, path: String) -> Result<Vec<GitBlameLine>> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let r = rel(&repo, &path);
        let absp = workdir(&repo).join(&r);
        let mut opts = git2::BlameOptions::new();
        let base = repo.blame_file(&r, Some(&mut opts))?;
        let content = std::fs::read(&absp)?;
        let blame = base.blame_buffer(&content)?;
        let mut cache: HashMap<Oid, (String, i64, String)> = HashMap::new();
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
                out.push(GitBlameLine { line: (start + i) as u32, sha: oid.to_string(), short_sha: if unc { "0000000".into() } else { oid.to_string()[..7].to_string() }, author: author.clone(), time, summary: summary.clone(), is_uncommitted: unc });
            }
        }
        out.sort_by_key(|l| l.line);
        Ok(out)
    }).await
}

// ───────────────────────── branches ─────────────────────────

#[tauri::command]
pub async fn git_branches(app: AppHandle, window: tauri::Window) -> Result<Vec<GitBranch>> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let mut out = vec![];
        for (b, t) in repo.branches(None)?.flatten() {
            let Some(name) = b.name().ok().flatten().map(String::from) else { continue };
            let is_remote = t == BranchType::Remote;
            if is_remote && name.ends_with("/HEAD") { continue; }
            let commit = b.get().peel_to_commit().ok();
            let sha = commit.as_ref().map(|c| c.id().to_string()).unwrap_or_default();
            let upstream = if is_remote { None } else { b.upstream().ok().and_then(|u| u.name().ok().flatten().map(String::from)) };
            out.push(GitBranch { name, is_current: b.is_head(), is_remote, upstream, sha, last_commit_time: commit.map(|c| c.time().seconds()) });
        }
        out.sort_by(|a, b| b.is_current.cmp(&a.is_current).then(a.is_remote.cmp(&b.is_remote)).then(b.last_commit_time.cmp(&a.last_commit_time)));
        Ok(out)
    }).await
}

pub fn checkout_sync(root: &Path, reference: &str, create: bool) -> Result<()> {
    let repo = open(root)?;
    if create {
        let head = head_commit(&repo).ok_or_else(|| CaretError::invalid("Repository has no commits yet"))?;
        repo.branch(reference, &head, false)?;
    }
    let (object, refname): (git2::Object, Option<String>) = if let Ok(b) = repo.find_branch(reference, BranchType::Local) {
        (b.get().peel(git2::ObjectType::Commit)?, Some(format!("refs/heads/{reference}")))
    } else if let Ok(rb) = repo.find_branch(reference, BranchType::Remote) {
        let local_name = reference.split_once('/').map(|(_, n)| n.to_string()).unwrap_or_else(|| reference.to_string());
        let commit = rb.get().peel_to_commit()?;
        let mut lb = match repo.find_branch(&local_name, BranchType::Local) { Ok(b) => b, Err(_) => repo.branch(&local_name, &commit, false)? };
        let _ = lb.set_upstream(Some(reference));
        (lb.get().peel(git2::ObjectType::Commit)?, Some(format!("refs/heads/{local_name}")))
    } else {
        (repo.revparse_single(reference)?.peel(git2::ObjectType::Commit)?, None)
    };
    let mut cb = git2::build::CheckoutBuilder::new();
    cb.safe();
    repo.checkout_tree(&object, Some(&mut cb)).map_err(|e| CaretError::new("git_conflict", format!("Checkout failed: {}. Commit or stash your changes first.", e.message())))?;
    match refname { Some(r) => repo.set_head(&r)?, None => repo.set_head_detached(object.id())? }
    Ok(())
}

#[tauri::command]
pub async fn git_checkout(app: AppHandle, window: tauri::Window, r#ref: String, create: Option<bool>) -> Result<()> {
    let root = root_of(&app, window.label())?;
    blocking(move || checkout_sync(&root, &r#ref, create.unwrap_or(false))).await?;
    changed(&app, window.label()); Ok(())
}

#[tauri::command]
pub async fn git_create_branch(app: AppHandle, window: tauri::Window, name: String, checkout: Option<bool>) -> Result<()> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let head = head_commit(&repo).ok_or_else(|| CaretError::invalid("Repository has no commits yet"))?;
        repo.branch(&name, &head, false)?;
        if checkout.unwrap_or(true) { repo.set_head(&format!("refs/heads/{name}"))?; }
        Ok(())
    }).await?;
    changed(&app, window.label()); Ok(())
}

#[tauri::command]
pub async fn git_delete_branch(app: AppHandle, window: tauri::Window, name: String, force: Option<bool>) -> Result<()> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        let mut b = repo.find_branch(&name, BranchType::Local).map_err(|_| CaretError::not_found(format!("branch {name}")))?;
        if b.is_head() { return Err(CaretError::invalid("Cannot delete the current branch")); }
        if !force.unwrap_or(false) {
            if let (Some(bo), Some(ho)) = (b.get().target(), repo.head().ok().and_then(|h| h.target())) {
                if let Ok((ahead, _)) = repo.graph_ahead_behind(bo, ho) { if ahead > 0 { return Err(CaretError::new("unmerged", format!("Branch '{name}' is not fully merged ({ahead} commits). Force delete to discard them."))); } }
            }
        }
        b.delete()?;
        Ok(())
    }).await?;
    changed(&app, window.label()); Ok(())
}

#[tauri::command]
pub async fn git_remotes(app: AppHandle, window: tauri::Window) -> Result<Vec<GitRemote>> {
    let root = root_of(&app, window.label())?;
    blocking(move || { let repo = open(&root)?; let names = repo.remotes()?; Ok(names.iter().flatten().flatten().filter_map(|n| repo.find_remote(n).ok().map(|r| GitRemote { name: n.to_string(), url: r.url().unwrap_or("").to_string() })).collect()) }).await
}

#[tauri::command]
pub async fn git_default_branch(app: AppHandle, window: tauri::Window) -> Result<Option<String>> {
    let root = root_of(&app, window.label())?;
    blocking(move || {
        let repo = open(&root)?;
        if let Ok(r) = repo.find_reference("refs/remotes/origin/HEAD") { if let Some(t) = r.symbolic_target().ok().flatten() { return Ok(t.strip_prefix("refs/remotes/origin/").map(String::from)); } }
        for c in ["main", "master", "develop", "trunk"] { if repo.find_branch(c, BranchType::Local).is_ok() { return Ok(Some(c.to_string())); } }
        Ok(None)
    }).await
}

#[tauri::command]
pub async fn git_init(app: AppHandle, window: tauri::Window) -> Result<()> {
    let root = root_of(&app, window.label())?;
    blocking(move || { Repository::init(&root)?; Ok(()) }).await?;
    changed(&app, window.label()); Ok(())
}

// ───────────────────────── git CLI ops ─────────────────────────

pub async fn run_git(root: &Path, args: &[&str], timeout: std::time::Duration) -> Result<GitRemoteOpResult> {
    let command = format!("git {}", args.join(" "));
    let fut = tokio::process::Command::new("git").args(args).current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C")
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true).output();
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() { if !text.is_empty() { text.push('\n'); } text.push_str(err.trim_end()); }
            if text.len() > 64 * 1024 { text.truncate(64 * 1024); text.push_str("\n…"); }
            Ok(GitRemoteOpResult { ok: out.status.success(), output: text, command })
        }
        Ok(Err(e)) => Ok(GitRemoteOpResult { ok: false, output: format!("failed to run git: {e}"), command }),
        Err(_) => Ok(GitRemoteOpResult { ok: false, output: format!("timed out after {}s", timeout.as_secs()), command }),
    }
}
const NET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[tauri::command]
pub async fn git_push(app: AppHandle, window: tauri::Window, remote: Option<String>, branch: Option<String>, set_upstream: Option<bool>, force: Option<bool>) -> Result<GitRemoteOpResult> {
    let root = root_of(&app, window.label())?;
    let mut args: Vec<String> = vec!["push".into()];
    if force.unwrap_or(false) { args.push("--force-with-lease".into()); }
    if set_upstream.unwrap_or(false) { args.push("-u".into()); }
    if let Some(r) = remote.filter(|r| !r.is_empty()) { args.push(r); if let Some(b) = branch.filter(|b| !b.is_empty()) { args.push(b); } }
    else if set_upstream.unwrap_or(false) { args.push("origin".into()); if let Some(b) = branch.filter(|b| !b.is_empty()) { args.push(b); } else if let Some(cur) = status_sync(&root).ok().and_then(|s| s.branch) { args.push(cur); } }
    let r = run_git(&root, &args.iter().map(String::as_str).collect::<Vec<_>>(), NET_TIMEOUT).await?;
    changed(&app, window.label()); Ok(r)
}
#[tauri::command]
pub async fn git_pull(app: AppHandle, window: tauri::Window, rebase: Option<bool>) -> Result<GitRemoteOpResult> {
    let root = root_of(&app, window.label())?;
    let args: Vec<&str> = if rebase.unwrap_or(false) { vec!["pull", "--rebase"] } else { vec!["pull"] };
    let r = run_git(&root, &args, NET_TIMEOUT).await?; changed(&app, window.label()); Ok(r)
}
#[tauri::command]
pub async fn git_fetch(app: AppHandle, window: tauri::Window) -> Result<GitRemoteOpResult> { let root = root_of(&app, window.label())?; let r = run_git(&root, &["fetch", "--all", "--prune"], NET_TIMEOUT).await?; changed(&app, window.label()); Ok(r) }
#[tauri::command]
pub async fn git_stash(app: AppHandle, window: tauri::Window, message: Option<String>) -> Result<GitRemoteOpResult> {
    let root = root_of(&app, window.label())?;
    let mut args = vec!["stash", "push", "--include-untracked"];
    let m = message.unwrap_or_default();
    if !m.is_empty() { args.push("-m"); args.push(&m); }
    let r = run_git(&root, &args, NET_TIMEOUT).await?; changed(&app, window.label()); Ok(r)
}
#[tauri::command]
pub async fn git_stash_pop(app: AppHandle, window: tauri::Window) -> Result<GitRemoteOpResult> { let root = root_of(&app, window.label())?; let r = run_git(&root, &["stash", "pop"], NET_TIMEOUT).await?; changed(&app, window.label()); Ok(r) }

pub fn parse_worktrees(porcelain: &str) -> Vec<GitWorktree> {
    let mut out = vec![];
    for (i, block) in porcelain.split("\n\n").filter(|b| !b.trim().is_empty()).enumerate() {
        let mut wt = GitWorktree { path: String::new(), branch: None, head: String::new(), is_main: i == 0, is_locked: false };
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") { wt.path = p.to_string(); }
            else if let Some(h) = line.strip_prefix("HEAD ") { wt.head = h.to_string(); }
            else if let Some(b) = line.strip_prefix("branch ") { wt.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string()); }
            else if line.starts_with("locked") { wt.is_locked = true; }
        }
        if !wt.path.is_empty() { out.push(wt); }
    }
    out
}

#[tauri::command]
pub async fn git_worktrees(app: AppHandle, window: tauri::Window) -> Result<Vec<GitWorktree>> {
    let root = root_of(&app, window.label())?;
    let r = run_git(&root, &["worktree", "list", "--porcelain"], std::time::Duration::from_secs(20)).await?;
    if !r.ok { return Err(CaretError::new("git", r.output)); }
    Ok(parse_worktrees(&r.output))
}

#[tauri::command]
pub async fn git_worktree_add(app: AppHandle, window: tauri::Window, path: String, branch: String, create_branch: Option<bool>) -> Result<GitWorktree> {
    let root = root_of(&app, window.label())?;
    let target = crate::paths::resolve(Some(&root), &path);
    if let Some(parent) = target.parent() { std::fs::create_dir_all(parent)?; }
    let t = target.to_string_lossy().to_string();
    let args: Vec<&str> = if create_branch.unwrap_or(true) { vec!["worktree", "add", "-b", &branch, &t] } else { vec!["worktree", "add", &t, &branch] };
    let r = run_git(&root, &args, std::time::Duration::from_secs(60)).await?;
    if !r.ok { return Err(CaretError::new("git", r.output)); }
    changed(&app, window.label());
    let list = run_git(&root, &["worktree", "list", "--porcelain"], std::time::Duration::from_secs(20)).await?;
    let canon = std::fs::canonicalize(&target).unwrap_or(target.clone());
    Ok(parse_worktrees(&list.output).into_iter().find(|w| Path::new(&w.path) == canon || Path::new(&w.path) == target).unwrap_or(GitWorktree { path: t, branch: Some(branch), head: String::new(), is_main: false, is_locked: false }))
}

#[tauri::command]
pub async fn git_worktree_remove(app: AppHandle, window: tauri::Window, path: String, force: Option<bool>) -> Result<()> {
    let root = root_of(&app, window.label())?;
    let target = crate::paths::resolve(Some(&root), &path).to_string_lossy().to_string();
    let mut args = vec!["worktree", "remove"]; if force.unwrap_or(false) { args.push("--force"); } args.push(&target);
    let r = run_git(&root, &args, std::time::Duration::from_secs(60)).await?;
    if !r.ok { return Err(CaretError::new("git", r.output)); }
    let _ = run_git(&root, &["worktree", "prune"], std::time::Duration::from_secs(20)).await;
    changed(&app, window.label()); Ok(())
}

// ───────────────────────── pull requests (GitHub CLI) ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct GitPrInfo {
    pub number: Option<i64>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub state: Option<String>,
    #[serde(rename = "isDraft")] pub is_draft: bool,
    #[serde(rename = "headRefName")] pub head_ref_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub review_decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub mergeable: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPrCreateResult { pub ok: bool, pub url: Option<String>, pub output: String, pub command: String, pub existing: bool }

/// `gh pr create` arguments for one PR. Pure so the flag shape is unit-tested without a GitHub remote.
pub fn pr_create_args(title: &str, body: &str, draft: bool, base: Option<&str>) -> Vec<String> {
    let mut args = vec!["pr".to_string(), "create".to_string(), "--title".to_string(), title.trim().to_string(), "--body".to_string(), body.trim().to_string()];
    if draft { args.push("--draft".to_string()); }
    if let Some(b) = base.map(str::trim).filter(|b| !b.is_empty()) { args.push("--base".to_string()); args.push(b.to_string()); }
    args
}

/// The PR URL in `gh` output (stdout on success, stderr when one already exists).
pub fn parse_pr_url(output: &str) -> Option<String> {
    output.split_whitespace().find_map(|tok| {
        let t = tok.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '<' | '>' | ','));
        let host = t.strip_prefix("https://")?;
        let path = host.split('/').collect::<Vec<_>>();
        // host/owner/repo/pull/<n>
        if path.len() >= 5 && path[3] == "pull" && path[4].chars().all(|c| c.is_ascii_digit()) { Some(format!("https://{host}")) } else { None }
    })
}

pub fn parse_pr_info(json_text: &str) -> Option<GitPrInfo> { serde_json::from_str(json_text.trim()).ok() }

pub(crate) async fn run_gh(root: &Path, args: &[&str], timeout: std::time::Duration) -> Result<GitRemoteOpResult> {
    let command = format!("gh {}", args.join(" "));
    let gh = crate::acp::process::resolve_command("gh").ok_or_else(|| CaretError::config("GitHub CLI (`gh`) not found on PATH. Install it from https://cli.github.com and run `gh auth login`"))?;
    let fut = tokio::process::Command::new(gh).args(args).current_dir(root)
        .env("PATH", crate::acp::process::augmented_path()).env("LC_ALL", "C")
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true).output();
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() { if !text.is_empty() { text.push('\n'); } text.push_str(err.trim_end()); }
            if text.len() > 64 * 1024 { text.truncate(64 * 1024); text.push_str("\n…"); }
            Ok(GitRemoteOpResult { ok: out.status.success(), output: text, command })
        }
        Ok(Err(e)) => Ok(GitRemoteOpResult { ok: false, output: format!("failed to run gh: {e}"), command }),
        Err(_) => Ok(GitRemoteOpResult { ok: false, output: format!("timed out after {}s", timeout.as_secs()), command }),
    }
}

/// Create (or surface the existing) pull request for the current branch: pushes with `-u` first when the
/// branch has no upstream, then `gh pr create`. Returns the PR URL either way it can be found.
#[tauri::command]
pub async fn git_create_pr(app: AppHandle, window: tauri::Window, title: String, body: Option<String>, draft: Option<bool>, base: Option<String>) -> Result<GitPrCreateResult> {
    let root = root_of(&app, window.label())?;
    if title.trim().is_empty() { return Err(CaretError::invalid("A pull request title is required")); }
    let status = status_sync(&root)?;
    let Some(branch) = status.branch.clone().filter(|b| !b.is_empty()) else { return Err(CaretError::invalid("Detached HEAD: check out a branch before creating a pull request")) };
    if status.upstream.is_none() {
        let push = run_git(&root, &["push", "-u", "origin", &branch], NET_TIMEOUT).await?;
        if !push.ok { return Ok(GitPrCreateResult { ok: false, url: None, output: push.output, command: push.command, existing: false }); }
    }
    let args = pr_create_args(&title, body.as_deref().unwrap_or(""), draft.unwrap_or(false), base.as_deref());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = run_gh(&root, &arg_refs, NET_TIMEOUT).await?;
    let url = parse_pr_url(&r.output);
    let existing = !r.ok && url.is_some();
    changed(&app, window.label());
    Ok(GitPrCreateResult { ok: r.ok || existing, url, output: r.output, command: r.command, existing })
}

/// The pull request for the current branch, if one exists (`gh pr view --json …`).
#[tauri::command]
pub async fn git_pr_view(app: AppHandle, window: tauri::Window) -> Result<Option<GitPrInfo>> {
    let root = root_of(&app, window.label())?;
    let r = run_gh(&root, &["pr", "view", "--json", "number,title,url,state,isDraft,headRefName"], std::time::Duration::from_secs(30)).await?;
    if !r.ok {
        let low = r.output.to_lowercase();
        if low.contains("no pull requests") || low.contains("no pr") || low.contains("not found") { return Ok(None); }
        return Err(CaretError::new("gh", r.output));
    }
    Ok(parse_pr_info(&r.output))
}

// ───────────────────────── pull request watching ─────────────────────────

/// Comparable snapshot of a PR's watch-relevant state, parsed leniently from `gh pr view --json …`.
#[derive(Debug, Clone, PartialEq)]
pub struct GitPrSnapshot {
    pub number: Option<i64>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub state: String,
    pub is_draft: bool,
    pub mergeable: String,
    pub review_decision: String,
    /// Sorted per-check `name=status/conclusion` entries.
    pub checks: Vec<String>,
    /// Sorted `author:state` review entries.
    pub reviews: Vec<String>,
}

impl GitPrSnapshot {
    /// Names of checks currently failed/errored/timed out.
    pub fn failing_checks(&self) -> Vec<String> {
        self.checks.iter().filter_map(|c| {
            let (name, st) = c.split_once('=')?;
            let st = st.to_lowercase();
            if st.contains("fail") || st.contains("error") || st.contains("timed_out") || st.contains("cancelled") { Some(name.to_string()) } else { None }
        }).collect()
    }
    /// All checks have reported a final status (none queued/in progress).
    pub fn checks_completed(&self) -> bool {
        !self.checks.is_empty() && self.checks.iter().all(|c| {
            let st = c.split_once('=').map(|(_, s)| s.to_lowercase()).unwrap_or_default();
            !st.contains("queued") && !st.contains("in_progress") && !st.contains("pending") && !st.is_empty()
        })
    }
    pub fn is_terminal(&self) -> bool { matches!(self.state.as_str(), "MERGED" | "CLOSED") }
}

/// Parse the extended `gh pr view --json number,title,url,state,isDraft,mergeable,reviewDecision,statusCheckRollup,reviews` payload.
pub fn parse_pr_snapshot(json_text: &str) -> Option<GitPrSnapshot> {
    let v: serde_json::Value = serde_json::from_str(json_text.trim()).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut checks: Vec<String> = v.get("statusCheckRollup").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|c| {
        let name = c.get("name").and_then(|x| x.as_str()).or_else(|| c.get("context").and_then(|x| x.as_str()))?;
        let st = c.get("status").and_then(|x| x.as_str()).map(|st| {
            let concl = c.get("conclusion").and_then(|x| x.as_str()).unwrap_or("");
            if concl.is_empty() { st.to_string() } else { format!("{st}/{concl}") }
        }).or_else(|| c.get("state").and_then(|x| x.as_str()).map(|x| x.to_string())).unwrap_or_default();
        Some(format!("{name}={st}"))
    }).collect()).unwrap_or_default();
    checks.sort();
    let mut reviews: Vec<String> = v.get("reviews").and_then(|x| x.as_array()).map(|a| a.iter().filter_map(|r| {
        let author = r.pointer("/author/login").and_then(|x| x.as_str()).unwrap_or("?");
        let st = r.get("state").and_then(|x| x.as_str()).unwrap_or("?");
        Some(format!("{author}:{st}"))
    }).collect()).unwrap_or_default();
    reviews.sort();
    Some(GitPrSnapshot {
        number: v.get("number").and_then(|x| x.as_i64()),
        title: v.get("title").and_then(|x| x.as_str()).map(|x| x.to_string()),
        url: v.get("url").and_then(|x| x.as_str()).map(|x| x.to_string()),
        state: { let st = s("state").to_uppercase(); if st.is_empty() { "OPEN".into() } else { st } },
        is_draft: v.get("isDraft").and_then(|x| x.as_bool()).unwrap_or(false),
        mergeable: s("mergeable"),
        review_decision: s("reviewDecision"),
        checks,
        reviews,
    })
}

/// Human-readable events between two snapshots (empty = nothing worth waking the agent for).
pub fn pr_change_events(old: &GitPrSnapshot, new: &GitPrSnapshot) -> Vec<String> {
    let mut out = vec![];
    if old.state != new.state { out.push(format!("PR state changed: {} → {}", old.state, new.state)); }
    if old.is_draft != new.is_draft { out.push(if new.is_draft { "PR converted to draft".into() } else { "PR marked ready for review".into() }); }
    if new.mergeable == "CONFLICTING" && old.mergeable != "CONFLICTING" { out.push("PR now has merge conflicts".into()); }
    let old_fail: BTreeSet<String> = old.failing_checks().into_iter().collect();
    let new_fail: BTreeSet<String> = new.failing_checks().into_iter().collect();
    let newly: Vec<String> = new_fail.difference(&old_fail).cloned().collect();
    if !newly.is_empty() { out.push(format!("checks newly failing: {}", newly.join(", "))); }
    if !old_fail.is_empty() && new_fail.is_empty() && new.checks_completed() { out.push("all checks are passing now".into()); }
    else if old.checks_completed() != new.checks_completed() && new.checks_completed() && new_fail.is_empty() && old_fail.is_empty() && !old.checks.is_empty() { out.push("all checks completed".into()); }
    if old.review_decision != new.review_decision && !new.review_decision.is_empty() { out.push(format!("review decision: {}", new.review_decision)); }
    if new.reviews.len() > old.reviews.len() {
        let added: Vec<String> = new.reviews.iter().filter(|r| !old.reviews.contains(r)).cloned().collect();
        if !added.is_empty() { out.push(format!("new review(s): {}", added.join(", "))); }
    }
    out
}

const PR_WATCH_FIELDS: &str = "number,title,url,state,isDraft,mergeable,reviewDecision,statusCheckRollup,reviews";

pub(crate) async fn fetch_pr_snapshot(root: &Path) -> Result<Option<GitPrSnapshot>> {
    let r = run_gh(root, &["pr", "view", "--json", PR_WATCH_FIELDS], std::time::Duration::from_secs(30)).await?;
    if !r.ok {
        let low = r.output.to_lowercase();
        if low.contains("no pull requests") || low.contains("no pr") || low.contains("not found") { return Ok(None); }
        return Err(CaretError::new("gh", r.output));
    }
    Ok(parse_pr_snapshot(&r.output))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitPrWatchInfo {
    pub session_id: String,
    pub number: Option<i64>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub branch: String,
    pub wakes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub last_event: Option<String>,
}

struct PrWatchEntry {
    info: parking_lot::Mutex<GitPrWatchInfo>,
    snapshot: parking_lot::Mutex<GitPrSnapshot>,
    abort: parking_lot::Mutex<Option<tokio::task::AbortHandle>>,
}

/// Live PR watches by Caret session id. A watch polls `gh pr view` and submits a follow-up turn into the
/// session when the PR changes (checks fail/pass, reviews, merge conflicts, merged/closed).
#[derive(Default)]
pub struct PrWatchState { watches: DashMap<String, Arc<PrWatchEntry>> }

type PrSnapshotFetch = Arc<dyn Fn(PathBuf) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<GitPrSnapshot>> + Send>> + Send + Sync>;

pub(crate) async fn pr_watch_loop(
    mgr: Arc<crate::ai::agent::manager::AgentManager>,
    watches: Arc<PrWatchState>,
    session_id: String,
    root: PathBuf,
    interval: std::time::Duration,
    fetch: PrSnapshotFetch,
) {
    let mut failures = 0usize;
    loop {
        tokio::time::sleep(interval).await;
        let Some(entry) = watches.watches.get(&session_id).map(|e| e.clone()) else { break };
        let new = match fetch(root.clone()).await {
            Some(s) => { failures = 0; s }
            None => {
                failures += 1;
                if failures >= 8 { tracing::warn!(session = %session_id, "pr watch: giving up after repeated fetch failures"); break; }
                continue;
            }
        };
        let events = { let old = entry.snapshot.lock(); pr_change_events(&old, &new) };
        let terminal = new.is_terminal();
        let url = new.url.clone().unwrap_or_default();
        { *entry.snapshot.lock() = new; }
        if !events.is_empty() {
            let text = format!("[PR watch] {}. PR: {} — inspect the current state (gh pr view / checks) and fix or report as appropriate. Do not re-run passing checks unnecessarily.", events.join("; "), if url.is_empty() { "current branch".to_string() } else { url });
            let mode = mgr.get_loaded(&session_id).map(|h| h.session.lock().mode.clone()).unwrap_or_else(|| "agent".into());
            let req = crate::ai::agent::session::SendMessageRequest { session_id: session_id.clone(), text, mode, ..Default::default() };
            match mgr.submit(req).await {
                Ok(()) => {
                    let mut info = entry.info.lock();
                    info.wakes += 1;
                    info.last_event = Some(events.join("; "));
                    info.url = entry.snapshot.lock().url.clone();
                    info.number = entry.snapshot.lock().number;
                    info.title = entry.snapshot.lock().title.clone();
                }
                Err(e) => { tracing::warn!(session = %session_id, error = %e.message, "pr watch: could not wake thread"); break; }
            }
            if entry.info.lock().wakes >= 16 { tracing::info!(session = %session_id, "pr watch: wake budget reached, stopping"); break; }
        }
        if terminal { break; }
    }
    watches.watches.remove(&session_id);
}

/// Shared implementation behind `git_pr_watch_start` and the headless remote executor.
pub(crate) async fn pr_watch_start_in(mgr: Arc<crate::ai::agent::manager::AgentManager>, watches: Arc<PrWatchState>, root: PathBuf, session_id: String, interval_secs: Option<u64>) -> Result<GitPrWatchInfo> {
    let _ = mgr.handle(&session_id)?; // the thread must exist
    if let Some((_, old)) = watches.watches.remove(&session_id) { if let Some(a) = old.abort.lock().take() { a.abort(); } }
    let status = status_sync(&root)?;
    let branch = status.branch.clone().filter(|b| !b.is_empty()).ok_or_else(|| CaretError::invalid("Detached HEAD: check out a branch whose pull request to watch"))?;
    let snapshot = fetch_pr_snapshot(&root).await?.ok_or_else(|| CaretError::invalid(format!("No pull request found for branch {branch}. Create one first (Git → Create pull request…)")))?;
    let info = GitPrWatchInfo { session_id: session_id.clone(), number: snapshot.number, title: snapshot.title.clone(), url: snapshot.url.clone(), branch, wakes: 0, last_event: None };
    let entry = Arc::new(PrWatchEntry { info: parking_lot::Mutex::new(info.clone()), snapshot: parking_lot::Mutex::new(snapshot), abort: parking_lot::Mutex::new(None) });
    watches.watches.insert(session_id.clone(), entry.clone());
    let interval = std::time::Duration::from_secs(interval_secs.unwrap_or(120).clamp(10, 3600));
    let fetch: PrSnapshotFetch = Arc::new(|r: PathBuf| Box::pin(async move { fetch_pr_snapshot(&r).await.ok().flatten() }));
    let handle = tokio::spawn(pr_watch_loop(mgr, watches.clone(), session_id.clone(), root, interval, fetch));
    *entry.abort.lock() = Some(handle.abort_handle());
    Ok(info)
}

impl PrWatchState {
    pub(crate) fn stop_watch(&self, session_id: &str) -> bool {
        match self.watches.remove(session_id) {
            Some((_, entry)) => { if let Some(a) = entry.abort.lock().take() { a.abort(); } true }
            None => false,
        }
    }
    pub(crate) fn list_watches(&self) -> Vec<GitPrWatchInfo> {
        self.watches.iter().map(|e| e.value().info.lock().clone()).collect()
    }
}

#[tauri::command]
pub async fn git_pr_watch_start(app: AppHandle, window: tauri::Window, session_id: String, interval_secs: Option<u64>) -> Result<GitPrWatchInfo> {
    let root = root_of(&app, window.label())?;
    let mgr: Arc<crate::ai::agent::manager::AgentManager> = app.state::<Arc<crate::ai::agent::manager::AgentManager>>().inner().clone();
    let watches: Arc<PrWatchState> = app.state::<Arc<PrWatchState>>().inner().clone();
    pr_watch_start_in(mgr, watches, root, session_id, interval_secs).await
}

#[tauri::command]
pub fn git_pr_watch_stop(app: AppHandle, session_id: String) -> Result<bool> {
    let watches: Arc<PrWatchState> = app.state::<Arc<PrWatchState>>().inner().clone();
    Ok(watches.stop_watch(&session_id))
}

#[tauri::command]
pub fn git_pr_watch_list(app: AppHandle) -> Result<Vec<GitPrWatchInfo>> {
    let watches: Arc<PrWatchState> = app.state::<Arc<PrWatchState>>().inner().clone();
    Ok(watches.watches.iter().map(|e| e.value().info.lock().clone()).collect())
}

// ───────────────────────── tests ─────────────────────────
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pr_args_url_and_info_parsing() {
        assert_eq!(pr_create_args("  Fix bug ", "Body", false, None), vec!["pr", "create", "--title", "Fix bug", "--body", "Body"]);
        let args = pr_create_args("T", "", true, Some(" main "));
        assert!(args.contains(&"--draft".to_string()));
        assert_eq!(args[args.len() - 2..], ["--base", "main"]);
        assert_eq!(parse_pr_url("Creating pull request for main into develop at https://github.com/o/r/pull/42\n").as_deref(), Some("https://github.com/o/r/pull/42"));
        assert_eq!(parse_pr_url("a pull request for branch \"main\" already exists:\nhttps://github.com/o/r/pull/7").as_deref(), Some("https://github.com/o/r/pull/7"));
        assert_eq!(parse_pr_url("no url here"), None);
        let info = parse_pr_info(r#"{"number":42,"title":"T","url":"https://github.com/o/r/pull/42","state":"OPEN","isDraft":true,"headRefName":"feat/x"}"#).unwrap();
        assert_eq!(info.number, Some(42)); assert!(info.is_draft); assert_eq!(info.head_ref_name.as_deref(), Some("feat/x"));
        assert!(parse_pr_info("not json").is_none());
    }
    fn snap(state: &str, lint: &str) -> GitPrSnapshot {
        GitPrSnapshot { number: Some(7), title: Some("T".into()), url: Some("https://github.com/o/r/pull/7".into()), state: state.into(), is_draft: false, mergeable: "MERGEABLE".into(), review_decision: String::new(), checks: vec![format!("lint=COMPLETED/{lint}"), "test=COMPLETED/SUCCESS".into()], reviews: vec![] }
    }

    #[test]
    fn pr_snapshot_parsing_and_change_events() {
        let j = r#"{"number":7,"title":"T","url":"https://github.com/o/r/pull/7","state":"OPEN","isDraft":false,"mergeable":"MERGEABLE","reviewDecision":"APPROVED","statusCheckRollup":[{"__typename":"CheckRun","name":"lint","status":"COMPLETED","conclusion":"FAILURE"},{"__typename":"StatusContext","context":"ci","state":"SUCCESS"}],"reviews":[{"author":{"login":"sam"},"state":"APPROVED"}]}"#;
        let s = parse_pr_snapshot(j).unwrap();
        assert_eq!(s.failing_checks(), vec!["lint"]);
        assert!(s.checks_completed());
        assert!(s.checks.contains(&"ci=SUCCESS".to_string()), "{:?}", s.checks);
        // no change -> no events
        assert!(pr_change_events(&s, &s).is_empty());
        // newly failing, then recovery, then merged
        let ok = snap("OPEN", "SUCCESS");
        let bad = snap("OPEN", "FAILURE");
        assert!(pr_change_events(&ok, &bad).iter().any(|e| e.contains("newly failing: lint")), "{:?}", pr_change_events(&ok, &bad));
        assert!(pr_change_events(&bad, &ok).iter().any(|e| e.contains("all checks are passing")), "{:?}", pr_change_events(&bad, &ok));
        let merged = snap("MERGED", "SUCCESS");
        assert!(pr_change_events(&ok, &merged).iter().any(|e| e.contains("OPEN → MERGED")));
        assert!(merged.is_terminal());
        let conflict = GitPrSnapshot { mergeable: "CONFLICTING".into(), ..snap("OPEN", "SUCCESS") };
        assert!(pr_change_events(&ok, &conflict).iter().any(|e| e.contains("conflicts")));
    }

    #[tokio::test]
    async fn pr_watch_loop_wakes_agent_on_changes_and_stops_at_merge() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct OkProvider;
        #[async_trait::async_trait]
        impl crate::ai::llm::LlmProvider for OkProvider {
            async fn stream(&self, req: &crate::ai::llm::LlmRequest, tx: tokio::sync::mpsc::Sender<crate::ai::llm::LlmEvent>, _c: tokio_util::sync::CancellationToken) -> crate::error::Result<()> {
                use crate::ai::llm::{LlmEvent, StopReason};
                let text = if req.purpose == "title" { "T" } else { "ok" };
                let _ = tx.send(LlmEvent::MessageStart { model: req.model.model.clone() }).await;
                let _ = tx.send(LlmEvent::TextDelta { index: 0, text: text.into() }).await;
                let _ = tx.send(LlmEvent::Stop { reason: StopReason::EndTurn, detail: None }).await;
                Ok(())
            }
            async fn list_models(&self) -> crate::error::Result<Vec<String>> { Ok(vec![]) }
            async fn embed(&self, _m: &str, _i: &[String]) -> crate::error::Result<Vec<Vec<f32>>> { Ok(vec![]) }
            fn name(&self) -> &'static str { "ok" }
        }
        let ws = crate::ai::agent::testutil::temp_workspace();
        // A catalog model no other test submits turns with (the default model would pollute parallel tests
        // that resolve it while this provider is registered).
        { let mut m = crate::ai::llm::TEST_PROVIDERS.lock(); m.get_or_insert_with(Default::default).insert("gemini-2.5-pro".into(), Arc::new(OkProvider)); }
        let mgr = Arc::new(crate::ai::agent::manager::AgentManager::new());
        let h = mgr.create_session(Some(ws.path().to_path_buf()), Some("agent".into()), Some("gemini-2.5-pro".into()), None, false, None).await.unwrap();
        let sid = h.id();
        let watches = Arc::new(PrWatchState::default());
        let baseline = snap("OPEN", "SUCCESS");
        let entry = Arc::new(PrWatchEntry { info: parking_lot::Mutex::new(GitPrWatchInfo { session_id: sid.clone(), number: Some(7), title: Some("T".into()), url: baseline.url.clone(), branch: "feat".into(), wakes: 0, last_event: None }), snapshot: parking_lot::Mutex::new(baseline.clone()), abort: parking_lot::Mutex::new(None) });
        watches.watches.insert(sid.clone(), entry.clone());
        let seq: Arc<Vec<GitPrSnapshot>> = Arc::new(vec![baseline.clone(), snap("OPEN", "FAILURE"), snap("OPEN", "SUCCESS"), snap("MERGED", "SUCCESS")]);
        let idx = Arc::new(AtomicUsize::new(0));
        let seq2 = seq.clone(); let idx2 = idx.clone();
        let fetch: PrSnapshotFetch = Arc::new(move |_root: PathBuf| {
            let seq = seq2.clone(); let idx = idx2.clone();
            Box::pin(async move { let i = idx.fetch_add(1, Ordering::SeqCst).min(seq.len() - 1); Some(seq[i].clone()) })
        });
        tokio::spawn(pr_watch_loop(mgr.clone(), watches.clone(), sid.clone(), ws.path().to_path_buf(), std::time::Duration::from_millis(20), fetch));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while watches.watches.contains_key(&sid) && std::time::Instant::now() < deadline { tokio::time::sleep(std::time::Duration::from_millis(25)).await; }
        assert!(!watches.watches.contains_key(&sid), "watch loop stopped after merge");
        for _ in 0..400 { if !h.is_running() { break; } tokio::time::sleep(std::time::Duration::from_millis(25)).await; }
        assert_eq!(entry.info.lock().wakes, 3, "fail + recovery + merged each woke the thread");
        let texts: Vec<String> = h.session.lock().messages.iter().filter(|m| m.role == crate::ai::agent::session::MessageRole::User).map(|m| m.text()).collect();
        assert_eq!(texts.iter().filter(|t| t.contains("[PR watch]")).count(), 3, "{texts:?}");
        { let mut m = crate::ai::llm::TEST_PROVIDERS.lock(); if let Some(map) = m.as_mut() { map.remove("gemini-2.5-pro"); } }
    }

    fn repo_fixture() -> (tempfile::TempDir, Repository) {
        let d = tempfile::tempdir().unwrap();
        let repo = Repository::init(d.path()).unwrap();
        { let mut cfg = repo.config().unwrap(); cfg.set_str("user.name", "Tester").unwrap(); cfg.set_str("user.email", "t@example.com").unwrap(); }
        std::fs::write(d.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(d.path().join("b.txt"), "b\n").unwrap();
        stage_sync(d.path(), &["a.txt".into(), "b.txt".into()]).unwrap();
        {
            let sig = signature(&repo);
            let tree = { let mut i = repo.index().unwrap(); let t = i.write_tree().unwrap(); repo.find_tree(t).unwrap() };
            repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[]).unwrap();
        }
        (d, repo)
    }
    #[test]
    fn status_diff_stage_commit_flow() {
        let (d, _repo) = repo_fixture();
        let root = d.path();
        let st = status_sync(root).unwrap();
        assert!(st.is_repo); assert!(st.branch.is_some(), "branch should be known on a fresh repo");
        assert!(st.staged.is_empty() && st.unstaged.is_empty() && st.untracked.is_empty());
        std::fs::write(root.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        std::fs::write(root.join("c.txt"), "new\n").unwrap();
        let st = status_sync(root).unwrap();
        assert_eq!(st.unstaged.len(), 1); assert_eq!(st.unstaged[0].status, GitFileStatus::Modified);
        assert_eq!(st.untracked.len(), 1); assert!(st.untracked[0].path.ends_with("c.txt"));
        let diff = diff_sync(root, None, false, None).unwrap();
        assert!(diff.contains("-two") && diff.contains("+TWO") && diff.contains("+three"), "{diff}");
        assert!(diff.contains("c.txt") && diff.contains("+new"), "untracked content shown: {diff}");
        stage_sync(root, &["a.txt".into()]).unwrap();
        let st = status_sync(root).unwrap();
        assert_eq!(st.staged.len(), 1); assert!(st.unstaged.is_empty());
        let sd = diff_sync(root, None, true, None).unwrap(); assert!(sd.contains("+TWO"));
        unstage_sync(root, Some(&["a.txt".into()])).unwrap();
        assert!(status_sync(root).unwrap().staged.is_empty());
        stage_sync(root, &["a.txt".into(), "c.txt".into()]).unwrap();
        assert!(commit_sync(root, "   ", false, false).is_err(), "empty message rejected");
        let sha = commit_sync(root, "second change\n\nbody here", false, true).unwrap();
        assert_eq!(sha.len(), 40);
        assert!(commit_sync(root, "nothing", false, false).is_err(), "no staged changes rejected");
        let st = status_sync(root).unwrap();
        assert!(st.staged.is_empty() && st.untracked.is_empty());
        // decorations + log
        let repo = open(root).unwrap();
        let decos = ref_decorations(&repo);
        let head = head_commit(&repo).unwrap();
        let c = to_commit(&head, &decos);
        assert_eq!(c.summary, "second change"); assert!(c.body.starts_with("body here") && c.body.contains("Signed-off-by: Tester")); assert!(c.refs.iter().any(|r| r == "HEAD"));
        assert!(touches_path(&repo, &head, Path::new("a.txt")));
        assert!(!touches_path(&repo, &head, Path::new("b.txt")));
    }
    #[test]
    fn checkout_and_branches() {
        let (d, repo) = repo_fixture();
        checkout_sync(d.path(), "feature", true).unwrap();
        assert_eq!(repo.head().unwrap().shorthand().ok(), Some("feature"));
        let main_name = repo.branches(Some(BranchType::Local)).unwrap().flatten().filter_map(|(b, _)| b.name().ok().flatten().map(String::from)).find(|n| n != "feature").unwrap();
        checkout_sync(d.path(), &main_name, false).unwrap();
        assert_eq!(repo.head().unwrap().shorthand().ok(), Some(main_name.as_str()));
    }
    #[test]
    fn worktree_porcelain_parse() {
        let txt = "worktree /r/main\nHEAD abc\nbranch refs/heads/main\n\nworktree /r/.caret/worktrees/x\nHEAD def\nbranch refs/heads/agent/x\nlocked\n\nworktree /r/d\nHEAD 123\ndetached\n";
        let w = parse_worktrees(txt);
        assert_eq!(w.len(), 3); assert!(w[0].is_main); assert_eq!(w[1].branch.as_deref(), Some("agent/x")); assert!(w[1].is_locked); assert!(w[2].branch.is_none());
    }
}
