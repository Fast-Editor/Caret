//! R0/R1 behavioral repro of Caret's workspace-confinement gap.
//!
//! This is a faithful, dependency-free transcription of the `normalize` /
//! `confine` / `resolve` helpers in `src-tauri/src/paths.rs`. It compiles with
//! `rustc --test` alone (no Tauri, no cargo graph), so CI can run it in seconds:
//!
//!     rustc --test --edition 2021 verification/repro/confine_repro.rs -o /tmp/r
//!     /tmp/r
//!
//! It demonstrates the observed behavior the Lean model proves about:
//!   * the UNCONFINED `resolve` (what the agent file tools actually call via
//!     `ctx.resolve`) lets an agent-supplied path escape the workspace, while
//!   * `confine` — present in paths.rs but never called by a tool — refuses it.
//!
//! The permission policy maps a read to `ToolEffect::ReadOnly => Decision::Allow`
//! (src-tauri/src/ai/agent/policy.rs) with no path check, so the escape below is
//! neither confined nor gated behind approval.

use std::path::{Component, Path, PathBuf};

/// Lexically normalize (resolve `.`/`..`) without touching the filesystem.
/// Transcribed verbatim from paths.rs.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `candidate` (absolute or workspace-relative) and confine it to `root`.
/// Transcribed from paths.rs `confine`.
fn confine(root: &Path, candidate: &str) -> Result<PathBuf, String> {
    let raw = Path::new(candidate);
    let joined = if raw.is_absolute() { raw.to_path_buf() } else { root.join(raw) };
    let norm = normalize(&joined);
    let root_n = normalize(root);
    if !norm.starts_with(&root_n) {
        return Err(format!("Path escapes workspace: {}", candidate));
    }
    Ok(norm)
}

/// Resolve absolute-or-relative path against root WITHOUT confinement.
/// Transcribed from paths.rs `resolve` — the function the agent file tools call.
fn resolve(root: &Path, candidate: &str) -> PathBuf {
    let raw = Path::new(candidate);
    if raw.is_absolute() {
        normalize(raw)
    } else {
        normalize(&root.join(candidate))
    }
}

#[cfg(test)]
mod repro {
    use super::*;

    #[test]
    fn unconfined_read_escapes_but_confine_refuses() {
        let root = Path::new("/work/repo");

        // (1) An absolute path the agent supplies to read_file. The unconfined
        //     resolve — what ctx.resolve calls — happily resolves outside root.
        let leaked = resolve(root, "/etc/passwd");
        assert!(
            !leaked.starts_with(root),
            "resolve escaped the workspace (the gap): {}",
            leaked.display()
        );
        //     The guard that exists but is unused would have refused it.
        assert!(confine(root, "/etc/passwd").is_err(), "confine should refuse absolute escape");

        // (2) A `..` traversal in a relative argument escapes too.
        let leaked2 = resolve(root, "../../etc/shadow");
        assert!(!leaked2.starts_with(root), "resolve escaped via ..: {}", leaked2.display());
        assert!(confine(root, "../../etc/shadow").is_err(), "confine should refuse .. escape");

        // (3) No false positives: a genuinely in-workspace read still resolves
        //     under confine, so routing reads through it costs nothing legitimate.
        assert_eq!(
            confine(root, "src/main.rs").expect("in-workspace read allowed"),
            Path::new("/work/repo/src/main.rs")
        );
    }
}
