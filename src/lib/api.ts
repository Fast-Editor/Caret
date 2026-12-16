/**
 * Typed command catalog. Every function maps 1:1 to a Rust `#[tauri::command]`.
 * Argument names are camelCase here and snake_case in Rust (Tauri converts).
 */
import type * as T from '@/types'
import { invoke, channel, type Channel } from './tauri'

const apiBase = {
  app: {
    info: () => invoke<T.AppInfo>('app_info'),
    processStats: () => invoke<T.ProcessStats>('app_process_stats'),
    openExternal: (url: string) => invoke<void>('app_open_external', { url }),
    showInFolder: (path: string) => invoke<void>('app_show_in_folder', { path }),
    openDevtools: () => invoke<void>('app_open_devtools'),
    log: (level: 'debug' | 'info' | 'warn' | 'error', message: string) => invoke<void>('app_log', { level, message }),
    /** OS desktop notification (tauri-plugin-notification). Gated by settings.notifications in src/lib/desktopNotifications.ts. */
    notifyDesktop: (title: string, body: string) => invoke<void>('app_notify_desktop', { title, body }),
  },

  workspace: {
    open: (path: string) => invoke<T.WorkspaceInfo>('workspace_open', { path }),
    current: () => invoke<T.WorkspaceInfo | null>('workspace_current'),
    close: () => invoke<void>('workspace_close'),
    recent: () => invoke<T.RecentWorkspace[]>('workspace_recent'),
    removeRecent: (path: string) => invoke<void>('workspace_remove_recent', { path }),
    ensureProjectDir: () => invoke<string>('workspace_ensure_project_dir'),
  },

  /** Caret windows (docs/MULTI_WINDOW.md). The calling window is implicit in `api.workspace.*`. */
  window: {
    /** Open a new window, empty or showing `path`; resolves to its label (`w2`, `w3`, …). */
    new: (path?: string | null) => invoke<string>('window_new', { path: path ?? null }),
    list: () => invoke<T.WindowSummary[]>('window_list'),
    focus: (label: string) => invoke<void>('window_focus', { label }),
    close: (label: string) => invoke<void>('window_close', { label }),
  },

  fs: {
    readDir: (path: string, showHidden = true) => invoke<T.DirEntry[]>('fs_read_dir', { path, showHidden }),
    readFile: (path: string, maxBytes?: number) => invoke<T.FileContent>('fs_read_file', { path, maxBytes }),
    writeFile: (path: string, content: string, opts?: { createDirs?: boolean; lineEnding?: 'lf' | 'crlf' }) =>
      invoke<T.WriteResult>('fs_write_file', { path, content, createDirs: opts?.createDirs ?? true, lineEnding: opts?.lineEnding }),
    stat: (path: string) => invoke<T.FileStat>('fs_stat', { path }),
    exists: (path: string) => invoke<boolean>('fs_exists', { path }),
    create: (path: string, kind: 'file' | 'dir') => invoke<void>('fs_create', { path, kind }),
    rename: (from: string, to: string) => invoke<void>('fs_rename', { from, to }),
    delete: (paths: string[], trash = true) => invoke<void>('fs_delete', { paths, trash }),
    copy: (from: string, to: string) => invoke<void>('fs_copy', { from, to }),
    move: (from: string, to: string) => invoke<void>('fs_move', { from, to }),
    quickOpen: (query: string, limit = 50) => invoke<T.QuickOpenResult[]>('fs_quick_open', { query, limit }),
    /** State of the quick-open index (partial / ignored tier merged); never waits for a build. */
    indexStatus: () => invoke<T.QuickOpenIndexStatus>('fs_index_status'),
    readImage: (path: string) => invoke<{ dataBase64: string; mime: string }>('fs_read_image', { path }),
    /** All non-ignored file paths (relative) — used for @-mention pickers; capped. */
    listFiles: (limit = 20000) => invoke<string[]>('fs_list_files', { limit }),
  },

  search: {
    /** Streams results into `onEvent`; resolves with a searchId usable for cancel. */
    text: (query: T.SearchQuery, onEvent: (e: T.SearchStreamEvent) => void) =>
      invoke<string>('search_text', { query, onEvent: channel(onEvent) }),
    cancel: (searchId: string) => invoke<void>('search_cancel', { searchId }),
    replace: (req: T.ReplaceRequest) => invoke<T.ReplaceResult>('search_replace', { req }),
  },

  git: {
    status: () => invoke<T.GitStatus>('git_status'),
    diff: (opts: { path?: string; staged?: boolean; base?: string }) => invoke<string>('git_diff', opts),
    diffStat: (base?: string) => invoke<T.GitDiffStat>('git_diff_stat', { base }),
    stage: (paths: string[]) => invoke<void>('git_stage', { paths }),
    unstage: (paths: string[]) => invoke<void>('git_unstage', { paths }),
    stageAll: () => invoke<void>('git_stage_all'),
    unstageAll: () => invoke<void>('git_unstage_all'),
    discard: (paths: string[]) => invoke<void>('git_discard', { paths }),
    commit: (message: string, opts?: { amend?: boolean; signoff?: boolean }) =>
      invoke<string>('git_commit', { message, amend: opts?.amend ?? false, signoff: opts?.signoff ?? false }),
    log: (opts?: { limit?: number; skip?: number; path?: string; rev?: string }) => invoke<T.GitCommit[]>('git_log', { ...opts }),
    commitFiles: (sha: string) => invoke<T.GitCommitFile[]>('git_commit_files', { sha }),
    showFile: (path: string, rev: string) => invoke<string>('git_show_file', { path, rev }),
    blame: (path: string) => invoke<T.GitBlameLine[]>('git_blame', { path }),
    branches: () => invoke<T.GitBranch[]>('git_branches'),
    checkout: (ref: string, create = false) => invoke<void>('git_checkout', { ref, create }),
    createBranch: (name: string, checkout = true) => invoke<void>('git_create_branch', { name, checkout }),
    deleteBranch: (name: string, force = false) => invoke<void>('git_delete_branch', { name, force }),
    push: (opts?: { remote?: string; branch?: string; setUpstream?: boolean; force?: boolean }) => invoke<T.GitRemoteOpResult>('git_push', { ...opts }),
    pull: (rebase = false) => invoke<T.GitRemoteOpResult>('git_pull', { rebase }),
    fetch: () => invoke<T.GitRemoteOpResult>('git_fetch'),
    stash: (message?: string) => invoke<T.GitRemoteOpResult>('git_stash', { message }),
    stashPop: () => invoke<T.GitRemoteOpResult>('git_stash_pop'),
    createPr: (opts: { title: string; body?: string; draft?: boolean; base?: string }) => invoke<T.GitPrCreateResult>('git_create_pr', { ...opts }),
    prView: () => invoke<T.GitPrInfo | null>('git_pr_view'),
    watchStart: (sessionId: string, intervalSecs?: number) => invoke<T.GitPrWatchInfo>('git_pr_watch_start', { sessionId, intervalSecs }),
    watchStop: (sessionId: string) => invoke<boolean>('git_pr_watch_stop', { sessionId }),
    watchList: () => invoke<T.GitPrWatchInfo[]>('git_pr_watch_list'),
    worktrees: () => invoke<T.GitWorktree[]>('git_worktrees'),
    worktreeAdd: (path: string, branch: string, createBranch = true) => invoke<T.GitWorktree>('git_worktree_add', { path, branch, createBranch }),
    worktreeRemove: (path: string, force = false) => invoke<void>('git_worktree_remove', { path, force }),
    init: () => invoke<void>('git_init'),
    remotes: () => invoke<{ name: string; url: string }[]>('git_remotes'),
    defaultBranch: () => invoke<string | null>('git_default_branch'),
  },

  pty: {
    spawn: (options: T.PtySpawnOptions, onEvent: (e: T.PtyEventExt) => void) =>
      invoke<T.PtyInfo>('pty_spawn', { options, onEvent: channel(onEvent) }),
    write: (id: string, data: string) => invoke<void>('pty_write', { id, data }),
    resize: (id: string, cols: number, rows: number) => invoke<void>('pty_resize', { id, cols, rows }),
    kill: (id: string) => invoke<void>('pty_kill', { id }),
    list: () => invoke<T.PtyInfo[]>('pty_list'),
    readBuffer: (id: string, lines = 200) => invoke<string>('pty_read_buffer', { id, lines }),
    runCommand: (command: string, cwd?: string, timeoutMs = 60000) =>
      invoke<{ stdout: string; stderr: string; code: number | null; timedOut: boolean }>('pty_run_command', { command, cwd, timeoutMs }),
  },

  lsp: {
    configs: (root?: string | null) => invoke<T.LspConfigEntry[]>('lsp_configs', { root: root ?? null }),
    /** `npm install` the server into ~/.caret/lsp; resolves with the refreshed entry. */
    install: (configId: string, root?: string | null) => invoke<T.LspConfigEntry>('lsp_install', { configId, root: root ?? null }),
    start: (configId: string, root: string, onMessage: (m: T.LspRawMessage) => void) =>
      invoke<T.LspServerStatus>('lsp_start', { configId, root, onMessage: channel(onMessage) }),
    stop: (serverId: string) => invoke<void>('lsp_stop', { serverId }),
    send: (serverId: string, message: T.LspRawMessage) => invoke<void>('lsp_send', { serverId, message }),
    status: () => invoke<T.LspServerStatus[]>('lsp_status'),
    diagnostics: () => invoke<T.FileDiagnostics[]>('lsp_diagnostics'),
    diagnosticsFor: (path: string) => invoke<T.FileDiagnostics[]>('lsp_diagnostics_for', { path }),
    /** UI pushes diagnostics it computed (e.g. Monaco TS worker) so agent tools can read them. */
    reportDiagnostics: (diags: T.FileDiagnostics) => invoke<void>('lsp_report_diagnostics', { diags }),
  },

  dialog: {
    /** Nil-safe native folder picker; rejects with code `dialog_unavailable` when the system panel cannot be shown. */
    pickFolder: (options?: { title?: string; defaultPath?: string }) => invoke<string | null>('dialog_pick_folder', { options: options ?? null }),
  },

  settings: {
    get: () => invoke<T.SettingsScopes>('settings_get'),
    update: (patch: T.SettingsPatch, scope: 'user' | 'workspace' = 'user') => invoke<T.Settings>('settings_update', { patch, scope }),
    reset: (scope: 'user' | 'workspace') => invoke<T.Settings>('settings_reset', { scope }),
    setSecret: (id: string, value: string) => invoke<void>('settings_set_secret', { id, value }),
    deleteSecret: (id: string) => invoke<void>('settings_delete_secret', { id }),
    listSecrets: () => invoke<string[]>('settings_list_secrets'),
    path: (scope: 'user' | 'workspace' | 'keybindings') => invoke<string>('settings_path', { scope }),
    listRemoteModels: (providerId: string) => invoke<string[]>('models_list_remote', { providerId }),
    testModel: (modelId: string) => invoke<{ ok: boolean; message: string; latencyMs: number }>('models_test', { modelId }),
    importEnvKeys: () => invoke<string[]>('settings_import_env_keys'),
  },

  chat: {
    /** Register the single agent event stream. Call once at startup (re-call after HMR). */
    /** `client` identifies this page (desktop webview or a remote browser) so several UIs receive events at once. */
    subscribe: (onEvent: (e: T.AgentEvent) => void, client?: string) => invoke<void>('chat_subscribe', { onEvent: channel(onEvent), client }),
    listSessions: (includeArchived = false) => invoke<T.ChatSessionSummary[]>('chat_list_sessions', { includeArchived }),
    createSession: (opts?: { mode?: T.ModeId; modelId?: string; title?: string; useWorktree?: boolean; agentId?: string }) => invoke<T.ChatSession>('chat_create_session', { ...opts }),
    getSession: (sessionId: string) => invoke<T.ChatSession>('chat_get_session', { sessionId }),
    deleteSession: (sessionId: string) => invoke<void>('chat_delete_session', { sessionId }),
    renameSession: (sessionId: string, title: string) => invoke<void>('chat_rename_session', { sessionId, title }),
    duplicateSession: (sessionId: string) => invoke<T.ChatSession>('chat_duplicate_session', { sessionId }),
    pinSession: (sessionId: string, pinned: boolean) => invoke<void>('chat_pin_session', { sessionId, pinned }),
    archiveSession: (sessionId: string, archived: boolean) => invoke<void>('chat_archive_session', { sessionId, archived }),
    exportSession: (sessionId: string, format: 'markdown' | 'json') => invoke<string>('chat_export_session', { sessionId, format }),
    send: (req: T.SendMessageRequest) => invoke<void>('chat_send', { req }),
    stop: (sessionId: string) => invoke<void>('chat_stop', { sessionId }),
    approve: (approvalId: string, option: T.ApprovalOption) => invoke<void>('chat_approve', { approvalId, option }),
    answerQuestion: (questionId: string, answer: string) => invoke<void>('chat_answer_question', { questionId, answer }),
    queueRemove: (sessionId: string, queuedId: string) => invoke<void>('chat_queue_remove', { sessionId, queuedId }),
    queueSendNow: (sessionId: string, queuedId: string) => invoke<void>('chat_queue_send_now', { sessionId, queuedId }),
    acceptChanges: (sessionId: string, changeIds: string[] | 'all') => invoke<void>('chat_accept_changes', { sessionId, changeIds: changeIds === 'all' ? null : changeIds }),
    rejectChanges: (sessionId: string, changeIds: string[] | 'all') => invoke<void>('chat_reject_changes', { sessionId, changeIds: changeIds === 'all' ? null : changeIds }),
    pendingChanges: (sessionId: string) => invoke<T.PendingChange[]>('chat_pending_changes', { sessionId }),
    changeDiff: (changeId: string) => invoke<T.PendingChange>('chat_change_diff', { changeId }),
    checkpoints: (sessionId: string) => invoke<T.Checkpoint[]>('chat_checkpoints', { sessionId }),
    restoreCheckpoint: (sessionId: string, checkpointId: string) => invoke<string[]>('chat_restore_checkpoint', { sessionId, checkpointId }),
    setTodos: (sessionId: string, todos: T.TodoItem[]) => invoke<void>('chat_set_todos', { sessionId, todos }),
    summarize: (sessionId: string) => invoke<void>('chat_summarize', { sessionId }),
    setMode: (sessionId: string, mode: T.ModeId) => invoke<void>('chat_set_mode', { sessionId, mode }),
    setModel: (sessionId: string, modelId: string) => invoke<void>('chat_set_model', { sessionId, modelId }),
    regenerate: (sessionId: string, messageId: string) => invoke<void>('chat_regenerate', { sessionId, messageId }),
    editMessage: (sessionId: string, messageId: string, text: string) => invoke<void>('chat_edit_message', { sessionId, messageId, text }),
    modes: () => invoke<{ id: string; name: string; description: string; icon?: string; builtin: boolean; tools: string[] | 'all' | 'readonly' }[]>('chat_list_modes'),
    contextPreview: (items: T.ContextItem[]) => invoke<{ totalTokens: number; items: { id: string; tokens: number; truncated: boolean }[] }>('chat_context_preview', { items }),
    mentionCandidates: (kind: T.ContextItemKind, query: string, limit = 30) => invoke<T.ContextItem[]>('chat_mention_candidates', { kind, query, limit }),
    toolCatalog: () => invoke<{ name: string; displayName: string; description: string; group: string; readonly: boolean }[]>('chat_tool_catalog'),
    /** Inject into the running turn (built-in agent) or send-now (ACP agents); idle sessions behave like `send`. */
    steer: (req: T.SendMessageRequest) => invoke<void>('chat_steer', { req }),
    queueUpdate: (sessionId: string, queuedId: string, text: string, context?: T.ContextItem[]) => invoke<void>('chat_queue_update', { sessionId, queuedId, text, context }),
    queueMove: (sessionId: string, queuedId: string, index: number) => invoke<void>('chat_queue_move', { sessionId, queuedId, index }),
    // thread lifecycle, title regeneration, message search (docs/THREADS.md)
    /** `until` in unix ms; null un-snoozes. */
    snoozeSession: (sessionId: string, until: number | null) => invoke<T.ChatSessionSummary>('chat_snooze_session', { sessionId, until }),
    settleSession: (sessionId: string, settled: boolean) => invoke<T.ChatSessionSummary>('chat_settle_session', { sessionId, settled }),
    /** Summaries from every workspace's session store (each carries `workspaceRoot`). */
    listSessionsAll: (includeArchived = false) => invoke<T.ChatSessionSummary[]>('chat_list_sessions_all', { includeArchived }),
    regenerateTitle: (sessionId: string) => invoke<string>('chat_regenerate_title', { sessionId }),
    searchMessages: (query: string, opts?: { includeArchived?: boolean; allWorkspaces?: boolean; limit?: number }) => invoke<T.MessageSearchHit[]>('chat_search_messages', { query, includeArchived: opts?.includeArchived ?? false, allWorkspaces: opts?.allWorkspaces ?? false, limit: opts?.limit ?? 50 }),
    /** Clone a thread; with `messageId` the fork keeps history up to and including that message. */
    forkSession: (sessionId: string, messageId?: string) => invoke<T.ChatSession>('chat_fork_session', { sessionId, messageId }),
    /** Move an idle thread to another agent and/or model; the conversation is transferred within `chat.handoffBudgetTokens`. */
    handoffSession: (sessionId: string, target: { agentId?: string; modelId?: string }) => invoke<T.ChatSession>('chat_handoff_session', { sessionId, agentId: target.agentId, modelId: target.modelId }),
    /** Send one prompt to several models at once (one session per model, same `fanOutGroup`). Returns the session ids. */
    fanOut: (req: T.FanOutRequest) => invoke<string[]>('chat_fan_out', { ...req }),
    /** Per-thread permission mode; `null` returns the thread to the settings default. Live ACP sessions get the mapped mode. */
    setPermissionMode: (sessionId: string, mode: T.PermissionMode | null) => invoke<T.ChatSession>('chat_set_permission_mode', { sessionId, mode }),
    worktreeStatus: (sessionId: string) => invoke<T.WorktreeStatus>('chat_worktree_status', { sessionId }),
    worktreeCleanupPreview: () => invoke<T.WorktreeCleanupCandidate[]>('chat_worktree_cleanup_preview'),
    worktreeCleanup: (sessionIds: string[]) => invoke<T.WorktreeCleanupReport>('chat_worktree_cleanup', { sessionIds }),
    /** Scratch thread: its own git repo under ~/.caret/scratch/<id>; works with no folder open. */
    createScratchSession: (opts?: { mode?: T.ModeId; modelId?: string; title?: string; agentId?: string }) => invoke<T.ChatSession>('chat_create_scratch_session', { ...opts }),
    /** Move a scratch thread's folder to `targetDir` (new or empty) and re-home the session there. */
    promoteScratch: (sessionId: string, targetDir: string) => invoke<T.ChatSession>('chat_promote_scratch', { sessionId, targetDir }),
  },

  ai: {
    complete: (req: T.CompletionRequest) => invoke<T.CompletionResult>('ai_complete', { req }),
    nextEdit: (req: T.NextEditRequest) => invoke<T.NextEditResult>('ai_next_edit', { req }),
    inlineEdit: (req: T.InlineEditRequest, onEvent: (e: T.InlineEditEvent) => void) => invoke<void>('ai_inline_edit', { req, onEvent: channel(onEvent) }),
    cancel: (requestId: string) => invoke<void>('ai_cancel', { requestId }),
    terminalCommand: (req: T.TerminalCommandRequest) => invoke<T.TerminalCommandResult>('ai_terminal_command', { req }),
    terminalFix: (req: T.TerminalFixRequest) => invoke<T.TerminalCommandResult>('ai_terminal_fix', { req }),
    terminalSuggest: (req: T.TerminalSuggestRequest) => invoke<T.TerminalSuggestResult>('ai_terminal_suggest', { req }),
    apply: (req: T.ApplyRequest) => invoke<T.ApplyResult>('ai_apply', { req }),
    commitMessage: (req: T.CommitMessageRequest) => invoke<T.CommitMessageResult>('ai_commit_message', { req }),
    review: (req: T.ReviewRequest, onEvent: (e: T.ReviewStreamEvent) => void) => invoke<string>('ai_review', { req, onEvent: channel(onEvent) }),
    reviews: () => invoke<T.ReviewResult[]>('ai_review_list'),
    dismissReview: (reviewId: string) => invoke<void>('ai_review_dismiss', { reviewId }),
    dismissFinding: (reviewId: string, findingId: string) => invoke<void>('ai_review_dismiss_finding', { reviewId, findingId }),
  },

  rules: {
    list: () => invoke<T.RuleInfo[]>('rules_list'),
    read: (ruleId: string) => invoke<string>('rules_read', { ruleId }),
    create: (opts: { name: string; kind: T.RuleKind; globs?: string[]; description?: string; content: string; scope: 'project' | 'user' }) => invoke<T.RuleInfo>('rules_create', { ...opts }),
    toggle: (ruleId: string, enabled: boolean) => invoke<void>('rules_toggle', { ruleId, enabled }),
    delete: (ruleId: string) => invoke<void>('rules_delete', { ruleId }),
  },
  memories: {
    list: () => invoke<T.MemoryItem[]>('memories_list'),
    add: (text: string, title?: string) => invoke<T.MemoryItem>('memories_add', { text, title }),
    update: (memoryId: string, text: string) => invoke<void>('memories_update', { memoryId, text }),
    delete: (memoryId: string) => invoke<void>('memories_delete', { memoryId }),
    toggle: (memoryId: string, enabled: boolean) => invoke<void>('memories_toggle', { memoryId, enabled }),
  },
  skills: { list: () => invoke<T.SkillInfo[]>('skills_list'), read: (skillId: string) => invoke<string>('skills_read', { skillId }) },
  commands: { list: () => invoke<T.SlashCommandInfo[]>('commands_list') },
  subagents: { list: () => invoke<T.SubagentInfo[]>('subagents_list') },
  cli: {
    takePendingOpens: () => invoke<T.OpenRequest[]>('cli_take_pending_opens'),
    status: () => invoke<T.CliStatus>('cli_status'),
    install: () => invoke<T.CliStatus>('cli_install'),
    uninstall: () => invoke<T.CliStatus>('cli_uninstall'),
  },
  hooks: { list: () => invoke<T.HookInfo[]>('hooks_list') },
  plans: {
    list: () => invoke<T.PlanInfo[]>('plans_list'),
    read: (path: string) => invoke<string>('plans_read', { path }),
    setStatus: (path: string, status: T.PlanInfo['status']) => invoke<void>('plans_set_status', { path, status }),
    build: (path: string, opts?: { sessionId?: string; modelId?: string; useWorktree?: boolean }) => invoke<string>('plans_build', { path, ...opts }),
  },

  index: {
    status: () => invoke<T.IndexStatus>('index_status'),
    start: () => invoke<void>('index_start'),
    pause: () => invoke<void>('index_pause'),
    resume: () => invoke<void>('index_resume'),
    rebuild: () => invoke<void>('index_rebuild'),
    clear: () => invoke<void>('index_clear'),
    search: (query: string, opts?: { limit?: number; pathPrefix?: string }) => invoke<T.CodebaseSearchHit[]>('index_search', { query, ...opts }),
  },
  docs: {
    list: () => invoke<T.DocSource[]>('docs_list'),
    add: (url: string, name?: string, opts?: { maxPages?: number; prefix?: string }) => invoke<T.DocSource>('docs_add', { url, name, ...opts }),
    remove: (docId: string) => invoke<void>('docs_remove', { docId }),
    refresh: (docId: string) => invoke<void>('docs_refresh', { docId }),
    search: (query: string, docIds?: string[], limit = 10) => invoke<T.DocSearchHit[]>('docs_search', { query, docIds, limit }),
  },

  mcp: {
    servers: () => invoke<T.McpServerStatus[]>('mcp_list_servers'),
    configs: () => invoke<T.McpServerConfig[]>('mcp_list_configs'),
    add: (config: T.McpServerConfig, scope: 'project' | 'user') => invoke<void>('mcp_add_server', { config, scope }),
    update: (config: T.McpServerConfig) => invoke<void>('mcp_update_server', { config }),
    remove: (serverId: string) => invoke<void>('mcp_remove_server', { serverId }),
    toggle: (serverId: string, enabled: boolean) => invoke<void>('mcp_toggle_server', { serverId, enabled }),
    restart: (serverId: string) => invoke<void>('mcp_restart_server', { serverId }),
    tools: () => invoke<T.McpToolInfo[]>('mcp_tools'),
    toggleTool: (serverId: string, tool: string, enabled: boolean) => invoke<void>('mcp_toggle_tool', { serverId, tool, enabled }),
    resources: (serverId?: string) => invoke<T.McpResourceInfo[]>('mcp_resources', { serverId }),
    readResource: (serverId: string, uri: string) => invoke<T.McpToolResult>('mcp_read_resource', { serverId, uri }),
    prompts: () => invoke<T.McpPromptInfo[]>('mcp_prompts'),
    getPrompt: (serverId: string, name: string, args: Record<string, string>) => invoke<{ role: string; text: string }[]>('mcp_get_prompt', { serverId, name, args }),
    callTool: (serverId: string, name: string, args: unknown) => invoke<T.McpToolResult>('mcp_call_tool', { serverId, name, args }),
    logs: (serverId: string) => invoke<string[]>('mcp_logs', { serverId }),
  },

  browser: {
    open: (url: string, label?: string) => invoke<T.BrowserTab>('browser_open', { url, label }),
    list: () => invoke<T.BrowserTab[]>('browser_list'),
    navigate: (tabId: string, url: string) => invoke<void>('browser_navigate', { tabId, url }),
    snapshot: (tabId: string) => invoke<T.BrowserSnapshot>('browser_snapshot', { tabId }),
    click: (tabId: string, ref: string) => invoke<void>('browser_click', { tabId, ref }),
    type: (tabId: string, ref: string, text: string, submit = false) => invoke<void>('browser_type', { tabId, ref, text, submit }),
    eval: (tabId: string, js: string) => invoke<string>('browser_eval', { tabId, js }),
    back: (tabId: string) => invoke<void>('browser_back', { tabId }),
    forward: (tabId: string) => invoke<void>('browser_forward', { tabId }),
    close: (tabId: string) => invoke<void>('browser_close', { tabId }),
  },
}

