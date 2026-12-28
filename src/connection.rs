use crate::protocol::*;
#[cfg(unix)]
use crate::x11;
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use iroh::{
    Endpoint, RelayMode,
    endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets},
};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::{
    fs::OpenOptions,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::process::{Child, Command};

#[derive(Debug, Clone, Args, PartialEq, Eq)]
pub struct Target {
    /// local, user@host, ssh:user@host, iroh-ssh:user@ENDPOINT_ID, pigeons:user@ENDPOINT_ID, or a [targets.<name>] preset from config.toml
    pub destination: Option<String>,
    /// Published graphical session name; required when more than one live session is published (default: auto, starting a one-shot host if none is running).
    #[arg(long)]
    pub session: Option<String>,
    /// Path to the iroh-view binary on the remote host (default: iroh-view).
    #[arg(long)]
    pub remote_binary: Option<String>,
    /// Additional OpenSSH -o setting, e.g. IdentityFile=/path/to/key.
    #[arg(long)]
    pub ssh_option: Vec<String>,
    /// Require direct P2P connectivity without using Iroh relays.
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

#[cfg(unix)]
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

#[cfg(windows)]
pub fn runtime_dir() -> Result<PathBuf> {
    crate::win32_desktop::runtime_dir()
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

#[cfg(unix)]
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

#[cfg(windows)]
pub fn session_name() -> Result<String> {
    Ok("win32".to_owned())
}

#[allow(dead_code)]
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

#[cfg(unix)]
pub fn socket_path(name: &str) -> Result<PathBuf> {
    validate_session(name)?;
    Ok(runtime_dir()?.join(format!("{name}.sock")))
}

pub async fn endpoint(no_relay: bool) -> Result<Endpoint> {
    let mut config = QuicTransportConfig::builder()
        .enable_segmentation_offload(std::env::var("IROH_VIEW_GSO").as_deref() != Ok("0"))
        .datagram_receive_buffer_size(Some(8 * 1024 * 1024))
        .datagram_send_buffer_size(2 * 1024 * 1024)
        .initial_rtt(Duration::from_millis(5))
        .keep_alive_interval(Duration::from_secs(2))
        .max_idle_timeout(Some(Duration::from_secs(8).try_into()?));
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
#[cfg(unix)]
fn is_session_live(dir: &Path, name: &str) -> bool {
    let lock_path = dir.join(format!("{name}.lock"));
    if let Ok(lock) = OpenOptions::new().write(true).open(&lock_path) {
        let locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0;
        return locked;
    }
    // Fallback when a socket exists without a lock file (e.g. unit tests): probe connect.
    std::os::unix::net::UnixStream::connect(dir.join(format!("{name}.sock"))).is_ok()
}

#[cfg(windows)]
fn is_session_live(_dir: &Path, name: &str) -> bool {
    crate::win32_desktop::is_session_lock_held(name)
}

#[cfg(unix)]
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

#[cfg(windows)]
fn find_live_sessions(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e.into()),
    };
    for e in entries {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == "json")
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

fn read_session_info(dir: &Path, name: &str) -> Result<SessionInfo> {
    let bytes = std::fs::read(dir.join(format!("{name}.json")))
        .with_context(|| format!("missing metadata for published session '{name}'"))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid metadata for published session '{name}'"))
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct X11Identity {
    display: (u32, u32),
    root: u64,
}

#[cfg(unix)]
struct LocalDisplayProbe {
    wayland_display: Option<String>,
    x11: Option<Result<X11Identity, String>>,
}

#[cfg(unix)]
impl LocalDisplayProbe {
    fn new() -> Self {
        Self {
            wayland_display: std::env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|v| !v.is_empty()),
            x11: None,
        }
    }

    fn verify(&mut self, info: &SessionInfo) -> Result<()> {
        if let Some(expected_wl) = info.display.strip_prefix("wayland:") {
            ensure!(
                self.wayland_display.as_deref() == Some(expected_wl),
                "local connections must use the same graphical session; use SSH for another session"
            );
            return Ok(());
        }
        let current = self.x11.get_or_insert_with(|| {
            x11::init().map_err(|e| format!("{e:#}"))?;
            let display = x11::Display::open().map_err(|e| format!("{e:#}"))?;
            let parsed = local_display(&display.name()).map_err(|e| format!("{e:#}"))?;
            Ok(X11Identity {
                display: parsed,
                root: display.root(),
            })
        });
        let current = match current {
            Ok(v) => *v,
            Err(msg) => bail!("{msg}"),
        };
        ensure!(
            local_display(&info.display)? == current.display && info.root == current.root,
            "local connections must use the same graphical session; use SSH for another session"
        );
        Ok(())
    }
}

#[cfg(windows)]
struct LocalDisplayProbe;

#[cfg(windows)]
impl LocalDisplayProbe {
    fn new() -> Self {
        Self
    }

    fn verify(&mut self, _info: &SessionInfo) -> Result<()> {
        Ok(())
    }
}

fn find_live_sessions_for_bootstrap(dir: &Path, local: bool) -> Result<Vec<String>> {
    let live = find_live_sessions(dir)?;
    if !local {
        return Ok(live);
    }
    let mut probe = LocalDisplayProbe::new();
    Ok(live
        .into_iter()
        .filter(|name| {
            read_session_info(dir, name)
                .and_then(|info| probe.verify(&info))
                .is_ok()
        })
        .collect())
}

fn session_not_published_msg(session: &str) -> String {
    format!(
        "graphical session '{session}' is not published; run `iroh-view host --session {session}` inside it (or omit --session to start a one-shot host)"
    )
}

/// Returns true when `bootstrap --session <session>` has no live published host and
/// should prepare the desktop environment to run a one-shot in-process host.
pub fn needs_oneshot_host(session: &str, local: bool) -> bool {
    if session != "auto" {
        return false;
    }
    match runtime_dir().and_then(|dir| find_live_sessions_for_bootstrap(&dir, local)) {
        Ok(live) => live.is_empty(),
        Err(_) => true,
    }
}

#[cfg(unix)]
pub async fn bootstrap_stdio(session: &str, no_relay: bool, local: bool) -> Result<()> {
    validate_session(session)?;
    let request: BootstrapRequest = tokio::time::timeout(
        Duration::from_secs(30),
        read_message(&mut tokio::io::stdin()),
    )
    .await??;

    let mut live_socket = None;
    if session == "auto" {
        let live = match runtime_dir() {
            Ok(dir) => find_live_sessions_for_bootstrap(&dir, local)?,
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
        let dir = runtime_dir()?;
        let socket_file = socket_path(session)?;
        if local {
            if !is_session_live(&dir, session) {
                bail!("{}", session_not_published_msg(session));
            }
            let info = read_session_info(&dir, session)?;
            LocalDisplayProbe::new().verify(&info)?;
        }
        let socket = UnixStream::connect(&socket_file)
            .await
            .with_context(|| session_not_published_msg(session))?;
        live_socket = Some(socket);
    }

    let mut socket = live_socket.unwrap();
    ensure!(
        socket.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "session socket belongs to another user"
    );
    write_message(&mut socket, &request).await?;
    let reply: BootstrapReply =
        tokio::time::timeout(Duration::from_secs(15), read_message(&mut socket)).await??;
    write_message(&mut tokio::io::stdout(), &reply).await?;
    Ok(())
}

#[cfg(windows)]
async fn connect_windows_pipe(
    name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::ClientOptions;
    let pipe = crate::win32_desktop::pipe_name(name)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match ClientOptions::new().open(&pipe) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(231 /* ERROR_PIPE_BUSY */) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(e);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(windows)]
pub async fn bootstrap_stdio(session: &str, no_relay: bool, local: bool) -> Result<()> {
    validate_session(session)?;
    let request: BootstrapRequest = tokio::time::timeout(
        Duration::from_secs(30),
        read_message(&mut tokio::io::stdin()),
    )
    .await??;

    let mut live_pipe = None;
    if session == "auto" {
        let live = match runtime_dir() {
            Ok(dir) => find_live_sessions_for_bootstrap(&dir, local)?,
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
            match connect_windows_pipe(&name).await {
                Ok(client) => live_pipe = Some(client),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if live_pipe.is_none() {
            // When SSH lands in Session 0 (or we're not yet running as SYSTEM), try launching a
            // one-shot SYSTEM host in the active interactive console session via an ephemeral
            // LocalSystem service (zero persistent daemon, full UAC/Winlogon streaming & control).
            if !crate::win32_desktop::is_interactive_desktop()
                || !crate::win32_desktop::is_running_as_system()
            {
                match crate::win32_service::bootstrap_oneshot_via_ephemeral_service(
                    &request, no_relay,
                )
                .await
                {
                    Ok(reply) => {
                        write_message(&mut tokio::io::stdout(), &reply).await?;
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!(
                            "Note: one-shot console-session UAC launch unavailable ({e:#}); falling back to in-process one-shot"
                        );
                        crate::win32_desktop::prepare_host()?;
                    }
                }
            }
            return crate::host::run_oneshot(
                request.client,
                request.app_version,
                request.capabilities,
                no_relay,
            )
            .await;
        }
    } else {
        let dir = runtime_dir()?;
        if local {
            if !is_session_live(&dir, session) {
                bail!("{}", session_not_published_msg(session));
            }
            let info = read_session_info(&dir, session)?;
            LocalDisplayProbe::new().verify(&info)?;
        }
        let client = connect_windows_pipe(session)
            .await
            .with_context(|| session_not_published_msg(session))?;
        live_pipe = Some(client);
    }

    let mut pipe = live_pipe.unwrap();
    write_message(&mut pipe, &request).await?;
    let reply: BootstrapReply =
        tokio::time::timeout(Duration::from_secs(15), read_message(&mut pipe)).await??;
    write_message(&mut tokio::io::stdout(), &reply).await?;
    Ok(())
}

fn is_shell_safe_unquoted(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./\\:-".contains(&b))
}

fn is_windows_path(s: &str) -> bool {
    s.contains('\\')
        || s.to_ascii_lowercase().ends_with(".exe")
        || (s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':')
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Format a remote binary/argument so it works identically across POSIX `sh`/`bash`/`zsh`,
/// Windows OpenSSH with `cmd.exe`, AND Windows OpenSSH with `powershell.exe` when safe
/// unquoted characters are used, while safely quoting paths containing spaces or metacharacters.
fn format_remote_arg(s: &str) -> String {
    if is_shell_safe_unquoted(s) {
        s.to_owned()
    } else if is_windows_path(s) {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        shell_quote(s)
    }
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

fn build_bootstrap_command(
    target: &ResolvedTarget,
    local: bool,
    session: &str,
    no_relay: bool,
) -> Result<(Command, Duration, &'static str)> {
    if local {
        let exe = std::env::current_exe().context("cannot locate iroh-view executable")?;
        let mut command = Command::new(exe);
        command.args(["bootstrap", "--session", session, "--local"]);
        if no_relay {
            command.arg("--no-relay");
        }
        Ok((command, Duration::from_secs(30), "local"))
    } else {
        let (transport, destination) = parse_ssh_destination(&target.destination)?;
        let mut command = Command::new("ssh");
        command.args(["-T", "-a", "-o", "ClearAllForwardings=yes"]);
        if let Some(proxy) = transport.proxy_command() {
            command.args(["-o", proxy]);
        }
        for option in &target.ssh_option {
            command.arg("-o").arg(option);
        }
        let mut remote_cmd = format!(
            "{} bootstrap --session {}",
            format_remote_arg(&target.remote_binary),
            format_remote_arg(session)
        );
        if no_relay {
            remote_cmd.push_str(" --no-relay");
        }
        command.arg(destination).arg(remote_cmd);
        Ok((command, Duration::from_secs(120), "SSH"))
    }
}

async fn bootstrap_child_error(c: &mut Child, label: &str, err: anyhow::Error) -> anyhow::Error {
    drop(c.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(3), c.wait())
        .await
        .ok()
        .and_then(|r| r.ok());
    if let Some(status) = status
        && !status.success()
    {
        return anyhow::anyhow!("{label} bootstrap failed ({status})");
    }
    err.context(format!("{label} bootstrap failed"))
}

async fn run_bootstrap_command(
    mut command: Command,
    request: &BootstrapRequest,
    timeout: Duration,
    label: &str,
) -> Result<(BootstrapReply, Child)> {
    let mut c = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to start {label} bootstrap"))?;
    if let Err(e) = write_message(c.stdin.as_mut().unwrap(), request).await {
        return Err(bootstrap_child_error(&mut c, label, e).await);
    }
    let reply = match tokio::time::timeout(timeout, read_message(c.stdout.as_mut().unwrap()))
        .await
        .with_context(|| format!("{label} bootstrap timed out"))?
    {
        Ok(reply) => reply,
        Err(e) => return Err(bootstrap_child_error(&mut c, label, e).await),
    };
    Ok((reply, c))
}

pub async fn connect(target: &ResolvedTarget) -> Result<Peer> {
    let local = target.destination == "local";
    let no_relay = target.no_relay || local;
    let session = target.session.as_deref().unwrap_or("auto");
    validate_session(session)?;
    let (command, timeout, label) = build_bootstrap_command(target, local, session, no_relay)?;
    let endpoint = endpoint(no_relay).await?;
    let request = BootstrapRequest::new(endpoint.id());
    let (reply, child) = run_bootstrap_command(command, &request, timeout, label).await?;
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
        child: Some(child),
        host_version: reply.app_version,
        capabilities,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SshTransport {
    Direct,
    IrohSsh,
    Pigeons,
}

impl SshTransport {
    fn proxy_command(self) -> Option<&'static str> {
        match self {
            Self::Direct => None,
            Self::IrohSsh => Some("ProxyCommand=iroh-ssh proxy %h"),
            Self::Pigeons => Some("ProxyCommand=pigeons fly --stdio %h"),
        }
    }
}

pub(crate) fn parse_ssh_destination(raw: &str) -> Result<(SshTransport, &str)> {
    let (transport, destination) = if let Some(d) = raw.strip_prefix("iroh-ssh:") {
        (SshTransport::IrohSsh, d)
    } else if let Some(d) = raw.strip_prefix("pigeons:") {
        (SshTransport::Pigeons, d)
    } else if let Some(d) = raw.strip_prefix("ssh:") {
        (SshTransport::Direct, d)
    } else if let Some((user, host)) = raw.split_once('@')
        && !user.is_empty()
        && !host.is_empty()
        && !user.contains(':')
    {
        (SshTransport::Direct, raw)
    } else {
        bail!(
            "target must be local, user@host, ssh:user@host, iroh-ssh:user@ENDPOINT_ID, or pigeons:user@ENDPOINT_ID"
        )
    };
    ensure!(
        !destination.starts_with('-')
            && !destination.is_empty()
            && destination
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"@._-:[]".contains(&b)),
        "invalid SSH destination"
    );
    Ok((transport, destination))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_ssh_iroh_ssh_pigeons_and_bare_user_at_host_destinations() {
        assert_eq!(
            parse_ssh_destination("ssh:alice@host").unwrap(),
            (SshTransport::Direct, "alice@host")
        );
        assert_eq!(
            parse_ssh_destination("alice@host").unwrap(),
            (SshTransport::Direct, "alice@host")
        );
        assert_eq!(
            parse_ssh_destination("iroh-ssh:alice@endpoint123").unwrap(),
            (SshTransport::IrohSsh, "alice@endpoint123")
        );
        assert_eq!(
            parse_ssh_destination("pigeons:alice@endpoint123").unwrap(),
            (SshTransport::Pigeons, "alice@endpoint123")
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
        // Safe binary/session tokens stay unquoted so POSIX sh, Windows cmd.exe, and PowerShell all accept them.
        assert_eq!(format_remote_arg("iroh-view"), "iroh-view");
        assert_eq!(format_remote_arg("/opt/iroh-view"), "/opt/iroh-view");
        assert_eq!(
            format_remote_arg(r"C:\Tools\iroh-view.exe"),
            r"C:\Tools\iroh-view.exe"
        );
        assert_eq!(
            format_remote_arg(r"C:\Program Files\iroh-view\iroh-view.exe"),
            r#""C:\Program Files\iroh-view\iroh-view.exe""#
        );
        assert_eq!(
            format_remote_arg("/tmp/a'b $(x)"),
            "'/tmp/a'\\''b $(x)'"
        );
    }
    #[cfg(unix)]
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

    #[test]
    fn build_bootstrap_command_uses_bootstrap_for_local_and_all_ssh_paths() {
        let base = ResolvedTarget {
            destination: "local".into(),
            session: None,
            remote_binary: "iroh-view".into(),
            ssh_option: Vec::new(),
            no_relay: false,
        };
        let (cmd, _, label) = build_bootstrap_command(&base, true, "auto", true).unwrap();
        assert_eq!(label, "local");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            ["bootstrap", "--session", "auto", "--local", "--no-relay"]
        );

        let ssh_target = ResolvedTarget {
            destination: "alice@host".into(),
            session: None,
            remote_binary: "/opt/iroh-view".into(),
            ssh_option: vec!["Port=2222".into()],
            no_relay: true,
        };
        let (cmd, _, label) = build_bootstrap_command(&ssh_target, false, "auto", true).unwrap();
        assert_eq!(label, "SSH");
        assert_eq!(cmd.as_std().get_program(), "ssh");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"alice@host".to_owned()));
        assert!(args.contains(&"Port=2222".to_owned()));
        assert_eq!(
            args.last().unwrap(),
            "/opt/iroh-view bootstrap --session auto --no-relay"
        );

        let iroh_ssh_target = ResolvedTarget {
            destination: "iroh-ssh:alice@endpoint123".into(),
            session: Some("desk".into()),
            remote_binary: "iroh-view".into(),
            ssh_option: Vec::new(),
            no_relay: false,
        };
        let (cmd, _, label) =
            build_bootstrap_command(&iroh_ssh_target, false, "desk", false).unwrap();
        assert_eq!(label, "SSH");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"ProxyCommand=iroh-ssh proxy %h".to_owned()));
        assert_eq!(
            args.last().unwrap(),
            "iroh-view bootstrap --session desk"
        );

        let pigeons_target = ResolvedTarget {
            destination: "pigeons:alice@endpoint123".into(),
            session: Some("desk".into()),
            remote_binary: "iroh-view".into(),
            ssh_option: Vec::new(),
            no_relay: false,
        };
        let (cmd, _, label) =
            build_bootstrap_command(&pigeons_target, false, "desk", false).unwrap();
        assert_eq!(label, "SSH");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"ProxyCommand=pigeons fly --stdio %h".to_owned()));
        assert!(args.contains(&"alice@endpoint123".to_owned()));
        assert_eq!(
            args.last().unwrap(),
            "iroh-view bootstrap --session desk"
        );
    }
}
