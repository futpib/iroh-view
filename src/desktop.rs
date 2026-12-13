use crate::{connection, x11};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    os::unix::{ffi::OsStringExt, fs::MetadataExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use zbus::blocking::{Proxy, connection::Builder};

/// Returns true when this host process is configured to run against a Wayland session.
pub fn is_wayland_host() -> bool {
    let env_cap = std::env::var("IROH_VIEW_CAPTURE").unwrap_or_default();
    if env_cap == "x11" {
        return false;
    }
    if env_cap == "pipewire" {
        return true;
    }
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_wayland {
        return false;
    }
    std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
        || std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WaylandCandidate {
    wayland_display: String,
    runtime_dir: PathBuf,
    dbus_address: Option<OsString>,
    current_desktop: Option<OsString>,
    hyprland_sig: Option<OsString>,
    swaysock: Option<OsString>,
    niri_socket: Option<OsString>,
}

#[derive(Default)]
struct ManagerEnv {
    x11: Option<Candidate>,
    wayland: bool,
    wayland_display: Option<String>,
    runtime_dir: Option<PathBuf>,
    dbus_address: Option<OsString>,
    current_desktop: Option<OsString>,
    hyprland_sig: Option<OsString>,
    swaysock: Option<OsString>,
    niri_socket: Option<OsString>,
}

#[derive(Default)]
struct LoginSessions {
    displays: BTreeSet<String>,
    wayland: bool,
}

fn normalize(display: &str) -> Option<String> {
    let (number, screen) = connection::local_display(display).ok()?;
    Some(if screen == 0 {
        format!(":{number}")
    } else {
        format!(":{number}.{screen}")
    })
}

fn login_sessions() -> Result<LoginSessions> {
    let connection = Builder::system()?
        .method_timeout(Duration::from_secs(2))
        .build()?;
    let manager = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    type Session = (String, u32, String, String, zbus::zvariant::OwnedObjectPath);
    let sessions: Vec<Session> = manager.call("ListSessions", &())?;
    let uid = unsafe { libc::geteuid() };
    let mut result = LoginSessions::default();
    for (_, owner, _, _, path) in sessions {
        if owner != uid {
            continue;
        }
        let session = Proxy::new(
            &connection,
            "org.freedesktop.login1",
            path,
            "org.freedesktop.login1.Session",
        )?;
        let Ok(kind) = session.get_property::<String>("Type") else {
            continue;
        };
        if session.get_property::<String>("State").unwrap_or_default() == "closing" {
            continue;
        }
        if kind == "wayland" {
            result.wayland = true;
        } else if kind == "x11"
            && let Ok(display) = session.get_property::<String>("Display")
            && let Some(display) = normalize(&display)
        {
            result.displays.insert(display);
        }
    }
    Ok(result)
}

fn manager_environment() -> Result<ManagerEnv> {
    let connection = Builder::session()?
        .method_timeout(Duration::from_secs(2))
        .build()?;
    let manager = Proxy::new(
        &connection,
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
    )?;
    let environment: Vec<String> = manager.get_property("Environment")?;
    let mut env_info = ManagerEnv::default();
    for entry in &environment {
        if entry == "XDG_SESSION_TYPE=wayland" {
            env_info.wayland = true;
        } else if let Some(val) = entry.strip_prefix("WAYLAND_DISPLAY=")
            && !val.is_empty()
        {
            env_info.wayland_display = Some(val.to_owned());
        } else if let Some(val) = entry.strip_prefix("XDG_RUNTIME_DIR=")
            && !val.is_empty()
        {
            env_info.runtime_dir = Some(PathBuf::from(val));
        } else if let Some(val) = entry.strip_prefix("DBUS_SESSION_BUS_ADDRESS=")
            && !val.is_empty()
        {
            env_info.dbus_address = Some(OsString::from(val));
        } else if let Some(val) = entry.strip_prefix("XDG_CURRENT_DESKTOP=")
            && !val.is_empty()
        {
            env_info.current_desktop = Some(OsString::from(val));
        } else if let Some(val) = entry.strip_prefix("HYPRLAND_INSTANCE_SIGNATURE=")
            && !val.is_empty()
        {
            env_info.hyprland_sig = Some(OsString::from(val));
        } else if let Some(val) = entry.strip_prefix("SWAYSOCK=")
            && !val.is_empty()
        {
            env_info.swaysock = Some(OsString::from(val));
        } else if let Some(val) = entry.strip_prefix("NIRI_SOCKET=")
            && !val.is_empty()
        {
            env_info.niri_socket = Some(OsString::from(val));
        }
    }
    let authority = std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty());
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    env_info.x11 = candidate(
        environment.join("\0").as_bytes(),
        &home,
        authority.as_deref(),
    );
    Ok(env_info)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Candidate {
    display: String,
    authority: Option<OsString>,
}

#[derive(Deserialize, Serialize)]
struct Probe {
    xwayland: bool,
}

pub fn probe() -> Result<()> {
    let display = x11::Display::open()?;
    let (mut opcode, mut event, mut error) = (0, 0, 0);
    let xwayland = unsafe {
        (display.x.XQueryExtension)(
            display.raw,
            c"XWAYLAND".as_ptr(),
            &mut opcode,
            &mut event,
            &mut error,
        ) != 0
    };
    println!("{}", serde_json::to_string(&Probe { xwayland })?);
    Ok(())
}

fn candidate(environment: &[u8], cwd: &Path, authority: Option<&OsStr>) -> Option<Candidate> {
    let mut display = None;
    let mut process_authority = None;
    for entry in environment.split(|&b| b == 0) {
        if let Some(value) = entry.strip_prefix(b"DISPLAY=") {
            display = std::str::from_utf8(value).ok();
        } else if let Some(value) = entry.strip_prefix(b"XAUTHORITY=")
            && !value.is_empty()
        {
            process_authority = Some(OsString::from_vec(value.to_vec()));
        }
    }
    let display = normalize(display?)?;
    let authority = authority.map(OsStr::to_owned).or_else(|| {
        process_authority.map(|path| {
            let path = PathBuf::from(path);
            if path.is_absolute() {
                path.into_os_string()
            } else {
                cwd.join(path).into_os_string()
            }
        })
    });
    Some(Candidate { display, authority })
}

fn process_candidates() -> Result<BTreeSet<Candidate>> {
    let uid = unsafe { libc::geteuid() };
    let authority = std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty());
    let mut candidates = BTreeSet::new();
    for entry in std::fs::read_dir("/proc").context("cannot discover desktop processes")? {
        let Ok(entry) = entry else { continue };
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.uid() != uid {
            continue;
        }
        let Ok(environment) = std::fs::read(path.join("environ")) else {
            continue;
        };
        // Resolve relative Xauthority paths without reading cookies.
        let cwd = std::fs::read_link(path.join("cwd")).unwrap_or_else(|_| path.join("cwd"));
        if let Some(candidate) = candidate(&environment, &cwd, authority.as_deref()) {
            candidates.insert(candidate);
            ensure!(
                candidates.len() <= 64,
                "too many desktop candidates; select DISPLAY explicitly"
            );
        }
    }
    Ok(candidates)
}

fn configure(command: &mut Command, candidate: &Candidate) {
    command.env("DISPLAY", &candidate.display);
    if let Some(authority) = &candidate.authority {
        command.env("XAUTHORITY", authority);
    } else {
        command.env_remove("XAUTHORITY");
    }
}

fn check(executable: &Path, candidate: &Candidate) -> Result<Option<Probe>> {
    let mut command = Command::new(executable);
    command
        .arg("probe-display")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure(&mut command, candidate);
    let mut child = command
        .spawn()
        .context("cannot verify discovered X11 display")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if child.try_wait()?.is_some() {
            let output = child.wait_with_output()?;
            return Ok(if output.status.success() {
                serde_json::from_slice(&output.stdout).ok()
            } else {
                None
            });
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn select(mut desktops: BTreeMap<String, Candidate>, wayland: bool) -> Result<Candidate> {
    if desktops.len() > 1 {
        bail!(
            "multiple accessible X11 desktops: {}; select one with DISPLAY=:N iroh-view host",
            desktops.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    if let Some((_, candidate)) = desktops.pop_first() {
        return Ok(candidate);
    }
    if wayland {
        bail!(
            "only XWayland displays were found; desktop capture currently requires an X11 login session"
        );
    }
    bail!(
        "no accessible X11 desktop found for this user; log into an X11 desktop, or set DISPLAY and XAUTHORITY from that session"
    );
}

fn verify_candidates(
    executable: &Path,
    candidates: impl IntoIterator<Item = Candidate>,
    allowed: &BTreeSet<String>,
    desktops: &mut BTreeMap<String, Candidate>,
    wayland_displays: &mut BTreeSet<String>,
) -> Result<()> {
    for candidate in candidates {
        if (!allowed.is_empty() && !allowed.contains(&candidate.display))
            || desktops.contains_key(&candidate.display)
            || wayland_displays.contains(&candidate.display)
        {
            continue;
        }
        if let Some(probe) = check(executable, &candidate)? {
            if probe.xwayland {
                wayland_displays.insert(candidate.display);
            } else {
                desktops.insert(candidate.display.clone(), candidate);
            }
        }
    }
    Ok(())
}

fn default_runtime_dir() -> PathBuf {
    let uid = unsafe { libc::geteuid() };
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")))
}

fn wayland_socket_connectable(wayland_display: &str, runtime_dir: &Path) -> bool {
    let path = PathBuf::from(wayland_display);
    let full = if path.is_absolute() {
        path
    } else {
        runtime_dir.join(path)
    };
    UnixStream::connect(full).is_ok()
}

fn default_dbus_address(runtime_dir: &Path) -> Option<OsString> {
    if let Some(addr) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").filter(|v| !v.is_empty()) {
        return Some(addr);
    }
    let bus = runtime_dir.join("bus");
    if bus.exists() {
        let mut s = OsString::from("unix:path=");
        s.push(bus.as_os_str());
        return Some(s);
    }
    None
}

fn wayland_candidate_from_environ(environment: &[u8]) -> Option<WaylandCandidate> {
    let mut wayland_display = None;
    let mut runtime_dir = None;
    let mut dbus_address = None;
    let mut current_desktop = None;
    let mut hyprland_sig = None;
    let mut swaysock = None;
    let mut niri_socket = None;
    for entry in environment.split(|&b| b == 0) {
        if let Some(v) = entry.strip_prefix(b"WAYLAND_DISPLAY=")
            && !v.is_empty()
        {
            wayland_display = std::str::from_utf8(v).ok().map(str::to_owned);
        } else if let Some(v) = entry.strip_prefix(b"XDG_RUNTIME_DIR=")
            && !v.is_empty()
        {
            runtime_dir = Some(PathBuf::from(OsString::from_vec(v.to_vec())));
        } else if let Some(v) = entry.strip_prefix(b"DBUS_SESSION_BUS_ADDRESS=")
            && !v.is_empty()
        {
            dbus_address = Some(OsString::from_vec(v.to_vec()));
        } else if let Some(v) = entry.strip_prefix(b"XDG_CURRENT_DESKTOP=")
            && !v.is_empty()
        {
            current_desktop = Some(OsString::from_vec(v.to_vec()));
        } else if let Some(v) = entry.strip_prefix(b"HYPRLAND_INSTANCE_SIGNATURE=")
            && !v.is_empty()
        {
            hyprland_sig = Some(OsString::from_vec(v.to_vec()));
        } else if let Some(v) = entry.strip_prefix(b"SWAYSOCK=")
            && !v.is_empty()
        {
            swaysock = Some(OsString::from_vec(v.to_vec()));
        } else if let Some(v) = entry.strip_prefix(b"NIRI_SOCKET=")
            && !v.is_empty()
        {
            niri_socket = Some(OsString::from_vec(v.to_vec()));
        }
    }
    let wayland_display = wayland_display?;
    let runtime_dir = runtime_dir.unwrap_or_else(default_runtime_dir);
    Some(WaylandCandidate {
        wayland_display,
        dbus_address: dbus_address.or_else(|| default_dbus_address(&runtime_dir)),
        runtime_dir,
        current_desktop,
        hyprland_sig,
        swaysock,
        niri_socket,
    })
}

fn discover_wayland_session(manager: &ManagerEnv) -> Option<(WaylandCandidate, &'static str)> {
    let runtime_dir = manager
        .runtime_dir
        .clone()
        .unwrap_or_else(default_runtime_dir);
    // 1. Explicit WAYLAND_DISPLAY in current environment.
    if let Ok(wl) = std::env::var("WAYLAND_DISPLAY")
        && !wl.is_empty()
        && wayland_socket_connectable(&wl, &runtime_dir)
    {
        return Some((
            WaylandCandidate {
                wayland_display: wl,
                dbus_address: manager
                    .dbus_address
                    .clone()
                    .or_else(|| default_dbus_address(&runtime_dir)),
                current_desktop: std::env::var_os("XDG_CURRENT_DESKTOP")
                    .filter(|v| !v.is_empty())
                    .or_else(|| manager.current_desktop.clone()),
                hyprland_sig: std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
                    .filter(|v| !v.is_empty())
                    .or_else(|| manager.hyprland_sig.clone()),
                swaysock: std::env::var_os("SWAYSOCK")
                    .filter(|v| !v.is_empty())
                    .or_else(|| manager.swaysock.clone()),
                niri_socket: std::env::var_os("NIRI_SOCKET")
                    .filter(|v| !v.is_empty())
                    .or_else(|| manager.niri_socket.clone()),
                runtime_dir,
            },
            "current environment",
        ));
    }
    // 2. Systemd user manager environment.
    if let Some(wl) = &manager.wayland_display
        && wayland_socket_connectable(wl, &runtime_dir)
    {
        return Some((
            WaylandCandidate {
                wayland_display: wl.clone(),
                dbus_address: manager
                    .dbus_address
                    .clone()
                    .or_else(|| default_dbus_address(&runtime_dir)),
                current_desktop: manager.current_desktop.clone(),
                hyprland_sig: manager.hyprland_sig.clone(),
                swaysock: manager.swaysock.clone(),
                niri_socket: manager.niri_socket.clone(),
                runtime_dir,
            },
            "systemd session information",
        ));
    }
    // 3. Same-user /proc environment fallback.
    let uid = unsafe { libc::geteuid() };
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.uid() != uid {
                continue;
            }
            let Ok(environ) = std::fs::read(path.join("environ")) else {
                continue;
            };
            if let Some(cand) = wayland_candidate_from_environ(&environ)
                && wayland_socket_connectable(&cand.wayland_display, &cand.runtime_dir)
            {
                return Some((cand, "same-user process fallback"));
            }
        }
    }
    // 4. Direct $XDG_RUNTIME_DIR/wayland-* socket scan.
    if let Ok(entries) = std::fs::read_dir(&runtime_dir) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                if name.starts_with("wayland-") && !name.ends_with(".lock") {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        names.sort();
        for name in names {
            if wayland_socket_connectable(&name, &runtime_dir) {
                return Some((
                    WaylandCandidate {
                        wayland_display: name,
                        dbus_address: manager
                            .dbus_address
                            .clone()
                            .or_else(|| default_dbus_address(&runtime_dir)),
                        current_desktop: manager.current_desktop.clone(),
                        hyprland_sig: manager.hyprland_sig.clone(),
                        swaysock: manager.swaysock.clone(),
                        niri_socket: manager.niri_socket.clone(),
                        runtime_dir,
                    },
                    "runtime socket scan",
                ));
            }
        }
    }
    None
}

fn exec_wayland_host(executable: &Path, wl: &WaylandCandidate, method: &str) -> Result<()> {
    eprintln!(
        "Using Wayland graphical session {} ({method})",
        wl.wayland_display
    );
    let mut command = Command::new(executable);
    command.args(std::env::args_os().skip(1));
    command
        .env("WAYLAND_DISPLAY", &wl.wayland_display)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_RUNTIME_DIR", &wl.runtime_dir)
        .env_remove("DISPLAY")
        .env_remove("XAUTHORITY");
    if let Some(dbus) = &wl.dbus_address {
        command.env("DBUS_SESSION_BUS_ADDRESS", dbus);
    }
    if let Some(desktop) = &wl.current_desktop {
        command.env("XDG_CURRENT_DESKTOP", desktop);
    }
    if let Some(sig) = &wl.hyprland_sig {
        command.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
    }
    if let Some(sock) = &wl.swaysock {
        command.env("SWAYSOCK", sock);
    }
    if let Some(sock) = &wl.niri_socket {
        command.env("NIRI_SOCKET", sock);
    }
    Err(command.exec()).context("cannot start host in the discovered Wayland graphical session")
}

pub fn prepare_host() -> Result<()> {
    let env_cap = std::env::var("IROH_VIEW_CAPTURE").unwrap_or_default();
    if env_cap == "kms" {
        return Ok(());
    }
    let executable = std::env::current_exe()?;
    // Already configured for Wayland (e.g. inside a Wayland session or after re-exec).
    if is_wayland_host() {
        let runtime_dir = default_runtime_dir();
        if let Ok(wl) = std::env::var("WAYLAND_DISPLAY")
            && !wl.is_empty()
            && wayland_socket_connectable(&wl, &runtime_dir)
        {
            return Ok(());
        }
        // IROH_VIEW_CAPTURE=pipewire without WAYLAND_DISPLAY set yet: try discovering Wayland.
        let manager = manager_environment().unwrap_or_default();
        if let Some((wl, method)) = discover_wayland_session(&manager) {
            return exec_wayland_host(&executable, &wl, method);
        }
        if env_cap == "pipewire" {
            return Ok(());
        }
    }
    let explicit = std::env::var("DISPLAY")
        .ok()
        .filter(|value| !value.is_empty());
    let mut selected_display = None;
    if let Some(display) = explicit {
        let current = Candidate {
            display: display.clone(),
            authority: std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty()),
        };
        if let Some(probe) = check(&executable, &current)? {
            if !probe.xwayland || env_cap == "x11" {
                return Ok(());
            }
            // Running with an XWayland DISPLAY (e.g. terminal inside Wayland): prefer native Wayland.
            let manager = manager_environment().unwrap_or_default();
            if let Some((wl, method)) = discover_wayland_session(&manager) {
                return exec_wayland_host(&executable, &wl, method);
            }
            return Ok(());
        }
        if current.authority.is_some() {
            return Ok(());
        }
        let Some(display) = normalize(&display) else {
            return Ok(());
        };
        selected_display = Some(display);
    }
    let sessions = login_sessions().unwrap_or_default();
    let manager = manager_environment().unwrap_or_default();
    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
        eprintln!(
            "Desktop discovery: {} registered X11 sessions; wayland={}; user-manager X11={}; user-manager WAYLAND_DISPLAY={:?}",
            sessions.displays.len(),
            sessions.wayland || manager.wayland,
            manager.x11.is_some(),
            manager.wayland_display,
        );
    }
    let allowed = selected_display
        .map(|display| BTreeSet::from([display]))
        .unwrap_or_else(|| sessions.displays.clone());
    let authority = std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty());
    let mut official = BTreeSet::new();
    let mut wayland_displays = BTreeSet::new();
    if let Some(x11_cand) = manager.x11.clone() {
        if manager.wayland && sessions.wayland {
            wayland_displays.insert(x11_cand.display);
        } else {
            official.insert(x11_cand);
        }
    }
    for display in &allowed {
        official.insert(Candidate {
            display: display.clone(),
            authority: authority.clone(),
        });
    }
    let mut desktops = BTreeMap::new();
    verify_candidates(
        &executable,
        official,
        &allowed,
        &mut desktops,
        &mut wayland_displays,
    )?;
    let official_complete = !desktops.is_empty()
        && (allowed.is_empty() || allowed.iter().all(|display| desktops.contains_key(display)));
    let method = if official_complete {
        "systemd session information"
    } else {
        verify_candidates(
            &executable,
            process_candidates()?,
            &allowed,
            &mut desktops,
            &mut wayland_displays,
        )?;
        "same-user process fallback"
    };
    if desktops.is_empty()
        && env_cap != "x11"
        && let Some((wl, wl_method)) = discover_wayland_session(&manager)
    {
        return exec_wayland_host(&executable, &wl, wl_method);
    }
    let candidate = select(desktops, sessions.wayland || !wayland_displays.is_empty())?;
    eprintln!("Using graphical session {} ({method})", candidate.display);
    let mut command = Command::new(executable);
    command.args(std::env::args_os().skip(1));
    configure(&mut command, &candidate);
    command
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("WAYLAND_DISPLAY");
    // Re-exec with the selected session instead of changing a threaded process's environment.
    Err(command.exec()).context("cannot start host in the discovered graphical session")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_environment_is_local_and_authority_is_scoped() {
        let cwd = Path::new("/home/example");
        let found = candidate(
            b"DISPLAY=unix/:2.0\0XAUTHORITY=.auth\0TOKEN=private\0",
            cwd,
            None,
        )
        .unwrap();
        assert_eq!(found.display, ":2");
        assert_eq!(found.authority.unwrap(), "/home/example/.auth");
        assert!(candidate(b"DISPLAY=localhost:10.0\0", cwd, None).is_none());
        assert!(candidate(b"DISPLAY=remote:0\0", cwd, None).is_none());
        assert!(candidate(b"DISPLAY=\0", cwd, None).is_none());
        let found = candidate(
            b"DISPLAY=:0\0XAUTHORITY=/ignored\0",
            cwd,
            Some(OsStr::new("/chosen")),
        )
        .unwrap();
        assert_eq!(found.authority.unwrap(), "/chosen");
    }

    #[test]
    fn desktop_selection_requires_one_native_display() {
        let candidate = Candidate {
            display: ":0".into(),
            authority: None,
        };
        assert!(
            select(BTreeMap::new(), false)
                .unwrap_err()
                .to_string()
                .contains("no accessible")
        );
        assert!(
            select(BTreeMap::new(), true)
                .unwrap_err()
                .to_string()
                .contains("XWayland")
        );
        let mut candidates = BTreeMap::from([(candidate.display.clone(), candidate.clone())]);
        assert_eq!(select(candidates.clone(), true).unwrap(), candidate);
        candidates.insert(
            ":2".into(),
            Candidate {
                display: ":2".into(),
                authority: None,
            },
        );
        let error = select(candidates, false).unwrap_err().to_string();
        assert!(error.contains(":0, :2"));
    }

    #[test]
    fn wayland_candidate_parses_session_environment() {
        let env = b"WAYLAND_DISPLAY=wayland-0\0XDG_RUNTIME_DIR=/run/user/1000\0DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\0XDG_CURRENT_DESKTOP=KDE\0";
        let cand = wayland_candidate_from_environ(env).unwrap();
        assert_eq!(cand.wayland_display, "wayland-0");
        assert_eq!(cand.runtime_dir, PathBuf::from("/run/user/1000"));
        assert_eq!(
            cand.dbus_address.as_deref(),
            Some(OsStr::new("unix:path=/run/user/1000/bus"))
        );
        assert_eq!(cand.current_desktop.as_deref(), Some(OsStr::new("KDE")));
        assert!(wayland_candidate_from_environ(b"DISPLAY=:0\0").is_none());
    }
}