export type { Channel }

// ═══════════════════════════ Wave 1 additions ═══════════════════════════
export const apiWave1 = {
  verify: {
    run: (scope: T.VerifyScope, onEvent: (e: T.VerifyEvent) => void) => invoke<string>('verify_run', { scope, onEvent: channel(onEvent) }),
    get: (reportId: string) => invoke<T.VerificationReport>('verify_get', { reportId }),
    list: (sessionId?: string, limit = 20) => invoke<T.VerificationReport[]>('verify_list', { sessionId, limit }),
    cancel: (reportId: string) => invoke<void>('verify_cancel', { reportId }),
    latestForSession: (sessionId: string) => invoke<T.VerificationReport | null>('verify_latest', { sessionId }),
    applyFix: (reportId: string, findingId: string) => invoke<T.PendingChange | null>('verify_apply_fix', { reportId, findingId }),
  },
  sandbox: {
    status: () => invoke<T.SandboxStatus>('sandbox_status'),
    classify: (command: string, cwd?: string) => invoke<T.CommandClassification>('sandbox_classify', { command, cwd }),
    mcpToolChanges: () => invoke<T.McpToolChange[]>('mcp_tool_changes'),
    acknowledgeMcpTool: (serverId: string, tool: string) => invoke<void>('mcp_acknowledge_tool', { serverId, tool }),
  },
  pty: {
    blocks: (id: string) => invoke<T.TerminalBlock[]>('pty_blocks', { id }),
    blockOutput: (id: string, blockId: string, maxChars = 20000) => invoke<string>('pty_block_output', { id, blockId, maxChars }),
    status: (id: string) => invoke<{ status: T.ProgramStatus; title?: string; detail?: string } | null>('pty_status', { id }),
  },
  acp: {
    agents: () => invoke<T.AcpAgentStatus[]>('acp_list_agents'),
    configs: () => invoke<T.AcpAgentConfig[]>('acp_list_configs'),
    add: (config: T.AcpAgentConfig) => invoke<T.AcpAgentConfig[]>('acp_add_agent', { config }),
    remove: (agentId: string) => invoke<T.AcpAgentConfig[]>('acp_remove_agent', { agentId }),
    toggle: (agentId: string, enabled: boolean) => invoke<T.AcpAgentConfig[]>('acp_toggle_agent', { agentId, enabled }),
    probe: (agentId: string) => invoke<T.AcpAgentStatus>('acp_probe', { agentId }),
    authenticate: (agentId: string, methodId: string) => invoke<T.AcpAgentStatus>('acp_authenticate', { agentId, methodId }),
    /** Signed-in state from the vendor CLI or its credentials file. */
    accountStatus: (agentId: string) => invoke<T.AcpAccountStatus>('acp_account_status', { agentId }),
    /** Shell line that signs the user in; run it in a Caret terminal (interactive). */
    loginCommand: (agentId: string) => invoke<string | null>('acp_login_command', { agentId }),
    addAccount: (baseId: string, name: string, env: Record<string, string>) => invoke<T.AcpAgentConfig[]>('acp_add_account', { baseId, name, env }),
    setMode: (sessionId: string, modeId: string) => invoke<T.AcpAgentStatus>('acp_set_mode', { sessionId, modeId }),
    /** Change a session config option (model, effort, …); remembered per agent for future sessions. */
    setConfigOption: (sessionId: string, configId: string, value: unknown) => invoke<T.AcpAgentStatus>('acp_set_config_option', { sessionId, configId, value }),
    /** Connect the agent and create its ACP session now so modes/options are available before the first message. */
    prepareSession: (sessionId: string, agentId: string) => invoke<T.AcpAgentStatus>('acp_prepare_session', { sessionId, agentId }),
    registry: () => invoke<T.AcpRegistryEntry[]>('acp_registry'),
    install: (entryId: string) => invoke<T.AcpRegistryEntry>('acp_install', { entryId }),
    logs: (agentId: string) => invoke<string[]>('acp_logs', { agentId }),
    sessionInfo: (sessionId: string) => invoke<{ agentId: string; acpSessionId: string; modes?: { currentModeId: string; availableModes: { id: string; name: string; description?: string }[] } | null; configOptions?: T.AcpConfigOption[] | null; commands: { name: string; description?: string }[] } | null>('acp_session_info', { sessionId }),
  },
  /** Auto routing (managed Lynkr sidecar). */
  router: {
    status: () => invoke<T.RouterStatus>('router_status'),
    install: () => invoke<T.RouterStatus>('router_install'),
    restart: () => invoke<T.RouterStatus>('router_restart'),
    stop: () => invoke<T.RouterStatus>('router_stop'),
    logs: () => invoke<string[]>('router_logs'),
    previewAssignment: () => invoke<T.RouterAssignment>('router_preview_assignment'),
    setOverride: (tier: T.RouterTier, modelId: string | null) => invoke<T.RouterStatus>('router_set_override', { tier, modelId }),
  },
  /** Ports panel: local listening TCP servers. */
  ports: {
    list: () => invoke<T.ListeningPort[]>('ports_list'),
    kill: (pid: number) => invoke<void>('ports_kill', { pid }),
  },
  /** Run and Debug (Debug Adapter Protocol). Ids for threads/frames/variables are opaque. */
  debug: {
    adapters: () => invoke<T.DebugAdapterStatus[]>('debug_adapters'),
    installAdapter: (id: string) => invoke<T.DebugAdapterStatus>('debug_install_adapter', { id }),
    listConfigs: (file?: string) => invoke<T.LaunchConfig[]>('debug_list_configs', { file }),
    start: (config: T.LaunchConfig) => invoke<T.DebugSessionInfo>('debug_start', { config }),
    sessions: () => invoke<T.DebugSessionInfo[]>('debug_sessions'),
    stop: (sessionId: string) => invoke<void>('debug_stop', { sessionId }),
    continue: (sessionId: string, threadId: number) => invoke<void>('debug_continue', { sessionId, threadId }),
    next: (sessionId: string, threadId: number) => invoke<void>('debug_next', { sessionId, threadId }),
    stepIn: (sessionId: string, threadId: number) => invoke<void>('debug_step_in', { sessionId, threadId }),
    stepOut: (sessionId: string, threadId: number) => invoke<void>('debug_step_out', { sessionId, threadId }),
    pause: (sessionId: string, threadId: number) => invoke<void>('debug_pause', { sessionId, threadId }),
    restart: (sessionId: string) => invoke<void>('debug_restart', { sessionId }),
    threads: (sessionId: string) => invoke<T.DapThread[]>('debug_threads', { sessionId }),
    stackTrace: (sessionId: string, threadId: number) => invoke<T.DapStackFrame[]>('debug_stack_trace', { sessionId, threadId }),
    scopes: (sessionId: string, frameId: number) => invoke<T.DapScope[]>('debug_scopes', { sessionId, frameId }),
    variables: (sessionId: string, variablesReference: number) => invoke<T.DapVariable[]>('debug_variables', { sessionId, variablesReference }),
    evaluate: (sessionId: string, expression: string, frameId?: number, context = 'repl') => invoke<T.DapEvaluateResult>('debug_evaluate', { sessionId, expression, frameId, context }),
    setBreakpoints: (file: string, lines: number[]) => invoke<T.DebugBreakpoint[]>('debug_set_breakpoints', { file, lines }),
    breakpoints: () => invoke<[string, number[]][]>('debug_breakpoints'),
    logs: () => invoke<string[]>('debug_logs'),
  },
  review: {
    comments: (sessionId: string) => invoke<T.ReviewComment[]>('chat_review_comments', { sessionId }),
    addComment: (sessionId: string, comment: Omit<T.ReviewComment, 'id' | 'createdAt' | 'author'>) => invoke<T.ReviewComment>('chat_add_review_comment', { sessionId, comment }),
    resolveComment: (sessionId: string, commentId: string, resolved = true) => invoke<void>('chat_resolve_review_comment', { sessionId, commentId, resolved }),
    deleteComment: (sessionId: string, commentId: string) => invoke<void>('chat_delete_review_comment', { sessionId, commentId }),
    /** Send all unresolved comments to the agent as a structured follow-up turn. */
    sendComments: (sessionId: string, text?: string) => invoke<void>('chat_send_review_comments', { sessionId, text }),
    groups: (sessionId: string) => invoke<T.ReviewGroup[]>('chat_review_groups', { sessionId }),
  },
  /** Persisted, cross-session terminal command history (`~/.caret/terminal/history.jsonl`). */
  terminalHistory: {
    append: (entry: T.HistoryEntry) => invoke<void>('terminal_history_append', { entry }),
    recent: (opts: { prefix?: string; cwd?: string; limit?: number } = {}) => invoke<T.HistoryEntry[]>('terminal_history_recent', { prefix: opts.prefix, cwd: opts.cwd, limit: opts.limit }),
    search: (query: string, limit = 50) => invoke<T.HistorySearchHit[]>('terminal_history_search', { query, limit }),
    nlSearch: (query: string, limit = 50) => invoke<T.HistoryNlResult>('terminal_history_nl_search', { query, limit }),
    clear: () => invoke<void>('terminal_history_clear'),
  },
  /** Caret as an MCP server for other agents (loopback, bearer token). */
  orchestrator: {
    status: () => invoke<T.OrchestratorStatus>('orchestrator_status'),
    rotateToken: () => invoke<T.OrchestratorStatus>('orchestrator_rotate_token'),
    snippets: () => invoke<T.OrchestratorSnippets>('orchestrator_snippets'),
  },
  /** T3 Code bridge (docs/T3.md): Caret-as-provider status, T3 MCP preset, thread handoff to T3. */
  t3: {
    status: () => invoke<T.T3Status>('t3_status'),
    setToken: (token: string) => invoke<void>('t3_set_token', { token }),
    connectMcp: (url: string) => invoke<T.T3ConnectResult>('t3_connect_mcp', { url }),
    handoffThread: (sessionId: string, providerId?: string) => invoke<T.T3HandoffResult>('t3_handoff_thread', { sessionId, providerId }),
  },
}
export type ApiWave1 = typeof apiWave1

