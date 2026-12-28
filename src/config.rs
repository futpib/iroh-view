//! XDG TOML configuration file support (`$XDG_CONFIG_HOME/iroh-view/config.toml` or
//! `~/.config/iroh-view/config.toml`) with named `[targets.<name>]` presets.

use crate::connection::{ResolvedTarget, Target};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub hotkeys: HotkeysConfig,
    pub view: ViewConfig,
    pub host: HostConfig,
    pub targets: BTreeMap<String, TargetConfig>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct HotkeysConfig {
    /// `moonlight` (default), `looking-glass`, `both`, or `none`.
    pub style: Option<String>,
    /// Modifier chord for Moonlight-style hotkeys (default: `ctrl+alt+shift`).
    pub chord: Option<String>,
    /// Single escape key for Looking Glass-style hotkeys (e.g. `ScrollLock`, `F12`, `RightCtrl`).
    pub escape_key: Option<String>,
}

impl HotkeysConfig {
    /// Merge an overriding hotkey table (e.g. from `[targets.<name>.hotkeys]`) on top of `self`.
    pub fn merged_with(&self, override_cfg: &HotkeysConfig) -> HotkeysConfig {
        HotkeysConfig {
            style: override_cfg.style.clone().or_else(|| self.style.clone()),
            chord: override_cfg.chord.clone().or_else(|| self.chord.clone()),
            escape_key: override_cfg
                .escape_key
                .clone()
                .or_else(|| self.escape_key.clone()),
        }
    }

