#![cfg(windows)]
//! Real end-to-end Windows integration tests exercising `iroh-view.exe` on live Windows:
//! - Display / source discovery (`probe-display`, `sources local`)
//! - Animated Win32 `fixture` + `view local` streaming (`screen`, `window`, `layout`) with stats
//! - Persistent `iroh-view host` over Windows Named Pipe IPC (`\\.\pipe\iroh-view-<SID>-<session>`)
//!   + `sources local --session <name>` + stale-lock absence after host exit

use serde_json::Value;
use std::{
    fs,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_iroh-view")
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[test]
fn windows_probe_display_and_config_commands() {
    let out = Command::new(bin())
        .arg("probe-display")
        .output()
        .expect("run probe-display");
    assert!(
        out.status.success(),
        "probe-display failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("os=windows"), "stdout: {stdout}");

    let cfg = Command::new(bin())
        .args(["--no-config", "config", "show"])
        .output()
        .expect("run config show");
    assert!(cfg.status.success());
}

#[test]
fn windows_e2e_oneshot_sources_and_local_viewer_stream_with_fixture() {
    let tmp = tempfile::tempdir().unwrap();
    let stats_path = tmp.path().join("win-local-stats.json");

    // 1. Spawn animated Win32 fixture window so the desktop has live motion.
    let _fixture = ChildGuard::new(
        Command::new(bin())
            .args(["fixture", "--windows", "1", "--duration", "30"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn win32 fixture"),
    );
    std::thread::sleep(Duration::from_millis(600));

    // 2. One-shot local `sources local` must enumerate layout + at least one screen.
    let src_out = Command::new(bin())
        .args(["--no-config", "sources", "local"])
        .output()
        .expect("run sources local");
    assert!(
        src_out.status.success(),
        "sources local failed:\n{}",
        String::from_utf8_lossy(&src_out.stderr)
    );
    let src_json: Value = serde_json::from_slice(&src_out.stdout)
        .expect("parse sources JSON");
    let sources = src_json["Sources"]
        .as_array()
        .expect("Sources array");
    assert!(
        sources.iter().all(|s| s["id"].as_u64().unwrap_or(0) != 0),
        "video source ID 0 is reserved for audio and must never be used: {sources:?}"
    );
    assert!(
        sources.iter().any(|s| s["kind"] == "layout"),
        "missing layout source in {sources:?}"
    );
    assert!(
        sources.iter().any(|s| s["kind"] == "screen"),
        "missing screen source in {sources:?}"
    );

    // 3. One-shot local GUI viewer streaming default layout (no --screen flag) for 4 seconds.
    let view_out = Command::new(bin())
        .args([
            "--no-config",
            "view",
            "local",
            "--no-audio",
            "--duration",
            "4",
            "--stats",
        ])
        .arg(&stats_path)
        .output()
        .expect("run local windows viewer");
    assert!(
        view_out.status.success(),
        "local windows viewer failed:\n{}",
        String::from_utf8_lossy(&view_out.stderr)
    );
    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    let rendered = stats["rendered"].as_u64().unwrap_or(0);
    assert!(
        rendered >= 5,
        "expected >= 5 rendered frames in windows->windows viewer, got {stats}"
    );
}

#[test]
fn windows_e2e_persistent_host_named_pipe_ipc_and_cleanup() {
    let session = format!("wintest-{}", std::process::id());
    let mut host = ChildGuard::new(
        Command::new(bin())
            .args(["--no-config", "host", "--session", &session, "--no-relay"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn persistent windows host"),
    );

    // Wait for Named Pipe session to become queryable via `sources local --session`.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut succeeded = false;
    while Instant::now() < deadline {
        let out = Command::new(bin())
            .args(["--no-config", "sources", "local", "--session", &session])
            .output()
            .expect("query persistent windows host");
        if out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.contains("One-shot host ready") {
                let v: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
                assert!(v["Sources"].as_array().is_some_and(|a| !a.is_empty()));
                succeeded = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(succeeded, "persistent Windows host Named Pipe IPC did not respond in time");

    // Kill host and verify the session lock/pipe immediately disappears so a replacement
    // persistent host can immediately bind the same session name without stale lock errors.
    if let Some(mut c) = host.0.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    std::thread::sleep(Duration::from_millis(300));
    let _host2 = ChildGuard::new(
        Command::new(bin())
            .args(["--no-config", "host", "--session", &session, "--no-relay"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn replacement persistent windows host"),
    );
    let deadline2 = Instant::now() + Duration::from_secs(15);
    let mut rebound = false;
    while Instant::now() < deadline2 {
        let out = Command::new(bin())
            .args(["--no-config", "sources", "local", "--session", &session])
            .output()
            .expect("query replacement persistent windows host");
        if out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.contains("One-shot host ready") {
                let v: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
                assert!(v["Sources"].as_array().is_some_and(|a| !a.is_empty()));
                rebound = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    assert!(rebound, "replacement Windows host failed to rebind session after kill");
}
