#![cfg(unix)]

use iroh::{Endpoint, RelayMode, endpoint::presets};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader},
    os::{
        fd::FromRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct XvfbGuard {
    child: Child,
    display: String,
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let num = self.display.trim_start_matches(':');
        let _ = std::fs::remove_file(format!("/tmp/.X{num}-lock"));
        let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{num}"));
    }
}

fn spawn_xvfb() -> Option<XvfbGuard> {
    spawn_xvfb_with_size("640x480x24")
}

fn spawn_xvfb_with_size(geometry: &str) -> Option<XvfbGuard> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    let read_fd = fds[0];
    let write_fd = fds[1];
    let mut cmd = Command::new("Xvfb");
    cmd.args([
        "-noreset",
        "-screen",
        "0",
        geometry,
        "-displayfd",
        &write_fd.to_string(),
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(write_fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn();
    unsafe { libc::close(write_fd) };
    let Ok(mut child) = child else {
        unsafe { libc::close(read_fd) };
        return None;
    };
    let mut reader = BufReader::new(unsafe { std::fs::File::from_raw_fd(read_fd) });
    let mut buf = String::new();
    let _ = reader.read_line(&mut buf);
    let num = buf.trim();
    if num.is_empty() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    Some(XvfbGuard {
        child,
        display: format!(":{num}"),
    })
}

async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) {
    w.write_u32(payload.len() as u32).await.unwrap();
    w.write_all(payload).await.unwrap();
    w.flush().await.unwrap();
}

async fn read_frame<R: tokio::io::AsyncRead + Unpin>(r: &mut R) -> Vec<u8> {
    let len = r.read_u32().await.unwrap() as usize;
    assert!(len < 1_048_576, "unexpectedly large frame: {len}");
    let mut data = vec![0u8; len];
    r.read_exact(&mut data).await.unwrap();
    data
}

#[test]
fn oneshot_bootstrap_ignores_stale_sockets_serves_authorized_client_and_exits() {
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not available; skipping oneshot bootstrap test");
        return;
    };

    // Create a private XDG_RUNTIME_DIR containing a stale dead socket + unlocked lock file.
    let runtime = tempfile::tempdir().unwrap();
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let session_dir = runtime.path().join("iroh-view");
    std::fs::create_dir(&session_dir).unwrap();
    std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stale_sock = session_dir.join("x11-stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());
    std::fs::write(session_dir.join("x11-stale.lock"), b"").unwrap();

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let attacker = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["bootstrap", "--session", "auto", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let request = serde_json::to_vec(&serde_json::json!({
            "client": client.id(),
            "app_version": "test-client",
            "capabilities": ["monitors", "apps", "status", "cursor", "fec"]
        }))
        .unwrap();
        write_frame(child.stdin.as_mut().unwrap(), &request).await;

        let reply_bytes = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("oneshot bootstrap timed out");
        let reply: Value = serde_json::from_slice(&reply_bytes).unwrap();
        assert!(reply["app_version"].as_str().is_some_and(|v| !v.is_empty()));
        assert!(reply["capabilities"].as_array().is_some_and(|c| !c.is_empty()));
        assert_eq!(reply["session"], "oneshot");
        let addr: iroh::EndpointAddr = serde_json::from_value(reply["addr"].clone()).unwrap();

        // Unauthorized peer must be rejected without terminating the one-shot host.
        if let Ok(conn) = attacker.connect(addr.clone(), b"iroh-view/1").await {
            tokio::time::timeout(Duration::from_secs(3), conn.closed())
                .await
                .expect("unauthorized peer was not rejected by oneshot host");
        }

        // Authorized client connects over Iroh, lists sources from Xvfb, and disconnects.
        let conn = client.connect(addr, b"iroh-view/1").await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_frame(&mut send, &serde_json::to_vec("List").unwrap()).await;
        let sources_bytes = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut recv))
            .await
            .expect("timed out waiting for sources");
        let sources_msg: Value = serde_json::from_slice(&sources_bytes).unwrap();
        let sources = sources_msg["Sources"]
            .as_array()
            .expect("expected Sources array");
        assert!(
            sources
                .iter()
                .any(|s| s["kind"] == "layout" && s["width"] == 640 && s["height"] == 480),
            "expected 640x480 layout source, got: {sources_msg}"
        );

        conn.close(0u32.into(), b"done");
        client.close().await;
        attacker.close().await;
        drop(child.stdin.take());

        // One-shot host must exit cleanly once its single session finishes.
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("oneshot host did not exit after client disconnected")
            .unwrap();
        assert!(status.success(), "oneshot host exited with {status}");
    });
}

