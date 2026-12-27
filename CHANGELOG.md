# Changelog

All notable changes to Caret. The version here must match `package.json`, `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml` (`npm run release:bump <version>` keeps them in sync).

## Unreleased

- Headless remote access: `caret serve --headless [--port N] [--dist <dir>] [folder]` serves the same paired
  browser UI with **no desktop window or webview at all**. The relay hub gains a direct in-process executor
  (`src-tauri/src/remote/headless.rs`) that runs app/settings/workspace/fs/git/PR/chat commands against the Rust
  core (including `chat_subscribe` streaming as channel callbacks and `plugin:event|listen` for settings/git/fs/
  workspace events), so Caret can run under launchd/systemd or over SSH on a headless host. Frontend assets come
  from a `dist/` build on disk (`--dist` / `$CARET_REMOTE_DIST` / `./dist`). Honest limits: terminals, LSP,
  debugger, MCP, codebase index, browser tool, external ACP agents and usage commands answer
  `not_available_headless` in this mode — use GUI `caret serve` for those. New settings/commands surface:
  `ServeArgs.headless/dist`, `Hub::set_direct_executor`, `Deps.direct_executor`. See docs/REMOTE.md.
- T3 Code bridge (docs/T3.md): Caret can now be used *inside* T3 Code and T3 Code inside Caret.
  `caret acp` runs Caret's built-in agent headless as an ACP v1 agent on stdio (initialize, session/new/load with
  transcript replay, prompt streaming, cancel, set_mode, set_config_option for model/effort/permission mode), so
  registering the binary as a Local ACP command provider in T3 makes Caret threads — with your own models, tools,
  command classification and sandbox — appear in T3's desktop, web and iPhone apps, approvals answered from there.
  ACP-born sessions persist as ordinary Caret sessions (origin `t3-acp`) in `~/.caret/sessions`. Degradation is
  explicit: MCP tools, the codebase index and the browser tool need the desktop app; agent questions are posted to
  the transcript and answered with an "unanswerable here" marker instead of hanging. Settings → MCP → T3 Code
  stores a scoped T3 MCP token, probes the local `t3` CLI (`t3 status --json`), writes the `t3` streamable-HTTP
  server into `~/.caret/mcp.json` (Bearer header, file chmod 0600) so Caret's agent can call `t3_thread_*` tools,
  and shows the register-in-T3 snippet. Thread menus gain **Continue in T3 Code**: `t3 thread start --provider caret
  --json` with the budgeted history as the first prompt, the local thread marked `t3:<id>` and read-only. New
  settings `t3.enabled/mcpUrl/tokenRef/binaryPath`; commands `t3_status`, `t3_set_token`, `t3_connect_mcp`,
  `t3_handoff_thread`.
- Pull requests from Source Control: **Create pull request…** (and palette `git.createPr`) checks for an existing
  PR for the branch, prompts for title/body, pushes with `-u` when needed, and runs `gh pr create` (GitHub CLI),
  opening the PR URL. **Watch pull request** (`git.watchPr`) polls the branch's PR every two minutes and wakes the
  active thread with a `[PR watch]` follow-up when checks fail/recover, reviews land, conflicts appear, or the PR
  merges/closes (stops on merge/close, after 16 wakes or 8 fetch failures; `git.watchPrStop` ends it sooner).
  New commands `git_create_pr`, `git_pr_view`, `git_pr_watch_start`, `git_pr_watch_stop`, `git_pr_watch_list`.
- External agents: **Google Antigravity** (`agy acp`, sign in with `agy acp --login`), **Kiro** (`kiro-cli acp`),
  **Muse Code** (`muse acp`) and **fx** (`fx acp`) join Claude Code, Codex, Cursor, Grok Build, Gemini CLI,
  OpenCode, Pi and GLM in Settings → Agents.
