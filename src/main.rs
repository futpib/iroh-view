mod audio;
#[cfg(all(unix, test))]
mod bench_gpu;
#[cfg(unix)]
mod capture_gpu;
mod capture_types;
mod clipboard;
mod codec;
mod config;
mod connection;
#[cfg(unix)]
mod cuda;
mod cursor;
#[cfg(unix)]
mod desktop;
#[cfg(unix)]
mod drm_kms;
mod gamepad;
#[cfg(unix)]
mod graphics;
mod host;
mod hotkeys;
mod hub;
mod metrics;
mod mirror_guard;
mod overlay;
mod protocol;
mod rate;
#[cfg(unix)]
mod uinput;
#[cfg(unix)]
mod vaapi;
mod viewer;
mod webcam;
#[cfg(unix)]
mod wayland;
#[cfg(unix)]
mod wayland_viewer;
#[cfg(windows)]
mod win32_audio;
#[cfg(windows)]
mod win32_clipboard;
#[cfg(windows)]
mod win32_desktop;
#[cfg(windows)]
mod win32_gamepad;
#[cfg(windows)]
mod win32_host;
mod win32_keymap;
#[cfg(windows)]
mod win32_service;
#[cfg(windows)]
mod win32_viewer;
mod window_event;
#[cfg(unix)]
mod x11;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use protocol::{Selection, StreamRequest};
use std::{ffi::OsString, path::PathBuf};

#[derive(Debug, Parser)]
#[command(
    version = protocol::APP_VERSION,
    about = "Linux (X11/Wayland) and Windows desktops, monitors, and windows over Iroh; SSH authentication",
    override_usage = "iroh-view [OPTIONS] <COMMAND>\n       iroh-view [OPTIONS] [DESTINATION] [VIEW OPTIONS]",
    after_help = "`view` is the default subcommand when no subcommand is given:\n  iroh-view user@hostname [VIEW OPTIONS]  is equivalent to  iroh-view view user@hostname [VIEW OPTIONS]\nRun `iroh-view view --help` to see all viewer options."
)]
struct Cli {
    /// Path to a TOML configuration file (default: $XDG_CONFIG_HOME/iroh-view/config.toml).
    #[arg(long, global = true, conflicts_with = "no_config")]
    config: Option<PathBuf>,
    /// Ignore any configuration file and use built-in defaults.
    #[arg(long, global = true, conflicts_with = "config")]
    no_config: bool,
    #[command(subcommand)]
    command: Command,
}

const KNOWN_SUBCOMMANDS: &[&str] = &[
    "host",
    "service",
    "sources",
    "view",
    "config",
    "bootstrap",
    "probe-display",
    "fixture",
    "help",
];

/// Insert the default `view` subcommand when the user omits an explicit subcommand (e.g.
/// `iroh-view user@hostname --fullscreen` -> `iroh-view view user@hostname --fullscreen`).
/// Preserves top-level `--help`/`-h`/`--version`/`-V`, leading global `--config`/`--no-config`
/// flags, and every explicit subcommand.
fn normalize_cli_args<I, T>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut out: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if out.is_empty() {
        return out;
    }
    let mut i = 1;
    while i < out.len() {
        let Some(arg) = out[i].to_str() else {
            // Non-UTF8 positional argument cannot be a subcommand name; treat as `view` arg.
            out.insert(i, OsString::from("view"));
            return out;
        };
        if arg == "--no-config" || arg.starts_with("--config=") {
            i += 1;
            continue;
        }
        if arg == "--config" {
            if i + 1 < out.len() {
                i += 2;
                continue;
            }
            // Missing value for `--config`: let clap report the exact error.
            return out;
        }
        if matches!(arg, "-h" | "--help" | "-V" | "--version") {
            return out;
        }
        if KNOWN_SUBCOMMANDS.contains(&arg) {
            return out;
        }
        // Any target (e.g. `user@hostname`, `ssh:user@host`, `local`, preset), `--`, or view flag
        // defaults to the `view` subcommand.
        out.insert(i, OsString::from("view"));
        return out;
    }
    // No subcommand or positional argument at all (e.g. `iroh-view` or `iroh-view --no-config`):
    // default to `view`.
    out.push(OsString::from("view"));
    out
}

impl Cli {
    fn parse_default() -> Self {
        Self::parse_from(normalize_cli_args(std::env::args_os()))
    }

    #[cfg(test)]
    fn try_parse_default<I, T>(args: I) -> std::result::Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString>,
    {
        Self::try_parse_from(normalize_cli_args(args))
    }
}

