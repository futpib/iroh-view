mod audio;
#[cfg(test)]
mod bench_gpu;
mod capture_gpu;
mod codec;
mod connection;
mod cuda;
mod cursor;
mod desktop;
mod drm_kms;
mod graphics;
mod host;
mod hotkeys;
mod metrics;
mod mirror_guard;
mod overlay;
mod protocol;
mod rate;
mod vaapi;
mod viewer;
mod wayland;
mod x11;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use protocol::{Selection, StreamRequest};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "X11 windows, applications and displays over Iroh; SSH authentication"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Publish this graphical session to clients authenticated by the OS or SSH.
    Host {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        no_relay: bool,
    },
    /// List windows and monitors in a local or remote graphical session.
    Sources {
        #[command(flatten)]
        target: connection::Target,
    },
    /// Open a window, application, monitor or full display layout.
    View {
        #[command(flatten)]
        target: connection::Target,
        #[arg(long, conflicts_with_all = ["app", "screen", "layout", "pick"])]
        window: Option<String>,
        #[arg(long, conflicts_with_all = ["window", "screen", "layout", "pick"])]
        app: Option<String>,
        #[arg(long, conflicts_with_all = ["window", "app", "layout", "pick"])]
        screen: Option<String>,
        #[arg(long, conflicts_with_all = ["window", "app", "screen", "pick"])]
        layout: bool,
        /// Interactively pick a local X11 window by clicking it with a crosshair cursor.
        #[arg(long, conflicts_with_all = ["window", "app", "screen", "layout"])]
        pick: bool,
        /// Present each source in a separate local window.
        #[arg(long)]
        separate: bool,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Target kbit/s per active video track.
        #[arg(long, default_value_t = 12000)]
        bitrate: u32,
        /// Reduce bitrate during congestion and recover up to the requested target.
        #[arg(long, conflicts_with = "qp")]
        adaptive_bitrate: bool,
        /// Add video recovery shards as a percentage of data shards (0..50).
        #[arg(long, default_value_t = 0)]
        fec: u8,
        /// Use a fixed H264/HEVC quantizer (0..51; lower means higher quality) without a bitrate cap.
        #[arg(long, conflicts_with = "bitrate")]
        qp: Option<u8>,
        /// Video encoder: auto, hevc, av1, h264_vaapi, hevc_vaapi, av1_vaapi, h264_qsv, hevc_qsv, av1_qsv, h264_nvenc, hevc_nvenc, av1_nvenc, or libx264.
        #[arg(long, default_value = "auto")]
        encoder: String,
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
        #[arg(long)]
        intra_refresh: bool,
        /// Capture backend: auto, x11, kms, or pipewire.
        #[arg(long, default_value = "auto")]
        capture: String,
        /// Quality preset: auto (default; adapts preset, bitrate, FEC, and intra-refresh to CPU/GPU load and network), fast, balanced, or high.
        #[arg(long, default_value = "auto")]
        quality: String,
        /// Stream host desktop audio (enabled by default for remote hosts; disabled on local/loopback targets to avoid feedback loops).
        #[arg(long, conflicts_with = "no_audio")]
        audio: bool,
        /// Disable host desktop audio streaming.
        #[arg(long, conflicts_with = "audio")]
        no_audio: bool,
        /// Forward keyboard and pointer input (enabled by default for remote connections and local --window/--app/--pick; opt-in for local --screen/--layout).
        #[arg(long, conflicts_with = "no_input")]
        input: bool,
        /// Disable keyboard and pointer input forwarding (read-only view).
        #[arg(long, conflicts_with = "input")]
        no_input: bool,
        /// Disable the hall-of-mirrors guard that masks local IrohView windows during screen/layout capture.
        #[arg(long)]
        no_mirror_guard: bool,
        /// Start the viewer window in fullscreen mode.
        #[arg(long)]
        fullscreen: bool,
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
    },
    #[command(hide = true)]
    Bootstrap {
        #[arg(long)]
        session: String,
        #[arg(long)]
        no_relay: bool,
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

fn main() -> Result<()> {
    vaapi::configure_process_env();
    let command = Cli::parse().command;
    if matches!(command, Command::Host { .. })
        || matches!(command, Command::Bootstrap { ref session, .. } if connection::needs_oneshot_host(session))
    {
        desktop::prepare_host()?;
    }
    x11::init()?;
    if matches!(command, Command::ProbeDisplay) {
        return desktop::probe();
    }
    ffmpeg_next::init()?;
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Error);
    tokio::runtime::Runtime::new()?.block_on(run(command))
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Host { session, no_relay } => host::run(session, no_relay).await,
        Command::Bootstrap { session, no_relay } => {
            connection::bootstrap_stdio(&session, no_relay).await
        }
        Command::ProbeDisplay => desktop::probe(),
        Command::Sources { target } => {
            let mut peer = connection::connect(&target).await?;
            protocol::write_message(&mut peer.send, &protocol::ClientMessage::List).await?;
            let response: protocol::ServerMessage = protocol::read_message(&mut peer.recv).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            peer.close().await;
            Ok(())
        }
        Command::View {
            target,
            window,
            app,
            screen,
            layout: _,
            pick,
            separate,
            fps,
            bitrate,
            adaptive_bitrate,
            fec,
            qp,
            encoder,
            bit10,
            hdr,
            yuv444,
            intra_refresh,
            capture,
            quality,
            audio,
            no_audio,
            input,
            no_input,
            no_mirror_guard,
            fullscreen,
            hotkey_style,
            hotkey_chord,
            escape_key,
            duration,
            stats,
        } => {
            let selection = if pick {
                ensure!(
                    target.destination == "local",
                    "--pick is only supported with the local target"
                );
                Selection::Window(tokio::task::spawn_blocking(x11::pick_window).await??)
            } else if let Some(w) = window {
                Selection::Window(
                    if let Some(hex) = w.strip_prefix("0x") {
                        u64::from_str_radix(hex, 16)
                    } else {
                        w.parse()
                    }
                    .context("invalid window ID")?,
                )
            } else if let Some(a) = app {
                Selection::App(a)
            } else if let Some(s) = screen {
                Selection::Screen(s)
            } else {
                Selection::Layout
            };
            let (effective_input, local_isolated_input) =
                resolve_input_mode(&target.destination, &selection, input, no_input);
            let local_host = local_hostname();
            let effective_audio = resolve_audio_mode(
                &target.destination,
                local_host.as_deref(),
                audio,
                no_audio,
            );
            let request = StreamRequest {
                profile: true,
                selection,
                fps,
                bitrate,
                adaptive_bitrate,
                fec,
                qp,
                encoder,
                audio: effective_audio,
                input: effective_input,
                local_isolated_input,
                bit10: bit10 || hdr,
                hdr,
                yuv444,
                intra_refresh,
                capture,
                quality,
                mirror_guard: !no_mirror_guard,
            };
            request.validate()?;
            let hotkeys = hotkeys::HotkeyConfig::resolve(
                hotkey_style.as_deref(),
                hotkey_chord.as_deref(),
                escape_key.as_deref(),
            )?;
            let peer = connection::connect(&target).await?;
            viewer::run(
                peer,
                request,
                viewer::ViewerOptions {
                    separate,
                    fullscreen,
                    hotkeys,
                    duration,
                    stats_path: stats,
                },
            )
            .await
        }
        Command::Fixture {
            parent,
            windows,
            report,
            duration,
            stress,
        } => x11::fixture(windows, report, duration, parent, stress),
    }
}