- Warren sandboxes: agent commands can run in a persistent Linux computer instead of on this Mac. Warren
  (https://github.com/veerareddyvishal144/warren) gives every thread a gVisor instance with a shell, a home directory
  that survives sleep, and exec/files APIs behind one key. Settings → Sandboxes configures the connection (API URL, key
  in `secrets.json`, a connect-via address for SSH tunnels, Test connection), the defaults for new instances, and lists
  every instance with start / stop / sleep / restart / delete, Open terminal (signed ttyd URL in a Caret browser tab)
  and a Run-a-command box. The composer's Sandbox picker binds a thread to a new or existing instance; from then on
  `run_terminal_cmd` pushes the workspace files that changed (gitignore-aware, `warren.syncExcludes`), runs the command
  in the synced copy under `warren.remoteRoot/<folder>`, and pulls back what the command created, changed or deleted
  as pending changes, so the review list stays the source of truth while installs, builds and `rm -rf` never touch
  this machine. Sandboxed commands skip the destructive-command prompt (`warren.autoApproveCommands`; the denylist still
  blocks) and tool cards show `[warren <id>]`. New settings section `warren`, commands `warren_status`, `warren_set_key`,
  `warren_list_instances`, `warren_get_instance`, `warren_create_instance`, `warren_instance_action`, `warren_exec`,
  `warren_terminal_url`, `warren_logs`, `warren_bind_thread`, `warren_unbind_thread`, `warren_sync`, event
  `caret://warren/changed`, palette command "Sandbox: Choose where commands run…". Verified end to end against a Warren
  development daemon: bind in 1.3 s, 44-file push, command in the instance, pulled file and deletion shown as pending
  changes. See docs/WARREN.md.
- Fixed: editing a message in a Claude Code (or any external agent) thread resent it through Caret's built-in agent with
  the default model instead of the thread's agent. Edited messages now take the same route as new ones and keep the
  thread's model.
- Fixed: Claude Code's "Bypass permissions" (and Gemini's yolo, Codex's never) did not stick. Picking it on the agent
  side left Caret's thread permission mode untouched, so Caret's own prompts kept coming and the next session pulled
  the agent back to the settings default. An agent-side mode choice now mirrors into the thread's permission mode
  (clamped by `agent.maxPermissionMode`), the permission picker follows it, and a remembered agent mode is honoured
  when a new session starts.
- Markdown preview is one click away. A markdown file's tab bar shows an eye button: click opens the rendered preview
  next to the source (splitting the editor when needed, focus stays in the source, the preview follows your typing),
  Alt-click opens it in the same group; a preview tab shows an "Open Source" button back. New command
  `editor.markdownPreviewSide` (⌘K V) alongside `editor.markdownPreview` (⌘⇧V); both are in the tab context menu.
- Fixed: a new window no longer duplicates the current one. "Open last workspace on startup" ran in every window, so
  File → New Window (and a Dock-click reopen) immediately reopened the folder the existing window shows; it now runs
  only in the first window of a cold start and other windows start empty.
- Fixed: opening a folder in one window no longer switches the other windows to it. The workspace-changed event was
  still broadcast app-wide when the focused window changed folder (a phase-0 compatibility path whose last consumer
  was migrated); it now reaches only the window that changed.
- Fixed: Open Folder can no longer crash Caret. When macOS fails to provide the native Open panel (its view-bridge
  service was unavailable after hours of running, logged as `NSXPCSharedListener … com.apple.view-bridge`), the
  dialog plugin aborted the whole process with every window in it. The folder picker now creates the panel itself with
  a nil check (`dialog_pick_folder`) and, when the system dialog is unavailable, asks for the path in a text field.
- Fixed: two windows on the same folder no longer restart each other's language servers every second. Servers are
  owned by the window whose client started them (one TypeScript server per window, as in VS Code); a window's servers
  stop when it leaves the folder or closes, and the status bar and diagnostics show only that window's servers.
- Multiple windows. File → New Window (Cmd+Shift+N) opens another Caret window, empty or on a folder, and every
  window is a complete Caret for the folder it shows: explorer, editor tabs, terminals, chat threads, git, search,
  Quick Open, language servers, codebase index and MCP servers are all scoped to that folder, and two windows on
  different projects never see each other's threads, git status, knowledge or diagnostics. Open Folder / Open Recent
  from a window that already shows a folder open it in a new window (`window.openFoldersIn`, `"new"` by default,
  `"current"` replaces in place; an empty window always opens in place; "Open in New Window" on explorer folders and
  recent entries). The Window menu lists the open windows and the palette has Window: Switch Window… and Close Other
  Windows; native menu commands go to the focused window only; closing a window with unsaved files asks once for all
  of them (Save All / Don't Save / Cancel); on macOS closing the last window keeps Caret running. `caret <path>`,
  Finder "Open with" and `caret://open?…` pick a window: a folder that is already open focuses its window, a file
  inside an open folder opens there, other folders go to the focused window when it is empty, otherwise to a new
  window (or in place with `"current"`). Per-folder services (watcher, Quick Open index, LSP, index, MCP, worktree
  cleanup) start when the first window opens a folder and stop when the last one leaves; two windows on one folder
  share them. Agent threads are rooted in the window that created them and a run keeps that root and that folder's
  `.caret/settings.json` for its whole duration even when another window is focused. New commands `window_new`,
  `window_list`, `window_focus`, `window_close`; `workspace_*`, `fs_*`, `search_*`, `git_*`, `lsp_status`, `index_*`,
  `mcp_*`, `chat_list_sessions` / `chat_create_session`, knowledge and verify commands act on the calling window.
  Automation bridge: `scripts/e2e.mjs --window w2 eval …`, `?window=<label>` on `/eval` and `/screenshot`,
  `GET /windows`. See docs/MULTI_WINDOW.md and docs/CLI.md ("Which window opens it").
- Fixed: Go to Definition, Type Definition, Implementation and references that land in another file now open that
  file (Cmd+click on an import or a symbol included). Monaco can only move the caret inside the file it is showing;
  Caret never registered an editor opener, so every cross-file jump was silently dropped.
- Language servers install themselves. When a file needs a server that is published on npm (TypeScript/JavaScript,
  Pyright, JSON/CSS/HTML, YAML, Bash) and none is installed, Caret offers a one-click install into `~/.caret/lsp`
  (also from the status bar's LSP popover); `lsp.offerInstall: false` turns the prompt off. Servers are now resolved
  from the workspace's own `node_modules/.bin` first, then `~/.caret/lsp`, then PATH, so a repository that pins its
  language server uses that copy. A saved server path that no longer exists falls back to the built-in command instead
  of leaving the language without a server. New command `lsp_install`; `lsp_configs` takes the workspace root.
- Performance: opening a folder no longer freezes the window. `workspace_open` ran on the main thread and the file
  watcher walked the whole tree (node_modules included) to seed its rename cache before the command returned, which
  stalled every IPC call for 7 to 9 s on a 600 MB JavaScript checkout. The command now runs off the main thread, the
  watcher starts on a background thread without the tree walk, a rapid folder switch cancels the previous folder's
  watcher, quick-open index and codebase index runs (the scan + embeddings run also waits 1.2 s for the switch to
  settle), and the UI reloads in tiers: explorer and editor first, git status and chat threads next, then branches,
  worktrees, MCP, rules and index status. Measured here: a 32 GB Rust + Node checkout (124,818 files) went from a
  2 to 4 minute freeze to a 30 ms open. The log now shows where the time goes (`workspace opened` with per-step ms,
  `file watcher started ms=`, `index stores opened`, `lsp servers stopped`, `mcp configs reloaded`). See
  docs/PERFORMANCE.md, "Opening a folder".
- Performance: the Quick Open file index is built in two phases. The ignore-aware list is published as soon as it is
  walked and is the only thing Cmd+P, @-mentions and the agent's file list ever wait for; files hidden only by ignore
  rules are merged in afterwards from the background. Both walks stop at a cap, a wall-clock budget (new settings
  `indexing.quickOpenBudgetMs`, default 8 s, and `indexing.quickOpenIgnoredBudgetMs`, default 1.5 s) or a workspace
  switch; a capped or timed-out list is reported as partial (`fs_index_status`) and Quick Open says "showing the first
  N files". `vendor/bundle` joined the heavy-directory skip list (`target`, `node_modules`, `dist`, `build`, `out`,
  `Pods`, `DerivedData`, `.gradle`, `.terraform`, `coverage`, `.tox` were already on it).
- Fixed: `caret <path>` from the terminal now reaches the Caret you are working in. With two or more copies of
  Caret.app registered for the same bundle id (a hand-copied `/Applications/Caret.app` next to the Homebrew cask in
  `~/Applications`, or an old build directory), `open -b dev.caret.editor` could pick a copy that was not running and
  cold-start a second Caret. The launcher now asks LaunchServices which copy is running and targets it by path, then
  the copy it was installed from, then the bundle id. The installed `~/.caret/bin/caret` is refreshed on the next
  start of a Caret that carries the fix. docs/CLI.md has a "Two copies of Caret" note on removing a stray copy.
- Fixed: agent events now reach every connected UI. The event stream had a single subscriber, so a remote browser (or a
  second window) connecting through `caret serve` silently took the desktop's channel and the desktop stopped updating
  (deleted threads lingered, streaming stalled) until it re-subscribed. Each page now has its own channel.
- Fixed: sending to a thread that was deleted elsewhere refreshes the list, drops the stale selection and says so,
  instead of surfacing a raw "session <id> not found".
- Homebrew: Caret has its own tap, `brew tap fast-editor/caret && brew trust fast-editor/caret && brew install --cask caret`.
  The cask was removed from the `fast-editor/lynkr` tap; reinstall from the new tap if you used the old one.
- Website: search and sharing basics. Canonical URLs on every page, per-page Open Graph and Twitter cards with a
  1200x630 share image, robots.txt and sitemap.xml, JSON-LD (SoftwareApplication, FAQPage, Organization, WebSite on the
  home page; TechArticle and breadcrumbs on docs), a web manifest, favicon.ico, llms.txt, and a redirect from the
  secondary Vercel alias to the canonical host.
- Release: the Homebrew cask bumps itself. A workflow in the tap repository follows the latest published release
  (every 30 minutes or on demand), so publishing a GitHub release is the only manual step for Homebrew users.

## 0.2.0 — 2026-11-08

- Usage page: the ledger is backfilled once from your saved chat sessions (and on demand with **Import past sessions**), so
  history from before this release is counted; when every request is priced at $0 the page says so and the chart shows
  tokens per day instead of an empty box; external agent histories are scanned newest first with a 1 GB cap (was 200 MB,
  which cut off part of a large Claude Code history). New command `usage_backfill`.
- Usage page: the Settings User / Workspace toggle now filters the ledger to the open folder in Workspace scope (external
  agent histories stay in User scope); the JSON button creates `.caret/settings.json` when a workspace has none yet
  instead of failing to open it.
- External agents: **Cursor** (official `cursor-agent acp`, your Cursor plan) and **Grok Build** (the Grok CLI's native
  `grok agent stdio` ACP server) join Claude Code, Codex, Gemini CLI, OpenCode, Pi and GLM. Settings → Agents now shows each agent's
  sign-in state from the vendor CLI, a **Sign in** button that runs the vendor login in a Caret terminal (ChatGPT for
  Codex, Cursor, Claude, Grok, OpenCode), **Check**, and **Add account** for a second Codex / Claude / Grok account with
  its own config home (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `GROK_HOME`).
- Commands that external agents run through Caret terminals are classified and sandboxed like the built-in agent's:
  blocked commands never run, destructive ones ask, approved ones run under Seatbelt or bubblewrap
  (`acp.terminalSafety`).
- UI zoom now uses the webview's native page zoom instead of CSS `zoom` on the root. Under CSS zoom WebKit reports
  mouse positions in a different space than element rectangles, so terminal hover, selection and link clicks landed a
  few rows away from the pointer at zoom levels other than 0.
- Terminal: file paths in output are clickable (validated against cwd and the workspace root, `:line:col` and
  `(line,col)` understood) and open in the editor; ghost-text command suggestions from history with the Tab model as
  fallback (→ / End accepts; `terminal.suggestions`); a **Fix last command** chip and *Fix Command (AI)* menu entry that
  propose a corrected command for a failed block into the ⌘K bar; persisted cross-session command history with
  lexical and natural-language search (⌘⌥H); per-theme ANSI palette editor with Windows Terminal / VS Code / iTerm2
  import and export; terminal background modes (panel, editor, app, transparent); dimmed inactive split panes;
  per-terminal colour from the list's right-click menu.
- Terminal list: clicking another terminal opened its actions menu instead of switching to it (the row was a
  click-triggered dropdown). Left click now selects; the Rename / Split / Add Output / Kill menu is on right click.
- Responsiveness: sixty read-only backend commands (settings, registries, status probes, file stat, session and
  knowledge lists) ran synchronously on the main thread and froze the whole window for the duration of their disk
  reads and process spawns; they now run on worker threads. The debugpy probe, which spawned a Python interpreter on
  every Settings or Debug render, is cached for a minute.
- Tab context menu: actions never ran because the outside-press listener closed the menu before the item's click
  fired; presses inside the menu are now ignored by that listener and only Escape closes it from the keyboard.
- Command palette: opening with ⌘⇧P listed nothing and nothing typed after the `>` prefix matched, because the prefix
  was scored as part of the query. The prefix is now stripped before matching and an empty query lists every command,
  recently used first.
- Menus, popovers, dialogs and toasts had no background or shadow (the floating-surface tokens were never defined per
  theme), so context menus floated transparently over code. Each theme now defines them.
- Tab bar: closed editors no longer linger as unclickable ghost tabs (the exit-animation timer was cancelled by the
  very state change that closing a tab causes, so ghosts piled up at the end of the strip and new tabs opened out of
  view).
- Quick Open, @-mentions and the file list now see files that only an ignore file hides (a repo's own `tmp/`, scratch
  folders): they form a second tier of the file index, ranked below tracked files, marked "ignored" in the list, and
  heavy directories such as node_modules, dist, build or target stay excluded. Semantic search and the AI context index
  still honour ignore files.
- Editor completions: debounced document edits are flushed to the language server before any request, and
  client→server writes are serialised, so completion lists are filtered against what you actually typed instead of
  a stale document (previously visible as an unfiltered Java list and insertions at the wrong column).
- Tab: ghost text now extends the highlighted suggest-widget item (Copilot-style augmentation) instead of
  disappearing whenever the LSP popup is open; identical in-flight requests are shared instead of cancelled, a
  cancelled request no longer poisons the next one with an empty answer, and empty answers are never cached.
  Monaco's own suggestion preview is off so the ghost text slot belongs to Tab. Request failures show as "Tab !" in
  the status bar and title bar.
- Tab: falls back to another configured provider for 45 s when the Tab model's provider errors.
- Language servers are resolved and launched with the same augmented PATH as ACP agents (Finder-launched apps get a
  minimal PATH); the Java hint explains the manual Eclipse JDT LS install (needs JDK 25).
- Fluid UI: motion tokens (`--dur-*`, `--ease`, `ui.motion` off/subtle/expressive, OS reduce-motion respected),
  presence animations for popovers, dialogs, toasts and menus, FLIP-animated tabs and sidebar panes, smooth composer
  growth, streaming caret, tool cards that fold with animated height, overlay scrollbars and 8/10/14 px radii.
- Threads: snooze (1 hour, tonight, tomorrow, next week) and settle threads from the row menu; snoozed threads wake automatically, settled and archived threads get a 5 s Undo toast. New `chat.autoSettleDays` setting marks idle threads as settled.
- Threads: history popover and Agents sidebar now show foldable sections (Working, Pinned, Today, Yesterday, This week, Earlier, Snoozed, Settled, Archived) with persisted fold state, plus a "by project" view across every workspace; opening another project's thread offers to open that folder.
- Threads: "Regenerate title" (row menu and `chat.regenerateTitle`), message search across session files from the history search box (`chat.searchMessages`, opens the thread and scrolls to the hit), and `chat.nextThread` / `chat.prevThread` (`ctrl+alt+]` / `ctrl+alt+[`).
- Backend: `chat_snooze_session`, `chat_settle_session`, `chat_list_sessions_all`, `chat_regenerate_title`, `chat_search_messages` commands; pin/archive/snooze/settle emit the new `session-updated` event; `Session` / `SessionSummary` gain `snoozedUntil`, `settled`, `archivedAt`, `pinnedAt`. See docs/THREADS.md.
- Steer a running agent: `Alt+Enter` (or the new Queue/Steer split control next to the stop button) injects your
  message before the agent's next step inside the current turn instead of waiting for it to finish; if the model had
  just answered, the turn continues with your message. The default for `Enter` while running is switchable
  (Queue or Steer) and remembered. External ACP agents fall back to send now (front of the queue, current turn
  cancelled). New command `chat_steer`, event `steer`, UI command `chat.steer`.
- `Cmd+Shift+Enter` sends the draft in a new background thread (same agent, model, mode, thinking) and keeps you on
  the current one; a toast offers **Open**. UI command `chat.sendInNewThread`.
- Queued messages are editable (click to edit, Enter saves, Esc cancels), reorderable (up/down) and keep Send now /
  Remove. Queued items now persist the full request (model, thinking, effort, agent) so a restart no longer drops
  those choices; older items are rebuilt from the session's current model and agent. Commands `chat_queue_update`,
  `chat_queue_move`.
- Desktop notifications when a thread finishes, fails, needs approval or asks a question (Settings > General >
  Notifications: master switch, only-when-unfocused, per-kind toggles, optional sound). One notification per
  transition, subagents excluded. `agent.chimeOnFinish` is now implemented as a short Web Audio beep, as is
  `notifications.sound`. Adds `tauri-plugin-notification` and the `app_notify_desktop` command.
- Permission modes: Supervised, Auto-accept edits, Auto and Full access replace the single auto-run switch. Pick a mode per thread from the composer (shield icon) or set a default and a cap in Settings > Agent > Permissions; a workspace `.caret/settings.json` can lower the cap for a project. Approval cards show which mode was in effect. (`agent.permissionMode`, `agent.maxPermissionMode`, `chat_set_permission_mode`)
- External agents follow the thread's permission mode: Claude Code and Gemini CLI session modes (`default` / `acceptEdits` / `autoEdit` / `bypassPermissions` / `yolo`) and Codex-style approval config options are set when the session starts and whenever the mode changes. Full access skips Caret's destructive-command prompt for agent terminals; blocked commands stay blocked.
- Worktree policies (Settings > Agent > Worktrees): worktree-per-thread default, location and branch template (`{slug}`, `{model}`, `{id}`, `{date}`), cleanup rules (inactive days, archived, merged, no commits), what to do with local changes (keep / stash / discard), delete branch with worktree, optional automatic cleanup on start with a report notification. Source Control > Worktrees gets a "Clean up agent worktrees" preview and shows thread titles and branches on agent worktrees. (`chat_worktree_status`, `chat_worktree_cleanup_preview`, `chat_worktree_cleanup`)
- Scratch threads: `Chat: New Scratch Thread` starts a chat in its own throwaway git repository under `~/.caret/scratch/<id>`, even with no folder open. A banner offers "Make it a project...", which moves the folder to a directory you pick and opens it as the workspace. (`chat_create_scratch_session`, `chat_promote_scratch`)
- `agent.autoRun` is now the legacy fallback used only when no default permission mode is set (off = Supervised, allowlist = Auto-accept edits, all = Auto).
- Deleting a thread that has a worktree also deletes its branch when `worktrees.deleteBranchWithWorktree` is on and the branch has no unmerged commits.
- Threads: **Fork from here** on any message (and **Fork thread** in the chat header) copies the conversation up to
  that point into a new thread, cut exactly at the turn boundary; the fork shows a "Forked from" link back to its
  parent. **Hand off** a thread mid-conversation to another agent or model from the agent and model pickers: the
  conversation is transferred within `chat.handoffBudgetTokens` (recent messages verbatim, older ones summarised),
  a muted note records the transfer, and the new `read_thread` tool lets the agent fetch summarised-away messages
  verbatim. External (ACP) agents now receive the same budgeted history on their first prompt, including when the
  agent was connected before the first message.
- **Compare models**: shift-click or toggle "Compare models" in the model picker to pick 2 to 4 models; Send becomes
  **Send to N** and runs the prompt in one thread per model (forks of the current thread when it has history, one
  worktree each when enabled). The Agents layout shows the batch side by side with per-model usage and a
  "Continue here" button.
- Settings → Usage: tokens, cost, cache hit rate and request counts for every Caret AI feature (agent chat, external agents in chat, inline edits, Tab, review, commit messages) with Today / 7 days / 30 days / All ranges, a cost-per-day chart, a breakdown by model, provider, agent, source, day or workspace, CSV export and an *Open usage folder* button.
- Local usage ledger at `~/.caret/usage/YYYY-MM.jsonl` (append-only, written off the agent loop), with `usage_summary`, `usage_daily`, `usage_recent`, `usage_export_csv`, `usage_external` and `usage_dir` commands.
- External agents on the Usage page: read-only parsing of Claude Code transcripts, Codex rollouts (including the 5-hour and weekly rate-limit windows as progress bars) and OpenCode messages (JSON tree or `opencode.db`), capped at 200 MB per agent and cached for 60 s.
- Model prices editor (`usage.customPrices`) plus a built-in list-price table for well-known Claude, GPT-5 / Codex, o-series, Gemini and Grok ids; unknown models show *set a price*.
- Status bar item with today's Caret spend that opens the Usage page (hidden at zero).
- Settings `usage.track` and `usage.includeExternal`.
- **Caret as an MCP server (orchestrator).** Settings → MCP → *Caret as an MCP server* exposes a loopback Streamable
  HTTP endpoint (`http://127.0.0.1:17431/mcp`, bearer token stored at `~/.caret/orchestrator/token`) with tools to
  spawn, steer, read and approve Caret threads: `list_agents`, `list_threads`, `create_thread`, `send` (blocks until the
  thread settles and returns the reply, files changed, usage and any pending approval or question), `wait`,
  `read_thread`, `stop`, `pending`, `approve`, `answer`, `delete_thread`. Threads run on any configured provider or
  external ACP agent and appear live in the window. Claude Code, Codex and Cursor/Caret snippets with copy buttons,
  token show/copy/rotate, `orchestrator.enabled` / `orchestrator.port` settings, `endpoint.json` for discovery
  (docs/ORCHESTRATOR.md).
- `AgentManager` now broadcasts every agent event on an in-process channel (`subscribe_events()`) alongside the UI
  channel.
- Remote access: `caret serve [--host 0.0.0.0] [--port N] [--no-window] [--print-url]` and Settings → **Remote** serve
  the full Caret UI to a browser on your LAN or over Tailscale. The Mac keeps running everything; the browser gets
  the same Vite bundle with a shim that relays every `invoke()` (including Channels and events) through the desktop
  webview over an authenticated WebSocket, so every existing command works remotely without a second implementation.
  Browsers pair with a six digit code (five minutes, one use, five attempts per minute per address); tokens are stored
  hashed in `~/.caret/remote/devices.json` and can be revoked from the settings page. New settings `remote.enabled`,
  `remote.host`, `remote.port`; new commands `remote_status`, `remote_pairing_code`, `remote_revoke_device`,
  `remote_executor_secret`, `remote_is_serving`, `remote_set_enabled`, `remote_restart`. See docs/REMOTE.md.
- Website: new `/compare` page with a grouped Caret / T3 Code / Cursor parity table (editor, agents and subscriptions, threads and workflow, safety, remote, footprint), the measured release-build numbers, and links from the header, footer and hero.
- Website: the External agents card and the subscription FAQ now list Claude Code, Codex, Cursor, Grok Build, Gemini CLI, OpenCode and Pi, and mention the signed-in state, Sign in button and second account per provider in Settings → Agents.
- Website: the download grid shows `winget` and `scoop` commands on the Windows tab and the AUR and Nix commands on the Linux tab.
- Packaging: manifests for winget (`packaging/winget`, schema 1.6, `FastEditor.Caret`), scoop (`packaging/scoop/caret.json` with `checkver` and `autoupdate`), the AUR (`packaging/aur`, `caret-bin` from the `.deb`, `provides=('caret')`) and a Nix flake (`flake.nix`, `nix run github:Fast-Editor/Caret` on aarch64-darwin and x86_64-linux).
- Release: `scripts/update-packaging.mjs` (`npm run release:packaging`) rewrites the version and sha256 fields in every manifest from `SHA256SUMS.txt`; a new `packaging` job in the Release workflow runs it after `checksums` and commits the result to main.
- Docs: new `docs/INSTALL.md` covering every install channel and which ones are published today; README install section and `docs/RELEASING.md` "Package managers" updated to match.

## 0.1.0 — 2026-10-28

First public release.

- Cursor-class editor: Monaco editor, Tab completions with next-edit prediction, ⌘K inline edits, agent chat with
  approvals, checkpoints, review bar, rules, memories, skills, plans, hooks and subagents.
- Verified Diff: diagnostics, project check, dependency grounding, security rules, tests, mutation score and lint after
  every agent turn, with a proof panel and one-click fixes.
- Command safety: shell AST classification, macOS Seatbelt / Linux bubblewrap sandboxing, MCP tool pins.
- Semantic terminal (OSC 133 / 7501 blocks), git, LSP, hybrid code index, MCP, browser tool.
- External agents over the Agent Client Protocol (Claude Code, Codex, Gemini CLI, OpenCode, …) with per-agent
  model, effort and mode pickers.
- Auto routing: a managed Lynkr sidecar scores every request and routes it to one of your configured models;
  routing decisions are shown on each reply.
- `caret` command-line launcher (`caret .`, `caret file:line:col`).
- Neutral dark theme, hand cursors, in-app updater, multi-platform release pipeline.
