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

        let request =
            serde_json::to_vec(&serde_json::json!({"version": 1, "client": client.id()})).unwrap();
        write_frame(child.stdin.as_mut().unwrap(), &request).await;

        let reply_bytes = tokio::time::timeout(
            Duration::from_secs(15),
            read_frame(child.stdout.as_mut().unwrap()),
        )
        .await
        .expect("oneshot bootstrap timed out");
        let reply: Value = serde_json::from_slice(&reply_bytes).unwrap();
        assert_eq!(reply["version"], 1);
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
