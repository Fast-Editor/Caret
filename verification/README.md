# Caret — workspace-confinement verification

A machine-checked model of the invariant **"an agent file operation only touches
paths inside the opened workspace root."** Caret's AI agent runs file tools
(`read_file`, `write_file`, …) on paths it chooses; those paths must not escape
the workspace, or an agent influenced by prompt injection could read secrets
outside it (`read_file ~/.ssh/id_rsa`).

## What it proves

`ConfinementContract.lean` models the lexical `normalize` / `confine` / `resolve`
helpers from `src-tauri/src/paths.rs` and checks:

| Property | Kind | Meaning |
|---|---|---|
| `confine_within` | proved | `confine` never returns a path outside the root. |
| `fixed_read_safe` | proved | a read routed through `confine` is always in-workspace. |
| `read_escapes_absolute` | witness | the **current** unconfined `resolve` (what the tools call) escapes on an absolute path. |
| `read_escapes_relative` | witness | …and on a `..` traversal. |
| `confine_refuses_absolute` | proved | the fix refuses exactly that escape. |
| `confine_allows_inside` | proved | no false positives — legitimate in-workspace reads still resolve. |

## The finding

`paths::confine` is the correct guard ("Path escapes workspace") — but it is
**never called by any tool**. The agent file tools call `ctx.resolve` →
`paths::resolve`, the unconfined twin, and the permission policy maps a read to
`ToolEffect::ReadOnly => Decision::Allow` (`src-tauri/src/ai/agent/policy.rs`)
with no path check. Writes/deletes get an `OutsideWorkspace` approval; reads do
not. So a read escapes the workspace with neither confinement nor approval — a
prompt-injection exfiltration path. Recommended fix: route the read tools
through `confine` (or gate out-of-workspace reads the way writes are gated).

## Trust base

Models the **lexical** normalization in `paths.rs` (no symlink / `canonicalize`
following — the code's `normalize` is lexical too). Lean 4.37.1, no Mathlib.
`confine_within` / `fixed_read_safe` rest on `propext`; the escape witnesses on
no axioms. Build: `lake build`. The repro under `repro/` is a dependency-free
transcription compiled with `rustc --test`.
