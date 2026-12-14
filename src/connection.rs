use crate::{protocol::*, x11};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use iroh::{
    Endpoint, RelayMode,
    endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UnixStream,
    process::{Child, Command},
};

#[derive(Debug, Clone, Args, PartialEq, Eq)]
pub struct Target {
    /// local, user@host, ssh:user@host, iroh-ssh:user@ENDPOINT_ID, or a [targets.<name>] preset from config.toml
    pub destination: Option<String>,
    /// Published graphical session name; required remotely when there is more than one.
    #[arg(long)]
    pub session: Option<String>,
    /// Path to the iroh-view binary on the remote host (default: iroh-view).
    #[arg(long)]
    pub remote_binary: Option<String>,
    /// Additional OpenSSH -o setting, e.g. IdentityFile=/path/to/key.
    #[arg(long)]
    pub ssh_option: Vec<String>,
    #[arg(long, conflicts_with = "relay")]
    pub no_relay: bool,
    /// Allow Iroh relays (overrides no_relay = true in config.toml).
    #[arg(long, conflicts_with = "no_relay")]
    pub relay: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub destination: String,
    pub session: Option<String>,
    pub remote_binary: String,
    pub ssh_option: Vec<String>,
    pub no_relay: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionInfo {
    pub name: String,
    pub display: String,
    pub root: u64,
}

pub fn runtime_dir() -> Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    let meta = std::fs::symlink_metadata(&base).context("no user runtime directory")?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "runtime directory must be private and owned by this user"
    );
    let dir = base.join("iroh-view");
    match std::fs::create_dir(&dir) {
        Ok(()) => std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "unsafe session directory"
    );
    Ok(dir)
}

pub fn validate_session(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "session name must contain only letters, digits, _ or -"
    );
    Ok(())
}

pub fn session_name() -> Result<String> {
    if crate::desktop::is_wayland_host()
        || (std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty())
            && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()))
    {
        let wl = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
        let base = Path::new(&wl)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("wayland-0");
        let sanitized: String = base
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b"_-".contains(&b) {
                    b as char
                } else {
                    '-'
                }
            })
            .take(64)
            .collect();
        let name = if sanitized.is_empty() {
            "wayland-0".to_owned()
        } else {
            sanitized
        };
        validate_session(&name)?;
        return Ok(name);
    }
    let display = std::env::var("DISPLAY")
        .context("DISPLAY is unset; run this in the graphical session")?;
    let (number, screen) = local_display(&display)?;
    Ok(if screen == 0 {
        format!("x11-{number}")
    } else {
        format!("x11-{number}-{screen}")
    })
}

pub(crate) fn local_display(display: &str) -> Result<(u32, u32)> {
    let suffix = display
        .strip_prefix(':')
        .or_else(|| display.strip_prefix("unix:"))
        .or_else(|| display.strip_prefix("unix/:"))
        .context("local mode requires a local X11 display")?;
    let (number, screen) = suffix.split_once('.').unwrap_or((suffix, "0"));
    Ok((
        number.parse().context("invalid display number")?,
        screen.parse().context("invalid screen number")?,
    ))
}

pub fn socket_path(name: &str) -> Result<PathBuf> {
    validate_session(name)?;
    Ok(runtime_dir()?.join(format!("{name}.sock")))
}

pub async fn endpoint(no_relay: bool) -> Result<Endpoint> {
    let mut config = QuicTransportConfig::builder()
        .enable_segmentation_offload(std::env::var("IROH_VIEW_GSO").as_deref() != Ok("0"))
        .datagram_receive_buffer_size(Some(8 * 1024 * 1024))
        .datagram_send_buffer_size(2 * 1024 * 1024)
        .initial_rtt(Duration::from_millis(5));
    match std::env::var("IROH_VIEW_CONGESTION")
        .as_deref()
        .unwrap_or("cubic")
    {
        "cubic" => (),
        "bbr3" => {
            config = config.congestion_controller_factory(Arc::new(
                noq_proto::congestion::Bbr3Config::default(),
            ))
        }
        _ => bail!("IROH_VIEW_CONGESTION must be cubic or bbr3"),
    }
    Ok(Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(if no_relay {
            RelayMode::Disabled
        } else {
            RelayMode::Default
        })
        .transport_config(config.build())
        .bind()
        .await?)
}

/// Check whether a published session socket in `dir` has a live host process behind it
/// without spuriously connecting to a running host's listener.
fn is_session_live(dir: &Path, name: &str) -> bool {
    let lock_path = dir.join(format!("{name}.lock"));
    if let Ok(lock) = OpenOptions::new().write(true).open(&lock_path) {
        let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0;
        return locked;
    }
    // Fallback when a socket exists without a lock file (e.g. unit tests): probe connect.
    std::os::unix::net::UnixStream::connect(dir.join(format!("{name}.sock"))).is_ok()
}