#[derive(Debug, Clone, Args, PartialEq, Eq)]
struct ViewArgs {
    #[command(flatten)]
    target: connection::Target,
    /// Stream a single window by ID (decimal or 0x... hex).
    #[arg(long, conflicts_with_all = ["app", "screen", "layout", "pick"])]
    window: Option<String>,
    /// Stream all windows belonging to an application (WM_CLASS / app ID).
    #[arg(long, conflicts_with_all = ["window", "screen", "layout", "pick"])]
    app: Option<String>,
    /// Stream a specific monitor by name, 1-based index, or "primary".
    #[arg(long, conflicts_with_all = ["window", "app", "layout", "pick"])]
    screen: Option<String>,
    /// Stream the full multi-monitor desktop layout.
    #[arg(long, conflicts_with_all = ["window", "app", "screen", "pick"])]
    layout: bool,
    /// Interactively pick a local X11 or Windows window by clicking it with a crosshair cursor.
    #[arg(long, conflicts_with_all = ["window", "app", "screen", "layout"])]
    pick: bool,
    /// Present each source in a separate local window.
    #[arg(long, conflicts_with = "no_separate")]
    separate: bool,
    /// Present all sources in a single shared window (overrides separate = true in config.toml).
    #[arg(long, conflicts_with = "separate")]
    no_separate: bool,
    /// Target frame rate (1..240; default: auto, negotiated from viewer and host display refresh rates).
    #[arg(long)]
    fps: Option<u32>,
    /// Target / maximum kbit/s per active video track (default: auto ceiling scaling with resolution & FPS, starting at 12000).
    #[arg(long)]
    bitrate: Option<u32>,
    /// Reduce bitrate during congestion and recover up to the requested target.
    #[arg(long, conflicts_with_all = ["qp", "no_adaptive_bitrate"])]
    adaptive_bitrate: bool,
    /// Disable adaptive bitrate (overrides adaptive_bitrate = true in config.toml).
    #[arg(long, conflicts_with = "adaptive_bitrate")]
    no_adaptive_bitrate: bool,
    /// Add video recovery shards as a percentage of data shards (0..50; default: 0).
    #[arg(long)]
    fec: Option<u8>,
    /// Use a fixed H264/HEVC quantizer (0..51; lower means higher quality) without a bitrate cap.
    #[arg(long, conflicts_with = "bitrate")]
    qp: Option<u8>,
    /// Video encoder: auto (default), hevc, av1, h264_vaapi, hevc_vaapi, av1_vaapi, h264_qsv, hevc_qsv, av1_qsv, h264_nvenc, hevc_nvenc, av1_nvenc, h264_amf, hevc_amf, av1_amf, h264_mf, hevc_mf, or libx264.
    #[arg(long)]
    encoder: Option<String>,
    /// Encode and present 10-bit P010 video (HEVC/AV1).
    #[arg(long = "10bit", alias = "bit10")]
    bit10: bool,
    /// Signal HDR10 (BT.2020 PQ, implies --10bit) with SDR tone-mapping on SDR displays.
    #[arg(long)]
    hdr: bool,
    /// Encode and present full-chroma YUV 4:4:4 video for crisp text.
    #[arg(long, conflicts_with_all = ["bit10", "hdr"])]
    yuv444: bool,
    /// Enable periodic intra-refresh (NVENC) to avoid IDR bitrate spikes.
    #[arg(long, conflicts_with = "no_intra_refresh")]
    intra_refresh: bool,
    /// Disable periodic intra-refresh (overrides intra_refresh = true in config.toml).
    #[arg(long, conflicts_with = "intra_refresh")]
    no_intra_refresh: bool,
    /// Capture backend: auto (default), x11, kms, pipewire, dxgi, wgc, or gdi.
    #[arg(long)]
    capture: Option<String>,
    /// Quality preset: auto (default; adapts preset, bitrate, FEC, and intra-refresh to CPU/GPU load and network), fast, balanced, or high.
    #[arg(long)]
    quality: Option<String>,
    /// Stream host desktop audio (enabled by default for remote hosts; disabled on local/loopback targets to avoid feedback loops).
    #[arg(long, conflicts_with = "no_audio")]
    audio: bool,
    /// Disable host desktop audio streaming.
    #[arg(long, conflicts_with = "audio")]
    no_audio: bool,
    /// Opt-in: stream the viewer's microphone to a virtual microphone on the remote host (always off by default and never saved in config.toml; toggle live with Ctrl+Alt+Shift+U).
    #[arg(long)]
    mic: bool,
    /// Opt-in: stream the viewer's webcam to a virtual webcam on the remote host (always off by default and never saved in config.toml; toggle live with Ctrl+Alt+Shift+W).
    #[arg(long, alias = "camera")]
    webcam: bool,
    /// Forward keyboard and pointer input (enabled by default for remote connections and local --window/--app/--pick; opt-in for local --screen/--layout).
    #[arg(long, conflicts_with = "no_input")]
    input: bool,
    /// Disable keyboard and pointer input forwarding (read-only view).
    #[arg(long, conflicts_with = "input")]
    no_input: bool,
    /// Enable clipboard text sync (default: remote -> local only for remote targets; local -> remote is always opt-in per session).
    #[arg(long, conflicts_with = "no_clipboard")]
    clipboard: bool,
    /// Disable clipboard text sync for this session.
    #[arg(long, conflicts_with = "clipboard")]
    no_clipboard: bool,
    /// Enable automatic hotplug gamepad forwarding to the remote host (default: auto for remote sessions with input enabled; virtual host gamepads are created lazily only when a controller is plugged in).
    #[arg(long, conflicts_with = "no_gamepad")]
    gamepad: bool,
    /// Disable gamepad forwarding for this session.
    #[arg(long, conflicts_with = "gamepad")]
    no_gamepad: bool,
    /// Enable the hall-of-mirrors guard (overrides mirror_guard = false in config.toml).
    #[arg(long, conflicts_with = "no_mirror_guard")]
    mirror_guard: bool,
    /// Disable the hall-of-mirrors guard that masks local IrohView windows during screen/layout capture.
    #[arg(long, conflicts_with = "mirror_guard")]
    no_mirror_guard: bool,
    /// Start the viewer window in fullscreen mode.
    #[arg(long, conflicts_with = "no_fullscreen")]
    fullscreen: bool,
    /// Start the viewer window windowed (overrides fullscreen = true in config.toml).
    #[arg(long, conflicts_with = "fullscreen")]
    no_fullscreen: bool,
    /// Start with keyboard and pointer grabbed so local OS/WM hotkeys (Alt+Tab, Super, etc.) go through to the remote host.
    #[arg(long, conflicts_with = "no_grab")]
    grab: bool,
    /// Do not grab keyboard and pointer on startup (overrides grab = true in config.toml).
    #[arg(long, conflicts_with = "grab")]
    no_grab: bool,
    /// Viewer hotkey style: moonlight (default: Ctrl+Alt+Shift), looking-glass (escape key), both, or none.
    #[arg(long)]
    hotkey_style: Option<String>,
    /// Modifier chord for Moonlight-style hotkeys (default: ctrl+alt+shift; e.g. ctrl+alt, super+shift, or none).
    #[arg(long)]
    hotkey_chord: Option<String>,
    /// Single escape key for Looking Glass-style hotkeys (e.g. ScrollLock, F12, RightCtrl, RightAlt, Pause, or none).
    #[arg(long)]
    escape_key: Option<String>,
    /// Exit after this many seconds for repeatable measurements.
    #[arg(long)]
    duration: Option<u64>,
    #[arg(long)]
    stats: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the active configuration file path (respecting --config and IROH_VIEW_CONFIG).
    Path,
    /// Write a commented starter config.toml at the active config path.
    Init {
        /// Overwrite an existing configuration file.
        #[arg(long)]
        force: bool,
    },
    /// Load, validate, and print the active configuration as TOML.
    Show,
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    /// Install (or update) and start the Windows LocalSystem service (`IrohViewService`) so
    /// `iroh-view host` runs with SYSTEM privileges in the interactive desktop session and can
    /// stream and control UAC prompts, the Winlogon lock screen, and elevated windows.
    Install {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        no_relay: bool,
        #[arg(long, conflicts_with = "no_mirror_guard")]
        mirror_guard: bool,
        #[arg(long, conflicts_with = "mirror_guard")]
        no_mirror_guard: bool,
    },
    /// Stop and remove the Windows `IrohViewService` service.
    Uninstall,
    /// Print the current status of the Windows `IrohViewService` service.
    Status,
    /// Internal entrypoint invoked by the Windows Service Control Manager.
    #[command(hide = true)]
    Run {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        no_relay: bool,
        #[arg(long, conflicts_with = "no_mirror_guard")]
        mirror_guard: bool,
        #[arg(long, conflicts_with = "mirror_guard")]
        no_mirror_guard: bool,
    },
    /// Internal ephemeral SCM launcher used for one-shot SSH elevation into the console session.
    #[command(hide = true)]
    OneshotLauncher {
        #[arg(long)]
        service_name: String,
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        no_relay: bool,
    },
    /// Internal one-shot SYSTEM host spawned inside the active interactive console session.
    #[command(hide = true)]
    OneshotHost {
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        no_relay: bool,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Publish this graphical session to clients authenticated by the OS or SSH.
    Host {
        #[arg(long)]
        session: Option<String>,
        #[arg(long, conflicts_with = "relay")]
        no_relay: bool,
        /// Allow Iroh relays (overrides no_relay = true in config.toml).
        #[arg(long, conflicts_with = "no_relay")]
        relay: bool,
        /// Enable the hall-of-mirrors guard (overrides mirror_guard = false in config.toml).
        #[arg(long, conflicts_with = "no_mirror_guard")]
        mirror_guard: bool,
        /// Disable the hall-of-mirrors guard on this host.
        #[arg(long, conflicts_with = "mirror_guard")]
        no_mirror_guard: bool,
    },
    /// Manage the Windows LocalSystem host service (enables streaming & controlling UAC prompts).
    Service {
        #[command(subcommand)]
        action: ServiceCommand,
    },
    /// List windows and monitors in a local or remote graphical session.
    Sources {
        #[command(flatten)]
        target: connection::Target,
    },
    /// Open a window, application, monitor or full display layout (default subcommand).
    View(ViewArgs),
    /// Inspect or initialize the TOML configuration file.
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
    #[command(hide = true)]
    Bootstrap {
        #[arg(long)]
        session: String,
        #[arg(long)]
        no_relay: bool,
        #[arg(long)]
        local: bool,
    },
    #[command(hide = true)]
    ProbeDisplay,
    /// Animated X11 windows and input counters for end-to-end verification.
    Fixture {
        #[arg(long)]
        parent: Option<u64>,
        #[arg(long, default_value_t = 2)]
        windows: u32,
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long, default_value_t = 120)]
        duration: u64,
        /// Animate a detailed scrolling pattern across the whole window.
        #[arg(long)]
        stress: bool,
    },
}