    pub fn validate(&self, section: &str) -> Result<()> {
        if let Some(style) = &self.style {
            crate::hotkeys::HotkeyStyle::parse(style)
                .with_context(|| format!("invalid [{section}].style"))?;
        }
        if let Some(chord) = &self.chord {
            crate::hotkeys::ChordMods::parse(chord)
                .with_context(|| format!("invalid [{section}].chord"))?;
        }
        if let Some(escape) = &self.escape_key {
            crate::hotkeys::EscapeKey::parse(escape)
                .with_context(|| format!("invalid [{section}].escape_key"))?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct HostConfig {
    pub session: Option<String>,
    pub no_relay: Option<bool>,
    pub mirror_guard: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfiguredSelection {
    Window(String),
    App(String),
    Screen(String),
    Layout,
    Pick,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ViewConfig {
    /// Default destination (`local`, `ssh:user@host`, `iroh-ssh:user@ID`, `pigeons:user@ID`, or a `[targets.<name>]` key).
    pub destination: Option<String>,
    pub session: Option<String>,
    pub remote_binary: Option<String>,
    pub ssh_options: Vec<String>,
    pub no_relay: Option<bool>,

    pub window: Option<String>,
    pub app: Option<String>,
    pub screen: Option<String>,
    pub layout: Option<bool>,
    pub pick: Option<bool>,

    pub separate: Option<bool>,
    pub fullscreen: Option<bool>,
    pub grab: Option<bool>,
    pub fps: Option<u32>,
    pub bitrate: Option<u32>,
    pub adaptive_bitrate: Option<bool>,
    pub fec: Option<u8>,
    pub qp: Option<u8>,
    pub encoder: Option<String>,
    #[serde(alias = "10bit")]
    pub bit10: Option<bool>,
    pub hdr: Option<bool>,
    pub yuv444: Option<bool>,
    pub intra_refresh: Option<bool>,
    pub capture: Option<String>,
    pub quality: Option<String>,
    pub audio: Option<bool>,
    pub input: Option<bool>,
    pub clipboard: Option<bool>,
    pub gamepad: Option<bool>,
    pub mirror_guard: Option<bool>,
    /// UI/overlay DPI scale override (1.0..=4.0). Overridden by `IROH_VIEW_SCALE`.
    pub scale: Option<f32>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TargetConfig {
    pub destination: Option<String>,
    pub session: Option<String>,
    pub remote_binary: Option<String>,
    pub ssh_options: Vec<String>,
    pub no_relay: Option<bool>,

    pub window: Option<String>,
    pub app: Option<String>,
    pub screen: Option<String>,
    pub layout: Option<bool>,
    pub pick: Option<bool>,

    pub separate: Option<bool>,
    pub fullscreen: Option<bool>,
    pub grab: Option<bool>,
    pub fps: Option<u32>,
    pub bitrate: Option<u32>,
    pub adaptive_bitrate: Option<bool>,
    pub fec: Option<u8>,
    pub qp: Option<u8>,
    pub encoder: Option<String>,
    #[serde(alias = "10bit")]
    pub bit10: Option<bool>,
    pub hdr: Option<bool>,
    pub yuv444: Option<bool>,
    pub intra_refresh: Option<bool>,
    pub capture: Option<String>,
    pub quality: Option<String>,
    pub audio: Option<bool>,
    pub input: Option<bool>,
    pub clipboard: Option<bool>,
    pub gamepad: Option<bool>,
    pub mirror_guard: Option<bool>,
    pub scale: Option<f32>,

    pub hotkeys: HotkeysConfig,
}

fn extract_selection(
    section: &str,
    window: Option<&str>,
    app: Option<&str>,
    screen: Option<&str>,
    layout: Option<bool>,
    pick: Option<bool>,
) -> Result<Option<ConfiguredSelection>> {
    let mut found: Option<(&'static str, ConfiguredSelection)> = None;
    let mut set = |name: &'static str, sel: ConfiguredSelection| -> Result<()> {
        if let Some((prev, _)) = &found {
            bail!("[{section}] cannot set both `{prev}` and `{name}`");
        }
        found = Some((name, sel));
        Ok(())
    };
    if let Some(w) = window {
        set("window", ConfiguredSelection::Window(w.to_owned()))?;
    }
    if let Some(a) = app {
        set("app", ConfiguredSelection::App(a.to_owned()))?;
    }
    if let Some(s) = screen {
        set("screen", ConfiguredSelection::Screen(s.to_owned()))?;
    }
    if layout == Some(true) {
        set("layout", ConfiguredSelection::Layout)?;
    }
    if pick == Some(true) {
        set("pick", ConfiguredSelection::Pick)?;
    }
    Ok(found.map(|(_, sel)| sel))
}

#[allow(clippy::too_many_arguments)]
fn validate_view_fields(
    section: &str,
    window: Option<&str>,
    app: Option<&str>,
    screen: Option<&str>,
    layout: Option<bool>,
    pick: Option<bool>,
    bitrate: Option<u32>,
    adaptive_bitrate: Option<bool>,
    qp: Option<u8>,
    bit10: Option<bool>,
    hdr: Option<bool>,
    yuv444: Option<bool>,
    scale: Option<f32>,
    session: Option<&str>,
) -> Result<()> {
    extract_selection(section, window, app, screen, layout, pick)?;
    if let Some(s) = session {
        crate::connection::validate_session(s)
            .with_context(|| format!("invalid [{section}].session"))?;
    }
    ensure!(
        !(qp.is_some() && bitrate.is_some()),
        "[{section}] cannot set both `qp` and `bitrate`"
    );
    ensure!(
        !(qp.is_some() && adaptive_bitrate == Some(true)),
        "[{section}] cannot set both `qp` and `adaptive_bitrate = true`"
    );
    ensure!(
        !(yuv444 == Some(true) && (bit10 == Some(true) || hdr == Some(true))),
        "[{section}] cannot combine `yuv444 = true` with `bit10` or `hdr`"
    );
    if let Some(s) = scale {
        ensure!(
            s.is_finite() && (0.5..=4.0).contains(&s),
            "[{section}].scale must be between 0.5 and 4.0 (got {s})"
        );
    }
    Ok(())
}

impl ViewConfig {
    pub fn selection(&self) -> Result<Option<ConfiguredSelection>> {
        extract_selection(
            "view",
            self.window.as_deref(),
            self.app.as_deref(),
            self.screen.as_deref(),
            self.layout,
            self.pick,
        )
    }

    pub fn validate(&self) -> Result<()> {
        validate_view_fields(
            "view",
            self.window.as_deref(),
            self.app.as_deref(),
            self.screen.as_deref(),
            self.layout,
            self.pick,
            self.bitrate,
            self.adaptive_bitrate,
            self.qp,
            self.bit10,
            self.hdr,
            self.yuv444,
            self.scale,
            self.session.as_deref(),
        )
    }
}

impl TargetConfig {
    pub fn validate(&self, name: &str) -> Result<()> {
        let section = format!("targets.{name}");
        validate_view_fields(
            &section,
            self.window.as_deref(),
            self.app.as_deref(),
            self.screen.as_deref(),
            self.layout,
            self.pick,
            self.bitrate,
            self.adaptive_bitrate,
            self.qp,
            self.bit10,
            self.hdr,
            self.yuv444,
            self.scale,
            self.session.as_deref(),
        )?;
        self.hotkeys.validate(&format!("{section}.hotkeys"))?;
        Ok(())
    }

    /// Overlay this target preset's view fields on top of `[view]` defaults.
    pub fn merged_view(&self, base: &ViewConfig) -> ViewConfig {
        let mut ssh_options = base.ssh_options.clone();
        ssh_options.extend(self.ssh_options.iter().cloned());

        // Selection in the target overrides any selection from `[view]`.
        let has_target_selection = self.window.is_some()
            || self.app.is_some()
            || self.screen.is_some()
            || self.layout == Some(true)
            || self.pick == Some(true);
        let (window, app, screen, layout, pick) = if has_target_selection {
            (
                self.window.clone(),
                self.app.clone(),
                self.screen.clone(),
                self.layout,
                self.pick,
            )
        } else {
            (
                base.window.clone(),
                base.app.clone(),
                base.screen.clone(),
                base.layout,
                base.pick,
            )
        };

        // Target rate-control mode overrides base rate-control mode cleanly.
        let (bitrate, adaptive_bitrate, qp) = if self.qp.is_some() {
            (
                None,
                self.adaptive_bitrate.or(Some(false)),
                self.qp,
            )
        } else if self.bitrate.is_some() || self.adaptive_bitrate == Some(true) {
            (
                self.bitrate.or(base.bitrate),
                self.adaptive_bitrate.or(base.adaptive_bitrate),
                None,
            )
        } else {
            (
                base.bitrate,
                self.adaptive_bitrate.or(base.adaptive_bitrate),
                base.qp,
            )
        };

        // Target pixel format overrides conflicting base pixel format cleanly.
        let (bit10, hdr, yuv444) = if self.yuv444 == Some(true) {
            (Some(false), Some(false), Some(true))
        } else if self.bit10 == Some(true) || self.hdr == Some(true) {
            (self.bit10.or(base.bit10), self.hdr.or(base.hdr), Some(false))
        } else {
            (
                self.bit10.or(base.bit10),
                self.hdr.or(base.hdr),
                self.yuv444.or(base.yuv444),
            )
        };

        ViewConfig {
            destination: self.destination.clone().or_else(|| base.destination.clone()),
            session: self.session.clone().or_else(|| base.session.clone()),
            remote_binary: self
                .remote_binary
                .clone()
                .or_else(|| base.remote_binary.clone()),
            ssh_options,
            no_relay: self.no_relay.or(base.no_relay),
            window,
            app,
            screen,
            layout,
            pick,
            separate: self.separate.or(base.separate),
            fullscreen: self.fullscreen.or(base.fullscreen),
            grab: self.grab.or(base.grab),
            fps: self.fps.or(base.fps),
            bitrate,
            adaptive_bitrate,
            fec: self.fec.or(base.fec),
            qp,
            encoder: self.encoder.clone().or_else(|| base.encoder.clone()),
            bit10,
            hdr,
            yuv444,
            intra_refresh: self.intra_refresh.or(base.intra_refresh),
            capture: self.capture.clone().or_else(|| base.capture.clone()),
            quality: self.quality.clone().or_else(|| base.quality.clone()),
            audio: self.audio.or(base.audio),
            input: self.input.or(base.input),
            clipboard: self.clipboard.or(base.clipboard),
            gamepad: self.gamepad.or(base.gamepad),
            mirror_guard: self.mirror_guard.or(base.mirror_guard),
            scale: self.scale.or(base.scale),
        }
    }
}

impl Config {
    pub fn parse_toml(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw).context("failed to parse TOML configuration")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        self.hotkeys.validate("hotkeys")?;
        self.view.validate()?;
        if let Some(session) = &self.host.session {
            crate::connection::validate_session(session).context("invalid [host].session")?;
        }
        for (name, target) in &self.targets {
            ensure!(
                !name.is_empty()
                    && name != "local"
                    && !name.starts_with("ssh:")
                    && !name.starts_with("iroh-ssh:")
                    && !name.starts_with("pigeons:"),
                "invalid target preset name {name:?}; cannot be empty, 'local', or start with 'ssh:' / 'iroh-ssh:' / 'pigeons:'"
            );
            target.validate(name)?;
        }
        Ok(())
    }

    /// Resolve a CLI `Target` against `[targets.<name>]` presets and `[view]` defaults.
    ///
    /// Precedence: explicit CLI flags > matched `[targets.<name>]` > `[view]` > built-in defaults.
    pub fn resolve_target<'a>(
        &'a self,
        cli: &Target,
    ) -> (ResolvedTarget, Option<(&'a str, &'a TargetConfig)>) {
        // Choose the raw destination identifier: CLI arg -> `[view].destination` -> `"local"`.
        let raw_dest = cli
            .destination
            .as_deref()
            .or(self.view.destination.as_deref())
            .unwrap_or("local");

        let matched = self
            .targets
            .get_key_value(raw_dest)
            .map(|(k, v)| (k.as_str(), v));
        let target_cfg = matched.map(|(_, v)| v);

        let destination = match target_cfg {
            Some(preset) => preset
                .destination
                .clone()
                .unwrap_or_else(|| "local".to_owned()),
            None => raw_dest.to_owned(),
        };

        let session = cli
            .session
            .clone()
            .or_else(|| target_cfg.and_then(|t| t.session.clone()))
            .or_else(|| self.view.session.clone());

        let remote_binary = cli
            .remote_binary
            .clone()
            .or_else(|| target_cfg.and_then(|t| t.remote_binary.clone()))
            .or_else(|| self.view.remote_binary.clone())
            .unwrap_or_else(|| "iroh-view".to_owned());

        let mut ssh_option = self.view.ssh_options.clone();
        if let Some(preset) = target_cfg {
            ssh_option.extend(preset.ssh_options.iter().cloned());
        }
        ssh_option.extend(cli.ssh_option.iter().cloned());

        let no_relay = if cli.no_relay {
            true
        } else if cli.relay {
            false
        } else {
            target_cfg
                .and_then(|t| t.no_relay)
                .or(self.view.no_relay)
                .unwrap_or(false)
        };

        (
            ResolvedTarget {
                destination,
                session,
                remote_binary,
                ssh_option,
                no_relay,
            },
            matched,
        )
    }

    /// Return the effective `[view]` config (merging the matched target preset, if any).
    pub fn effective_view(&self, preset: Option<&TargetConfig>) -> ViewConfig {
        match preset {
            Some(t) => t.merged_view(&self.view),
            None => self.view.clone(),
        }
    }

    /// Return the effective `[hotkeys]` config (merging the matched target preset, if any).
    pub fn effective_hotkeys(&self, preset: Option<&TargetConfig>) -> HotkeysConfig {
        match preset {
            Some(t) => self.hotkeys.merged_with(&t.hotkeys),
            None => self.hotkeys.clone(),
        }
    }
}

/// Default config path:
/// - `$XDG_CONFIG_HOME/iroh-view/config.toml` if `XDG_CONFIG_HOME` is set
/// - On Windows: `%APPDATA%\iroh-view\config.toml`, falling back to `%USERPROFILE%\.config\iroh-view\config.toml`
/// - On Unix: `$HOME/.config/iroh-view/config.toml`
pub fn default_path() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("iroh-view").join("config.toml"));
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA")
            && !appdata.is_empty()
        {
            return Ok(PathBuf::from(appdata).join("iroh-view").join("config.toml"));
        }
        if let Some(profile) = std::env::var_os("USERPROFILE")
            && !profile.is_empty()
        {
            return Ok(PathBuf::from(profile)
                .join(".config")
                .join("iroh-view")
                .join("config.toml"));
        }
        anyhow::bail!("neither XDG_CONFIG_HOME, APPDATA, nor USERPROFILE is set; pass --config <PATH>");
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .context("neither XDG_CONFIG_HOME nor HOME is set; pass --config <PATH>")?;
        Ok(PathBuf::from(home)
            .join(".config")
            .join("iroh-view")
            .join("config.toml"))
    }
}

fn env_is_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Resolve the active config file path (if any) without reading it.
///
/// Precedence:
/// 1. `--no-config` -> `None`
/// 2. `--config <PATH>` -> `Some((path, explicit=true))`
/// 3. `IROH_VIEW_NO_CONFIG=1` -> `None`
/// 4. `IROH_VIEW_CONFIG=<PATH>` -> `Some((path, explicit=true))`
/// 5. Default XDG path -> `Some((path, explicit=false))`
pub fn resolve_path(
    cli_path: Option<&Path>,
    cli_no_config: bool,
) -> Result<Option<(PathBuf, bool)>> {
    if cli_no_config {
        return Ok(None);
    }
    if let Some(p) = cli_path {
        return Ok(Some((p.to_path_buf(), true)));
    }
    if env_is_truthy("IROH_VIEW_NO_CONFIG") {
        return Ok(None);
    }
    if let Some(env_path) = std::env::var_os("IROH_VIEW_CONFIG").filter(|v| !v.is_empty()) {
        return Ok(Some((PathBuf::from(env_path), true)));
    }
    Ok(Some((default_path()?, false)))
}

/// Load the configuration file, returning `(Config, Option<loaded_path>)`.
///
/// - Missing default config silently returns `(Config::default(), None)`.
/// - Missing explicit config (`--config` or `IROH_VIEW_CONFIG`) returns an error.
/// - Invalid TOML or unknown keys always return an error.
pub fn load(cli_path: Option<&Path>, cli_no_config: bool) -> Result<(Config, Option<PathBuf>)> {
    let Some((path, explicit)) = resolve_path(cli_path, cli_no_config)? else {
        return Ok((Config::default(), None));
    };
    load_from_path(&path, explicit)
}

pub fn load_from_path(path: &Path, explicit: bool) -> Result<(Config, Option<PathBuf>)> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let cfg = Config::parse_toml(&raw)
                .with_context(|| format!("invalid config file {}", path.display()))?;
            Ok((cfg, Some(path.to_path_buf())))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => {
            Ok((Config::default(), None))
        }
        Err(e) => Err(e).with_context(|| format!("failed to read config file {}", path.display())),
    }
}