fn resolve_input_mode(
    destination: &str,
    selection: &Selection,
    input_flag: bool,
    no_input_flag: bool,
) -> (bool, bool) {
    let is_local = destination == "local";
    let auto_input = !is_local || matches!(selection, Selection::Window(_) | Selection::App(_));
    let enabled = if input_flag {
        true
    } else if no_input_flag {
        false
    } else {
        auto_input
    };
    let isolated = enabled && is_local;
    (enabled, isolated)
}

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

fn extract_ssh_host(destination: &str) -> Option<&str> {
    let rest = destination.strip_prefix("ssh:")?;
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
    audio_flag: bool,
    no_audio_flag: bool,
) -> bool {
    if audio_flag {
        true
    } else if no_audio_flag {
        false
    } else {
        !is_same_machine_destination(destination, local_hostname)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_input_defaults_enable_isolated_mpx_only_for_window_and_app() {
        assert_eq!(
            resolve_input_mode("local", &Selection::Window(0x42), false, false),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::App("Firefox".into()), false, false),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Window(0x42), false, true),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Screen("DP-1".into()), false, false),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Layout, false, false),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Screen("DP-1".into()), true, false),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("local", &Selection::Layout, true, false),
            (true, true)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Window(0x42), false, false),
            (true, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Screen("DP-0".into()), false, false),
            (true, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Layout, false, false),
            (true, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Screen("DP-0".into()), false, true),
            (false, false)
        );
        assert_eq!(
            resolve_input_mode("ssh:user@host", &Selection::Window(0x42), true, false),
            (true, false)
        );
    }

    #[test]
    fn cli_accepts_pick_and_no_input_and_rejects_conflicts() {
        let parsed = Cli::try_parse_from(["iroh-view", "view", "--pick"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::View {
                pick: true,
                input: false,
                no_input: false,
                ..
            }
        ));
        let parsed =
            Cli::try_parse_from(["iroh-view", "view", "--window", "0x10", "--no-input"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::View {
                no_input: true,
                input: false,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["iroh-view", "view", "--pick", "--window", "0x10"]).is_err());
        assert!(Cli::try_parse_from(["iroh-view", "view", "--input", "--no-input"]).is_err());
        assert!(Cli::try_parse_from(["iroh-view", "view", "--audio", "--no-audio"]).is_err());
        let parsed =
            Cli::try_parse_from(["iroh-view", "view", "ssh:alice@remote", "--no-audio"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::View {
                audio: false,
                no_audio: true,
                ..
            }
        ));
    }

    #[test]
    fn audio_defaults_enable_on_remote_hosts_and_avoid_same_machine_loops() {
        let local = Some("futpib-desktop");
        assert!(!resolve_audio_mode("local", local, false, false));
        assert!(resolve_audio_mode("local", local, true, false));
        assert!(!resolve_audio_mode("ssh:futpib@localhost", local, false, false));
        assert!(!resolve_audio_mode("ssh:futpib@127.0.0.1", local, false, false));
        assert!(!resolve_audio_mode("ssh:futpib@[::1]:2222", local, false, false));
        assert!(!resolve_audio_mode("ssh:futpib@futpib-desktop", local, false, false));
        assert!(!resolve_audio_mode("ssh:futpib@futpib-desktop.local", local, false, false));
        assert!(resolve_audio_mode("ssh:futpib@futpib-desktop", local, true, false));
        assert!(resolve_audio_mode("ssh:futpib@other-box", local, false, false));
        assert!(!resolve_audio_mode("ssh:futpib@other-box", local, false, true));
        assert!(resolve_audio_mode("iroh-node-id-target", local, false, false));
        assert!(!resolve_audio_mode("iroh-node-id-target", local, false, true));
    }
}