#[cfg(unix)]
fn probe_viewer_refresh_hz() -> Option<u32> {
    if wayland_viewer::should_use_wayland_viewer()
        && let Ok(wl) = wayland::WaylandDisplay::open()
        && let Some(hz) = wl.preferred_refresh_hz()
    {
        return Some(hz);
    }
    if let Ok(d) = x11::Display::open()
        && let Some(hz) = d.preferred_refresh_hz()
    {
        return Some(hz);
    }
    None
}

#[cfg(windows)]
fn probe_viewer_refresh_hz() -> Option<u32> {
    win32_desktop::probe_viewer_refresh_hz()
}

fn main() -> Result<()> {
    #[cfg(unix)]
    vaapi::configure_process_env();
    #[cfg(windows)]
    win32_desktop::enable_per_monitor_dpi_awareness();
    let cli = Cli::parse_default();
    if let Command::Config { action } = cli.command {
        return run_config_command(action, cli.config.as_deref(), cli.no_config);
    }
    if let Command::Service { action } = &cli.command
        && !matches!(action, ServiceCommand::OneshotHost { .. })
    {
        if let Command::Service { action } = cli.command {
            return run_service_command(action);
        }
        unreachable!();
    }
    let cfg = if matches!(
        cli.command,
        Command::Host { .. } | Command::Sources { .. } | Command::View(_)
    ) {
        config::load(cli.config.as_deref(), cli.no_config)?.0
    } else {
        config::Config::default()
    };
    let command = cli.command;
    if matches!(command, Command::Host { .. }) {
        #[cfg(unix)]
        desktop::prepare_host()?;
        #[cfg(windows)]
        win32_desktop::prepare_host()?;
    } else if matches!(command, Command::Bootstrap { ref session, local, .. } if connection::needs_oneshot_host(session, local))
    {
        #[cfg(unix)]
        desktop::prepare_host()?;
        #[cfg(windows)]
        win32_desktop::enable_per_monitor_dpi_awareness();
    }
    #[cfg(unix)]
    if let Err(e) = x11::init() {
        let on_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if !on_wayland {
            return Err(e);
        }
    }
    if matches!(command, Command::ProbeDisplay) {
        #[cfg(unix)]
        return desktop::probe();
        #[cfg(windows)]
        return win32_desktop::probe();
    }
    ffmpeg_next::init()?;
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);
    let mut rt = tokio::runtime::Builder::new_multi_thread();
    rt.enable_all();
    // Viewer/sources offload video decode, audio, and UI/GL onto dedicated OS threads; capping
    // Tokio workers to 2 avoids idle worker/migration overhead on thin dual-core laptops.
    if matches!(command, Command::View(_) | Command::Sources { .. }) {
        rt.worker_threads(2);
    }
    rt.build()?.block_on(run(command, cfg))
}