#[test]
#[ignore = "requires an active Wayland/KWin session"]
fn oneshot_wayland_bootstrap_streams_live_video_and_accepts_input() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        // Simulate SSH environment: no DISPLAY, no WAYLAND_DISPLAY, no XAUTHORITY, XDG_SESSION_TYPE=tty.
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["bootstrap", "--session", "auto", "--no-relay"])
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("XAUTHORITY")
            .env("XDG_SESSION_TYPE", "tty")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let request = serde_json::to_vec(&serde_json::json!({
            "client": client.id(),
            "app_version": "test-client",
            "capabilities": ["monitors", "apps", "status", "cursor", "fec", "auto_quality", "adaptive_bitrate"]
        }))
        .unwrap();
        write_frame(child.stdin.as_mut().unwrap(), &request).await;

        let reply_bytes = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("oneshot Wayland bootstrap timed out");
        let reply: Value = serde_json::from_slice(&reply_bytes).unwrap();
        assert!(reply["app_version"].as_str().is_some_and(|v| !v.is_empty()));
        let addr: iroh::EndpointAddr = serde_json::from_value(reply["addr"].clone()).unwrap();

        let conn = client.connect(addr, b"iroh-view/1").await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();

        let subscribe = serde_json::json!({
            "Subscribe": {
                "profile": true,
                "selection": "Layout",
                "fps": 30,
                "bitrate": 12000,
                "adaptive_bitrate": false,
                "fec": 0,
                "qp": null,
                "encoder": "auto",
                "audio": true,
                "input": true,
                "local_isolated_input": false,
                "bit10": false,
                "hdr": false,
                "yuv444": false,
                "intra_refresh": false,
                "capture": "auto",
                "quality": "auto",
                "mirror_guard": true
            }
        });
        write_frame(&mut send, &serde_json::to_vec(&subscribe).unwrap()).await;

        // Send benign ReleaseAll to verify input thread starts without error.
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({"Input": "ReleaseAll"})).unwrap(),
        )
        .await;

        let mut got_sources = false;
        let mut got_encoder = false;
        let mut got_cursor_shape = false;
        let mut got_cursor_pos = false;
        let mut datagrams = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline
            && (!got_encoder || !got_cursor_shape || !got_cursor_pos || datagrams == 0)
        {
            tokio::select! {
                d = conn.read_datagram() => {
                    let bytes = d.expect("datagram read failed");
                    assert!(bytes.len() > 32 && (&bytes[..4] == b"IV01" || &bytes[..4] == b"IV02"));
                    datagrams += 1;
                }
                msg = read_frame(&mut recv) => {
                    let val: Value = serde_json::from_slice(&msg).unwrap();
                    if let Some(err) = val.get("Error") {
                        panic!("host reported stream error: {err}");
                    }
                    if val.get("Sources").is_some() {
                        got_sources = true;
                        eprintln!("control msg: {val}");
                    } else if let Some(enc) = val.get("Encoder") {
                        got_encoder = true;
                        eprintln!("negotiated encoder: {enc}");
                    } else if let Some(shape) = val.get("CursorShape") {
                        let w = shape["width"].as_u64().unwrap_or(0);
                        let h = shape["height"].as_u64().unwrap_or(0);
                        let xhot = shape["xhot"].as_u64().unwrap_or(u64::MAX);
                        let yhot = shape["yhot"].as_u64().unwrap_or(u64::MAX);
                        let rgba_len = shape["rgba"].as_array().map_or(0, Vec::len);
                        assert!(w > 0 && h > 0 && w <= 128 && h <= 128, "invalid cursor dims: {w}x{h}");
                        assert!(xhot < w && yhot < h, "hotspot ({xhot},{yhot}) out of {w}x{h}");
                        assert_eq!(rgba_len, (w * h * 4) as usize, "cursor rgba length mismatch");
                        eprintln!("received CursorShape: {w}x{h} hot=({xhot},{yhot}) bytes={rgba_len}");
                        got_cursor_shape = true;
                    } else if let Some(pos) = val.get("CursorPos") {
                        eprintln!("received CursorPos: {pos}");
                        got_cursor_pos = true;
                    } else {
                        eprintln!("control msg: {val}");
                    }
                }
            }
        }
        assert!(got_sources, "never received Sources");
        assert!(got_encoder, "never received Encoder");
        assert!(got_cursor_shape, "never received CursorShape from Wayland host");
        assert!(got_cursor_pos, "never received CursorPos from Wayland host");
        assert!(datagrams > 0, "never received encoded video datagrams");

        // Keep stream open 1.5s more to verify static desktop keepalive doesn't fail/error.
        let keepalive_end = tokio::time::Instant::now() + Duration::from_millis(1500);
        while tokio::time::Instant::now() < keepalive_end {
            tokio::select! {
                _ = tokio::time::sleep_until(keepalive_end) => break,
                d = conn.read_datagram() => {
                    if d.is_ok() { datagrams += 1; }
                }
                msg = read_frame(&mut recv) => {
                    let val: Value = serde_json::from_slice(&msg).unwrap();
                    if let Some(err) = val.get("Error") {
                        panic!("host reported stream error during keepalive: {err}");
                    }
                    if let Some(perf) = val.get("Performance") {
                        eprintln!("performance: {perf}");
                    }
                }
            }
        }
        eprintln!("received {datagrams} total video datagrams from live Wayland KWin stream");

        write_frame(&mut send, &serde_json::to_vec("Stop").unwrap()).await;
        conn.close(0u32.into(), b"done");
        client.close().await;
        drop(child.stdin.take());
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .expect("oneshot host did not exit")
            .unwrap();
        assert!(status.success(), "oneshot host exited with {status}");
    });
}

