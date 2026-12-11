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
mod metrics;
mod mirror_guard;
mod protocol;
mod rate;
mod vaapi;
mod viewer;
mod wayland;
mod x11;

use anyhow::{Context, Result};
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
        #[arg(long, conflicts_with_all = ["app", "screen", "layout"])]
        window: Option<String>,
        #[arg(long, conflicts_with_all = ["window", "screen", "layout"])]
        app: Option<String>,
        #[arg(long, conflicts_with_all = ["window", "app", "layout"])]
        screen: Option<String>,
        #[arg(long)]
        layout: bool,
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
        /// Encoder speed/quality tradeoff: fast, balanced (default), or high.
        #[arg(long, default_value = "balanced")]
        quality: String,
        #[arg(long)]
        audio: bool,
        /// Forward keyboard and pointer input. Disabled by default for local mirroring.
        #[arg(long)]
        input: bool,
        /// Disable the hall-of-mirrors guard that masks local IrohView windows during screen/layout capture.
        #[arg(long)]
        no_mirror_guard: bool,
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
    if matches!(command, Command::Host { .. }) {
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
        Command::Bootstrap { session } => connection::bootstrap_stdio(&session).await,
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
            input,
            no_mirror_guard,
            duration,
            stats,
        } => {
            let selection = if let Some(w) = window {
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
            let request = StreamRequest {
                profile: true,
                selection,
                fps,
                bitrate,
                adaptive_bitrate,
                fec,
                qp,
                encoder,
                audio,
                input,
                bit10: bit10 || hdr,
                hdr,
                yuv444,
                intra_refresh,
                capture,
                quality,
                mirror_guard: !no_mirror_guard,
            };
            request.validate()?;
            let peer = connection::connect(&target).await?;
            viewer::run(peer, request, separate, duration, stats).await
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
