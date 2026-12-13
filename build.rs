use std::{path::Path, process::Command};

fn git_output(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn emit_git_rerun_hints() {
    let Some(head_path) = git_output(&["rev-parse", "--git-path", "HEAD"]) else {
        return;
    };
    if Path::new(&head_path).exists() {
        println!("cargo:rerun-if-changed={head_path}");
        if let Ok(head_contents) = std::fs::read_to_string(&head_path)
            && let Some(ref_name) = head_contents.trim().strip_prefix("ref: ")
            && let Some(ref_path) = git_output(&["rev-parse", "--git-path", ref_name])
            && Path::new(&ref_path).exists()
        {
            println!("cargo:rerun-if-changed={ref_path}");
        }
    }
    if let Some(packed) = git_output(&["rev-parse", "--git-path", "packed-refs"])
        && Path::new(&packed).exists()
    {
        println!("cargo:rerun-if-changed={packed}");
    }
    if let Some(index) = git_output(&["rev-parse", "--git-path", "index"])
        && Path::new(&index).exists()
    {
        println!("cargo:rerun-if-changed={index}");
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=IROH_VIEW_GIT_COMMIT");
    emit_git_rerun_hints();

    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());

    let commit = std::env::var("IROH_VIEW_GIT_COMMIT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let mut sha = git_output(&["rev-parse", "--short", "HEAD"])?;
            let dirty = Command::new("git")
                .args(["status", "--porcelain", "--untracked-files=no"])
                .output()
                .ok()
                .is_some_and(|o| o.status.success() && !o.stdout.is_empty());
            if dirty {
                sha.push_str("-dirty");
            }
            Some(sha)
        });

    let (commit_env, full_version) = match commit {
        Some(sha) => {
            let ver = format!("{pkg_version} ({sha})");
            (sha, ver)
        }
        None => ("unknown".into(), pkg_version),
    };

    println!("cargo:rustc-env=IROH_VIEW_GIT_COMMIT={commit_env}");
    println!("cargo:rustc-env=IROH_VIEW_VERSION={full_version}");
}