fn create_private_runtime_dir() -> tempfile::TempDir {
    let runtime = tempfile::tempdir().unwrap();
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let session_dir = runtime.path().join("iroh-view");
    std::fs::create_dir(&session_dir).unwrap();
    std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    runtime
}

#[test]
fn local_sources_and_view_use_oneshot_host_and_ignore_stale_sockets() {
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not available; skipping local oneshot test");
        return;
    };
    let runtime = create_private_runtime_dir();
    let session_dir = runtime.path().join("iroh-view");
    // Leave behind a stale socket + unlocked lock file + stale metadata JSON.
    let stale_sock = session_dir.join("x11-stale.sock");
    drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());
    std::fs::write(session_dir.join("x11-stale.lock"), b"").unwrap();
    std::fs::write(
        session_dir.join("x11-stale.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "x11-stale",
            "display": xvfb.display,
            "root": 0
        }))
        .unwrap(),
    )
    .unwrap();

    // `iroh-view sources local`, omitted target (`iroh-view sources`), and explicit `--session auto`
    // must all launch a one-shot local host automatically and return the 640x480 layout.
    for args in [
        &["--no-config", "sources", "local"][..],
        &["--no-config", "sources"][..],
        &["--no-config", "sources", "local", "--session", "auto"][..],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(args)
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "args {args:?} failed ({}): {stderr}",
            output.status
        );
        assert!(
            stderr.contains("One-shot host ready"),
            "expected one-shot host for {args:?}, got stderr: {stderr}"
        );
        let msg: Value = serde_json::from_slice(&output.stdout).unwrap();
        let sources = msg["Sources"].as_array().expect("expected Sources array");
        assert!(
            sources
                .iter()
                .any(|s| s["kind"] == "layout" && s["width"] == 640 && s["height"] == 480),
            "expected 640x480 layout for {args:?}, got: {msg}"
        );
    }

    // Explicit non-existent `--session` must fail cleanly without starting a one-shot host.
    let missing = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args(["--no-config", "sources", "local", "--session", "missing"])
        .env("DISPLAY", &xvfb.display)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let missing_stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        missing_stderr.contains("is not published"),
        "expected not-published error, got: {missing_stderr}"
    );

    // `iroh-view view local` must also bootstrap a one-shot host rather than failing with
    // "session not published".
    let stats_path = runtime.path().join("view-local-stats.json");
    let view_out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "--no-config",
            "view",
            "local",
            "--layout",
            "--encoder",
            "libx264",
            "--no-audio",
            "--duration",
            "1",
            "--stats",
        ])
        .arg(&stats_path)
        .env("DISPLAY", &xvfb.display)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("IROH_VIEW_GPU_IMPORT", "0")
        .env("IROH_VIEW_GPU_CAPTURE", "0")
        .output()
        .unwrap();
    let view_stderr = String::from_utf8_lossy(&view_out.stderr);
    assert!(
        view_stderr.contains("One-shot host ready"),
        "expected `iroh-view view local` to start a one-shot host, stderr: {view_stderr}"
    );
    assert!(
        !view_stderr.contains("session not published"),
        "unexpected session-not-published error: {view_stderr}"
    );
    if view_out.status.success() {
        let stats: Value = serde_json::from_slice(&std::fs::read(&stats_path).unwrap()).unwrap();
        assert!(
            stats["frames"].as_u64().unwrap_or(0) > 0,
            "expected decoded frames from local one-shot view, got: {stats}"
        );
    } else {
        // Headless Xvfb environments without GLX/EGL may fail only when creating the GL context,
        // after one-shot bootstrap + Iroh connection already succeeded.
        assert!(
            view_stderr.contains("Viewer authenticated"),
            "view local failed before completing one-shot Iroh handshake: {view_stderr}"
        );
    }
}