/// Write the commented starter template to `path`, creating parent directories as needed.
pub fn init(path: &Path, force: bool) -> Result<PathBuf> {
    if path.exists() && !force {
        bail!(
            "config file already exists at {} (pass --force to overwrite)",
            path.display()
        );
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }
    fs::write(path, starter_template())
        .with_context(|| format!("failed to write config file {}", path.display()))?;
    Ok(path.to_path_buf())
}

pub fn starter_template() -> &'static str {
    r#"# iroh-view configuration file
#
# Default location: $XDG_CONFIG_HOME/iroh-view/config.toml (or ~/.config/iroh-view/config.toml)
# Override with:    --config <PATH> | IROH_VIEW_CONFIG=<PATH> | --no-config | IROH_VIEW_NO_CONFIG=1
# Precedence:       CLI flags > environment variables > [targets.<name>] > [view]/[hotkeys]/[host] > defaults
#
# All settings below are commented out so built-in defaults remain active until you uncomment them.

[hotkeys]
# Hotkey style: "moonlight" (default), "looking-glass", "both", or "none"
# style = "moonlight"
# Modifier chord for Moonlight-style hotkeys (default: "ctrl+alt+shift")
# chord = "ctrl+alt+shift"
# Single escape key for Looking Glass-style hotkeys:
# ScrollLock, F1..F12, RightCtrl, RightAlt, Pause, Menu, Insert, CapsLock, or "none"
# escape_key = "ScrollLock"

