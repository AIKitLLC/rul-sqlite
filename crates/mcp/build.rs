use std::fs;
use std::path::Path;
use std::process::Command;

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
    let git_head = workspace_root.join(".git/HEAD");
    if git_head.exists() {
        println!("cargo:rerun-if-changed={}", git_head.display());
        if let Ok(head_text) = fs::read_to_string(&git_head) {
            if let Some(ref_path) = head_text.trim().strip_prefix("ref: ") {
                let full_ref = workspace_root.join(".git").join(ref_path.trim());
                if full_ref.exists() {
                    println!("cargo:rerun-if-changed={}", full_ref.display());
                }
            }
        }
    }

    let git_sha = git_short_sha(workspace_root);
    let rul_rev = rul_rev_from_workspace_toml(workspace_root);
    println!("cargo:rustc-env=RULITE_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=RULITE_RUL_REV={rul_rev}");
}