fn run_service_command(action: ServiceCommand) -> Result<()> {
    #[cfg(windows)]
    {
        match action {
            ServiceCommand::Install {
                session,
                no_relay,
                mirror_guard,
                no_mirror_guard,
            } => win32_service::install(
                session,
                no_relay,
                cli_tri_state(mirror_guard, no_mirror_guard),
            ),
            ServiceCommand::Uninstall => win32_service::uninstall(),
            ServiceCommand::Status => win32_service::status(),
            ServiceCommand::Run {
                session,
                no_relay,
                mirror_guard,
                no_mirror_guard,
            } => win32_service::run_service(
                session,
                no_relay,
                cli_tri_state(mirror_guard, no_mirror_guard),
            ),
            ServiceCommand::OneshotLauncher {
                service_name,
                pipe,
                no_relay,
            } => win32_service::run_oneshot_launcher(service_name, pipe, no_relay),
            ServiceCommand::OneshotHost { .. } => unreachable!("handled in async runtime"),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        anyhow::bail!("`iroh-view service` is only supported on Windows hosts");
    }
}

fn run_config_command(
    action: ConfigCommand,
    cli_config: Option<&std::path::Path>,
    cli_no_config: bool,
) -> Result<()> {
    match action {
        ConfigCommand::Path => {
            match config::resolve_path(cli_config, cli_no_config)? {
                Some((path, _)) => println!("{}", path.display()),
                None => println!("(disabled)"),
            }
            Ok(())
        }
        ConfigCommand::Init { force } => {
            let Some((path, _)) = config::resolve_path(cli_config, cli_no_config)? else {
                anyhow::bail!("cannot initialize config file when --no-config / IROH_VIEW_NO_CONFIG is active");
            };
            let written = config::init(&path, force)?;
            println!("Wrote starter config to {}", written.display());
            Ok(())
        }
        ConfigCommand::Show => {
            let (cfg, loaded_path) = config::load(cli_config, cli_no_config)?;
            match loaded_path {
                Some(path) => println!("# source: {}", path.display()),
                None if cli_no_config => println!("# source: built-in defaults (--no-config)"),
                None => {
                    let hint = config::resolve_path(cli_config, cli_no_config)
                        .ok()
                        .flatten()
                        .map(|(p, _)| p.display().to_string())
                        .unwrap_or_else(|| "none".into());
                    println!("# source: built-in defaults (no file at {hint})");
                }
            }
            print!("{}", toml::to_string_pretty(&cfg)?);
            Ok(())
        }
    }
}

fn bool_override(pos: bool, neg: bool, cfg: Option<bool>, default: bool) -> bool {
    if pos {
        true
    } else if neg {
        false
    } else {
        cfg.unwrap_or(default)
    }
}

fn cli_tri_state(pos: bool, neg: bool) -> Option<bool> {
    if pos {
        Some(true)
    } else if neg {
        Some(false)
    } else {
        None
    }
}

fn resolve_view_plan(
    cfg: &config::Config,
    args: ViewArgs,
) -> Result<(
    connection::ResolvedTarget,
    config::ConfiguredSelection,
    StreamRequest,
    viewer::ViewerOptions,
)> {
    let ViewArgs {
        target,
        window,
        app,
        screen,
        layout,
        pick,
        separate,
        no_separate,
        fps,
        bitrate,
        adaptive_bitrate,
        no_adaptive_bitrate,
        fec,
        qp,
        encoder,
        bit10,
        hdr,
        yuv444,
        intra_refresh,
        no_intra_refresh,
        capture,
        quality,
        audio,
        no_audio,
        mic,
        webcam,
        input,
        no_input,
        clipboard,
        no_clipboard,
        gamepad,
        no_gamepad,
        mirror_guard,
        no_mirror_guard,
        fullscreen,
        no_fullscreen,
        grab,
        no_grab,
        hotkey_style,
        hotkey_chord,
        escape_key,
        ..
    } = args;
    let (resolved_target, matched) = cfg.resolve_target(&target);
    let preset = matched.map(|(_, t)| t);
    let view_cfg = cfg.effective_view(preset);
    let hotkeys_cfg = cfg.effective_hotkeys(preset);

    let cli_selection = if pick {
        Some(config::ConfiguredSelection::Pick)
    } else if let Some(w) = window {
        Some(config::ConfiguredSelection::Window(w))
    } else if let Some(a) = app {
        Some(config::ConfiguredSelection::App(a))
    } else if let Some(s) = screen {
        Some(config::ConfiguredSelection::Screen(s))
    } else if layout {
        Some(config::ConfiguredSelection::Layout)
    } else {
        None
    };
    let config_selection = view_cfg.selection()?;
    let auto_pick_display = cli_selection.is_none() && config_selection.is_none();
    let configured_selection = cli_selection
        .or(config_selection)
        .unwrap_or(config::ConfiguredSelection::Layout);

    let provisional_selection = match &configured_selection {
        config::ConfiguredSelection::Pick => Selection::Window(0),
        config::ConfiguredSelection::Window(w) => Selection::Window(parse_window_id(w)?),
        config::ConfiguredSelection::App(a) => Selection::App(a.clone()),
        config::ConfiguredSelection::Screen(s) => Selection::Screen(s.clone()),
        config::ConfiguredSelection::Layout => Selection::Layout,
    };

    let (effective_bitrate, effective_auto_bitrate, effective_adaptive, effective_qp) =
        if qp.is_some() {
            (12000, false, false, qp)
        } else if bitrate.is_some() || adaptive_bitrate {
            (
                bitrate.or(view_cfg.bitrate).unwrap_or(12000),
                bitrate.is_none() && view_cfg.bitrate.is_none(),
                bool_override(
                    adaptive_bitrate,
                    no_adaptive_bitrate,
                    view_cfg.adaptive_bitrate,
                    false,
                ),
                None,
            )
        } else {
            (
                view_cfg.bitrate.unwrap_or(12000),
                view_cfg.bitrate.is_none() && view_cfg.qp.is_none(),
                bool_override(
                    adaptive_bitrate,
                    no_adaptive_bitrate,
                    view_cfg.adaptive_bitrate,
                    false,
                ),
                view_cfg.qp,
            )
        };

    let (effective_bit10, effective_hdr, effective_yuv444) = if yuv444 {
        (false, false, true)
    } else if bit10 || hdr {
        (bit10 || hdr, hdr, false)
    } else {
        let eff_hdr = view_cfg.hdr.unwrap_or(false);
        let eff_bit10 = view_cfg.bit10.unwrap_or(false) || eff_hdr;
        let eff_yuv444 = view_cfg.yuv444.unwrap_or(false);
        (eff_bit10, eff_hdr, eff_yuv444)
    };

    let (effective_input, local_isolated_input) = resolve_input_mode(
        &resolved_target.destination,
        &provisional_selection,
        cli_tri_state(input, no_input).or(view_cfg.input),
    );
    let local_host = local_hostname();
    let effective_audio = resolve_audio_mode(
        &resolved_target.destination,
        local_host.as_deref(),
        cli_tri_state(audio, no_audio).or(view_cfg.audio),
    );
    let effective_clipboard = resolve_clipboard_mode(
        &resolved_target.destination,
        cli_tri_state(clipboard, no_clipboard).or(view_cfg.clipboard),
    );
    let effective_gamepad = resolve_gamepad_mode(
        &resolved_target.destination,
        local_host.as_deref(),
        effective_input,
        cli_tri_state(gamepad, no_gamepad).or(view_cfg.gamepad),
    );

    let (effective_fps, auto_fps) = match fps.or(view_cfg.fps) {
        Some(explicit) => (explicit, false),
        None => (probe_viewer_refresh_hz().unwrap_or(protocol::DEFAULT_FPS), true),
    };

    let request = StreamRequest {
        profile: true,
        selection: provisional_selection,
        fps: effective_fps,
        auto_fps,
        bitrate: effective_bitrate,
        auto_bitrate: effective_auto_bitrate,
        adaptive_bitrate: effective_adaptive,
        fec: fec.or(view_cfg.fec).unwrap_or(0),
        qp: effective_qp,
        encoder: encoder
            .or(view_cfg.encoder)
            .unwrap_or_else(|| "auto".into()),
        audio: effective_audio,
        input: effective_input,
        local_isolated_input,
        bit10: effective_bit10,
        hdr: effective_hdr,
        yuv444: effective_yuv444,
        intra_refresh: bool_override(
            intra_refresh,
            no_intra_refresh,
            view_cfg.intra_refresh,
            false,
        ),
        capture: capture
            .or(view_cfg.capture)
            .unwrap_or_else(|| "auto".into()),
        quality: quality
            .or(view_cfg.quality)
            .unwrap_or_else(|| "auto".into()),
        mirror_guard: bool_override(mirror_guard, no_mirror_guard, view_cfg.mirror_guard, true),
        clipboard: effective_clipboard,
        gamepad: effective_gamepad,
    };
    request.validate()?;

    let hotkeys = hotkeys::HotkeyConfig::resolve_with_config(
        hotkey_style.as_deref(),
        hotkey_chord.as_deref(),
        escape_key.as_deref(),
        hotkeys_cfg.style.as_deref(),
        hotkeys_cfg.chord.as_deref(),
        hotkeys_cfg.escape_key.as_deref(),
    )?;

    let options = viewer::ViewerOptions {
        separate: bool_override(separate, no_separate, view_cfg.separate, false),
        fullscreen: bool_override(fullscreen, no_fullscreen, view_cfg.fullscreen, false),
        grab: bool_override(grab, no_grab, view_cfg.grab, false),
        mic,
        webcam,
        auto_pick_display,
        hotkeys,
        scale_override: view_cfg.scale,
        duration: None,
        stats_path: None,
    };

    Ok((resolved_target, configured_selection, request, options))
}

fn parse_window_id(raw: &str) -> Result<u64> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
    } else {
        raw.parse()
    }
    .context("invalid window ID")
}

