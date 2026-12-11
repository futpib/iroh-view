use crate::{connection, x11};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    os::unix::{ffi::OsStringExt, fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use zbus::blocking::{Proxy, connection::Builder};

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

fn manager_environment() -> Result<(Option<Candidate>, bool)> {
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
    let wayland = environment
        .iter()
        .any(|value| value == "XDG_SESSION_TYPE=wayland");
    let authority = std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty());
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    Ok((
        candidate(
            environment.join("\0").as_bytes(),
            &home,
            authority.as_deref(),
        ),
        wayland,
    ))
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

pub fn prepare_host() -> Result<()> {
    if matches!(
        std::env::var("IROH_VIEW_CAPTURE").as_deref(),
        Ok("pipewire") | Ok("kms")
    ) {
        return Ok(());
    }
    let executable = std::env::current_exe()?;
    let explicit = std::env::var("DISPLAY")
        .ok()
        .filter(|value| !value.is_empty());
    let mut selected_display = None;
    if let Some(display) = explicit {
        let current = Candidate {
            display: display.clone(),
            authority: std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty()),
        };
        if check(&executable, &current)?.is_some() || current.authority.is_some() {
            return Ok(());
        }
        let Some(display) = normalize(&display) else {
            return Ok(());
        };
        selected_display = Some(display);
    }
    let sessions = login_sessions().unwrap_or_default();
    let (manager, manager_wayland) = manager_environment().unwrap_or_default();
    if std::env::var_os("IROH_VIEW_TRACE").is_some() {
        eprintln!(
            "X11 discovery: {} registered X11 sessions; user-manager display available: {}",
            sessions.displays.len(),
            manager.is_some(),
        );
    }
    let allowed = selected_display
        .map(|display| BTreeSet::from([display]))
        .unwrap_or_else(|| sessions.displays.clone());
    let authority = std::env::var_os("XAUTHORITY").filter(|value| !value.is_empty());
    let mut official = BTreeSet::new();
    let mut wayland_displays = BTreeSet::new();
    if let Some(manager) = manager {
        if manager_wayland && sessions.wayland {
            wayland_displays.insert(manager.display);
        } else {
            official.insert(manager);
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
}
