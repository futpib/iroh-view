#![cfg(unix)]
//! Real end-to-end integration tests exercising external boundaries without mocks:
//! - Real OpenSSH (`sshd` + `ssh`) and `iroh-ssh` (`server` + `proxy`) bootstrap
//! - Real X11 `iroh-view view` GUI viewer against `Xvfb` + animated fixture
//! - Real Wayland `iroh-view view` native EGL viewer + Wayland host inside isolated `kwin_wayland --virtual`
//! - Real PipeWire/PulseAudio desktop audio + opt-in `--mic` virtual microphone lifecycle
//! - Real hardware GPU encoder (`auto`) smoke check when a GPU is present

use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    net::TcpListener,
    os::{
        fd::FromRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

struct ChildGuard(Child);

impl ChildGuard {
    fn kill_and_wait(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

struct XvfbGuard {
    child: Child,
    display: String,
}

impl Drop for XvfbGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let num = self.display.trim_start_matches(':');
        let _ = fs::remove_file(format!("/tmp/.X{num}-lock"));
        let _ = fs::remove_file(format!("/tmp/.X11-unix/X{num}"));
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
        "1280x720x24",
        "-nolisten",
        "tcp",
        "-ac",
        "-displayfd",
        &write_fd.to_string(),
    ])
    .stdin(Stdio::null())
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
    let mut reader = BufReader::new(unsafe { fs::File::from_raw_fd(read_fd) });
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

struct HeadlessKwin {
    child: Child,
    runtime_dir: tempfile::TempDir,
    wayland_display: String,
}

static NEXT_KWIN_OFFSET: AtomicU32 = AtomicU32::new(0);

impl HeadlessKwin {
    fn spawn() -> Option<Self> {
        let runtime_dir = tempfile::tempdir().ok()?;
        fs::set_permissions(runtime_dir.path(), fs::Permissions::from_mode(0o700)).ok()?;
        let seq = NEXT_KWIN_OFFSET.fetch_add(1, Ordering::Relaxed);
        let wayland_display = format!("iroh-e2e-wl-{}-{seq}", std::process::id());
        let orig_rt = std::env::var("XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
        for sock in ["pipewire-0", "pipewire-0-manager", "bus"] {
            let src = Path::new(&orig_rt).join(sock);
            if src.exists() {
                let _ = std::os::unix::fs::symlink(&src, runtime_dir.path().join(sock));
            }
        }
        let mut child = Command::new("kwin_wayland")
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
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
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

fn private_runtime_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn find_sshd_binary() -> Option<PathBuf> {
    for candidate in ["/usr/bin/sshd", "/usr/sbin/sshd"] {
        let p = Path::new(candidate);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn has_command(name: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {name} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn wait_tcp_port(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn current_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| {
            String::from_utf8_lossy(
                &Command::new("id")
                    .arg("-un")
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim()
            .to_owned()
        })
}

/// Real end-to-end test of BOTH `ssh:user@host` and `iroh-ssh:user@ENDPOINT_ID` bootstrap paths
/// against an isolated user-mode `sshd` and real `iroh-ssh server` + `iroh-ssh proxy`.
#[test]
fn e2e_ssh_and_iroh_ssh_bootstrap_with_real_sshd_and_iroh_ssh_server() {
    let Some(sshd_bin) = find_sshd_binary() else {
        eprintln!("sshd not installed; skipping real ssh/iroh-ssh e2e test");
        return;
    };
    if !has_command("ssh") || !has_command("ssh-keygen") {
        eprintln!("ssh/ssh-keygen not installed; skipping real ssh/iroh-ssh e2e test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping real ssh/iroh-ssh e2e test");
        return;
    };

    let work = tempfile::tempdir().unwrap();
    let runtime = private_runtime_dir();

    // Generate ephemeral ed25519 host + client keys.
    let host_key = work.path().join("host_ed25519");
    let client_key = work.path().join("client_ed25519");
    for key in [&host_key, &client_key] {
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(key)
            .status()
            .unwrap();
        assert!(status.success(), "ssh-keygen failed for {}", key.display());
    }
    let auth_keys = work.path().join("authorized_keys");
    let pub_key = fs::read_to_string(client_key.with_extension("pub")).unwrap();
    fs::write(&auth_keys, pub_key).unwrap();
    fs::set_permissions(&auth_keys, fs::Permissions::from_mode(0o600)).unwrap();

    let port = pick_free_port();
    let pid_file = work.path().join("sshd.pid");
    let sshd_conf = work.path().join("sshd_config");
    fs::write(
        &sshd_conf,
        format!(
            "Port {port}\n\
             ListenAddress 127.0.0.1\n\
             HostKey {}\n\
             AuthorizedKeysFile {}\n\
             PidFile {}\n\
             PasswordAuthentication no\n\
             KbdInteractiveAuthentication no\n\
             PubkeyAuthentication yes\n\
             UsePAM no\n\
             StrictModes no\n\
             Subsystem sftp internal-sftp\n",
            host_key.display(),
            auth_keys.display(),
            pid_file.display(),
        ),
    )
    .unwrap();

    let _sshd = ChildGuard(
        Command::new(&sshd_bin)
            .args(["-D", "-e", "-f"])
            .arg(&sshd_conf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn user-mode sshd"),
    );
    assert!(
        wait_tcp_port(port, Duration::from_secs(5)),
        "user-mode sshd did not listen on 127.0.0.1:{port}"
    );

    // Start a persistent host on Xvfb so both ssh: and iroh-ssh: bootstrap authorize against it.
    let mut host_child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "e2e-ssh", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let sock_path = runtime.path().join("iroh-view/e2e-ssh.sock");
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !sock_path.exists() {
        assert!(
            host_child.0.try_wait().unwrap().is_none(),
            "persistent host exited early"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock_path.exists(), "host socket was not created");

    // Wrapper executable invoked on the "remote" side via --remote-binary so sshd's clean env
    // still points to our isolated XDG_RUNTIME_DIR and Xvfb DISPLAY.
    let wrapper = work.path().join("remote-iroh-view.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport XDG_RUNTIME_DIR='{}'\nexport DISPLAY='{}'\nunset XAUTHORITY WAYLAND_DISPLAY\nexec '{}' \"$@\"\n",
            runtime.path().display(),
            xvfb.display,
            env!("CARGO_BIN_EXE_iroh-view"),
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let user = current_username();
    let base_ssh_opts = [
        format!("IdentityFile={}", client_key.display()),
        "IdentitiesOnly=yes".into(),
        "BatchMode=yes".into(),
        "StrictHostKeyChecking=no".into(),
        "UserKnownHostsFile=/dev/null".into(),
    ];

    // 1. Plain `ssh:user@127.0.0.1` bootstrap -> real Iroh QUIC sources query.
    let mut ssh_cmd = Command::new(env!("CARGO_BIN_EXE_iroh-view"));
    ssh_cmd
        .args([
            "sources",
            &format!("ssh:{user}@127.0.0.1"),
            "--session",
            "e2e-ssh",
            "--no-relay",
            "--remote-binary",
        ])
        .arg(&wrapper)
        .args(["--ssh-option", &format!("Port={port}")]);
    for opt in &base_ssh_opts {
        ssh_cmd.args(["--ssh-option", opt]);
    }
    let out = ssh_cmd.output().unwrap();
    assert!(
        out.status.success(),
        "ssh: sources failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        parsed["Sources"].as_array().is_some_and(|a| !a.is_empty()),
        "expected Sources from ssh: bootstrap, got {parsed}"
    );

    // 2. Real `iroh-ssh:user@ENDPOINT_ID` bootstrap through `iroh-ssh server` + `iroh-ssh proxy %h`.
    if !has_command("iroh-ssh") {
        eprintln!("iroh-ssh not installed; skipping iroh-ssh half of e2e test");
        return;
    }
    let iroh_ssh_keys = work.path().join("iroh-ssh-keys");
    fs::create_dir(&iroh_ssh_keys).unwrap();
    let mut iroh_ssh_srv = ChildGuard(
        Command::new("iroh-ssh")
            .args(["server", "--persist", "--ssh-port", &port.to_string(), "--key-dir"])
            .arg(&iroh_ssh_keys)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn iroh-ssh server"),
    );

    // Read endpoint ID and wait until iroh-ssh prints "Waiting for incoming connections..."
    // so the Iroh endpoint + mDNS/Pkarr publishers are actually bound before we connect.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<String>();
    if let Some(stdout) = iroh_ssh_srv.0.stdout.take() {
        std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut ep: Option<String> = None;
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if ep.is_none() {
                    for token in line.split_whitespace() {
                        if let Some((_, id)) = token.split_once('@')
                            && id.len() == 64
                            && id.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            ep = Some(id.to_owned());
                            break;
                        }
                    }
                }
                if line.contains("Waiting for incoming connections")
                    && let Some(id) = ep.clone()
                {
                    let _ = ready_tx.send(id);
                }
            }
        });
    }

    let endpoint_id = match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(id) => Some(id),
        Err(_) => {
            if iroh_ssh_srv.0.try_wait().ok().flatten().is_some() {
                eprintln!("iroh-ssh server exited early (unsupported flags or restricted env); skipping iroh-ssh half");
                return;
            }
            None
        }
    };
    let Some(endpoint_id) = endpoint_id else {
        eprintln!("could not read ready endpoint ID from iroh-ssh server; skipping iroh-ssh half");
        return;
    };
    // `iroh-ssh server` spawns `endpoint.online().await` + Pkarr/DHT/mDNS publishing in the
    // background *after* printing "Waiting for incoming connections...". Give it time to finish
    // publishing before the first lookup so we don't poison the local DNS negative cache.
    let mut last_out = None;
    for attempt in 0..4 {
        std::thread::sleep(Duration::from_millis(if attempt == 0 { 3500 } else { 2000 }));
        let mut iroh_cmd = Command::new(env!("CARGO_BIN_EXE_iroh-view"));
        iroh_cmd
            .args([
                "sources",
                &format!("iroh-ssh:{user}@{endpoint_id}"),
                "--session",
                "e2e-ssh",
                "--no-relay",
                "--remote-binary",
            ])
            .arg(&wrapper);
        for opt in &base_ssh_opts {
            iroh_cmd.args(["--ssh-option", opt]);
        }
        let out = iroh_cmd.output().unwrap();
        if out.status.success() {
            last_out = Some(out);
            break;
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        let transient = stderr.contains("Discovery produced no results")
            || stderr.contains("No addressing information available");
        last_out = Some(out);
        if !transient {
            break;
        }
    }
    let out = last_out.unwrap();
    assert!(
        out.status.success(),
        "iroh-ssh: sources failed (endpoint={endpoint_id}): stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        parsed["Sources"].as_array().is_some_and(|a| !a.is_empty()),
        "expected Sources from iroh-ssh: bootstrap, got {parsed}"
    );
}

/// Real X11 `iroh-view view` GUI binary streaming an animated fixture on isolated `Xvfb`,
/// verifying end-to-end capture, encode, QUIC transport, decode, GL render, and QP/VBV stats.
#[test]
fn e2e_x11_viewer_binary_renders_animated_fixture_and_records_full_stats() {
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping X11 viewer e2e test");
        return;
    };
    let runtime = private_runtime_dir();
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("x11_stats.json");

    let _fixture = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["fixture", "--stress"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));

    let out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "view",
            "local",
            "--layout",
            "--duration",
            "2",
            "--no-audio",
            "--no-input",
            "--encoder",
            "libx264",
            "--quality",
            "balanced",
            "--stats",
        ])
        .arg(&stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "X11 viewer failed: stderr={stderr}");
    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(
        stats["frames"].as_u64().unwrap_or(0) > 0,
        "no frames decoded: {stats}; stderr={stderr}"
    );
    assert!(
        stats["rendered"].as_u64().unwrap_or(0) > 0,
        "no frames rendered: {stats}; stderr={stderr}"
    );
    assert_eq!(stats["selected_path"].as_str(), Some("direct"));
    let host_timing = &stats["host_timing"][0];
    assert!(
        host_timing["fps"].as_u64().unwrap_or(0) > 0,
        "missing fps: {host_timing}; stderr={stderr}"
    );
    assert!(
        host_timing["vbv_kbytes"].as_u64().unwrap_or(0) > 0,
        "missing vbv_kbytes: {host_timing}; stderr={stderr}"
    );
    assert!(
        host_timing["frame_bytes"]["count"].as_u64().unwrap_or(0) > 0,
        "missing frame_bytes: {host_timing}; stderr={stderr}"
    );
    assert!(
        host_timing["encoded_qp"]["count"].as_u64().unwrap_or(0) > 0,
        "missing encoded_qp: {host_timing}; stderr={stderr}"
    );
}

/// Real Wayland `iroh-view view` native EGL viewer + real Wayland host inside isolated headless
/// `kwin_wayland --virtual` (never touches the user's running desktop session).
#[test]
fn e2e_wayland_viewer_and_host_binaries_render_live_on_isolated_kwin() {
    let Some(kwin) = HeadlessKwin::spawn() else {
        eprintln!("kwin_wayland --virtual unavailable; skipping Wayland viewer e2e test");
        return;
    };
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("wl_stats.json");

    let out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "view",
            "local",
            "--layout",
            "--duration",
            "2",
            "--no-audio",
            "--no-input",
            "--encoder",
            "libx264",
            "--quality",
            "balanced",
            "--stats",
        ])
        .arg(&stats_path)
        .env("XDG_RUNTIME_DIR", kwin.runtime_dir.path())
        .env("WAYLAND_DISPLAY", &kwin.wayland_display)
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .env_remove("XAUTHORITY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "Wayland viewer+host failed: stderr={stderr}");
    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(
        stats["frames"].as_u64().unwrap_or(0) > 0,
        "Wayland viewer decoded 0 frames: {stats}; stderr={stderr}"
    );
    assert!(
        stats["rendered"].as_u64().unwrap_or(0) > 0,
        "Wayland viewer rendered 0 frames: {stats}; stderr={stderr}"
    );
    assert_eq!(stats["selected_path"].as_str(), Some("direct"));
}

struct PactlModule(u32);

impl PactlModule {
    fn load_null_sink(name: &str) -> Option<Self> {
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                &format!("sink_name={name}"),
                "rate=48000",
                "channels=2",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(Self(id))
    }
}

impl Drop for PactlModule {
    fn drop(&mut self) {
        let _ = Command::new("pactl")
            .args(["unload-module", &self.0.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Real PipeWire/PulseAudio end-to-end test for BOTH desktop audio (host -> viewer) and opt-in
/// viewer microphone (`--mic` -> host virtual `"IrohView Microphone"`), using private silent null
/// sinks so nothing plays on speakers or reads a physical mic.
#[test]
fn e2e_audio_and_optin_mic_virtual_source_over_pipewire_pulse() {
    if !has_command("pactl") || !has_command("ffmpeg") {
        eprintln!("pactl or ffmpeg missing; skipping live audio/mic e2e test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping live audio/mic e2e test");
        return;
    };
    let pid = std::process::id();
    let src_sink_name = format!("iroh_e2e_src_{pid}");
    let dst_sink_name = format!("iroh_e2e_dst_{pid}");
    let Some(_src_sink) = PactlModule::load_null_sink(&src_sink_name) else {
        eprintln!("PulseAudio/PipeWire server unavailable; skipping live audio/mic e2e test");
        return;
    };
    let Some(_dst_sink) = PactlModule::load_null_sink(&dst_sink_name) else {
        return;
    };

    // Drive a real audible 440 Hz tone into our private null sink (so silence suppression wakes
    // cleanly on both host desktop audio and viewer --mic capture).
    let _tone = ChildGuard(
        Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=20",
                "-ac",
                "2",
                "-f",
                "pulse",
                &src_sink_name,
            ])
            .env("PULSE_SINK", &src_sink_name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));

    let runtime = private_runtime_dir();
    let orig_rt = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let orig_pulse = Path::new(&orig_rt).join("pulse");
    if orig_pulse.exists() {
        let _ = std::os::unix::fs::symlink(&orig_pulse, runtime.path().join("pulse"));
    }
    let pulse_server = std::env::var("PULSE_SERVER")
        .unwrap_or_else(|_| format!("unix:{}/native", orig_pulse.display()));
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("audio_mic_stats.json");
    let host_log = stats_dir.path().join("audio_mic_host.log");
    let monitor = format!("{src_sink_name}.monitor");

    // Spawn an isolated persistent host so we can scope PipeWire/PulseAudio virtual-mic leak
    // assertions strictly to this test's host PID without colliding with concurrent e2e tests.
    let host_log_file = fs::File::create(&host_log).unwrap();
    let mut host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "e2e-audio-mic", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("PULSE_SERVER", &pulse_server)
            .env("IROH_VIEW_AUDIO_SOURCE", &monitor)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(host_log_file))
            .spawn()
            .unwrap(),
    );
    let host_pid = host.0.id();
    let sock_path = runtime.path().join("iroh-view/e2e-audio-mic.sock");
    let sock_deadline = Instant::now() + Duration::from_secs(10);
    while !sock_path.exists() && Instant::now() < sock_deadline {
        assert!(
            host.0.try_wait().unwrap().is_none(),
            "audio+mic host exited early; log={}",
            fs::read_to_string(&host_log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        sock_path.exists(),
        "audio+mic host socket did not appear; log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );

    let list_host_mic_sources = || -> Vec<String> {
        let mic_prefix = format!("iroh_view_mic_{host_pid}_");
        let sink_prefix = format!("iroh_view_mic_sink_{host_pid}_");
        let out = Command::new("pactl")
            .args(["list", "short", "sources"])
            .env("PULSE_SERVER", &pulse_server)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1))
            .filter(|name| name.starts_with(&mic_prefix) || name.starts_with(&sink_prefix))
            .map(ToOwned::to_owned)
            .collect()
    };

    let out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "--no-config",
            "view",
            "local",
            "--session",
            "e2e-audio-mic",
            "--no-relay",
            "--layout",
            "--duration",
            "3",
            "--input",
            "--audio",
            "--mic",
            "--no-gamepad",
            "--encoder",
            "libx264",
            "--stats",
        ])
        .arg(&stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env("PULSE_SERVER", &pulse_server)
        .env("IROH_VIEW_AUDIO_SOURCE", &monitor)
        .env("IROH_VIEW_MIC_SOURCE", &monitor)
        .env("PULSE_SINK", &dst_sink_name)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "audio+mic viewer failed: {stderr}\nhost_log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );

    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(
        stats["audio_packets"].as_u64().unwrap_or(0) > 10,
        "expected >10 desktop audio packets over Iroh, got {stats}; stderr={stderr}\nhost_log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );
    assert!(
        stats["mic_packets_sent"].as_u64().unwrap_or(0) > 10,
        "expected >10 viewer mic packets over Iroh, got {stats}; stderr={stderr}\nhost_log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );

    // Virtual host microphone created by this host must be cleanly torn down after viewer
    // disconnect (even while the persistent host stays running).
    let drain_deadline = Instant::now() + Duration::from_secs(3);
    let mut leaked = list_host_mic_sources();
    while !leaked.is_empty() && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(50));
        leaked = list_host_mic_sources();
    }
    assert!(
        leaked.is_empty(),
        "virtual microphone leaked for host pid {host_pid} after disconnect: {leaked:?}\nhost_log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );
    let _ = host.0.kill();
    let _ = host.0.wait();
}

/// Real PipeWire end-to-end test for opt-in viewer webcam (`--webcam` -> host virtual
/// `"IrohView Webcam"` `Video/Source` node), verifying:
/// 1. Default OFF (without `--webcam`): zero webcam frames sent, zero virtual webcam nodes created.
/// 2. Read-only (`--no-input --webcam`): blocked with zero frames sent and zero virtual webcam nodes.
/// 3. Opt-in (`--input --webcam`): viewer captures from a real PipeWire `Video/Source`, encodes
///    H.264 over Iroh QUIC, host creates a real PipeWire `"IrohView Webcam"` node, a real PipeWire
///    consumer (`gst-launch-1.0 pipewiresrc`) receives live decoded frames, and disconnect cleanly
///    tears down the virtual webcam node with zero leaks.
#[test]
fn e2e_optin_webcam_virtual_camera_and_default_rules_over_pipewire() {
    if !has_command("gst-launch-1.0") || !has_command("pw-cli") {
        eprintln!("gst-launch-1.0 or pw-cli missing; skipping live webcam e2e test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping live webcam e2e test");
        return;
    };
    let orig_rt = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
    let pw_sock = Path::new(&orig_rt).join("pipewire-0");
    if !pw_sock.exists() {
        eprintln!("PipeWire socket missing; skipping live webcam e2e test");
        return;
    }

    let list_iroh_webcams = || -> std::collections::BTreeSet<String> {
        let out = Command::new("pw-cli")
            .args(["ls", "Node"])
            .output()
            .unwrap();
        let mut names = std::collections::BTreeSet::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("node.name = ") {
                let name = rest.trim().trim_matches('"');
                if name.starts_with("iroh_view_webcam_") {
                    names.insert(name.to_owned());
                }
            }
        }
        names
    };

    let pid = std::process::id();
    let test_cam_name = format!("iroh_e2e_cam_{pid}");
    let sink_props = format!(
        "p,media.class=Video/Source,media.role=Camera,node.name={test_cam_name},node.description=IrohE2ECam"
    );
    let _cam_src = ChildGuard(
        Command::new("gst-launch-1.0")
            .args([
                "-q",
                "videotestsrc",
                "is-live=true",
                "pattern=ball",
                "!",
                "video/x-raw,format=I420,width=320,height=240,framerate=30/1",
                "!",
                "pipewiresink",
                &format!("stream-properties={sink_props}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    // Wait for our test PipeWire Video/Source node to register.
    let wait_deadline = Instant::now() + Duration::from_secs(4);
    let mut test_cam_ready = false;
    while Instant::now() < wait_deadline {
        let out = Command::new("pw-cli").args(["ls", "Node"]).output().unwrap();
        if String::from_utf8_lossy(&out.stdout).contains(&test_cam_name) {
            test_cam_ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !test_cam_ready {
        eprintln!("gst-launch-1.0 pipewiresink did not register test Video/Source; skipping");
        return;
    }

    let runtime = private_runtime_dir();
    let _ = std::os::unix::fs::symlink(&pw_sock, runtime.path().join("pipewire-0"));
    let pw_lock = Path::new(&orig_rt).join("pipewire-0.lock");
    if pw_lock.exists() {
        let _ = std::os::unix::fs::symlink(&pw_lock, runtime.path().join("pipewire-0.lock"));
    }
    let stats_dir = tempfile::tempdir().unwrap();
    let host_log = stats_dir.path().join("webcam_host.log");
    let cam_env = format!("pipewire:{test_cam_name}");

    // Spawn an isolated persistent host so PipeWire virtual-webcam node assertions are scoped
    // strictly to `iroh_view_webcam_{host_pid}_*` with zero cross-talk from concurrent runs.
    let host_log_file = fs::File::create(&host_log).unwrap();
    let mut host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "e2e-webcam", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("IROH_VIEW_VIRTUAL_WEBCAM_DEVICE", "pipewire")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(host_log_file))
            .spawn()
            .unwrap(),
    );
    let host_pid = host.0.id();
    let sock_path = runtime.path().join("iroh-view/e2e-webcam.sock");
    let sock_deadline = Instant::now() + Duration::from_secs(10);
    while !sock_path.exists() && Instant::now() < sock_deadline {
        assert!(
            host.0.try_wait().unwrap().is_none(),
            "webcam host exited early; log={}",
            fs::read_to_string(&host_log).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        sock_path.exists(),
        "webcam host socket did not appear; log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );
    let host_cam_prefix = format!("iroh_view_webcam_{host_pid}_");
    let list_host_webcams = || -> std::collections::BTreeSet<String> {
        list_iroh_webcams()
            .into_iter()
            .filter(|name| name.starts_with(&host_cam_prefix))
            .collect()
    };

    // 1. Default OFF rule: omitting `--webcam` sends 0 frames and creates 0 virtual cameras.
    let default_stats_path = stats_dir.path().join("webcam_default_off.json");
    let out_default = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "--no-config",
            "view",
            "local",
            "--session",
            "e2e-webcam",
            "--no-relay",
            "--layout",
            "--duration",
            "2",
            "--input",
            "--no-audio",
            "--no-gamepad",
            "--encoder",
            "libx264",
            "--stats",
        ])
        .arg(&default_stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env("IROH_VIEW_WEBCAM_SOURCE", &cam_env)
        .env("IROH_VIEW_VIRTUAL_WEBCAM_DEVICE", "pipewire")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let default_stderr = String::from_utf8_lossy(&out_default.stderr);
    assert!(
        out_default.status.success(),
        "default-off viewer failed: {default_stderr}"
    );
    let default_stats: Value =
        serde_json::from_str(&fs::read_to_string(&default_stats_path).unwrap()).unwrap();
    assert_eq!(
        default_stats["webcam_frames_sent"].as_u64().unwrap_or(0),
        0,
        "default session without --webcam must send 0 webcam frames: {default_stats}; stderr={default_stderr}"
    );
    assert_eq!(
        default_stats["webcam_packets_sent"].as_u64().unwrap_or(0),
        0,
        "default session without --webcam must send 0 webcam packets: {default_stats}; stderr={default_stderr}"
    );
    assert!(
        list_host_webcams().is_empty(),
        "default session must not create any virtual webcam for host pid {host_pid}"
    );

    // 2. Read-only rule: `--no-input --webcam` blocks webcam forwarding.
    let ro_stats_path = stats_dir.path().join("webcam_readonly.json");
    let out_ro = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "--no-config",
            "view",
            "local",
            "--session",
            "e2e-webcam",
            "--no-relay",
            "--layout",
            "--duration",
            "2",
            "--no-input",
            "--no-audio",
            "--no-gamepad",
            "--webcam",
            "--encoder",
            "libx264",
            "--stats",
        ])
        .arg(&ro_stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env("IROH_VIEW_WEBCAM_SOURCE", &cam_env)
        .env("IROH_VIEW_VIRTUAL_WEBCAM_DEVICE", "pipewire")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let ro_stderr = String::from_utf8_lossy(&out_ro.stderr);
    assert!(out_ro.status.success(), "readonly webcam viewer failed: {ro_stderr}");
    assert!(
        ro_stderr.contains("WEBCAM BLOCKED"),
        "expected WEBCAM BLOCKED notice in --no-input session, got stderr: {ro_stderr}"
    );
    let ro_stats: Value =
        serde_json::from_str(&fs::read_to_string(&ro_stats_path).unwrap()).unwrap();
    assert_eq!(ro_stats["webcam_frames_sent"].as_u64().unwrap_or(0), 0);
    assert_eq!(ro_stats["webcam_packets_sent"].as_u64().unwrap_or(0), 0);
    assert!(
        list_host_webcams().is_empty(),
        "readonly session must not create any virtual webcam for host pid {host_pid}"
    );

    // 3. Opt-in live streaming: `--input --webcam` streams H.264 over Iroh QUIC to host's
    //    PipeWire `"IrohView Webcam"` node, a real `gst-launch-1.0 pipewiresrc` consumer reads
    //    decoded RGB frames, and disconnect cleanly tears down the virtual camera node.
    let live_stats_path = stats_dir.path().join("webcam_live.json");
    let child = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "--no-config",
            "view",
            "local",
            "--session",
            "e2e-webcam",
            "--no-relay",
            "--layout",
            "--duration",
            "8",
            "--input",
            "--no-audio",
            "--no-gamepad",
            "--webcam",
            "--encoder",
            "libx264",
            "--stats",
        ])
        .arg(&live_stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env("IROH_VIEW_WEBCAM_SOURCE", &cam_env)
        .env("IROH_VIEW_VIRTUAL_WEBCAM_DEVICE", "pipewire")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Poll for this host's newly created `iroh_view_webcam_{host_pid}_*` PipeWire node.
    let mut created_node: Option<String> = None;
    let poll_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < poll_deadline {
        if let Some(new_node) = list_host_webcams().into_iter().next() {
            created_node = Some(new_node);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let created_node = created_node.unwrap_or_else(|| {
        panic!(
            "expected host virtual webcam node ({host_cam_prefix}*) in PipeWire; host_log={}",
            fs::read_to_string(&host_log).unwrap_or_default()
        )
    });

    // Read real decoded RGB frames out of the host's `IrohView Webcam` node via GStreamer pipewiresrc.
    let dump_path = stats_dir.path().join("vcam_rgb.raw");
    let gst_err_path = stats_dir.path().join("gst_pipewiresrc.stderr");
    let gst_err_file = fs::File::create(&gst_err_path).unwrap();
    let mut gst_child = ChildGuard(
        Command::new("gst-launch-1.0")
            .args([
                "-q",
                "pipewiresrc",
                &format!("target-object={created_node}"),
                "num-buffers=3",
                "!",
                "video/x-raw,format=I420,width=320,height=240",
                "!",
                "videoconvert",
                "!",
                "video/x-raw,format=RGB,width=320,height=240",
                "!",
                "filesink",
                &format!("location={}", dump_path.display()),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(gst_err_file))
            .spawn()
            .unwrap(),
    );
    let gst_deadline = Instant::now() + Duration::from_secs(12);
    let mut gst_status = None;
    while Instant::now() < gst_deadline {
        if let Some(st) = gst_child.0.try_wait().unwrap() {
            gst_status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let gst_status = gst_status.unwrap_or_else(|| {
        let _ = gst_child.0.kill();
        let _ = gst_child.0.wait();
        panic!(
            "pipewiresrc consumer timed out reading {created_node}; gst_stderr={}\nhost_log={}",
            fs::read_to_string(&gst_err_path).unwrap_or_default(),
            fs::read_to_string(&host_log).unwrap_or_default()
        );
    });
    assert!(
        gst_status.success(),
        "pipewiresrc consumer failed reading {created_node} ({gst_status}): {}\nhost_log={}",
        fs::read_to_string(&gst_err_path).unwrap_or_default(),
        fs::read_to_string(&host_log).unwrap_or_default()
    );
    let dumped = fs::read(&dump_path).unwrap();
    let expected_frame_bytes = 320 * 240 * 3;
    assert!(
        dumped.len() >= expected_frame_bytes,
        "expected >= {expected_frame_bytes} RGB bytes from host virtual webcam, got {}",
        dumped.len()
    );
    assert!(
        dumped.iter().any(|&b| b > 20),
        "expected non-black decoded pixels from host virtual webcam"
    );

    let out_live = child.wait_with_output().unwrap();
    let live_stderr = String::from_utf8_lossy(&out_live.stderr);
    assert!(
        out_live.status.success(),
        "live webcam viewer failed: {live_stderr}\nhost_log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );
    let live_stats: Value =
        serde_json::from_str(&fs::read_to_string(&live_stats_path).unwrap()).unwrap();
    assert!(
        live_stats["webcam_frames_sent"].as_u64().unwrap_or(0) > 10,
        "expected >10 viewer webcam frames over Iroh, got {live_stats}; stderr={live_stderr}"
    );
    assert!(
        live_stats["webcam_packets_sent"].as_u64().unwrap_or(0) > 10,
        "expected >10 viewer webcam packets over Iroh, got {live_stats}; stderr={live_stderr}"
    );

    // Virtual host webcam created by this host must be cleanly torn down after disconnect.
    let drain_deadline = Instant::now() + Duration::from_secs(3);
    let mut leaked = list_host_webcams();
    while !leaked.is_empty() && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(50));
        leaked = list_host_webcams();
    }
    assert!(
        leaked.is_empty(),
        "virtual webcam PipeWire node leaked for host pid {host_pid} after disconnect: {leaked:?}\nhost_log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );
    let _ = host.0.kill();
    let _ = host.0.wait();
}

/// Real hardware encoder (`--encoder auto`) end-to-end smoke check when a hardware GPU exists.
#[test]
fn e2e_hardware_encoder_auto_runs_when_gpu_present() {
    let has_gpu = Path::new("/dev/nvidia0").exists() || Path::new("/dev/dri/renderD128").exists();
    if !has_gpu {
        eprintln!("no GPU device node found; skipping hardware encoder e2e smoke test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping hardware encoder e2e smoke test");
        return;
    };
    let runtime = private_runtime_dir();
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("hw_stats.json");

    let out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "view",
            "local",
            "--layout",
            "--duration",
            "2",
            "--no-audio",
            "--no-input",
            "--encoder",
            "auto",
            "--stats",
        ])
        .arg(&stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "hw auto viewer failed: {stderr}");
    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(
        stats["frames"].as_u64().unwrap_or(0) > 0,
        "no frames decoded: {stats}; stderr={stderr}"
    );
    let encoders = stats["encoders"].as_object().expect("missing encoders map");
    assert!(
        !encoders.is_empty(),
        "expected at least one encoder: {stats}; stderr={stderr}"
    );
    let used_hw = encoders.values().any(|v| {
        v.as_str()
            .is_some_and(|n| n.contains("nvenc") || n.contains("vaapi") || n.contains("qsv"))
    });
    // Only enforce hardware encoding when an actual HW encode driver is verified present
    // (NVIDIA driver responding to nvidia-smi, or VAAPI reporting an H.264/HEVC encode entrypoint);
    // systems with /dev/dri/renderD128 but no VAAPI encode driver legitimately fall back to libx264.
    let has_nvidia_hw = Path::new("/dev/nvidia0").exists()
        && Command::new("nvidia-smi")
            .arg("-L")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    let has_vaapi_encode = {
        let render_nodes: Vec<PathBuf> = fs::read_dir("/dev/dri")
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("renderD"))
            })
            .collect();
        let drm_has_encode = render_nodes.iter().any(|dev| {
            Command::new("vainfo")
                .args(["--display", "drm", "--device"])
                .arg(dev)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("VAEntrypointEncSlice"))
        });
        drm_has_encode
            || Command::new("vainfo")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).contains("VAEntrypointEncSlice"))
    };
    if has_nvidia_hw || has_vaapi_encode {
        assert!(
            used_hw,
            "expected a hardware encoder on GPU host, got encoders={encoders:?}; stderr={stderr}"
        );
    }
}

/// Real X11 (`Xvfb`) end-to-end binary test exercising `iroh-view host` + `iroh-view view --app`
/// across:
/// - starting while the host screen is already locked (`i3lock` covering the screen) -> viewer
///   connects cleanly, streams the lock screen display (no app pixel leak), and never exits early
/// - unlocking -> seamlessly transitions to the target app window
/// - locking mid-stream -> switches back to the lock screen display
/// - minimizing / moving the app window completely off-screen -> recovers cleanly via `HostAction`
#[test]
fn e2e_x11_app_and_window_survive_lock_screen_minimized_and_offscreen() {
    use x11_dl::xlib;

    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping e2e app lock-screen/offscreen test");
        return;
    };
    let runtime = private_runtime_dir();
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("app_lock_stats.json");

    let x = xlib::Xlib::open().unwrap();
    let disp_c = std::ffi::CString::new(xvfb.display.as_str()).unwrap();
    let dpy = unsafe { (x.XOpenDisplay)(disp_c.as_ptr()) };
    assert!(!dpy.is_null(), "failed to open Xvfb display {}", xvfb.display);
    let screen = unsafe { (x.XDefaultScreen)(dpy) };
    let root = unsafe { (x.XRootWindow)(dpy, screen) };
    let sw = unsafe { (x.XDisplayWidth)(dpy, screen) as u32 };
    let sh = unsafe { (x.XDisplayHeight)(dpy, screen) as u32 };

    let create_win = |x_pos: i32, y_pos: i32, w: u32, h: u32, name: &str| -> u64 {
        unsafe {
            let win = (x.XCreateSimpleWindow)(dpy, root, x_pos, y_pos, w, h, 0, 0, 0x0022_66cc);
            let cname = std::ffi::CString::new(name).unwrap();
            (x.XStoreName)(dpy, win, cname.as_ptr());
            let mut hint = xlib::XClassHint {
                res_name: cname.as_ptr().cast_mut(),
                res_class: cname.as_ptr().cast_mut(),
            };
            (x.XSetClassHint)(dpy, win, &mut hint);
            (x.XMapWindow)(dpy, win);
            (x.XSync)(dpy, 0);
            win
        }
    };

    // Start with the target app window AND an active fullscreen `i3lock` screen locker!
    let app_win = create_win(100, 80, 480, 320, "LockTestApp");
    let lock_win = create_win(0, 0, sw, sh, "i3lock");

    let mut viewer = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args([
                "view",
                "local",
                "--app",
                "LockTestApp",
                "--duration",
                "4",
                "--no-audio",
                "--no-input",
                "--encoder",
                "libx264",
                "--stats",
            ])
            .arg(&stats_path)
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("IROH_VIEW_DISABLE_DBUS_LOCK_CHECK", "1")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Let the viewer stream the lock screen briefly, then unlock -> stream LockTestApp ->
    // move LockTestApp completely off-screen -> move it partially off-screen -> re-lock!
    std::thread::sleep(Duration::from_millis(1200));
    unsafe {
        // Unlock by unmapping i3lock.
        (x.XUnmapWindow)(dpy, lock_win);
        (x.XSync)(dpy, 0);
    }
    std::thread::sleep(Duration::from_millis(900));
    unsafe {
        // Move completely off-screen (triggers AppMinimized without crashing).
        (x.XMoveWindow)(dpy, app_win, 5000, 5000);
        (x.XSync)(dpy, 0);
    }
    std::thread::sleep(Duration::from_millis(500));
    unsafe {
        // Bring partially off-screen (negative X -> resumes live window stream cleanly).
        (x.XMoveResizeWindow)(dpy, app_win, -120, 40, 480, 320);
        (x.XSync)(dpy, 0);
    }
    std::thread::sleep(Duration::from_millis(700));
    unsafe {
        // Re-lock mid-stream!
        (x.XMapRaised)(dpy, lock_win);
        (x.XSync)(dpy, 0);
    }

    let mut stderr_buf = Vec::new();
    let stderr_pipe = viewer.0.stderr.take().unwrap();
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut pipe = stderr_pipe;
        let _ = pipe.read_to_end(&mut stderr_buf);
        stderr_buf
    });
    let status = viewer.0.wait().unwrap();
    let stderr_bytes = stderr_reader.join().unwrap();
    unsafe {
        (x.XDestroyWindow)(dpy, lock_win);
        (x.XDestroyWindow)(dpy, app_win);
        (x.XCloseDisplay)(dpy);
    }
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    assert!(
        status.success(),
        "viewer --app failed across lock/unlock/offscreen transitions: {stderr}"
    );
    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(
        stats["frames"].as_u64().unwrap_or(0) > 0,
        "expected decoded frames across lock/app transitions: {stats}; stderr={stderr}"
    );
    let seen: Vec<u64> = stats["sources_seen"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_u64())
        .collect();
    assert!(
        seen.contains(&app_win),
        "expected viewer to stream target app window 0x{app_win:x} after unlock, saw {seen:?}; stderr={stderr}"
    );
    assert!(
        seen.iter().any(|&id| id != app_win),
        "expected viewer to stream lock-screen display source while locked, saw {seen:?}; stderr={stderr}"
    );
}