async fn run(command: Command, cfg: config::Config) -> Result<()> {
    match command {
        Command::Host {
            session,
            no_relay,
            relay,
            mirror_guard,
            no_mirror_guard,
        } => {
            let effective_session = session.or(cfg.host.session);
            let effective_no_relay = bool_override(no_relay, relay, cfg.host.no_relay, false);
            let effective_mirror_guard =
                bool_override(mirror_guard, no_mirror_guard, cfg.host.mirror_guard, true);
            mirror_guard::set_host_default(effective_mirror_guard);
            host::run(effective_session, effective_no_relay).await
        }
        Command::Bootstrap {
            session,
            no_relay,
            local,
        } => connection::bootstrap_stdio(&session, no_relay, local).await,
        Command::ProbeDisplay => {
            #[cfg(unix)]
            {
                desktop::probe()
            }
            #[cfg(windows)]
            {
                win32_desktop::probe()
            }
        }
        Command::Config { .. } => unreachable!("handled before runtime startup"),
        Command::Service {
            action: ServiceCommand::OneshotHost { pipe, no_relay },
        } => {
            #[cfg(windows)]
            {
                host::run_oneshot_over_pipe(&pipe, no_relay).await
            }
            #[cfg(not(windows))]
            {
                let _ = (pipe, no_relay);
                anyhow::bail!("`iroh-view service` is only supported on Windows hosts");
            }
        }
        Command::Service { .. } => unreachable!("handled before runtime startup"),
        Command::Sources { target } => {
            let (resolved, _) = cfg.resolve_target(&target);
            let mut peer = connection::connect(&resolved).await?;
            protocol::write_message(&mut peer.send, &protocol::ClientMessage::List).await?;
            let response: protocol::ServerMessage = protocol::read_message(&mut peer.recv).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            peer.close().await;
            Ok(())
        }
        Command::View(args) => {
            let duration = args.duration;
            let stats = args.stats.clone();
            let (resolved_target, configured_selection, mut request, mut options) =
                resolve_view_plan(&cfg, args)?;
            if matches!(configured_selection, config::ConfiguredSelection::Pick) {
                ensure!(
                    resolved_target.destination == "local",
                    "--pick is only supported with the local target"
                );
                #[cfg(unix)]
                {
                    ensure!(
                        !desktop::is_wayland_host(),
                        "--pick is only supported on X11 and Windows; on Wayland run `iroh-view sources local` and pass --window or --app"
                    );
                    request.selection =
                        Selection::Window(tokio::task::spawn_blocking(x11::pick_window).await??);
                }
                #[cfg(windows)]
                {
                    request.selection = Selection::Window(
                        tokio::task::spawn_blocking(win32_host::pick_window).await??,
                    );
                }
            }
            options.duration = duration;
            options.stats_path = stats;
            let peer = connection::connect(&resolved_target).await?;
            viewer::run(peer, request, options).await
        }
        Command::Fixture {
            parent,
            windows,
            report,
            duration,
            stress,
        } => {
            #[cfg(unix)]
            {
                x11::fixture(windows, report, duration, parent, stress)
            }
            #[cfg(windows)]
            {
                win32_host::fixture(windows, report, duration, parent, stress)
            }
        }
    }
}

fn resolve_input_mode(
    destination: &str,
    selection: &Selection,
    explicit: Option<bool>,
) -> (bool, bool) {
    let is_local = destination == "local";
    let auto_input = !is_local || matches!(selection, Selection::Window(_) | Selection::App(_));
    let enabled = explicit.unwrap_or(auto_input);
    let isolated = enabled && is_local;
    (enabled, isolated)
}

#[cfg(unix)]
fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(windows)]
fn local_hostname() -> Option<String> {
    win32_desktop::local_hostname()
}

