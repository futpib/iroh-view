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
    }
}

fn spawn_xvfb() -> Option<XvfbGuard> {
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
        "640x480x24",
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