/// Real X11 (`Xvfb`) end-to-end binary test verifying `--window <id>` starting while the host
/// screen is ALREADY locked and the target window is minimized/unmapped underneath:
/// - viewer must NOT fail startup (`selected window or monitor does not exist`)
/// - viewer streams the lock screen while locked
/// - once unlocked and the window is mapped, viewer seamlessly streams the target window
#[test]
fn e2e_x11_window_starts_cleanly_while_locked_and_minimized_then_recovers() {
    use x11_dl::xlib;

    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping e2e --window locked startup test");
        return;
    };
    let runtime = private_runtime_dir();
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("win_lock_stats.json");

    let x = xlib::Xlib::open().unwrap();
    let disp_c = std::ffi::CString::new(xvfb.display.as_str()).unwrap();
    let dpy = unsafe { (x.XOpenDisplay)(disp_c.as_ptr()) };
    assert!(!dpy.is_null());
    let screen = unsafe { (x.XDefaultScreen)(dpy) };
    let root = unsafe { (x.XRootWindow)(dpy, screen) };
    let sw = unsafe { (x.XDisplayWidth)(dpy, screen) as u32 };
    let sh = unsafe { (x.XDisplayHeight)(dpy, screen) as u32 };

    // Create target window (initially unmapped / minimized!) + fullscreen `i3lock` window.
    let target_win = unsafe {
        let win = (x.XCreateSimpleWindow)(dpy, root, 60, 60, 440, 300, 0, 0, 0x0044_aa66);
        let cname = std::ffi::CString::new("LockedWinApp").unwrap();
        (x.XStoreName)(dpy, win, cname.as_ptr());
        let mut hint = xlib::XClassHint {
            res_name: cname.as_ptr().cast_mut(),
            res_class: cname.as_ptr().cast_mut(),
        };
        (x.XSetClassHint)(dpy, win, &mut hint);
        // Deliberately leave target_win unmapped (minimized) while host starts locked!
        win
    };
    let lock_win = unsafe {
        let win = (x.XCreateSimpleWindow)(dpy, root, 0, 0, sw, sh, 0, 0, 0x0011_1111);
        let cname = std::ffi::CString::new("i3lock").unwrap();
        (x.XStoreName)(dpy, win, cname.as_ptr());
        let mut hint = xlib::XClassHint {
            res_name: cname.as_ptr().cast_mut(),
            res_class: cname.as_ptr().cast_mut(),
        };
        (x.XSetClassHint)(dpy, win, &mut hint);
        (x.XMapWindow)(dpy, win);
        (x.XSync)(dpy, 0);
        win
    };

    let win_arg = format!("0x{target_win:x}");
    let mut viewer = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args([
                "view",
                "local",
                "--window",
                &win_arg,
                "--duration",
                "3",
                "--no-audio",
                "--no-input",
                "--encoder",
                "libx264",
                "--stats",
            ])
            .arg(&stats_path)
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("IROH_VIEW_DISABLE_DBUS_LOCK_CHECK", "1")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );

    // Wait while locked, then unlock and restore (map) target_win.
    std::thread::sleep(Duration::from_millis(1200));
    unsafe {
        (x.XUnmapWindow)(dpy, lock_win);
        (x.XMapRaised)(dpy, target_win);
        (x.XSync)(dpy, 0);
    }

    let mut stderr_buf = Vec::new();
    let stderr_pipe = viewer.0.stderr.take().unwrap();
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut pipe = stderr_pipe;
        let _ = pipe.read_to_end(&mut stderr_buf);
        stderr_buf
    });
    let status = viewer.0.wait().unwrap();
    let stderr_bytes = stderr_reader.join().unwrap();
    unsafe {
        (x.XDestroyWindow)(dpy, lock_win);
        (x.XDestroyWindow)(dpy, target_win);
        (x.XCloseDisplay)(dpy);
    }
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    assert!(
        status.success(),
        "viewer --window failed when starting locked+minimized: {stderr}"
    );
    let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
    assert!(
        stats["frames"].as_u64().unwrap_or(0) > 0,
        "expected decoded frames across locked startup + unlock: {stats}; stderr={stderr}"
    );
    let seen: Vec<u64> = stats["sources_seen"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_u64())
        .collect();
    assert!(
        seen.contains(&target_win),
        "expected viewer to recover target window 0x{target_win:x} after unlock, saw {seen:?}; stderr={stderr}"
    );
    assert!(
        seen.iter().any(|&id| id != target_win),
        "expected viewer to stream lock-screen display source while locked, saw {seen:?}; stderr={stderr}"
    );
}