#[test]
fn local_reuses_live_same_display_host_and_isolates_other_displays() {
    let Some(xvfb_a) = spawn_xvfb_with_size("640x480x24") else {
        eprintln!("Xvfb not available; skipping local session isolation test");
        return;
    };
    let Some(xvfb_b) = spawn_xvfb_with_size("800x600x24") else {
        eprintln!("Second Xvfb unavailable; skipping local session isolation test");
        return;
    };
    let runtime = create_private_runtime_dir();

    // Start a persistent host on display A with a custom session name.
    struct HostGuard(Child);
    impl Drop for HostGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _host = HostGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["--no-config", "host", "--no-relay", "--session", "custom-a"])
            .env("DISPLAY", &xvfb_a.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let info_path = runtime.path().join("iroh-view/custom-a.json");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !info_path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "persistent host did not publish custom-a.json"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // From display A: `sources local` (auto) reuses the live `custom-a` host without one-shot.
    let same_auto = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args(["--no-config", "sources", "local"])
        .env("DISPLAY", &xvfb_a.display)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    let same_stderr = String::from_utf8_lossy(&same_auto.stderr);
    assert!(same_auto.status.success(), "{same_stderr}");
    assert!(
        !same_stderr.contains("One-shot host ready"),
        "expected live persistent host reuse on display A, got stderr: {same_stderr}"
    );
    let same_msg: Value = serde_json::from_slice(&same_auto.stdout).unwrap();
    assert!(
        same_msg["Sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == "layout" && s["width"] == 640 && s["height"] == 480),
        "expected 640x480 layout from display A host: {same_msg}"
    );

    // From display B: `sources local` (auto) ignores display A's host and launches a one-shot
    // host on display B (800x600).
    let other_auto = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args(["--no-config", "sources", "local"])
        .env("DISPLAY", &xvfb_b.display)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    let other_stderr = String::from_utf8_lossy(&other_auto.stderr);
    assert!(other_auto.status.success(), "{other_stderr}");
    assert!(
        other_stderr.contains("One-shot host ready"),
        "expected display B to start its own one-shot host, got stderr: {other_stderr}"
    );
    let other_msg: Value = serde_json::from_slice(&other_auto.stdout).unwrap();
    assert!(
        other_msg["Sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["kind"] == "layout" && s["width"] == 800 && s["height"] == 600),
        "expected 800x600 layout from display B one-shot host: {other_msg}"
    );

    // From display B: explicitly targeting display A's session locally must be rejected.
    let cross_session = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args(["--no-config", "sources", "local", "--session", "custom-a"])
        .env("DISPLAY", &xvfb_b.display)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11")
        .env("XDG_RUNTIME_DIR", runtime.path())
        .output()
        .unwrap();
    assert!(!cross_session.status.success());
    let cross_stderr = String::from_utf8_lossy(&cross_session.stderr);
    assert!(
        cross_stderr.contains("local connections must use the same graphical session"),
        "expected same-session rejection, got: {cross_stderr}"
    );
}

fn xclip_available() -> bool {
    Command::new("xclip")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn xclip_set(display: &str, text: &str) {
    use std::io::Write;
    // `-selection clipboard -i` daemonizes to own the selection; keep stdout/stderr null so
    // waiting on the parent does not hang on inherited pipe FDs.
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-i"])
        .env("DISPLAY", display)
        .env_remove("XAUTHORITY")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn xclip -i");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "xclip -i failed with {status}");
}

fn xclip_get(display: &str) -> String {
    let out = Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .env("DISPLAY", display)
        .env_remove("XAUTHORITY")
        .output()
        .expect("run xclip -o");
    assert!(
        out.status.success(),
        "xclip -o failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn clipboard_sync_guest_to_host_opt_in_host_to_guest_readonly_block_and_no_secret_logging() {
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not available; skipping end-to-end clipboard test");
        return;
    };
    if !xclip_available() {
        eprintln!("xclip not available; skipping end-to-end clipboard test");
        return;
    }

    let runtime = tempfile::tempdir().unwrap();
    std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    let guest_secret = "guest-vm-clipboard-payload-🚀-42";
    let host_opt_in = "explicit-host-to-guest-paste-99";
    let readonly_attempt = "must-be-blocked-in-readonly-mode-77";

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        // ---- Part 1: interactive session (clipboard=true, input=true) ----
        let client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["bootstrap", "--session", "auto", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let boot_req = serde_json::to_vec(&serde_json::json!({
            "client": client.id(),
            "app_version": "test-viewer",
            "capabilities": ["monitors", "apps", "status", "clipboard"]
        }))
        .unwrap();
        write_frame(child.stdin.as_mut().unwrap(), &boot_req).await;
        let reply_bytes = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("oneshot bootstrap timed out");
        let reply: Value = serde_json::from_slice(&reply_bytes).unwrap();
        assert!(
            reply["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == "clipboard"),
            "host must advertise clipboard capability: {reply}"
        );
        let addr: iroh::EndpointAddr = serde_json::from_value(reply["addr"].clone()).unwrap();

        let conn = client.connect(addr, b"iroh-view/1").await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let sub = serde_json::to_vec(&serde_json::json!({
            "Subscribe": {
                "profile": false,
                "selection": "Layout",
                "fps": 10,
                "bitrate": 2000,
                "encoder": "libx264",
                "audio": false,
                "input": true,
                "clipboard": true,
                "mirror_guard": false
            }
        }))
        .unwrap();
        write_frame(&mut send, &sub).await;

        // Wait for initial Sources so the host's clipboard worker is running.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let bytes = tokio::time::timeout_at(deadline, read_frame(&mut recv))
                .await
                .expect("timed out waiting for Sources");
            let msg: Value = serde_json::from_slice(&bytes).unwrap();
            if msg.get("Sources").is_some() {
                break;
            }
        }

        // A. Guest -> Host (remote -> local): copy inside Xvfb guest and verify viewer receives it.
        xclip_set(&xvfb.display, guest_secret);
        let clip_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut received_clip = None;
        while tokio::time::Instant::now() < clip_deadline {
            let bytes = tokio::time::timeout_at(clip_deadline, read_frame(&mut recv))
                .await
                .expect("timed out waiting for ServerMessage::Clipboard");
            let msg: Value = serde_json::from_slice(&bytes).unwrap();
            if let Some(text) = msg.get("Clipboard").and_then(|c| c.get("text")).and_then(Value::as_str) {
                received_clip = Some(text.to_owned());
                break;
            }
        }
        assert_eq!(received_clip.as_deref(), Some(guest_secret));

        // B. Host -> Guest (explicit opt-in send): write to guest clipboard and verify no echo back.
        let send_clip = serde_json::to_vec(&serde_json::json!({
            "Clipboard": { "text": host_opt_in }
        }))
        .unwrap();
        write_frame(&mut send, &send_clip).await;

        let poll_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut applied = String::new();
        while std::time::Instant::now() < poll_deadline {
            applied = xclip_get(&xvfb.display);
            if applied == host_opt_in {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(applied, host_opt_in, "guest clipboard should reflect opt-in host paste");

        // Ensure the host does NOT echo `host_opt_in` back to the viewer.
        let echo_deadline = tokio::time::Instant::now() + Duration::from_millis(350);
        while let Ok(bytes) = tokio::time::timeout_at(echo_deadline, read_frame(&mut recv)).await {
            let msg: Value = serde_json::from_slice(&bytes).unwrap();
            if let Some(text) = msg.get("Clipboard").and_then(|c| c.get("text")).and_then(Value::as_str) {
                panic!("host unexpectedly echoed viewer clipboard write back: len={}", text.len());
            }
        }

        write_frame(&mut send, &serde_json::to_vec("Stop").unwrap()).await;
        conn.close(0u32.into(), b"done");
        client.close().await;
        drop(child.stdin.take());
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("oneshot host did not exit")
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "oneshot host failed: {stderr}");
        assert!(
            !stderr.contains(guest_secret) && !stderr.contains(host_opt_in),
            "host logs must NEVER contain clipboard contents! stderr:\n{stderr}"
        );

        // ---- Part 2: read-only session (clipboard=true, input=false) ----
        let ro_client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let mut ro_child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["bootstrap", "--session", "auto", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "x11")
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let ro_boot = serde_json::to_vec(&serde_json::json!({
            "client": ro_client.id(),
            "app_version": "test-viewer",
            "capabilities": ["monitors", "apps", "status", "clipboard"]
        }))
        .unwrap();
        write_frame(ro_child.stdin.as_mut().unwrap(), &ro_boot).await;
        let ro_reply_bytes = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(ro_child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("readonly oneshot bootstrap timed out");
        let ro_reply: Value = serde_json::from_slice(&ro_reply_bytes).unwrap();
        let ro_addr: iroh::EndpointAddr =
            serde_json::from_value(ro_reply["addr"].clone()).unwrap();

        let ro_conn = ro_client.connect(ro_addr, b"iroh-view/1").await.unwrap();
        let (mut ro_send, mut ro_recv) = ro_conn.open_bi().await.unwrap();
        let ro_sub = serde_json::to_vec(&serde_json::json!({
            "Subscribe": {
                "profile": false,
                "selection": "Layout",
                "fps": 10,
                "bitrate": 2000,
                "encoder": "libx264",
                "audio": false,
                "input": false,
                "clipboard": true,
                "mirror_guard": false
            }
        }))
        .unwrap();
        write_frame(&mut ro_send, &ro_sub).await;

        let ro_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let bytes = tokio::time::timeout_at(ro_deadline, read_frame(&mut ro_recv))
                .await
                .expect("timed out waiting for readonly Sources");
            let msg: Value = serde_json::from_slice(&bytes).unwrap();
            if msg.get("Sources").is_some() {
                break;
            }
        }

        // Seed guest clipboard and attempt an unauthorized write from the read-only viewer.
        xclip_set(&xvfb.display, "readonly-guest-original");
        let bad_write = serde_json::to_vec(&serde_json::json!({
            "Clipboard": { "text": readonly_attempt }
        }))
        .unwrap();
        write_frame(&mut ro_send, &bad_write).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            xclip_get(&xvfb.display),
            "readonly-guest-original",
            "read-only (--no-input) session must block viewer -> guest clipboard writes"
        );

        write_frame(&mut ro_send, &serde_json::to_vec("Stop").unwrap()).await;
        ro_conn.close(0u32.into(), b"done");
        ro_client.close().await;
        drop(ro_child.stdin.take());
        let ro_output = tokio::time::timeout(Duration::from_secs(5), ro_child.wait_with_output())
            .await
            .expect("readonly oneshot host did not exit")
            .unwrap();
        let ro_stderr = String::from_utf8_lossy(&ro_output.stderr);
        assert!(ro_output.status.success(), "readonly host failed: {ro_stderr}");
        assert!(
            !ro_stderr.contains(readonly_attempt),
            "readonly host logs must never contain clipboard contents! stderr:\n{ro_stderr}"
        );
    });
}

static UINPUT_INTEGRATION_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn uinput_writable() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

fn find_sys_input_device(name_substr: &str) -> Option<(String, String, String)> {
    let entries = std::fs::read_dir("/sys/class/input").ok()?;
    for entry in entries.flatten() {
        let name_path = entry.path().join("device/name");
        let Ok(name) = std::fs::read_to_string(&name_path) else {
            continue;
        };
        let name = name.trim();
        if name.contains(name_substr) {
            let vendor = std::fs::read_to_string(entry.path().join("device/id/vendor"))
                .unwrap_or_default()
                .trim()
                .to_owned();
            let product = std::fs::read_to_string(entry.path().join("device/id/product"))
                .unwrap_or_default()
                .trim()
                .to_owned();
            return Some((name.to_owned(), vendor, product));
        }
    }
    None
}

async fn wait_sys_input_state(name_substr: &str, expect_present: bool, timeout: Duration) -> Option<(String, String, String)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let found = find_sys_input_device(name_substr);
        if found.is_some() == expect_present {
            return found;
        }
        if tokio::time::Instant::now() >= deadline {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct HeadlessKwin {
    child: std::process::Child,
    runtime_dir: tempfile::TempDir,
    wayland_display: String,
}

impl HeadlessKwin {
    fn spawn() -> Option<Self> {
        let runtime_dir = tempfile::tempdir().ok()?;
        let wayland_display = format!("iroh-test-wl-{}", std::process::id());
        // Symlink live PipeWire/D-Bus sockets if present so KWin can publish screencast streams
        // without touching the user's running Wayland/X11 session.
        let orig_rt = std::env::var("XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
        for sock in ["pipewire-0", "pipewire-0-manager", "bus"] {
            let src = std::path::Path::new(&orig_rt).join(sock);
            if src.exists() {
                let _ = std::os::unix::fs::symlink(&src, runtime_dir.path().join(sock));
            }
        }
        let mut child = std::process::Command::new("kwin_wayland")
            .args([
                "--virtual",
                "--socket",
                &wayland_display,
                "--no-lockscreen",
                "--no-global-shortcuts",
                "--no-kactivities",
            ])
            .env("XDG_RUNTIME_DIR", runtime_dir.path())
            .env("XDG_SESSION_TYPE", "wayland")
            .env("KWIN_DRM_DEVICES", "")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let sock_path = runtime_dir.path().join(&wayland_display);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if sock_path.exists() {
                return Some(Self {
                    child,
                    runtime_dir,
                    wayland_display,
                });
            }
            if child.try_wait().ok().flatten().is_some() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }
}

impl Drop for HeadlessKwin {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn x11_xvfb_lazy_touch_gamepad_uinput_and_qp_observability_end_to_end() {
    let _guard = UINPUT_INTEGRATION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping X11 touch/gamepad integration test");
        return;
    };
    let has_uinput = uinput_writable();

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["bootstrap", "--session", "auto", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let req = serde_json::to_vec(&serde_json::json!({
            "client": client.id(),
            "app_version": "test-client",
            "capabilities": ["touch", "gamepad", "auto_fps", "auto_bitrate", "pause_video", "status", "monitors", "apps"]
        }))
        .unwrap();
        write_frame(child.stdin.as_mut().unwrap(), &req).await;
        let reply_bytes = tokio::time::timeout(
            Duration::from_secs(10),
            read_frame(child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("X11 oneshot bootstrap timed out");
        let reply: Value = serde_json::from_slice(&reply_bytes).unwrap();
        let addr: iroh::EndpointAddr = serde_json::from_value(reply["addr"].clone()).unwrap();

        let conn = client.connect(addr, b"iroh-view/1").await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let sub = serde_json::to_vec(&serde_json::json!({
            "Subscribe": {
                "profile": true,
                "selection": "Layout",
                "fps": 30,
                "auto_fps": true,
                "bitrate": 12000,
                "auto_bitrate": true,
                "encoder": "libx264",
                "audio": false,
                "input": true,
                "clipboard": false,
                "gamepad": true,
                "mirror_guard": false,
                "quality": "auto"
            }
        }))
        .unwrap();
        write_frame(&mut send, &sub).await;

        let mut source_id = None;
        let mut datagrams = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline && (source_id.is_none() || datagrams == 0) {
            tokio::select! {
                d = conn.read_datagram() => {
                    if d.is_ok() { datagrams += 1; }
                }
                msg = read_frame(&mut recv) => {
                    let val: Value = serde_json::from_slice(&msg).unwrap();
                    if let Some(err) = val.get("Error") {
                        panic!("host error: {err}");
                    }
                    if let Some(srcs) = val.get("Sources").and_then(Value::as_array)
                        && let Some(first) = srcs.first()
                    {
                        source_id = first.get("id").and_then(Value::as_u64);
                    }
                }
            }
        }
        let source_id = source_id.expect("never received Sources");
        assert!(datagrams > 0, "never received encoded video datagrams");

        let pad_label = format!("X11Pad-{}", std::process::id());
        if has_uinput {
            // Lazy guarantee: neither virtual gamepad nor virtual touchscreen exists before input.
            assert!(
                find_sys_input_device(&pad_label).is_none(),
                "virtual gamepad must not exist before GamepadConnect"
            );
            assert!(
                find_sys_input_device("iroh-view virtual touchscreen").is_none(),
                "virtual touchscreen must not exist before first touch input"
            );
        }

        // 1. Hotplug virtual Xbox 360 gamepad -> verify kernel sysfs appearance & clean unplug.
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({
                "Input": { "GamepadConnect": { "slot": 0, "name": pad_label } }
            }))
            .unwrap(),
        )
        .await;
        if has_uinput {
            let dev = wait_sys_input_state(&pad_label, true, Duration::from_secs(3)).await;
            let (name, vendor, product) =
                dev.expect("virtual Xbox 360 gamepad did not appear in /sys/class/input");
            assert!(name.starts_with("IrohView Gamepad"), "unexpected name: {name}");
            assert_eq!(vendor, "045e", "virtual gamepad vendor must be Xbox 360 (045e)");
            assert_eq!(product, "028e", "virtual gamepad product must be Xbox 360 (028e)");
        }
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({
                "Input": {
                    "GamepadState": {
                        "slot": 0, "buttons": 1, "lx": 16000, "ly": -8000,
                        "rx": 0, "ry": 0, "lt": 128, "rt": 255
                    }
                }
            }))
            .unwrap(),
        )
        .await;
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({
                "Input": { "GamepadDisconnect": { "slot": 0 } }
            }))
            .unwrap(),
        )
        .await;
        if has_uinput {
            let gone = wait_sys_input_state(&pad_label, false, Duration::from_secs(3)).await;
            assert!(
                gone.is_none(),
                "virtual gamepad must be destroyed cleanly after GamepadDisconnect"
            );
        }

        // 2. Multi-finger touch sequence -> verify lazy virtual touchscreen spawns on first touch.
        for touch in [
            serde_json::json!({ "source": source_id, "id": 1, "phase": "Down", "x": 100, "y": 120 }),
            serde_json::json!({ "source": source_id, "id": 2, "phase": "Down", "x": 200, "y": 220 }),
            serde_json::json!({ "source": source_id, "id": 0, "phase": "Frame", "x": 0, "y": 0 }),
            serde_json::json!({ "source": source_id, "id": 1, "phase": "Motion", "x": 140, "y": 160 }),
            serde_json::json!({ "source": source_id, "id": 0, "phase": "Frame", "x": 0, "y": 0 }),
            serde_json::json!({ "source": source_id, "id": 1, "phase": "Up", "x": 140, "y": 160 }),
            serde_json::json!({ "source": source_id, "id": 2, "phase": "Up", "x": 200, "y": 220 }),
            serde_json::json!({ "source": source_id, "id": 0, "phase": "Frame", "x": 0, "y": 0 }),
        ] {
            write_frame(
                &mut send,
                &serde_json::to_vec(&serde_json::json!({ "Input": { "Touch": touch } })).unwrap(),
            )
            .await;
        }
        if has_uinput {
            let ts = wait_sys_input_state(
                "iroh-view virtual touchscreen",
                true,
                Duration::from_secs(3),
            )
            .await;
            assert!(
                ts.is_some(),
                "virtual touchscreen should spawn lazily in /sys/class/input on first touch"
            );
        }

        // 3. Verify Performance telemetry includes new QP / frame_bytes / VBV observability.
        let mut got_perf = false;
        let perf_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < perf_deadline && !got_perf {
            tokio::select! {
                _ = tokio::time::sleep_until(perf_deadline) => break,
                d = conn.read_datagram() => { let _ = d; }
                msg = read_frame(&mut recv) => {
                    let val: Value = serde_json::from_slice(&msg).unwrap();
                    if let Some(err) = val.get("Error") {
                        panic!("host error during perf wait: {err}");
                    }
                    if let Some(arr) = val.get("Performance").and_then(Value::as_array)
                        && let Some(t) = arr.first()
                    {
                        assert!(t["fps"].as_u64().unwrap_or(0) > 0, "missing fps: {t}");
                        assert!(t["vbv_kbytes"].as_u64().unwrap_or(0) > 0, "missing vbv_kbytes: {t}");
                        assert!(t["frame_bytes"]["count"].as_u64().unwrap_or(0) > 0, "missing frame_bytes: {t}");
                        assert!(t["encoded_qp"]["count"].as_u64().unwrap_or(0) > 0, "missing encoded_qp: {t}");
                        got_perf = true;
                    }
                }
            }
        }
        assert!(got_perf, "never received Performance telemetry with QP/VBV stats");

        write_frame(&mut send, &serde_json::to_vec("Stop").unwrap()).await;
        conn.close(0u32.into(), b"done");
        client.close().await;
        drop(child.stdin.take());
        let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("X11 oneshot host did not exit")
            .unwrap();
        assert!(
            out.status.success(),
            "X11 oneshot host failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if has_uinput {
            let cleaned = wait_sys_input_state(
                "iroh-view virtual touchscreen",
                false,
                Duration::from_secs(3),
            )
            .await;
            assert!(
                cleaned.is_none(),
                "virtual touchscreen must be destroyed when host exits"
            );
        }
    });
}