[view]
# Default target when omitted on the CLI ("local", "ssh:user@host", "iroh-ssh:user@ID", "pigeons:user@ID", or a preset name below)
# destination = "local"
# session = "auto"
# remote_binary = "iroh-view"
# ssh_options = ["ServerAliveInterval=15"]
# no_relay = false

# Default selection (set at most one: window, app, screen, layout = true, or pick = true)
# screen = "primary"
# layout = true

# Presentation & stream defaults
# fullscreen = false
# grab = false            # start with keyboard+pointer grabbed (system keys -> remote; Ctrl+Alt+Shift+Z to toggle)
# separate = false
# fps = 60
# bitrate = 12000
# adaptive_bitrate = false
# fec = 0
# qp = 28                 # fixed quantizer (0..51); cannot be combined with bitrate or adaptive_bitrate
# encoder = "auto"        # auto, hevc, av1, h264_nvenc, hevc_nvenc, h264_vaapi, h264_qsv, libx264, ...
# bit10 = false
# hdr = false
# yuv444 = false
# intra_refresh = false
# capture = "auto"        # auto, x11, kms, pipewire
# quality = "auto"        # auto, fast, balanced, high
# audio = true            # omit to auto-enable for remote hosts and auto-disable for local/loopback
# input = true            # omit to auto-enable for remote hosts and local window/app
# clipboard = true        # remote -> local only by default; local -> remote is always opt-in per session
# mirror_guard = true
# scale = 2.0             # UI/overlay DPI scale override (1.0..4.0; overridden by IROH_VIEW_SCALE)