fn find_live_sessions(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e.into()),
    };
    for e in entries {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == "sock")
            && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
            && validate_session(stem).is_ok()
            && is_session_live(dir, stem)
        {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// Returns true when `bootstrap --session <session>` has no live published host and
/// should prepare the desktop environment to run a one-shot in-process host.
pub fn needs_oneshot_host(session: &str) -> bool {
    if session != "auto" {
        return false;
    }
    match runtime_dir().and_then(|dir| find_live_sessions(&dir)) {
        Ok(live) => live.is_empty(),
        Err(_) => true,
    }
}

pub async fn bootstrap_stdio(session: &str, no_relay: bool) -> Result<()> {
    let request: BootstrapRequest = tokio::time::timeout(
        Duration::from_secs(30),
        read_message(&mut tokio::io::stdin()),
    )
    .await??;

    let mut live_socket = None;
    if session == "auto" {
        let live = match runtime_dir() {
            Ok(dir) => find_live_sessions(&dir)?,
            Err(_) => Vec::new(),
        };
        if live.len() > 1 {
            bail!(
                "specify --session; found {} live published graphical sessions ({})",
                live.len(),
                live.join(", ")
            );
        }
        if let Some(name) = live.into_iter().next() {
            match UnixStream::connect(socket_path(&name)?).await {
                Ok(socket) => live_socket = Some(socket),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    // Host exited between probe and connect; fall through to one-shot host.
                }
                Err(e) => return Err(e.into()),
            }
        }
        if live_socket.is_none() {
            return crate::host::run_oneshot(
                request.client,
                request.app_version,
                request.capabilities,
                no_relay,
            )
            .await;
        }
    } else {
        let socket = UnixStream::connect(socket_path(session)?).await.with_context(|| {
            format!(
                "graphical session '{session}' is not published; run `iroh-view host --session {session}` inside it (or omit --session to start a one-shot host)"
            )
        })?;
        live_socket = Some(socket);
    }

    let mut socket = live_socket.unwrap();
    ensure!(
        socket.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "session socket belongs to another user"
    );
    write_message(&mut socket, &request).await?;
    let reply: BootstrapReply = read_message(&mut socket).await?;
    write_message(&mut tokio::io::stdout(), &reply).await?;
    Ok(())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub async fn close_child(child: &mut Option<Child>) {
    if let Some(c) = child.as_mut() {
        drop(c.stdin.take());
        if tokio::time::timeout(Duration::from_secs(3), c.wait())
            .await
            .is_err()
        {
            let _ = c.kill().await;
            let _ = c.wait().await;
        }
    }
}

pub struct Peer {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    pub child: Option<Child>,
    pub host_version: Option<String>,
    pub capabilities: NegotiatedCapabilities,
}

impl Peer {
    pub async fn close(&mut self) {
        self.conn.close(0u32.into(), b"viewer closed");
        self.endpoint.close().await;
        close_child(&mut self.child).await;
    }
}

pub async fn connect(target: &ResolvedTarget) -> Result<Peer> {
    let local = target.destination == "local";
    let endpoint = endpoint(target.no_relay || local).await?;
    let request = BootstrapRequest::new(endpoint.id());
    let mut child = None;
    let reply: BootstrapReply = if local {
        let default = session_name()?;
        let name = target.session.as_deref().unwrap_or(&default);
        validate_session(name)?;
        let info: SessionInfo = serde_json::from_slice(
            &std::fs::read(runtime_dir()?.join(format!("{name}.json")))
                .context("session not published; start iroh-view host")?,
        )?;
        if let Some(expected_wl) = info.display.strip_prefix("wayland:") {
            let current_wl = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
            ensure!(
                current_wl == expected_wl,
                "local connections must use the same graphical session; use SSH for another session"
            );
        } else {
            let display = x11::Display::open()?;
            ensure!(
                local_display(&info.display)? == local_display(&display.name())?
                    && info.root == display.root(),
                "local connections must use the same graphical session; use SSH for another session"
            );
        }
        let mut socket = UnixStream::connect(socket_path(name)?).await?;
        ensure!(
            socket.peer_cred()?.uid() == unsafe { libc::geteuid() },
            "session socket belongs to another user"
        );
        write_message(&mut socket, &request).await?;
        tokio::time::timeout(Duration::from_secs(15), read_message(&mut socket)).await??
    } else {
        let (iroh, destination) = parse_ssh_destination(&target.destination)?;
        let session = target.session.as_deref().unwrap_or("auto");
        validate_session(session)?;
        let mut command = Command::new("ssh");
        command.args(["-T", "-a", "-o", "ClearAllForwardings=yes"]);
        if iroh {
            command.args(["-o", "ProxyCommand=iroh-ssh proxy %h:%p"]);
        }
        for option in &target.ssh_option {
            command.arg("-o").arg(option);
        }
        let mut remote_cmd = format!(
            "{} bootstrap --session {}",
            shell_quote(&target.remote_binary),
            shell_quote(session)
        );
        if target.no_relay {
            remote_cmd.push_str(" --no-relay");
        }
        command.arg(destination).arg(remote_cmd);
        let mut c = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        write_message(c.stdin.as_mut().unwrap(), &request).await?;
        let reply = match tokio::time::timeout(
            Duration::from_secs(120),
            read_message(c.stdout.as_mut().unwrap()),
        )
        .await
        .context("SSH bootstrap timed out")?
        {
            Ok(reply) => reply,
            Err(e) => {
                drop(c.stdin.take());
                let status = tokio::time::timeout(Duration::from_secs(3), c.wait())
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                if let Some(status) = status
                    && !status.success()
                {
                    bail!("SSH bootstrap failed ({status})");
                }
                return Err(e).context("SSH bootstrap failed");
            }
        };
        child = Some(c);
        reply
    };
    let capabilities = NegotiatedCapabilities::for_peer(&reply.capabilities);
    log_version_exchange(
        "viewer",
        "host",
        None,
        reply.app_version.as_deref(),
        &capabilities,
    );
    let conn = tokio::time::timeout(Duration::from_secs(30), endpoint.connect(reply.addr, ALPN))
        .await
        .context("Iroh connection timed out")??;
    let (send, recv) = conn.open_bi().await?;
    Ok(Peer {
        endpoint,
        conn,
        send,
        recv,
        child,
        host_version: reply.app_version,
        capabilities,
    })
}

pub(crate) fn parse_ssh_destination(raw: &str) -> Result<(bool, &str)> {
    let (iroh, destination) = if let Some(d) = raw.strip_prefix("iroh-ssh:") {
        (true, d)
    } else if let Some(d) = raw.strip_prefix("ssh:") {
        (false, d)
    } else if let Some((user, host)) = raw.split_once('@')
        && !user.is_empty()
        && !host.is_empty()
        && !user.contains(':')
    {
        (false, raw)
    } else {
        bail!("target must be local, user@host, ssh:user@host, or iroh-ssh:user@ENDPOINT_ID")
    };
    ensure!(
        !destination.starts_with('-')
            && !destination.is_empty()
            && destination
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"@._-:[]".contains(&b)),
        "invalid SSH destination"
    );
    Ok((iroh, destination))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_ssh_iroh_ssh_and_bare_user_at_host_destinations() {
        assert_eq!(parse_ssh_destination("ssh:alice@host").unwrap(), (false, "alice@host"));
        assert_eq!(parse_ssh_destination("alice@host").unwrap(), (false, "alice@host"));
        assert_eq!(
            parse_ssh_destination("iroh-ssh:alice@endpoint123").unwrap(),
            (true, "alice@endpoint123")
        );
        assert!(parse_ssh_destination("unknown-preset").is_err());
        assert!(parse_ssh_destination("http:alice@host").is_err());
        assert!(parse_ssh_destination("@host").is_err());
        assert!(parse_ssh_destination("alice@").is_err());
        assert!(parse_ssh_destination("-oProxyCommand=bad@host").is_err());
    }
    #[test]
    fn equivalent_local_display_names_share_a_session() {
        for display in [":0", ":0.0", "unix:0", "unix/:0.0"] {
            assert_eq!(local_display(display).unwrap(), (0, 0));
        }
        assert_eq!(local_display(":0.1").unwrap(), (0, 1));
        assert!(local_display("localhost:0").is_err());
    }
    #[test]
    fn rejects_path_traversal_and_shell_session_names() {
        for bad in ["../other", "", "a/b", "a;touch x", "x\n"] {
            assert!(validate_session(bad).is_err());
        }
        assert!(validate_session("x11-0").is_ok());
    }
    #[test]
    fn quotes_remote_executable_without_shell_expansion() {
        assert_eq!(shell_quote("/tmp/a'b $(x)"), "'/tmp/a'\\''b $(x)'");
    }
    #[test]
    fn find_live_sessions_ignores_stale_sockets_and_detects_flocked_hosts() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find_live_sessions(dir.path()).unwrap().is_empty());

        // Stale session: socket file exists + unlocked lock file (simulating SIGKILL'd host).
        let stale_sock = dir.path().join("x11-stale.sock");
        drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());
        std::fs::write(dir.path().join("x11-stale.lock"), b"").unwrap();
        assert!(
            find_live_sessions(dir.path()).unwrap().is_empty(),
            "stale socket with unlocked lock file must be ignored"
        );

        // Live session: socket file + exclusive flock held by a live host.
        let live_sock = dir.path().join("x11-live.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&live_sock).unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.path().join("x11-live.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        // flock on a separate file description from the same process checks lock contention.
        assert_eq!(
            find_live_sessions(dir.path()).unwrap(),
            vec!["x11-live".to_owned()]
        );
    }
}