#[test]
fn isolated_wayland_kwin_streams_video_accepts_touch_gamepad_and_pause_resume() {
    let _guard = UINPUT_INTEGRATION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(kwin) = HeadlessKwin::spawn() else {
        eprintln!("kwin_wayland --virtual unavailable; skipping isolated Wayland integration test");
        return;
    };
    let has_uinput = uinput_writable();

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();

        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["bootstrap", "--session", "auto", "--no-relay"])
            .env("XDG_RUNTIME_DIR", kwin.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &kwin.wayland_display)
            .env("XDG_SESSION_TYPE", "wayland")
            .env_remove("DISPLAY")
            .env_remove("XAUTHORITY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let req = serde_json::to_vec(&serde_json::json!({
            "client": client.id(),
            "app_version": "test-client",
            "capabilities": [
                "monitors", "apps", "status", "cursor", "touch", "gamepad",
                "pause_video", "auto_fps", "auto_bitrate", "auto_quality"
            ]
        }))
        .unwrap();
        write_frame(child.stdin.as_mut().unwrap(), &req).await;

        let reply_bytes = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("isolated Wayland bootstrap timed out");
        let reply: Value = serde_json::from_slice(&reply_bytes).unwrap();
        let addr: iroh::EndpointAddr = serde_json::from_value(reply["addr"].clone()).unwrap();

        let conn = client.connect(addr, b"iroh-view/1").await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();

        let sub = serde_json::to_vec(&serde_json::json!({
            "Subscribe": {
                "profile": true,
                "selection": "Layout",
                "fps": 30,
                "auto_fps": true,
                "bitrate": 12000,
                "auto_bitrate": true,
                "encoder": "libx264",
                "audio": false,
                "input": true,
                "clipboard": false,
                "gamepad": true,
                "mirror_guard": false,
                "quality": "auto"
            }
        }))
        .unwrap();
        write_frame(&mut send, &sub).await;

        let mut source_id = None;
        let mut got_encoder = false;
        let mut datagrams = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline
            && (source_id.is_none() || !got_encoder || datagrams == 0)
        {
            tokio::select! {
                d = conn.read_datagram() => {
                    let bytes = d.expect("datagram read failed");
                    assert!(bytes.len() > 32 && (&bytes[..4] == b"IV01" || &bytes[..4] == b"IV02"));
                    datagrams += 1;
                }
                msg = read_frame(&mut recv) => {
                    let val: Value = serde_json::from_slice(&msg).unwrap();
                    if let Some(err) = val.get("Error") {
                        panic!("Wayland host error: {err}");
                    }
                    if let Some(srcs) = val.get("Sources").and_then(Value::as_array)
                        && let Some(first) = srcs.first()
                    {
                        source_id = first.get("id").and_then(Value::as_u64);
                    } else if val.get("Encoder").is_some() {
                        got_encoder = true;
                    }
                }
            }
        }
        let source_id = source_id.expect("Wayland host never sent Sources");
        assert!(got_encoder, "Wayland host never sent Encoder");
        assert!(datagrams > 0, "Wayland host never sent live video datagrams");

        // Exercise real multi-finger touch + hotplug gamepad + pause/resume on Wayland host.
        for touch in [
            serde_json::json!({ "source": source_id, "id": 1, "phase": "Down", "x": 120, "y": 140 }),
            serde_json::json!({ "source": source_id, "id": 0, "phase": "Frame", "x": 0, "y": 0 }),
            serde_json::json!({ "source": source_id, "id": 1, "phase": "Motion", "x": 220, "y": 240 }),
            serde_json::json!({ "source": source_id, "id": 0, "phase": "Frame", "x": 0, "y": 0 }),
            serde_json::json!({ "source": source_id, "id": 1, "phase": "Up", "x": 220, "y": 240 }),
            serde_json::json!({ "source": source_id, "id": 0, "phase": "Frame", "x": 0, "y": 0 }),
        ] {
            write_frame(
                &mut send,
                &serde_json::to_vec(&serde_json::json!({ "Input": { "Touch": touch } })).unwrap(),
            )
            .await;
        }

        let wl_pad = format!("WLPad-{}", std::process::id());
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({
                "Input": { "GamepadConnect": { "slot": 0, "name": wl_pad } }
            }))
            .unwrap(),
        )
        .await;
        if has_uinput {
            let dev = wait_sys_input_state(&wl_pad, true, Duration::from_secs(3)).await;
            assert!(dev.is_some(), "Wayland host did not create virtual gamepad");
        }
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({
                "Input": { "GamepadDisconnect": { "slot": 0 } }
            }))
            .unwrap(),
        )
        .await;
        if has_uinput {
            let gone = wait_sys_input_state(&wl_pad, false, Duration::from_secs(3)).await;
            assert!(gone.is_none(), "Wayland host did not destroy virtual gamepad");
        }

        // Exercise viewer-hidden pause -> resume on live Wayland stream.
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({ "SetVideoPaused": { "paused": true } }))
                .unwrap(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        write_frame(
            &mut send,
            &serde_json::to_vec(&serde_json::json!({ "SetVideoPaused": { "paused": false } }))
                .unwrap(),
        )
        .await;
        let resumed_before = datagrams;
        let resume_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < resume_deadline && datagrams == resumed_before {
            tokio::select! {
                _ = tokio::time::sleep_until(resume_deadline) => break,
                d = conn.read_datagram() => {
                    if d.is_ok() { datagrams += 1; }
                }
                msg = read_frame(&mut recv) => {
                    let val: Value = serde_json::from_slice(&msg).unwrap();
                    if let Some(err) = val.get("Error") {
                        panic!("Wayland host error after resume: {err}");
                    }
                }
            }
        }
        assert!(
            datagrams > resumed_before,
            "Wayland host did not resume video frames after SetVideoPaused(false)"
        );

        write_frame(&mut send, &serde_json::to_vec("Stop").unwrap()).await;
        conn.close(0u32.into(), b"done");
        client.close().await;
        drop(child.stdin.take());
        let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("Wayland oneshot host did not exit")
            .unwrap();
        assert!(
            out.status.success(),
            "Wayland oneshot host failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    });
}
