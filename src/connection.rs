use crate::{protocol::*, x11};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use iroh::{
    Endpoint, RelayMode,
    endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets},
};
use serde::{Deserialize, Serialize};
use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UnixStream,
    process::{Child, Command},
};

#[derive(Debug, Args)]
pub struct Target {
    /// local, ssh:user@host, or iroh-ssh:user@ENDPOINT_ID
    #[arg(default_value = "local")]
    pub destination: String,
    /// Published graphical session name; required remotely when there is more than one.
    #[arg(long)]
    pub session: Option<String>,
    #[arg(long, default_value = "iroh-view")]
    pub remote_binary: String,
    /// Additional OpenSSH -o setting, e.g. IdentityFile=/path/to/key.
    #[arg(long)]
    pub ssh_option: Vec<String>,
    #[arg(long)]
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
    let display = std::env::var("DISPLAY")
        .context("DISPLAY is unset; run this in the X11 graphical session")?;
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

pub async fn bootstrap_stdio(session: &str) -> Result<()> {
    let session = if session == "auto" {
        let mut names = Vec::new();
        for e in std::fs::read_dir(runtime_dir()?)? {
            let p = e?.path();
            if p.extension().is_some_and(|x| x == "sock") {
                names.push(p.file_stem().unwrap().to_string_lossy().to_string());
            }
        }
        ensure!(
            names.len() == 1,
            "specify --session; found {} published graphical sessions",
            names.len()
        );
        names.remove(0)
    } else {
        session.to_owned()
    };
    let mut socket = UnixStream::connect(socket_path(&session)?)
        .await
        .context("graphical session is not published; run iroh-view host inside it")?;
    ensure!(
        socket.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "session socket belongs to another user"
    );
    let request: BootstrapRequest = tokio::time::timeout(
        Duration::from_secs(30),
        read_message(&mut tokio::io::stdin()),
    )
    .await??;
    write_message(&mut socket, &request).await?;
    let reply: BootstrapReply = read_message(&mut socket).await?;
    write_message(&mut tokio::io::stdout(), &reply).await?;
    Ok(())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub struct Peer {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    child: Option<Child>,
}

impl Peer {
    pub async fn close(&mut self) {
        self.conn.close(0u32.into(), b"viewer closed");
        self.endpoint.close().await;
        if let Some(c) = self.child.as_mut() {
            let _ = c.wait().await;
        }
    }
}

pub async fn connect(target: &Target) -> Result<Peer> {
    let local = target.destination == "local";
    let endpoint = endpoint(target.no_relay || local).await?;
    let request = BootstrapRequest {
        version: VERSION,
        client: endpoint.id(),
    };
    let mut child = None;
    let reply: BootstrapReply = if local {
        let default = session_name()?;
        let name = target.session.as_deref().unwrap_or(&default);
        validate_session(name)?;
        let info: SessionInfo = serde_json::from_slice(
            &std::fs::read(runtime_dir()?.join(format!("{name}.json")))
                .context("session not published; start iroh-view host")?,
        )?;
        let display = x11::Display::open()?;
        ensure!(
            local_display(&info.display)? == local_display(&display.name())?
                && info.root == display.root(),
            "local connections must use the same graphical session; use SSH for another session"
        );
        let mut socket = UnixStream::connect(socket_path(name)?).await?;
        ensure!(
            socket.peer_cred()?.uid() == unsafe { libc::geteuid() },
            "session socket belongs to another user"
        );
        write_message(&mut socket, &request).await?;
        tokio::time::timeout(Duration::from_secs(15), read_message(&mut socket)).await??
    } else {
        let (iroh, destination) = if let Some(d) = target.destination.strip_prefix("iroh-ssh:") {
            (true, d)
        } else if let Some(d) = target.destination.strip_prefix("ssh:") {
            (false, d)
        } else {
            bail!("target must be local, ssh:user@host, or iroh-ssh:user@ENDPOINT_ID")
        };
        ensure!(
            !destination.starts_with('-')
                && !destination.is_empty()
                && destination
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@._-:[]".contains(&b)),
            "invalid SSH destination"
        );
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
        command.arg(destination).arg(format!(
            "{} bootstrap --session {}",
            shell_quote(&target.remote_binary),
            shell_quote(session)
        ));
        let mut c = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        write_message(c.stdin.as_mut().unwrap(), &request).await?;
        let reply = tokio::time::timeout(
            Duration::from_secs(120),
            read_message(c.stdout.as_mut().unwrap()),
        )
        .await
        .context("SSH bootstrap timed out")??;
        child = Some(c);
        reply
    };
    ensure!(reply.version == VERSION, "incompatible server protocol");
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