fn extract_ssh_host(destination: &str) -> Option<&str> {
    let rest = if let Some(r) = destination.strip_prefix("ssh:") {
        r
    } else if let Some((user, host)) = destination.split_once('@')
        && !user.is_empty()
        && !host.is_empty()
        && !user.contains(':')
    {
        destination
    } else {
        return None;
    };
    let host_part = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    if let Some(bracketed) = host_part.strip_prefix('[') {
        return bracketed.split(']').next();
    }
    Some(host_part.split(':').next().unwrap_or(host_part))
}

fn is_same_machine_destination(destination: &str, local_hostname: Option<&str>) -> bool {
    if destination == "local" {
        return true;
    }
    let Some(host) = extract_ssh_host(destination) else {
        return false;
    };
    let host = host.trim().trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("localhost.localdomain")
        || host == "::1"
        || host == "0.0.0.0"
        || host.starts_with("127.")
    {
        return true;
    }
    if let Some(local) = local_hostname {
        let local = local.trim().trim_end_matches('.');
        if !local.is_empty() {
            let local_short = local.split('.').next().unwrap_or(local);
            let host_short = host.split('.').next().unwrap_or(host);
            if host.eq_ignore_ascii_case(local) || host_short.eq_ignore_ascii_case(local_short) {
                return true;
            }
        }
    }
    false
}

fn resolve_audio_mode(
    destination: &str,
    local_hostname: Option<&str>,
    explicit: Option<bool>,
) -> bool {
    explicit.unwrap_or_else(|| !is_same_machine_destination(destination, local_hostname))
}

fn resolve_clipboard_mode(destination: &str, explicit: Option<bool>) -> bool {
    explicit.unwrap_or(destination != "local")
}