// ═══════════════════════════ remote access (`caret serve`) ═══════════════════════════
export const apiRemote = {
  /** Browser access to this Caret over the LAN / Tailscale, relayed through the desktop webview (docs/REMOTE.md). */
  remote: {
    status: () => invoke<T.RemoteStatus>('remote_status'),
    /** Issue a fresh six digit pairing code (valid five minutes, one use). */
    pairingCode: () => invoke<T.RemotePairingCode>('remote_pairing_code'),
    revokeDevice: (id: string) => invoke<T.RemoteStatus>('remote_revoke_device', { id }),
    /** Per-process executor secret for the desktop webview; refused when asked from a remote session. */
    executorSecret: () => invoke<string>('remote_executor_secret'),
    isServing: () => invoke<boolean>('remote_is_serving'),
    /** Persist `remote.enabled` and start or stop the server. */
    setEnabled: (enabled: boolean) => invoke<T.RemoteStatus>('remote_set_enabled', { enabled }),
    /** Restart on the current host/port settings. */
    restart: () => invoke<T.RemoteStatus>('remote_restart'),
  },
}
// ═══════════════════════════ Warren sandboxes (docs/WARREN.md) ═══════════════════════════
export const apiWarren = {
  /** Remote command executor: per-thread Linux instances behind one API key (Rust `warren_*`). */
  warren: {
    status: () => invoke<T.WarrenStatus>('warren_status'),
    /** Store the `sk_live_…` key under `settings.warren.apiKeyRef` in secrets.json; answers with a fresh status. */
    setKey: (key: string) => invoke<T.WarrenStatus>('warren_set_key', { key }),
    listInstances: () => invoke<T.WarrenInstance[]>('warren_list_instances'),
    getInstance: (id: string) => invoke<T.WarrenInstance>('warren_get_instance', { id }),
    /** Returns the instance in `provisioning`; poll `getInstance` until `running`. */
    createInstance: (opts: T.WarrenCreateInstanceOpts = {}) => invoke<T.WarrenInstance>('warren_create_instance', { opts }),
    instanceAction: (id: string, action: T.WarrenInstanceAction) => invoke<{ id: string; status: T.WarrenInstanceStatus }>('warren_instance_action', { id, action }),
    exec: (id: string, command: string, timeoutSecs?: number) => invoke<T.WarrenExecResult>('warren_exec', { id, command, timeoutSecs }),
    /** Signed URL for the browser terminal (ttyd, port 7681). */
    terminalUrl: (id: string, ttlSecs?: number) => invoke<T.WarrenTerminalUrl>('warren_terminal_url', { id, ttlSecs }),
    logs: (id: string, tail?: number) => invoke<{ logs: string }>('warren_logs', { id, tail }),
    /** Bind a thread to an instance; `null` creates one named after the folder. Resolves once the instance is running. */
    bindThread: (sessionId: string, instanceId: string | null) => invoke<T.SandboxBinding>('warren_bind_thread', { sessionId, instanceId }),
    unbindThread: (sessionId: string, deleteInstance: boolean) => invoke<T.ChatSession>('warren_unbind_thread', { sessionId, deleteInstance }),
    sync: (sessionId: string, direction: 'push' | 'pull') => invoke<T.SyncReport>('warren_sync', { sessionId, direction }),
  },
}
/** Full command surface: base domains plus wave-1 additions. */
export const api = {
  ...apiBase, ...apiWave1, ...apiRemote, ...apiWarren, pty: { ...apiBase.pty, ...apiWave1.pty },
  /** Usage ledger (`~/.caret/usage/YYYY-MM.jsonl`) and external agent histories; see docs/USAGE.md. */
  usage: {
    /** `workspace` limits the ledger to requests recorded in that folder (the Workspace scope on the Usage page). */
    summary: (range: T.UsageRange, groupBy: T.UsageGroupBy, workspace?: string) => invoke<T.UsageSummary>('usage_summary', { range, groupBy, workspace }),
    daily: (range: T.UsageRange, workspace?: string) => invoke<T.UsageDailyPoint[]>('usage_daily', { range, workspace }),
    recent: (limit = 50) => invoke<T.UsageEntry[]>('usage_recent', { limit }),
    exportCsv: (range: T.UsageRange, workspace?: string) => invoke<string>('usage_export_csv', { range, workspace }),
    external: (range: T.UsageRange = '30d') => invoke<T.UsageExternalReport>('usage_external', { range }),
    dir: () => invoke<string>('usage_dir'),
    /** Import usage from saved sessions into the ledger (idempotent). */
    backfill: () => invoke<T.UsageBackfillReport>('usage_backfill'),
  },
}
export type Api = typeof api