/// Real cross-display matrix on Linux:
/// - X11 host (`Xvfb`) -> Wayland native EGL viewer (`kwin_wayland --virtual`)
/// - Wayland host (`kwin_wayland --virtual`) -> X11 viewer (`Xvfb`)
#[test]
fn e2e_x11_and_wayland_cross_display_matrix() {
    let Some(sshd_bin) = find_sshd_binary() else {
        eprintln!("sshd not installed; skipping cross-display matrix e2e test");
        return;
    };
    if !has_command("ssh") || !has_command("ssh-keygen") {
        eprintln!("ssh/ssh-keygen missing; skipping cross-display matrix e2e test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping cross-display matrix e2e test");
        return;
    };
    let Some(kwin) = HeadlessKwin::spawn() else {
        eprintln!("kwin_wayland --virtual unavailable; skipping cross-display matrix e2e test");
        return;
    };

    let work = tempfile::tempdir().unwrap();
    let x11_runtime = private_runtime_dir();

    let host_key = work.path().join("host_ed25519");
    let client_key = work.path().join("client_ed25519");
    for key in [&host_key, &client_key] {
        assert!(
            Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(key)
                .status()
                .unwrap()
                .success()
        );
    }
    let auth_keys = work.path().join("authorized_keys");
    fs::write(&auth_keys, fs::read_to_string(client_key.with_extension("pub")).unwrap()).unwrap();
    fs::set_permissions(&auth_keys, fs::Permissions::from_mode(0o600)).unwrap();

    let port = pick_free_port();
    let sshd_conf = work.path().join("sshd_config");
    fs::write(
        &sshd_conf,
        format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nUsePAM no\nStrictModes no\nSubsystem sftp internal-sftp\n",
            host_key.display(),
            auth_keys.display(),
            work.path().join("sshd.pid").display(),
        ),
    )
    .unwrap();
    let _sshd = ChildGuard(
        Command::new(&sshd_bin)
            .args(["-D", "-e", "-f"])
            .arg(&sshd_conf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(wait_tcp_port(port, Duration::from_secs(5)));

    let user = current_username();
    let base_ssh_opts = [
        format!("Port={port}"),
        format!("IdentityFile={}", client_key.display()),
        "IdentitiesOnly=yes".into(),
        "BatchMode=yes".into(),
        "StrictHostKeyChecking=no".into(),
        "UserKnownHostsFile=/dev/null".into(),
    ];

    // --- 1. X11 Host (Xvfb) -> Wayland Viewer (kwin_wayland) ---
    let mut x11_host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "x11-cross", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", x11_runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let x11_sock = x11_runtime.path().join("iroh-view/x11-cross.sock");
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !x11_sock.exists() {
        assert!(x11_host.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(x11_sock.exists(), "x11-cross host socket missing");

    let x11_wrapper = work.path().join("x11-host-wrapper.sh");
    fs::write(
        &x11_wrapper,
        format!(
            "#!/bin/sh\nexport XDG_RUNTIME_DIR='{}'\nexport DISPLAY='{}'\nunset XAUTHORITY WAYLAND_DISPLAY\nexec '{}' \"$@\"\n",
            x11_runtime.path().display(),
            xvfb.display,
            env!("CARGO_BIN_EXE_iroh-view"),
        ),
    )
    .unwrap();
    fs::set_permissions(&x11_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let stats_x2w = work.path().join("x11_to_wayland.json");
    let mut cmd_x2w = Command::new(env!("CARGO_BIN_EXE_iroh-view"));
    cmd_x2w
        .args([
            "view",
            &format!("ssh:{user}@127.0.0.1"),
            "--session",
            "x11-cross",
            "--no-relay",
            "--layout",
            "--duration",
            "2",
            "--no-audio",
            "--no-input",
            "--encoder",
            "libx264",
            "--remote-binary",
        ])
        .arg(&x11_wrapper)
        .arg("--stats")
        .arg(&stats_x2w)
        .env("XDG_RUNTIME_DIR", kwin.runtime_dir.path())
        .env("WAYLAND_DISPLAY", &kwin.wayland_display)
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .env_remove("XAUTHORITY");
    for opt in &base_ssh_opts {
        cmd_x2w.args(["--ssh-option", opt]);
    }
    let out_x2w = cmd_x2w.output().unwrap();
    let x2w_stderr = String::from_utf8_lossy(&out_x2w.stderr);
    assert!(
        out_x2w.status.success(),
        "X11 host -> Wayland viewer failed: {x2w_stderr}"
    );
    let st_x2w: Value = serde_json::from_str(&fs::read_to_string(&stats_x2w).unwrap()).unwrap();
    assert!(
        st_x2w["rendered"].as_u64().unwrap_or(0) > 0,
        "X11->Wayland rendered 0: {st_x2w}; stderr={x2w_stderr}"
    );

    // --- 2. Wayland Host (kwin_wayland) -> X11 Viewer (Xvfb) ---
    let mut wl_host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "wl-cross", "--no-relay"])
            .env("XDG_RUNTIME_DIR", kwin.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &kwin.wayland_display)
            .env("XDG_SESSION_TYPE", "wayland")
            .env_remove("DISPLAY")
            .env_remove("XAUTHORITY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wl_sock = kwin.runtime_dir.path().join("iroh-view/wl-cross.sock");
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !wl_sock.exists() {
        assert!(wl_host.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(wl_sock.exists(), "wl-cross host socket missing");

    let wl_wrapper = work.path().join("wl-host-wrapper.sh");
    fs::write(
        &wl_wrapper,
        format!(
            "#!/bin/sh\nexport XDG_RUNTIME_DIR='{}'\nexport WAYLAND_DISPLAY='{}'\nexport XDG_SESSION_TYPE=wayland\nunset DISPLAY XAUTHORITY\nexec '{}' \"$@\"\n",
            kwin.runtime_dir.path().display(),
            kwin.wayland_display,
            env!("CARGO_BIN_EXE_iroh-view"),
        ),
    )
    .unwrap();
    fs::set_permissions(&wl_wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let stats_w2x = work.path().join("wayland_to_x11.json");
    let mut cmd_w2x = Command::new(env!("CARGO_BIN_EXE_iroh-view"));
    cmd_w2x
        .args([
            "view",
            &format!("ssh:{user}@127.0.0.1"),
            "--session",
            "wl-cross",
            "--no-relay",
            "--layout",
            "--duration",
            "2",
            "--no-audio",
            "--no-input",
            "--encoder",
            "libx264",
            "--remote-binary",
        ])
        .arg(&wl_wrapper)
        .arg("--stats")
        .arg(&stats_w2x)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", x11_runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("XAUTHORITY");
    for opt in &base_ssh_opts {
        cmd_w2x.args(["--ssh-option", opt]);
    }
    let out_w2x = cmd_w2x.output().unwrap();
    let w2x_stderr = String::from_utf8_lossy(&out_w2x.stderr);
    assert!(
        out_w2x.status.success(),
        "Wayland host -> X11 viewer failed: {w2x_stderr}"
    );
    let st_w2x: Value = serde_json::from_str(&fs::read_to_string(&stats_w2x).unwrap()).unwrap();
    assert!(
        st_w2x["rendered"].as_u64().unwrap_or(0) > 0,
        "Wayland->X11 rendered 0: {st_w2x}; stderr={w2x_stderr}"
    );
}

/// Multiple concurrent viewers connecting to a single persistent `iroh-view host`:
/// - Viewers 1 & 2 watch the same `--layout` with compatible settings -> share one live capture +
///   encoder (`Source ready (shared):`).
/// - Viewer 3 watches `--layout` with a divergent quality/bitrate -> splits cleanly onto its own
///   encoder without interrupting Viewers 1 & 2.
/// - Viewer 4 watches a distinct fixture `--window` simultaneously -> independent source track
///   with clean refcounted teardown when each viewer exits.
#[test]
fn e2e_concurrent_multi_viewer_sharing_divergence_and_distinct_sources_on_xvfb() {
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping concurrent multi-viewer e2e test");
        return;
    };
    let runtime = private_runtime_dir();
    let stats_dir = tempfile::tempdir().unwrap();

    // Animated fixture window so we have both `--layout` and a distinct `--window` target.
    let _fixture = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["fixture", "--stress"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(350));

    let host_log = stats_dir.path().join("host.log");
    let host_stderr = fs::File::create(&host_log).unwrap();
    let mut host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "multi", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(host_stderr))
            .spawn()
            .unwrap(),
    );

    // Wait for published host socket to come up.
    let sock_path = runtime.path().join("iroh-view/multi.sock");
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    while !sock_path.exists() && Instant::now() < ready_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        sock_path.exists(),
        "host failed to publish socket; log={}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );

    // Discover the fixture window ID via `sources`.
    let sources_out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args(["sources", "local", "--session", "multi", "--no-relay"])
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert!(
        sources_out.status.success(),
        "sources failed: {}",
        String::from_utf8_lossy(&sources_out.stderr)
    );
    let sources_json: Value = serde_json::from_slice(&sources_out.stdout).unwrap();
    let fixture_win_id = sources_json["Sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"].as_str() == Some("window"))
        .and_then(|s| s["id"].as_u64())
        .expect("expected fixture window in host sources");

    let spawn_viewer = |name: &str, extra_args: &[&str]| -> (std::process::Child, PathBuf) {
        let stats_path = stats_dir.path().join(format!("{name}.json"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iroh-view"));
        cmd.args([
            "view",
            "local",
            "--session",
            "multi",
            "--no-relay",
            "--duration",
            "3",
            "--no-audio",
            "--no-input",
            "--encoder",
            "libx264",
        ])
        .args(extra_args)
        .arg("--stats")
        .arg(&stats_path)
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        (cmd.spawn().unwrap(), stats_path)
    };

    // Viewer 1: --layout, balanced, 8000 kbps
    let (v1, s1) = spawn_viewer("v1", &["--layout", "--quality", "balanced", "--bitrate", "8000"]);
    // Brief stagger so Viewer 1 establishes the shared track before Viewer 2 attaches, and so
    // Viewer 2 presents frames before Viewer 3's window maps on top of it on the same Xvfb.
    std::thread::sleep(Duration::from_millis(450));
    // Viewer 2: identical --layout, balanced, 8000 kbps -> must share Viewer 1's encoder!
    let (v2, s2) = spawn_viewer("v2", &["--layout", "--quality", "balanced", "--bitrate", "8000"]);
    std::thread::sleep(Duration::from_millis(600));
    // Viewer 3: divergent quality & bitrate on --layout -> splits cleanly onto its own encoder!
    let (v3, s3) = spawn_viewer("v3", &["--layout", "--quality", "fast", "--bitrate", "2000"]);
    std::thread::sleep(Duration::from_millis(450));
    // Viewer 4: distinct fixture window source concurrently!
    let win_arg = fixture_win_id.to_string();
    let (v4, s4) = spawn_viewer("v4", &["--window", &win_arg, "--quality", "balanced"]);

    for (label, child, stats_path) in [("v1", v1, s1), ("v2", v2, s2), ("v3", v3, s3), ("v4", v4, s4)] {
        let out = child.wait_with_output().unwrap();
        let v_stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{label} failed: stderr={v_stderr}\nhost_log={}",
            fs::read_to_string(&host_log).unwrap_or_default()
        );
        let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
        assert!(
            stats["frames"].as_u64().unwrap_or(0) > 0,
            "{label} decoded 0 frames: {stats}; stderr={v_stderr}\nhost_log={}",
            fs::read_to_string(&host_log).unwrap_or_default()
        );
        assert!(
            stats["rendered"].as_u64().unwrap_or(0) > 0,
            "{label} rendered 0 frames: {stats}; stderr={v_stderr}\nhost_log={}",
            fs::read_to_string(&host_log).unwrap_or_default()
        );
    }

    // Tear down host cleanly and verify the shared-encoder path was hit for Viewer 2.
    let _ = host.0.kill();
    let _ = host.0.wait();
    let log = fs::read_to_string(&host_log).unwrap_or_default();
    assert!(
        log.contains("Source ready (shared):"),
        "expected Viewer 2 to share Viewer 1's live capture+encoder; host log:\n{log}"
    );
}

#[cfg(unix)]
#[test]
fn e2e_interactive_hotkeys_modals_grab_title_and_looking_glass_on_xvfb() {
    if !has_command("xdotool") || !has_command("xprop") {
        eprintln!("xdotool/xprop not installed; skipping interactive hotkey e2e test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping interactive hotkey e2e test");
        return;
    };
    let runtime = private_runtime_dir();
    let work = tempfile::tempdir().unwrap();
    let host_log = work.path().join("host.log");

    let mut fixture = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["fixture", "--windows", "1", "--duration", "60"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fixture"),
    );
    std::thread::sleep(Duration::from_millis(450));

    let host_log_file = fs::File::create(&host_log).unwrap();
    let mut host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "e2e-hk", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(host_log_file))
            .spawn()
            .expect("spawn host"),
    );

    let sock = runtime.path().join("iroh-view/e2e-hk.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "host socket did not appear");

    let find_viewer_win = |display: &str| -> Option<String> {
        let out = Command::new("xdotool")
            .args(["search", "--class", "^IrohView$"])
            .env("DISPLAY", display)
            .env_remove("XAUTHORITY")
            .output()
            .ok()?;
        for wid in String::from_utf8_lossy(&out.stdout).lines() {
            let wid = wid.trim();
            if wid.is_empty() {
                continue;
            }
            let prop = Command::new("xprop")
                .args(["-id", wid, "WM_CLASS"])
                .env("DISPLAY", display)
                .env_remove("XAUTHORITY")
                .output()
                .ok()?;
            if String::from_utf8_lossy(&prop.stdout).contains("\"IrohView\"") {
                return Some(wid.to_owned());
            }
        }
        None
    };

    let xdo = |display: &str, args: &[&str]| {
        let _ = Command::new("xdotool")
            .args(args)
            .env("DISPLAY", display)
            .env_remove("XAUTHORITY")
            .status();
    };

    let read_titles = |display: &str, wid: &str| -> (String, String) {
        let wm = Command::new("xprop")
            .args(["-id", wid, "WM_NAME"])
            .env("DISPLAY", display)
            .env_remove("XAUTHORITY")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let net = Command::new("xprop")
            .args(["-id", wid, "_NET_WM_NAME"])
            .env("DISPLAY", display)
            .env_remove("XAUTHORITY")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        (wm, net)
    };

    // 1. Moonlight mode: Cheatsheet -> Send Reserved Key -> Switcher -> Two-Way Clip + Grab title -> Pause/Resume -> Quit
    let mut v1 = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args([
                "--no-config",
                "view",
                "local",
                "--session",
                "e2e-hk",
                "--layout",
                "--input",
                "--clipboard",
                "--no-mirror-guard",
                "--encoder",
                "libx264",
            ])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn moonlight viewer"),
    );

    let mut wid = None;
    let w_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < w_deadline {
        if let Some(w) = find_viewer_win(&xvfb.display) {
            wid = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let wid = wid.expect("IrohView window did not appear");
    std::thread::sleep(Duration::from_millis(700));
    xdo(&xvfb.display, &["windowfocus", "--sync", &wid]);
    std::thread::sleep(Duration::from_millis(150));

    // Open Cheatsheet -> filter "reserved" -> Enter (opens Send Reserved Key) -> filter "f5" -> Enter
    xdo(&xvfb.display, &["key", "Control_L+Alt_L+Shift_L+h"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["type", "--delay", "20", "reserved"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["key", "Return"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["type", "--delay", "20", "f5"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["key", "Return"]);
    std::thread::sleep(Duration::from_millis(300));

    // Open Display Switcher -> Right -> Enter (live switch)
    xdo(&xvfb.display, &["key", "Control_L+Alt_L+Shift_L+m"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["key", "Right"]);
    std::thread::sleep(Duration::from_millis(150));
    xdo(&xvfb.display, &["key", "Return"]);
    std::thread::sleep(Duration::from_millis(350));

    let wait_for_titles =
        |display: &str, wid: &str, pred: &dyn Fn(&str, &str) -> bool| -> (String, String) {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut last = read_titles(display, wid);
            while !pred(&last.0, &last.1) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
                last = read_titles(display, wid);
            }
            last
        };

    // Enable TWO-WAY clipboard, then GRAB, then UNGRAB: title MUST preserve [Clip: TWO-WAY!] throughout!
    xdo(&xvfb.display, &["key", "Control_L+Alt_L+Shift_L+c"]);
    let (wm_2w, net_2w) = wait_for_titles(&xvfb.display, &wid, &|wm, net| {
        wm.contains("[Clip: TWO-WAY!]") && net.contains("[Clip: TWO-WAY!]")
    });
    assert!(
        wm_2w.contains("[Clip: TWO-WAY!]") && net_2w.contains("[Clip: TWO-WAY!]"),
        "expected TWO-WAY badge in WM_NAME and _NET_WM_NAME, got wm={wm_2w} net={net_2w}"
    );

    xdo(&xvfb.display, &["key", "Control_L+Alt_L+Shift_L+z"]);
    let (wm_grab, net_grab) = wait_for_titles(&xvfb.display, &wid, &|wm, net| {
        wm.contains("[Clip: TWO-WAY!]")
            && wm.contains("[GRABBED]")
            && net.contains("[Clip: TWO-WAY!]")
            && net.contains("[GRABBED]")
    });
    assert!(
        wm_grab.contains("[Clip: TWO-WAY!]") && wm_grab.contains("[GRABBED]"),
        "grab must preserve [Clip: TWO-WAY!] alongside [GRABBED]: wm={wm_grab} net={net_grab}"
    );
    assert!(
        net_grab.contains("[Clip: TWO-WAY!]") && net_grab.contains("[GRABBED]"),
        "_NET_WM_NAME must preserve [Clip: TWO-WAY!] alongside [GRABBED]: {net_grab}"
    );

    xdo(&xvfb.display, &["key", "Control_L+Alt_L+Shift_L+z"]);
    let (wm_ungrab, _) = wait_for_titles(&xvfb.display, &wid, &|wm, _| {
        wm.contains("[Clip: TWO-WAY!]") && !wm.contains("[GRABBED]")
    });
    assert!(
        wm_ungrab.contains("[Clip: TWO-WAY!]") && !wm_ungrab.contains("[GRABBED]"),
        "ungrab must preserve [Clip: TWO-WAY!] and clear [GRABBED]: {wm_ungrab}"
    );

    // Unmap -> host pauses video -> Map -> host resumes video
    xdo(&xvfb.display, &["windowunmap", &wid]);
    std::thread::sleep(Duration::from_millis(600));
    xdo(&xvfb.display, &["windowmap", &wid]);
    std::thread::sleep(Duration::from_millis(600));
    xdo(&xvfb.display, &["windowfocus", "--sync", &wid]);
    std::thread::sleep(Duration::from_millis(150));

    // Quit via Ctrl+Alt+Shift+Q
    xdo(&xvfb.display, &["key", "Control_L+Alt_L+Shift_L+q"]);
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    while v1.0.try_wait().unwrap().is_none() && Instant::now() < exit_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        v1.0.try_wait().unwrap().is_some(),
        "Moonlight viewer did not exit on Ctrl+Alt+Shift+Q"
    );
    let mut v1_stderr = String::new();
    if let Some(mut s) = v1.0.stderr.take() {
        use std::io::Read;
        let _ = s.read_to_string(&mut v1_stderr);
    }
    assert!(
        v1_stderr.contains("SENT TO REMOTE: Ctrl+Alt+Shift+F5"),
        "expected Send Reserved Key toast in viewer stderr:\n{v1_stderr}"
    );
    assert!(
        v1_stderr.contains("INPUT GRABBED:") && v1_stderr.contains("INPUT RELEASED:"),
        "expected grab/ungrab toasts in viewer stderr:\n{v1_stderr}"
    );

    // 2. Looking Glass escape-key mode (F12 tap grab/ungrab, F12+Q quit)
    let mut v2 = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args([
                "--no-config",
                "view",
                "local",
                "--session",
                "e2e-hk",
                "--layout",
                "--input",
                "--no-mirror-guard",
                "--hotkey-style",
                "looking-glass",
                "--escape-key",
                "F12",
                "--encoder",
                "libx264",
            ])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn looking-glass viewer"),
    );
    let mut wid2 = None;
    let w2_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < w2_deadline {
        if let Some(w) = find_viewer_win(&xvfb.display) {
            wid2 = Some(w);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let wid2 = wid2.expect("Looking Glass viewer window did not appear");
    std::thread::sleep(Duration::from_millis(600));
    xdo(&xvfb.display, &["windowfocus", "--sync", &wid2]);
    std::thread::sleep(Duration::from_millis(150));

    xdo(&xvfb.display, &["key", "F12"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["key", "F12"]);
    std::thread::sleep(Duration::from_millis(250));
    xdo(&xvfb.display, &["keydown", "F12"]);
    std::thread::sleep(Duration::from_millis(100));
    xdo(&xvfb.display, &["key", "q"]);
    std::thread::sleep(Duration::from_millis(100));
    xdo(&xvfb.display, &["keyup", "F12"]);

    let lg_deadline = Instant::now() + Duration::from_secs(5);
    while v2.0.try_wait().unwrap().is_none() && Instant::now() < lg_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        v2.0.try_wait().unwrap().is_some(),
        "Looking Glass viewer did not exit on F12+Q"
    );
    let mut v2_stderr = String::new();
    if let Some(mut s) = v2.0.stderr.take() {
        use std::io::Read;
        let _ = s.read_to_string(&mut v2_stderr);
    }
    assert!(
        v2_stderr.contains("Tap F12 to release") && v2_stderr.contains("Tap F12 to grab"),
        "expected Looking Glass F12 grab/ungrab toasts:\n{v2_stderr}"
    );

    let _ = host.0.kill();
    let _ = host.0.wait();
    let _ = fixture.0.kill();
    let _ = fixture.0.wait();
    let hlog = fs::read_to_string(&host_log).unwrap_or_default();
    assert!(
        hlog.contains("video paused (viewer hidden)")
            && hlog.contains("video resumed (viewer visible)"),
        "expected pause/resume transitions in host log:\n{hlog}"
    );
}

#[cfg(unix)]
#[test]
fn e2e_host_sigterm_drains_virtual_mic_and_handles_multiviewer_mic_contention() {
    if !has_command("pactl") {
        eprintln!("pactl not installed; skipping host SIGTERM mic cleanup e2e test");
        return;
    }
    let pulse_ok = Command::new("pactl")
        .arg("info")
        .output()
        .is_ok_and(|o| o.status.success());
    if !pulse_ok {
        eprintln!("PulseAudio/PipeWire unavailable; skipping host SIGTERM mic cleanup e2e test");
        return;
    }
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping host SIGTERM mic cleanup e2e test");
        return;
    };
    let runtime = private_runtime_dir();
    let work = tempfile::tempdir().unwrap();
    let host_log = work.path().join("host.log");
    let uid = unsafe { libc::geteuid() };
    let pulse_server = std::env::var("PULSE_SERVER")
        .unwrap_or_else(|_| format!("unix:/run/user/{uid}/pulse/native"));

    let host_log_file = fs::File::create(&host_log).unwrap();
    let mut host = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args(["host", "--session", "e2e-mic-term", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("PULSE_SERVER", &pulse_server)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(host_log_file))
            .spawn()
            .expect("spawn host"),
    );
    let host_pid = host.0.id();
    let sock = runtime.path().join("iroh-view/e2e-mic-term.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "host socket did not appear");

    let count_host_mics = || -> usize {
        let needle = format!("iroh_view_mic_{host_pid}_");
        Command::new("pactl")
            .args(["list", "short", "modules"])
            .env("PULSE_SERVER", &pulse_server)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| l.contains(&needle))
                    .count()
            })
            .unwrap_or(0)
    };

    // Viewer 1 claims the exclusive host virtual mic.
    let mut v1 = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_iroh-view"))
            .args([
                "--no-config",
                "view",
                "local",
                "--session",
                "e2e-mic-term",
                "--layout",
                "--input",
                "--mic",
                "--no-audio",
                "--no-mirror-guard",
                "--encoder",
                "libx264",
            ])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env("PULSE_SERVER", &pulse_server)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn v1"),
    );

    let mic_deadline = Instant::now() + Duration::from_secs(8);
    while count_host_mics() == 0 && Instant::now() < mic_deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        count_host_mics() >= 1,
        "expected host virtual mic module for pid {host_pid}; host log:\n{}",
        fs::read_to_string(&host_log).unwrap_or_default()
    );

    // Viewer 2 tries --mic while Viewer 1 holds it -> must get explicit busy notice.
    let v2_out = Command::new(env!("CARGO_BIN_EXE_iroh-view"))
        .args([
            "--no-config",
            "view",
            "local",
            "--session",
            "e2e-mic-term",
            "--layout",
            "--input",
            "--mic",
            "--no-audio",
            "--no-mirror-guard",
            "--encoder",
            "libx264",
            "--duration",
            "2",
        ])
        .env("DISPLAY", &xvfb.display)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_SESSION_TYPE", "x11")
        .env("PULSE_SERVER", &pulse_server)
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .output()
        .expect("run v2");
    let v2_err = String::from_utf8_lossy(&v2_out.stderr);
    assert!(
        v2_err.contains("virtual microphone already in use by viewer"),
        "expected busy mic rejection for Viewer 2, got:\n{v2_err}"
    );

    // Send SIGTERM to persistent host WHILE Viewer 1 is still connected with active mic.
    // Host must drain serve() cleanly and unload every virtual mic module it created!
    unsafe {
        libc::kill(host_pid as libc::pid_t, libc::SIGTERM);
    }
    let exit_deadline = Instant::now() + Duration::from_secs(8);
    while host.0.try_wait().unwrap().is_none() && Instant::now() < exit_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        host.0.try_wait().unwrap().is_some(),
        "host did not exit promptly on SIGTERM"
    );
    let _ = v1.0.kill();
    let _ = v1.0.wait();
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while count_host_mics() > 0 && Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        count_host_mics(),
        0,
        "host SIGTERM leaked PipeWire virtual microphone modules for pid {host_pid}"
    );
}