[host]
# session = "desktop"
# no_relay = false
# mirror_guard = true

# Named target presets: run `iroh-view view work` or `iroh-view sources work`
#
# [targets.work]
# destination = "ssh:alice@workstation"
# screen = "DP-0"
# fullscreen = true
# fps = 60
# bitrate = 25000
# quality = "high"
# ssh_options = ["Port=2222"]
#
# [targets.work.hotkeys]
# style = "both"
# escape_key = "F12"
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_cli_target() -> Target {
        Target {
            destination: None,
            session: None,
            remote_binary: None,
            ssh_option: Vec::new(),
            no_relay: false,
            relay: false,
        }
    }

    #[test]
    fn starter_template_parses_as_empty_default_config() {
        let cfg = Config::parse_toml(starter_template()).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn missing_default_config_returns_defaults_and_missing_explicit_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.toml");
        let (cfg, loaded) = load_from_path(&missing, false).unwrap();
        assert_eq!(cfg, Config::default());
        assert!(loaded.is_none());
        assert!(load_from_path(&missing, true).is_err());
    }

    #[test]
    fn rejects_unknown_keys_and_invalid_combinations() {
        assert!(Config::parse_toml("[view]\nunknown_knob = 123\n").is_err());
        assert!(Config::parse_toml("[hotkeys]\nstyle = 'bogus'\n").is_err());
        assert!(Config::parse_toml("[view]\nscreen = 'DP-0'\napp = 'Firefox'\n").is_err());
        assert!(Config::parse_toml("[view]\nbitrate = 10000\nqp = 24\n").is_err());
        assert!(Config::parse_toml("[view]\nyuv444 = true\nhdr = true\n").is_err());
        assert!(Config::parse_toml("[view]\nscale = 0.0\n").is_err());
        assert!(Config::parse_toml("[targets.local]\ndestination = 'local'\n").is_err());
    }

    #[test]
    fn parses_full_config_and_resolves_named_targets_with_cli_overrides() {
        let raw = r#"
[hotkeys]
style = "moonlight"
chord = "ctrl+alt"

[view]
destination = "work"
fps = 60
bitrate = 15000
ssh_options = ["ServerAliveInterval=15"]
screen = "primary"
fullscreen = false
scale = 1.5

[host]
session = "desk"
no_relay = true
mirror_guard = false

[targets.work]
destination = "ssh:alice@workstation"
session = "main"
remote_binary = "/opt/iroh-view"
ssh_options = ["Port=2222"]
no_relay = true
screen = "DP-0"
fullscreen = true
bitrate = 30000
quality = "high"
scale = 2.0

[targets.work.hotkeys]
style = "both"
escape_key = "F12"
"#;
        let cfg = Config::parse_toml(raw).unwrap();
        assert_eq!(cfg.host.session.as_deref(), Some("desk"));
        assert_eq!(cfg.host.no_relay, Some(true));
        assert_eq!(cfg.host.mirror_guard, Some(false));

        // Omitting CLI destination picks `[view].destination = "work"` which resolves `[targets.work]`.
        let (resolved, matched) = cfg.resolve_target(&empty_cli_target());
        let (preset_name, preset) = matched.expect("work preset should match");
        assert_eq!(preset_name, "work");
        assert_eq!(resolved.destination, "ssh:alice@workstation");
        assert_eq!(resolved.session.as_deref(), Some("main"));
        assert_eq!(resolved.remote_binary, "/opt/iroh-view");
        assert_eq!(
            resolved.ssh_option,
            vec!["ServerAliveInterval=15", "Port=2222"]
        );
        assert!(resolved.no_relay);

        let view = cfg.effective_view(Some(preset));
        assert_eq!(view.screen.as_deref(), Some("DP-0"));
        assert_eq!(view.fullscreen, Some(true));
        assert_eq!(view.fps, Some(60));
        assert_eq!(view.bitrate, Some(30000));
        assert_eq!(view.quality.as_deref(), Some("high"));
        assert_eq!(view.scale, Some(2.0));

        let hk = cfg.effective_hotkeys(Some(preset));
        assert_eq!(hk.style.as_deref(), Some("both"));
        assert_eq!(hk.chord.as_deref(), Some("ctrl+alt"));
        assert_eq!(hk.escape_key.as_deref(), Some("F12"));

        // Explicit CLI flags override preset values (`--relay` flips `no_relay = true` to false).
        let cli = Target {
            destination: Some("work".into()),
            session: Some("override".into()),
            remote_binary: Some("/usr/local/bin/iroh-view".into()),
            ssh_option: vec!["IdentityFile=/tmp/k".into()],
            no_relay: false,
            relay: true,
        };
        let (resolved, _) = cfg.resolve_target(&cli);
        assert_eq!(resolved.destination, "ssh:alice@workstation");
        assert_eq!(resolved.session.as_deref(), Some("override"));
        assert_eq!(resolved.remote_binary, "/usr/local/bin/iroh-view");
        assert_eq!(
            resolved.ssh_option,
            vec![
                "ServerAliveInterval=15",
                "Port=2222",
                "IdentityFile=/tmp/k"
            ]
        );
        assert!(!resolved.no_relay);
    }

    #[test]
    fn target_selection_and_rate_control_override_base_view_cleanly() {
        let raw = r#"
[view]
screen = "DP-0"
qp = 28
yuv444 = true

[targets.lan]
destination = "ssh:bob@lan"
layout = true
bitrate = 40000
hdr = true
"#;
        let cfg = Config::parse_toml(raw).unwrap();
        let preset = cfg.targets.get("lan").unwrap();
        let merged = cfg.effective_view(Some(preset));
        assert_eq!(merged.selection().unwrap(), Some(ConfiguredSelection::Layout));
        assert_eq!(merged.bitrate, Some(40000));
        assert_eq!(merged.qp, None);
        assert_eq!(merged.hdr, Some(true));
        assert_eq!(merged.yuv444, Some(false));
    }

    #[test]
    fn init_writes_template_and_refuses_overwrite_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        init(&path, false).unwrap();
        assert!(path.exists());
        let (cfg, loaded) = load_from_path(&path, true).unwrap();
        assert_eq!(cfg, Config::default());
        assert_eq!(loaded.as_deref(), Some(path.as_path()));
        assert!(init(&path, false).is_err());
        init(&path, true).unwrap();
    }

    #[test]
    fn config_rejects_persisting_local_to_remote_clipboard_on() {
        for forbidden in [
            "[view]\nlocal_to_remote = true\n",
            "[view]\nclipboard_send = true\n",
            "[view]\nclipboard_direction = \"two-way\"\n",
            "[view]\nmic = true\n",
            "[view]\nwebcam = true\n",
            "[view]\ncamera = true\n",
            "[targets.vm]\ndestination = \"ssh:u@vm\"\nlocal_to_remote = true\n",
            "[targets.vm]\ndestination = \"ssh:u@vm\"\nmic = true\n",
            "[targets.vm]\ndestination = \"ssh:u@vm\"\nwebcam = true\n",
            "[targets.vm]\ndestination = \"ssh:u@vm\"\ncamera = true\n",
        ] {
            assert!(
                Config::parse_toml(forbidden).is_err(),
                "config must reject persisting host->guest clipboard opt-in: {forbidden}"
            );
        }
    }
}