fn resolve_gamepad_mode(
    destination: &str,
    local_hostname: Option<&str>,
    input_enabled: bool,
    explicit: Option<bool>,
) -> bool {
    if !input_enabled {
        return false;
    }
    explicit.unwrap_or_else(|| !is_same_machine_destination(destination, local_hostname))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_input_defaults_enable_isolated_mpx_only_for_window_and_app() {
        assert_eq!(
            resolve_input_mode("local", &Selection::Window(0x42), None),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::App("Firefox".into()), None),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Window(0x42), Some(false)),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Screen("DP-1".into()), None),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Layout, None),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Screen("DP-1".into()), Some(true)),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Layout, Some(true)),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Window(0x42), None),
            (true, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Screen("DP-0".into()), None),
            (true, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Layout, None),
            (true, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Screen("DP-0".into()), Some(false)),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Window(0x42), Some(true)),
            (true, false)
        );
    }

    #[test]
    fn cli_accepts_pick_and_no_input_and_rejects_conflicts() {
        let parsed = Cli::try_parse_default(["iroh-view", "view", "--pick"])
            .unwrap()
            .command;
        assert!(matches!(
            parsed,
            Command::View(ViewArgs {
                pick: true,
                input: false,
                no_input: false,
                ..
            })
        ));
        let parsed =
            Cli::try_parse_default(["iroh-view", "view", "--window", "0x10", "--no-input"])
                .unwrap()
                .command;
        assert!(matches!(
            parsed,
            Command::View(ViewArgs {
                no_input: true,
                input: false,
                ..
            })
        ));
        assert!(Cli::try_parse_default(["iroh-view", "view", "--pick", "--window", "0x10"]).is_err());
        assert!(Cli::try_parse_default(["iroh-view", "view", "--input", "--no-input"]).is_err());
        assert!(Cli::try_parse_default(["iroh-view", "view", "--audio", "--no-audio"]).is_err());
        assert!(
            Cli::try_parse_default(["iroh-view", "view", "--fullscreen", "--no-fullscreen"])
                .is_err()
        );
        assert!(Cli::try_parse_default(["iroh-view", "view", "--grab", "--no-grab"]).is_err());
        assert!(
            Cli::try_parse_default(["iroh-view", "--config", "a.toml", "--no-config", "config", "show"])
                .is_err()
        );
        let parsed = Cli::try_parse_default(["iroh-view", "view", "ssh:alice@remote", "--no-audio"])
            .unwrap()
            .command;
        assert!(matches!(
            parsed,
            Command::View(ViewArgs {
                audio: false,
                no_audio: true,
                ..
            })
        ));
        let parsed = Cli::try_parse_default(["iroh-view", "config", "init", "--force"])
            .unwrap()
            .command;
        assert!(matches!(
            parsed,
            Command::Config {
                action: ConfigCommand::Init { force: true }
            }
        ));
    }

    #[test]
    fn cli_defaults_to_view_subcommand_and_preserves_other_subcommands() {
        use clap::CommandFactory;
        // Ensure KNOWN_SUBCOMMANDS stays in sync with clap's actual subcommand list.
        let mut clap_subs: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_owned())
            .collect();
        clap_subs.push("help".into());
        clap_subs.sort();
        let mut known: Vec<String> = KNOWN_SUBCOMMANDS.iter().map(|s| (*s).to_owned()).collect();
        known.sort();
        assert_eq!(
            known, clap_subs,
            "KNOWN_SUBCOMMANDS must match all Command variants"
        );

        let extract_view = |args: &[&str]| -> (Option<PathBuf>, bool, ViewArgs) {
            let cli =
                Cli::try_parse_default(args).unwrap_or_else(|e| panic!("failed {args:?}: {e}"));
            let cfg = cli.config.clone();
            let no_cfg = cli.no_config;
            match cli.command {
                Command::View(v) => (cfg, no_cfg, v),
                _ => panic!("expected View for {args:?}"),
            }
        };

        // Bare target, ssh: target, preset, flags, and global flags match explicit `view` identically.
        assert_eq!(
            extract_view(&["iroh-view", "user@hostname"]),
            extract_view(&["iroh-view", "view", "user@hostname"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "user@hostname", "--screen", "DP-1", "--fullscreen", "--fps", "30"]),
            extract_view(&["iroh-view", "view", "user@hostname", "--screen", "DP-1", "--fullscreen", "--fps", "30"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "--fullscreen", "user@hostname"]),
            extract_view(&["iroh-view", "view", "--fullscreen", "user@hostname"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "--config", "a.toml", "user@hostname", "--no-audio"]),
            extract_view(&["iroh-view", "--config", "a.toml", "view", "user@hostname", "--no-audio"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "--config=a.toml", "user@hostname"]),
            extract_view(&["iroh-view", "--config=a.toml", "view", "user@hostname"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "user@hostname", "--no-config"]),
            extract_view(&["iroh-view", "view", "user@hostname", "--no-config"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "ssh:alice@remote", "--no-audio"]),
            extract_view(&["iroh-view", "view", "ssh:alice@remote", "--no-audio"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "work"]),
            extract_view(&["iroh-view", "view", "work"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "--pick"]),
            extract_view(&["iroh-view", "view", "--pick"])
        );
        assert_eq!(
            extract_view(&["iroh-view"]),
            extract_view(&["iroh-view", "view"])
        );
        assert_eq!(
            extract_view(&["iroh-view", "--", "host"]).2.target.destination.as_deref(),
            Some("host")
        );

        // Targets whose usernames match subcommand names are never mistaken for subcommands.
        for dest in ["host@example.com", "sources@box", "config@dev", "fixture@lab", "view@host"] {
            let (_, _, v) = extract_view(&["iroh-view", dest]);
            assert_eq!(v.target.destination.as_deref(), Some(dest));
        }

        // Conflicts still apply identically when `view` is omitted.
        assert!(Cli::try_parse_default(["iroh-view", "--pick", "--window", "0x10"]).is_err());
        assert!(Cli::try_parse_default(["iroh-view", "user@host", "--input", "--no-input"]).is_err());

        // Top-level --help and --version stay at top level instead of routing to `view`.
        let help_err = Cli::try_parse_default(["iroh-view", "--help"]).unwrap_err();
        assert_eq!(help_err.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(help_err.to_string().contains("default subcommand"));
        let ver_err = Cli::try_parse_default(["iroh-view", "--version"]).unwrap_err();
        assert_eq!(ver_err.kind(), clap::error::ErrorKind::DisplayVersion);

        // Every other subcommand keeps working (including with global --config/--no-config).
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "host", "--session", "desktop"])
                .unwrap()
                .command,
            Command::Host { session: Some(ref s), .. } if s == "desktop"
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "--no-config", "host"])
                .unwrap()
                .command,
            Command::Host { .. }
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "--config=a.toml", "host"])
                .unwrap()
                .command,
            Command::Host { .. }
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "sources", "user@hostname"])
                .unwrap()
                .command,
            Command::Sources { target } if target.destination.as_deref() == Some("user@hostname")
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "--config", "a.toml", "config", "show"])
                .unwrap()
                .command,
            Command::Config { action: ConfigCommand::Show }
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "bootstrap", "--session", "auto"])
                .unwrap()
                .command,
            Command::Bootstrap { ref session, .. } if session == "auto"
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "probe-display"])
                .unwrap()
                .command,
            Command::ProbeDisplay
        ));
        assert!(matches!(
            Cli::try_parse_default(["iroh-view", "fixture", "--windows", "1"])
                .unwrap()
                .command,
            Command::Fixture { windows: 1, .. }
        ));
    }

    #[test]
    fn audio_defaults_enable_on_remote_hosts_and_avoid_same_machine_loops() {
        let local = Some("futpib-desktop");
        assert!(!resolve_audio_mode("local", local, None));
        assert!(resolve_audio_mode("local", local, Some(true)));
        assert!(!resolve_audio_mode("ssh:futpib@localhost", local, None));
        assert!(!resolve_audio_mode("futpib@localhost", local, None));
        assert!(!resolve_audio_mode("ssh:futpib@127.0.0.1", local, None));
        assert!(!resolve_audio_mode("ssh:futpib@[::1]:2222", local, None));
        assert!(!resolve_audio_mode("ssh:futpib@futpib-desktop", local, None));
        assert!(!resolve_audio_mode("futpib@futpib-desktop", local, None));
        assert!(!resolve_audio_mode("ssh:futpib@futpib-desktop.local", local, None));
        assert!(resolve_audio_mode("ssh:futpib@futpib-desktop", local, Some(true)));
        assert!(resolve_audio_mode("ssh:futpib@other-box", local, None));
        assert!(resolve_audio_mode("futpib@other-box", local, None));
        assert!(!resolve_audio_mode("ssh:futpib@other-box", local, Some(false)));
        assert!(resolve_audio_mode("iroh-node-id-target", local, None));
        assert!(!resolve_audio_mode("iroh-node-id-target", local, Some(false)));
    }

    #[test]
    fn resolve_view_plan_merges_config_target_preset_and_cli_overrides() {
        let cfg = config::Config::parse_toml(
            r#"
[hotkeys]
style = "looking-glass"
escape_key = "F12"

[view]
fps = 60
bitrate = 15000
fullscreen = true
mirror_guard = false
scale = 2.0

[targets.work]
destination = "ssh:alice@workstation"
screen = "DP-0"
grab = true
bitrate = 30000
audio = false
"#,
        )
        .unwrap();

        // Using the `work` preset with no CLI overrides inherits preset + `[view]` + `[hotkeys]`.
        let parsed = Cli::try_parse_default(["iroh-view", "view", "work"])
            .unwrap()
            .command;
        let Command::View(args) = parsed else {
            panic!("expected View command");
        };
        let (resolved, _, req, opts) = resolve_view_plan(&cfg, args).unwrap();
        assert_eq!(resolved.destination, "ssh:alice@workstation");
        assert_eq!(req.selection, Selection::Screen("DP-0".into()));
        assert_eq!(req.bitrate, 30000);
        assert!(!req.audio);
        assert!(req.input);
        assert!(!req.mirror_guard);
        assert!(opts.fullscreen);
        assert!(opts.grab);
        assert_eq!(opts.scale_override, Some(2.0));
        assert_eq!(opts.hotkeys.style, hotkeys::HotkeyStyle::LookingGlass);
        assert_eq!(opts.hotkeys.escape_key.unwrap().label, "F12");

        // Explicit CLI flags override preset and config cleanly.
        let parsed = Cli::try_parse_default([
            "iroh-view",
            "view",
            "work",
            "--layout",
            "--no-fullscreen",
            "--no-grab",
            "--mirror-guard",
            "--audio",
            "--qp",
            "26",
            "--hotkey-style",
            "moonlight",
        ])
        .unwrap()
        .command;
        let Command::View(args) = parsed else {
            panic!("expected View command");
        };
        let (_, _, req, opts) = resolve_view_plan(&cfg, args).unwrap();
        assert_eq!(req.selection, Selection::Layout);
        assert_eq!(req.qp, Some(26));
        assert!(req.audio);
        assert!(req.mirror_guard);
        assert!(!opts.fullscreen);
        assert!(!opts.grab);
        assert!(!opts.auto_pick_display);
        assert_eq!(opts.hotkeys.style, hotkeys::HotkeyStyle::Moonlight);
        assert_eq!(opts.hotkeys.escape_key, None);
    }

    #[test]
    fn auto_pick_display_is_enabled_only_when_no_selection_is_explicit() {
        let cfg = config::Config::default();
        let resolve = |args: &[&str], cfg: &config::Config| {
            let parsed = Cli::try_parse_default(args).unwrap().command;
            let Command::View(view_args) = parsed else {
                panic!("expected View");
            };
            resolve_view_plan(cfg, view_args)
                .unwrap()
                .3
                .auto_pick_display
        };
        assert!(resolve(&["iroh-view", "view", "ssh:alice@host"], &cfg));
        assert!(resolve(&["iroh-view", "ssh:alice@host"], &cfg));
        assert!(resolve(&["iroh-view", "view"], &cfg));
        assert!(resolve(&["iroh-view"], &cfg));
        assert!(!resolve(
            &["iroh-view", "view", "ssh:alice@host", "--layout"],
            &cfg
        ));
        assert!(!resolve(
            &["iroh-view", "view", "ssh:alice@host", "--screen", "DP-1"],
            &cfg
        ));
        assert!(!resolve(
            &["iroh-view", "view", "ssh:alice@host", "--window", "0x10"],
            &cfg
        ));
        let cfg_with_layout: config::Config = toml::from_str("[view]\nlayout = true\n").unwrap();
        assert!(!resolve(
            &["iroh-view", "view", "ssh:alice@host"],
            &cfg_with_layout
        ));
    }

    #[test]
    fn clipboard_defaults_remote_only_and_honors_cli_and_config_flags() {
        let cfg = config::Config::default();
        let resolve_clip = |args: &[&str], cfg: &config::Config| {
            let parsed = Cli::try_parse_default(args).unwrap().command;
            let Command::View(view_args) = parsed else {
                panic!("expected View");
            };
            resolve_view_plan(cfg, view_args).unwrap().2.clipboard
        };
        assert!(resolve_clip(&["iroh-view", "view", "ssh:alice@vm"], &cfg));
        assert!(resolve_clip(&["iroh-view", "alice@vm"], &cfg));
        assert!(!resolve_clip(&["iroh-view", "view", "local"], &cfg));
        assert!(resolve_clip(
            &["iroh-view", "view", "local", "--clipboard"],
            &cfg
        ));
        assert!(!resolve_clip(
            &["iroh-view", "view", "ssh:alice@vm", "--no-clipboard"],
            &cfg
        ));
        let cfg_off: config::Config = toml::from_str("[view]\nclipboard = false\n").unwrap();
        assert!(!resolve_clip(&["iroh-view", "ssh:alice@vm"], &cfg_off));
        assert!(resolve_clip(
            &["iroh-view", "ssh:alice@vm", "--clipboard"],
            &cfg_off
        ));
    }

    #[test]
    fn gamepad_defaults_remote_with_input_and_honors_cli_and_config_flags() {
        let cfg = config::Config::default();
        let resolve_gp = |args: &[&str], cfg: &config::Config| {
            let parsed = Cli::try_parse_default(args).unwrap().command;
            let Command::View(view_args) = parsed else {
                panic!("expected View");
            };
            resolve_view_plan(cfg, view_args).unwrap().2.gamepad
        };
        assert!(resolve_gp(&["iroh-view", "view", "ssh:alice@vm"], &cfg));
        assert!(resolve_gp(&["iroh-view", "alice@vm"], &cfg));
        assert!(!resolve_gp(&["iroh-view", "view", "local"], &cfg));
        assert!(!resolve_gp(
            &["iroh-view", "view", "ssh:alice@vm", "--no-input"],
            &cfg
        ));
        assert!(!resolve_gp(
            &["iroh-view", "view", "ssh:alice@vm", "--no-input", "--gamepad"],
            &cfg
        ));
        assert!(!resolve_gp(
            &["iroh-view", "view", "ssh:alice@vm", "--no-gamepad"],
            &cfg
        ));
        assert!(resolve_gp(
            &["iroh-view", "view", "local", "--input", "--gamepad"],
            &cfg
        ));
        let cfg_off: config::Config = toml::from_str("[view]\ngamepad = false\n").unwrap();
        assert!(!resolve_gp(&["iroh-view", "ssh:alice@vm"], &cfg_off));
        assert!(resolve_gp(
            &["iroh-view", "ssh:alice@vm", "--gamepad"],
            &cfg_off
        ));
    }

    #[test]
    fn service_subcommand_parses_without_default_view_insertion() {
        let parsed = Cli::try_parse_default([
            "iroh-view",
            "service",
            "install",
            "--session",
            "main",
            "--no-relay",
        ])
        .unwrap()
        .command;
        assert!(matches!(
            parsed,
            Command::Service {
                action: ServiceCommand::Install {
                    session: Some(ref s),
                    no_relay: true,
                    ..
                }
            } if s == "main"
        ));
        let parsed_status = Cli::try_parse_default(["iroh-view", "service", "status"])
            .unwrap()
            .command;
        assert!(matches!(
            parsed_status,
            Command::Service {
                action: ServiceCommand::Status
            }
        ));
    }

    #[test]
    fn webcam_defaults_off_like_mic_and_supports_opt_in_cli_flag_and_alias() {
        let cfg = config::Config::default();
        let resolve_cam = |args: &[&str]| {
            let parsed = Cli::try_parse_default(args).unwrap().command;
            let Command::View(view_args) = parsed else {
                panic!("expected View");
            };
            let (_, _, _, opts) = resolve_view_plan(&cfg, view_args).unwrap();
            (opts.mic, opts.webcam)
        };
        // Both mic and webcam default OFF for remote and local targets.
        assert_eq!(resolve_cam(&["iroh-view", "ssh:alice@vm"]), (false, false));
        assert_eq!(resolve_cam(&["iroh-view", "view", "local"]), (false, false));
        // Explicit opt-in enables webcam (and --camera alias works).
        assert_eq!(
            resolve_cam(&["iroh-view", "ssh:alice@vm", "--webcam"]),
            (false, true)
        );
        assert_eq!(
            resolve_cam(&["iroh-view", "ssh:alice@vm", "--camera"]),
            (false, true)
        );
        assert_eq!(
            resolve_cam(&["iroh-view", "ssh:alice@vm", "--mic", "--webcam"]),
            (true, true)
        );
    }
}
