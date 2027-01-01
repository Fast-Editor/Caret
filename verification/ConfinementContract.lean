/-
  Keel — a Lean 4 model of Caret's workspace-confinement invariant.

  Caret is an agentic code editor; its AI agent runs file tools (read_file,
  write_file, …) on paths it chooses (src-tauri/src/ai/agent/tools/fs_tools.rs).
  Those paths must stay inside the opened workspace, or an agent influenced by
  prompt injection could read secrets outside it (e.g. `read_file ~/.ssh/id_rsa`).

  The repo already ships the correct guard — `paths::confine(root, candidate)`
  (src-tauri/src/paths.rs), which lexically normalizes and REJECTS a path that
  escapes `root` ("Path escapes workspace"). But:

    * the file tools call `ctx.resolve` → `paths::resolve`, the UNCONFINED twin
      ("resolve … WITHOUT confinement"), and
    * the permission policy maps a read to `ToolEffect::ReadOnly => Decision::Allow`
      (src-tauri/src/ai/agent/policy.rs) with no path check, while writes/deletes
      get an `OutsideWorkspace` approval.

  So a read escapes the workspace with neither confinement nor approval, and
  `confine` is never called by any tool. This file models `normalize`/`confine`/
  `resolve`, machine-checks that the current (unconfined) read escapes, and proves
  that routing reads through `confine` upholds the invariant.

  Trust base: models the LEXICAL normalization in paths.rs (no symlink / `canonicalize`
  following — the code's `normalize` is lexical too). Checked with Lean 4.37.1, no Mathlib.
-/
namespace Caret

/-- A path component. `normal n` is a named segment; `parent` is `..`; `cur` is `.`. -/
inductive Comp where
  | normal : Nat → Comp
  | parent : Comp
  | cur    : Comp
deriving DecidableEq

/-- A path is its component sequence (absolute, rooted at `/`). -/
abbrev Path := List Comp

/-- One step of lexical normalization — mirrors paths.rs `normalize`
    (`ParentDir => out.pop()`, `CurDir => {}`, else `out.push`). -/
def normStep (acc : Path) (c : Comp) : Path :=
  match c with
  | Comp.cur      => acc
  | Comp.parent   => acc.dropLast        -- pop; dropLast [] = [], like PathBuf::pop on empty
  | Comp.normal n => acc ++ [Comp.normal n]

/-- Lexically resolve `.`/`..` without touching the filesystem. -/
def normalize (p : Path) : Path := p.foldl normStep []

/-- Component-wise prefix test (Rust `Path::starts_with` is component-wise). -/
def isPrefix : Path → Path → Bool
  | [],      _       => true
  | _ :: _,  []      => false
  | a :: as, b :: bs => if a = b then isPrefix as bs else false

/-- Join a candidate onto the root: an absolute candidate ignores root. -/
def joined (root : Path) (absolute : Bool) (cand : Path) : Path :=
  if absolute then cand else root ++ cand

/-- `paths::confine` — resolve AND confine; `none` ⇔ "Path escapes workspace". -/
def confine (root : Path) (absolute : Bool) (cand : Path) : Option Path :=
  if isPrefix (normalize root) (normalize (joined root absolute cand))
  then some (normalize (joined root absolute cand))
  else none

/-- `paths::resolve` — resolve WITHOUT confinement (what the file tools call). -/
def resolveU (root : Path) (absolute : Bool) (cand : Path) : Path :=
  normalize (joined root absolute cand)

/-! ### The contract, proved for the confined read path. -/

/-- CONTRACT: `confine` never yields a path outside the workspace root — a local
    fact, independent of any approval prompt. -/
theorem confine_within (root : Path) (a : Bool) (c : Path) (p : Path) :
    confine root a c = some p → isPrefix (normalize root) p = true := by
  unfold confine
  intro hp
  split at hp
  · next h => injection hp with e; subst e; exact h
  · next => simp at hp

/-- A read routed through `confine` is therefore always in-workspace. -/
def fixedReadPath (root : Path) (a : Bool) (c : Path) : Option Path := confine root a c

theorem fixed_read_safe (root : Path) (a : Bool) (c : Path) (p : Path) :
    fixedReadPath root a c = some p → isPrefix (normalize root) p = true :=
  confine_within root a c p

/-! ### The gap in the current code (machine-checked). -/

-- Component ids: 1=work, 2=etc, 3=passwd, 4=secret, 5=main.rs
def wsRoot    : Path := [Comp.normal 1]                    -- /work
def etcPasswd : Path := [Comp.normal 2, Comp.normal 3]     -- /etc/passwd  (absolute)
def dotdot    : Path := [Comp.parent, Comp.normal 4]       -- ../secret    (relative)
def subFile   : Path := [Comp.normal 5]                    -- main.rs      (relative, inside)

/-- THE GAP: the current read path (unconfined `resolve`, and `ReadOnly ⇒ Allow`
    so no approval) yields a path OUTSIDE the workspace for an absolute argument. -/
theorem read_escapes_absolute :
    isPrefix (normalize wsRoot) (resolveU wsRoot true etcPasswd) = false := by decide

/-- …and for a `..` traversal in a relative argument. -/
theorem read_escapes_relative :
    isPrefix (normalize wsRoot) (resolveU wsRoot false dotdot) = false := by decide

/-- THE FIX refuses exactly those escapes. -/
theorem confine_refuses_absolute : confine wsRoot true etcPasswd = none := by decide
theorem confine_refuses_relative : confine wsRoot false dotdot = none := by decide

/-- …while a genuinely in-workspace read still resolves (no false positives). -/
theorem confine_allows_inside :
    confine wsRoot false subFile = some [Comp.normal 1, Comp.normal 5] := by decide

-- Provenance: no `sorry` / extra axioms.
#print axioms confine_within
#print axioms fixed_read_safe
#print axioms read_escapes_absolute
#print axioms read_escapes_relative
#print axioms confine_refuses_absolute
#print axioms confine_allows_inside

end Caret