#[cfg(unix)]
#[test]
fn e2e_pigeons_transport_config_cli_codec_modes_and_wayland_pick_guard() {
    let work = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_iroh-view");

    // 1. CLI config subcommands & platform guards
    let cfg_dir = work.path().join("xdg-cfg");
    let path_out = Command::new(bin)
        .args(["config", "path"])
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .unwrap();
    assert!(path_out.status.success());
    assert!(
        String::from_utf8_lossy(&path_out.stdout)
            .trim()
            .ends_with("iroh-view/config.toml")
    );

    let init_out = Command::new(bin)
        .args(["config", "init"])
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .unwrap();
    assert!(init_out.status.success());

    let init_again = Command::new(bin)
        .args(["config", "init"])
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .unwrap();
    assert!(!init_again.status.success(), "config init without --force must fail");

    let init_force = Command::new(bin)
        .args(["config", "init", "--force"])
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .unwrap();
    assert!(init_force.status.success());

    let show_out = Command::new(bin)
        .args(["config", "show"])
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .unwrap();
    assert!(show_out.status.success());

    // Linux service refusal
    let svc_out = Command::new(bin).args(["service", "status"]).output().unwrap();
    assert!(!svc_out.status.success());
    assert!(String::from_utf8_lossy(&svc_out.stderr).contains("only supported on Windows"));

    // Wayland --pick refusal (clear error instead of confusing X11 failure or XWayland hang)
    let pick_wl = Command::new(bin)
        .args(["--no-config", "view", "local", "--pick"])
        .env("WAYLAND_DISPLAY", "wayland-nonexistent-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .output()
        .unwrap();
    assert!(!pick_wl.status.success());
    let pick_err = String::from_utf8_lossy(&pick_wl.stderr);
    assert!(
        pick_err.contains("--pick is only supported on X11 and Windows"),
        "expected clear Wayland --pick guidance, got: {pick_err}"
    );

    // 2. Live Xvfb codec modes (--yuv444, --qp, --fec, --app --separate) + pigeons: E2E
    let Some(xvfb) = spawn_xvfb() else {
        eprintln!("Xvfb not installed; skipping codec & pigeons half of e2e test");
        return;
    };
    let runtime = private_runtime_dir();

    let mut fixture = ChildGuard(
        Command::new(bin)
            .args(["fixture", "--windows", "2", "--duration", "60"])
            .env("DISPLAY", &xvfb.display)
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fixture"),
    );
    std::thread::sleep(Duration::from_millis(500));

    let mut host = ChildGuard(
        Command::new(bin)
            .args(["host", "--session", "e2e-modes", "--no-relay"])
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn host"),
    );
    let sock = runtime.path().join("iroh-view/e2e-modes.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "host socket did not appear");

    for (name, extra_args) in [
        ("yuv444", &["--layout", "--yuv444", "--encoder", "libx264"][..]),
        ("qp24_fec", &["--layout", "--qp", "24", "--fec", "20", "--encoder", "libx264"][..]),
        ("separate_2win", &["--app", "IrohViewFixture", "--separate", "--encoder", "libx264"][..]),
    ] {
        let stats_path = work.path().join(format!("{name}.json"));
        let mut cmd = Command::new(bin);
        cmd.args(["--no-config", "view", "local", "--session", "e2e-modes", "--duration", "2", "--stats"])
            .arg(&stats_path)
            .args(extra_args)
            .env("DISPLAY", &xvfb.display)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_SESSION_TYPE", "x11")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null());
        let out = cmd.output().expect("run viewer mode");
        let mode_stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "mode {name} failed: stderr={mode_stderr}"
        );
        let stats: Value = serde_json::from_str(&fs::read_to_string(&stats_path).unwrap()).unwrap();
        assert!(
            stats["frames"].as_u64().unwrap_or(0) > 0 && stats["rendered"].as_u64().unwrap_or(0) > 0,
            "mode {name} produced no rendered frames: {stats}; stderr={mode_stderr}"
        );
        if name == "separate_2win" {
            assert_eq!(
                stats["presentation_sizes"].as_object().map_or(0, |m| m.len()),
                2,
                "separate_2win must open 2 viewer windows: {stats}; stderr={mode_stderr}"
            );
        }
    }

    // 3. End-to-end `pigeons:user@ENDPOINT_ID` over real loopback sshd + shim `pigeons` binary
    if let Some(sshd_bin) = find_sshd_binary()
        && has_command("ssh")
        && has_command("ssh-keygen")
        && has_command("python3")
    {
        let host_key = work.path().join("host_ed25519");
        let client_key = work.path().join("client_ed25519");
        for key in [&host_key, &client_key] {
            assert!(
                Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                    .arg(key)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let auth_keys = work.path().join("authorized_keys");
        fs::copy(client_key.with_extension("pub"), &auth_keys).unwrap();
        fs::set_permissions(&auth_keys, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let port = pick_free_port();
        let sshd_cfg = work.path().join("sshd_config");
        fs::write(
            &sshd_cfg,
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nUsePAM no\nStrictModes no\nAcceptEnv XDG_RUNTIME_DIR\n",
                host_key.display(),
                auth_keys.display(),
                work.path().join("sshd.pid").display()
            ),
        )
        .unwrap();
        let mut sshd = ChildGuard(
            Command::new(&sshd_bin)
                .args(["-D", "-f"])
                .arg(&sshd_cfg)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sshd"),
        );
        assert!(wait_tcp_port(port, Duration::from_secs(5)), "sshd did not listen");

        let shim_dir = work.path().join("shim-bin");
        fs::create_dir_all(&shim_dir).unwrap();
        let shim_log = work.path().join("pigeons_args.log");
        let shim_path = shim_dir.join("pigeons");
        fs::write(
            &shim_path,
            format!(
                "#!/usr/bin/env bash\necho \"$*\" >> \"{}\"\nexec python3 -c 'import socket,select,sys,os\ns=socket.create_connection((\"127.0.0.1\",int(sys.argv[1])))\ns.setblocking(False)\ni=0\nos.set_blocking(0,False)\nwhile True:\n r,_,_=select.select([s]+([i] if i is not None else []),[],[],30)\n if not r: break\n if s in r:\n  d=s.recv(65536)\n  if not d: break\n  os.write(1,d)\n if i is not None and i in r:\n  try: d=os.read(i,65536)\n  except BlockingIOError: continue\n  if not d:\n   s.shutdown(socket.SHUT_WR); i=None\n  else: s.sendall(d)\n' {port}\n",
                shim_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&shim_path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        let user = current_username();
        let path_env = format!(
            "{}:{}",
            shim_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new(bin)
            .args([
                "--no-config",
                "sources",
                &format!("pigeons:{user}@endpoint_e2e_test"),
                "--session",
                "e2e-modes",
                "--remote-binary",
                bin,
                "--no-relay",
                "--ssh-option",
                &format!("IdentityFile={}", client_key.display()),
                "--ssh-option",
                "StrictHostKeyChecking=no",
                "--ssh-option",
                &format!("UserKnownHostsFile={}", work.path().join("known_hosts").display()),
                "--ssh-option",
                "SendEnv=XDG_RUNTIME_DIR",
            ])
            .env("PATH", path_env)
            .env("XDG_RUNTIME_DIR", runtime.path())
            .stdin(Stdio::null())
            .output()
            .expect("run pigeons sources");
        assert!(
            out.status.success(),
            "pigeons: sources failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(parsed.get("Sources").is_some(), "expected Sources JSON, got {parsed}");
        assert_eq!(
            fs::read_to_string(&shim_log).unwrap().trim(),
            "fly --stdio endpoint_e2e_test"
        );
        let _ = sshd.0.kill();
        let _ = sshd.0.wait();
    }

    let _ = host.0.kill();
    let _ = host.0.wait();
    let _ = fixture.0.kill();
    let _ = fixture.0.wait();
}
