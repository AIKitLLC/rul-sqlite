use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_path(workspace_root: &Path, spec: &str) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--git-path", spec])
        .current_dir(workspace_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    Some(if p.is_absolute() {
        p
    } else {
        workspace_root.join(p)
    })
}

fn emit_rerun_if_exists(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn watch_git_head(workspace_root: &Path) {
    let head_path = git_path(workspace_root, "HEAD")
        .unwrap_or_else(|| workspace_root.join(".git").join("HEAD"));
    if !head_path.exists() {
        return;
    }
    emit_rerun_if_exists(&head_path);

    if let Some(packed_refs) = git_path(workspace_root, "packed-refs") {
        emit_rerun_if_exists(&packed_refs);
    }

    if let Ok(head_text) = fs::read_to_string(&head_path) {
        if let Some(ref_name) = head_text.trim().strip_prefix("ref: ") {
            let ref_name = ref_name.trim();
            if !ref_name.is_empty() {
                if let Some(resolved_ref) = git_path(workspace_root, ref_name) {
                    if resolved_ref.exists() {
                        emit_rerun_if_exists(&resolved_ref);
                    } else if let Some(parent) = resolved_ref.parent() {
                        // Packed or unborn branch ref: watch parent dir so creating the loose
                        // ref file on commit triggers a build.rs rerun without watching a
                        // nonexistent file (which forces unconditional rebuilds).
                        emit_rerun_if_exists(parent);
                    }
                }
            }
        }
    }

    // Per-worktree HEAD reflog updates on commits/resets/checkouts even when refs are packed.
    if let Some(logs_head) = git_path(workspace_root, "logs/HEAD") {
        emit_rerun_if_exists(&logs_head);
    }
}

fn git_short_sha(workspace_root: &Path) -> String {
    if let Ok(v) = std::env::var("RULITE_GIT_SHA") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let out = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .current_dir(workspace_root)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                "unknown".to_string()
            } else {
                s
            }
        }
        _ => "unknown".to_string(),
    }
}

fn rul_rev_from_workspace_toml(workspace_root: &Path) -> String {
    let toml_path = workspace_root.join("Cargo.toml");
    let Ok(contents) = fs::read_to_string(&toml_path) else {
        return "unknown".to_string();
    };
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("rul ") || trimmed.starts_with("rul=") {
            if let Some(after_rev) = trimmed.split("rev").nth(1) {
                if let Some(quoted) = after_rev.split('"').nth(1) {
                    let short: String = quoted.chars().take(8).collect();
                    if !short.is_empty() {
                        return short;
                    }
                }
            }
        }
    }
    "unknown".to_string()
}

fn main() {
    println!("cargo:rerun-if-env-changed=RULITE_GIT_SHA");
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let workspace_root = Path::new(&manifest_dir)
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new(&manifest_dir));

    let cargo_toml = workspace_root.join("Cargo.toml");
    if cargo_toml.exists() {
        println!("cargo:rerun-if-changed={}", cargo_toml.display());
    }
    watch_git_head(workspace_root);

    let git_sha = git_short_sha(workspace_root);
    let rul_rev = rul_rev_from_workspace_toml(workspace_root);
    println!("cargo:rustc-env=RULITE_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=RULITE_RUL_REV={rul_rev}");
}
