<div align="center">
  <h1>iroh-view</h1>
  <h4>Low-latency Linux &amp; Windows desktop, monitor, and window streaming over Iroh — authenticated with SSH, zero port forwarding.</h4>
</div>

## About

**iroh-view** is a self-hosted remote desktop and streaming tool for **Linux (X11 &amp; Wayland)** and **Windows 10/11**. A single binary acts as both host and viewer across any combination of Linux X11, Linux Wayland, and Windows: install it on both machines and connect over your existing SSH (or [`iroh-ssh`](https://github.com/rustonbsd/iroh-ssh)) access — no open firewall ports, no pairing PINs, and no accounts.

SSH is used only to authenticate and authorize a fresh one-time [Iroh](https://iroh.computer) QUIC session. Video, audio, and input then flow directly peer-to-peer over your LAN (or automatically via an Iroh relay over NAT/WAN), with hardware GPU capture, encoding, decoding, and OpenGL presentation on NVIDIA, Intel, and AMD GPUs.

## Features

- **Cross-platform Linux (X11 / Wayland) &amp; Windows** — full 3×3 host/viewer interoperability between X11, Wayland, and Windows
- **Zero-setup one-shot or persistent hosting** — connect directly over SSH without pre-starting a daemon, or run a persistent `iroh-view host` (with cross-session Named Pipe IPC on Windows so Session 0 OpenSSH bootstraps cleanly into your interactive desktop session)
- **Hardware-accelerated video** — H.264, HEVC, and AV1 via NVIDIA NVENC/NVDEC, Intel VAAPI/QSV, AMD VAAPI/AMF, and Windows Media Foundation (`h264_mf`/`hevc_mf`) / D3D11VA, with automatic `libx264` CPU fallback
- **10-bit, HDR10, and YUV 4:4:4** — crisp full-chroma text mode (`--yuv444`) and BT.2020 PQ HDR (`--hdr`)
- **Stream a monitor, full multi-monitor layout, single window, or whole app** — live monitor switching and spatial Display Switcher without reconnecting
- **Automatic quality, FPS, and bitrate** — negotiates display refresh rates, scales the adaptive bitrate ceiling with resolution (up to 80 Mbps at 4K60), adapts preset tier and Reed–Solomon FEC to live load and packet loss, and drops to idle when screens are static or the viewer is hidden
- **Audio &amp; webcam with privacy-first opt-in** — 48 kHz Opus desktop audio (PulseAudio/PipeWire on Linux, WASAPI loopback/render on Windows), plus opt-in viewer microphone (`--mic`) and viewer webcam (`--webcam` via V4L2/PipeWire → host PipeWire `Video/Source` or `v4l2loopback`) forwarding
- **Full input &amp; peripherals** — keyboard, pointer, system-hotkey grab, lock-screen unlock (`/dev/uinput` on Linux, `SendInput` + `Winlogon` detection on Windows), multitouch (`WM_POINTER*` / `InjectTouchInput` on Windows), and automatic hotplug Xbox 360 gamepad forwarding with rumble (`evdev`/`uinput` on Linux, XInput + optional `ViGEmClient.dll` on Windows)
- **Privacy-first defaults** — remote → local clipboard only by default (local → remote is opt-in per session), microphone and webcam always off by default, and automatic hall-of-mirrors masking (`WDA_EXCLUDEFROMCAPTURE` on Windows)

## Installation

### Arch / Manjaro (AUR)

```sh
paru -S iroh-view-git
# or: yay -S iroh-view-git
```

For other distributions, see [Building from Source](#building-from-source).

## Quick Start

Install `iroh-view` on both machines, then connect:

```sh
# Stream a remote machine (auto-starts a one-shot host over SSH and auto-picks the best monitor)
iroh-view alice@workstation

# Or explicitly using ssh: / iroh-ssh: / pigeons:
iroh-view view ssh:alice@workstation
iroh-view view iroh-ssh:alice@ENDPOINT_ID
iroh-view view pigeons:alice@ENDPOINT_ID
```

Common ways to pick what to view:

```sh
# List remote monitors, windows, and running apps
iroh-view sources alice@workstation

# Stream a specific monitor, or the full multi-monitor layout
iroh-view alice@workstation --screen DP-0
iroh-view alice@workstation --layout

# Stream one app (follows dialogs/new windows) or one window
iroh-view alice@workstation --app Firefox
iroh-view alice@workstation --app Firefox --separate
iroh-view alice@workstation --window 0x400002

# Local window/app mirroring (--pick lets you click a window)
iroh-view view local --pick
```

To run a persistent host instead of one-shot SSH bootstrap:

```sh
iroh-view host                  # discovers your active X11 or Wayland session automatically
iroh-view host --session desk   # optional custom session name
```

## Feature Compatibility

### Video Codecs & GPU Acceleration

| Backend | GPU Vendor / OS | H.264 | HEVC | AV1 | 10-bit / HDR | YUV 4:4:4 | Zero-Copy Capture / Display |
|---|---|:---:|:---:|:---:|:---:|:---:|:---:|
| **NVENC / NVDEC** | NVIDIA (Linux &amp; Windows) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ (Linux GLX-TFP / CUDA-GL) |
| **VAAPI** | Intel (Linux) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ (DRI3 / EGL DMA-BUF) |
| **QuickSync (QSV)** | Intel (Linux &amp; Windows) | ✅ | ✅ | ✅ | 🟡 | 🟡 | ✅ (Linux VAAPI interop) |
| **VAAPI / AMF** | AMD (Linux VAAPI / Windows AMF) | ✅ | ✅ | ✅ | ✅ | 🟡 | ✅ (Linux DRI3 / EGL DMA-BUF) |
| **Media Foundation / D3D11VA** | Windows (Any GPU / OS) | ✅ | ✅ | ➖ | ➖ | ➖ | ➖ |
| **Software (`libx264`)** | Any CPU | ✅ | ➖ | ➖ | ➖ | ✅ | ➖ |

### Display Servers & Capture

| Environment | Host Capture | Viewer Display | Multi-Monitor | Single Window / App | Multitouch | Gamepads + Rumble |
|---|:---:|:---:|:---:|:---:|:---:|:---:|
| **X11 (Xorg)** | ✅ (GLX-TFP / DRI3 / SHM) | ✅ (EGL / GLX) | ✅ | ✅ | ✅<sup>1</sup> | ✅<sup>1</sup> |
| **Wayland (KWin)** | ✅ (Screencast / PipeWire) | ✅ (Native EGL) | ✅ | ✅ | ✅<sup>1</sup> | ✅<sup>1</sup> |
| **Wayland (Portal / wlroots)** | ✅ (PipeWire) | ✅ (Native EGL) | ✅ | 🟡 | ✅<sup>1</sup> | ✅<sup>1</sup> |
| **Windows 10 / 11** | ✅ (DXGI Duplication / GDI / PrintWindow) | ✅ (Native Win32 WGL<sup>2</sup>) | ✅ | ✅ | ✅ | ✅<sup>3</sup> |
| **Direct DRM / KMS** | ✅ (`--capture kms`) | ✅ (`IROH_VIEW_RENDERER=drm`) | ✅ | ➖ | ✅<sup>1</sup> | ✅<sup>1</sup> |

**Legend:** ✅ Supported | 🟡 Partial / Hardware-dependent | ➖ Not Applicable

> [!NOTE]
> <sup>1</sup> On Linux, multitouch, lock-screen unlock, and virtual Xbox 360 gamepads use `/dev/uinput` on the host and are created **lazily on demand** (zero virtual devices are created when no touchscreen or gamepad is used).
> <sup>2</sup> On Windows, `Win32Window` uses the native hardware OpenGL ICD when available and automatically falls back to Mesa `opengl32.dll` (`llvmpipe`, or `IROH_VIEW_OPENGL_DLL`) on systems with only Microsoft GDI Generic OpenGL 1.1 (e.g., VMs without GPU passthrough).
> <sup>3</sup> Windows viewer gamepads + rumble use built-in XInput natively; Windows host virtual Xbox 360 controllers load `ViGEmClient.dll` dynamically if ViGEmBus is installed.

## Viewer Shortcuts

Shortcuts default to **Moonlight/Sunshine style** (`Ctrl+Alt+Shift+...`). You can switch to **Looking Glass style** (`--hotkey-style looking-glass`, `--escape-key F12`) or enable both (`--hotkey-style both`).

| Shortcut | Action |
|---|---|
| `Ctrl+Alt+Shift+/` or `H` | Open searchable hotkey cheatsheet (run actions or open **Send Reserved Key** submenu to forward any intercepted binding to remote) |
| `Ctrl+Alt+Shift+M` | Open interactive spatial Display Switcher |
| `Ctrl+Alt+Shift+1..9` / `F1..F12` | Switch remote monitor live |
| `Ctrl+Alt+Shift+0` / `A` | Switch to full multi-monitor layout |
| `Ctrl+Alt+Shift+Tab` / `[` / `]` | Cycle connected monitors |
| `Ctrl+Alt+Shift+Click` | Zoom into clicked monitor (from layout view) |
| `Ctrl+Alt+Shift+F` or `X` | Toggle fullscreen |
| `Ctrl+Alt+Shift+Z` | Toggle keyboard & pointer grab (passes `Alt+Tab`, `Super`, etc. to host) |
| `Ctrl+Alt+Shift+I` | Pause / resume remote input |
| `Ctrl+Alt+Shift+V` | Send local clipboard text to host **once** |
| `Ctrl+Alt+Shift+C` | Toggle per-session two-way (`local ↔ remote`) clipboard sync |
| `Ctrl+Alt+Shift+U` | Toggle per-session viewer microphone → host virtual mic |
| `Ctrl+Alt+Shift+W` | Toggle per-session viewer webcam → host virtual webcam |
| `Ctrl+Alt+Shift+Q` | Quit viewer |

## Privacy & Security Defaults

- **SSH authentication, zero standing tokens:** Each connection authorizes a fresh ephemeral Iroh public identity for 30 seconds over SSH (or local user-owned Unix socket). Unauthorized Iroh peers are rejected.
- **Clipboard is remote → local only by default:** Copying on the remote machine updates your local clipboard; your local clipboard is never read or sent to the host unless you explicitly press `Ctrl+Alt+Shift+V` (one-shot) or `Ctrl+Alt+Shift+C` (current session only, never saved to config, shown with an amber badge). Plain UTF-8 text up to 256 KiB only; contents are never logged.
- **Microphone and webcam are always off by default:** Opt in per session with `--mic` / `Ctrl+Alt+Shift+U` or `--webcam` (`--camera`) / `Ctrl+Alt+Shift+W` (never persisted in `config.toml`; blocked in `--no-input` read-only sessions; shown with a coral `LIVE` badge and torn down immediately on stop/mute).
- **Local loopback safety:** Audio and gamepad forwarding default to off for same-machine targets to prevent feedback loops and duplicate controllers, and mirror guard masks overlapping viewer windows during screen capture.

## Configuration

`iroh-view` reads an optional TOML config at `~/.config/iroh-view/config.toml` (Linux, or `$XDG_CONFIG_HOME/iroh-view/config.toml`) or `%APPDATA%\iroh-view\config.toml` (Windows).

```sh
iroh-view config init    # create a commented starter config.toml
iroh-view config show    # validate and print active settings
iroh-view config path    # print active config path
```

```toml
[hotkeys]
style = "moonlight"          # moonlight, looking-glass, both, or none
chord = "ctrl+alt+shift"
# escape_key = "F12"

[view]
quality = "auto"             # auto, fast, balanced, or high
# fps = 60                   # default: auto-negotiated from viewer & host refresh rates
# bitrate = 25000            # default: auto ceiling scaling with resolution & FPS
# scale = 2.0                # UI overlay DPI scale override

[targets.work]
destination = "ssh:alice@workstation"
screen = "DP-0"
fullscreen = true
encoder = "hevc"
ssh_options = ["Port=2222"]
```

Connect to a saved preset with `iroh-view view work` (or `iroh-view work`). CLI flags always override config values.

## Common Options

| Option | Description |
|---|---|
| `--screen <NAME\|N\|primary>` | Stream a specific monitor (`--layout` for all monitors) |
| `--window <ID>` / `--app <CLASS>` | Stream a single window or all windows of an app (`--separate` for per-window viewers) |
| `--fullscreen` / `--grab` | Start fullscreen / start with system hotkey grab enabled |
| `--fps <N>` | Override auto-negotiated frame rate |
| `--bitrate <KBPS>` | Pin maximum bitrate ceiling (default: starts at 12 Mbps, scales ceiling up to 80 Mbps at 4K60) |
| `--qp <0..51>` | Uncapped constant-quality quantizer mode (great for fast LANs; lower is sharper) |
| `--encoder <NAME>` | `auto`, `hevc`, `av1`, `h264_nvenc`, `hevc_nvenc`, `h264_vaapi`, `hevc_vaapi`, `h264_qsv`, `libx264`, etc. |
| `--quality <TIER>` | `auto` (default), `fast`, `balanced`, or `high` |
| `--10bit` / `--hdr` / `--yuv444` | 10-bit P010, HDR10 BT.2020 PQ, or full-chroma 4:4:4 text mode |
| `--fec <0..50>` | Minimum Reed–Solomon forward error correction percentage |
| `--no-input` / `--no-audio` / `--no-clipboard` / `--no-gamepad` | Disable individual subsystems for a session |
| `--mic` | Enable viewer microphone → host virtual microphone for this session |
| `--webcam` (`--camera`) | Enable viewer webcam → host virtual webcam for this session |
| `--no-relay` | Require direct P2P connectivity (pass on both host and viewer) |
| `--stats <FILE>` | Write JSON session telemetry (path/RTT, FPS, encode/decode/present timings, QP, VBV) on exit |

<details>
<summary>Advanced environment variables</summary>

| Variable | Side | Purpose |
|---|---|---|
| `IROH_VIEW_TRACE=1` | Both | Verbose capture, XI2 touch, and transport diagnostics |
| `IROH_VIEW_INPUT=auto\|uinput\|xtest` | Host | Select kernel `/dev/uinput` or XTest input injection |
| `IROH_VIEW_GPU_CAPTURE=0\|1` | Host | Force MIT-SHM (`0`) or DRI3 (`1`); NVIDIA Xorg defaults to leak-free GLX-TFP |
| `IROH_VIEW_GPU_CONVERT=0` | Host | Disable VAAPI VPP / CUDA-GL GPU color conversion |
| `IROH_VIEW_IDLE_SKIP=0` | Host | Disable static-frame and audio silence skipping (useful for benchmarks) |
| `IROH_VIEW_AUDIO_SOURCE=<NAME>` | Host | Select a specific PulseAudio/PipeWire monitor source |
| `IROH_VIEW_MIC_SOURCE=<NAME>` | Viewer | Select a specific viewer microphone source |
| `IROH_VIEW_WEBCAM_SOURCE=<DEV\|pipewire:NAME>` | Viewer | Select a specific viewer webcam (`/dev/videoN` or `pipewire:<name>`) |
| `IROH_VIEW_WEBCAM_SIZE=<WxH>` / `IROH_VIEW_WEBCAM_FPS=<N>` / `IROH_VIEW_WEBCAM_BITRATE=<KBPS>` | Viewer | Override viewer webcam capture resolution, FPS, or H.264 bitrate |
| `IROH_VIEW_VIRTUAL_WEBCAM_DEVICE=<pipewire\|v4l2\|/dev/videoN>` | Host | Select host virtual webcam backend (`pipewire` `Video/Source` or `v4l2loopback`) |
| `IROH_VIEW_RENDERER=egl\|glx\|drm` | Viewer | Override viewer presentation backend (`drm` enables direct KMS scanout on a VT) |
| `IROH_VIEW_GPU_IMPORT=0` | Viewer | Disable zero-copy EGL/CUDA texture import |
| `IROH_VIEW_CONGESTION=cubic\|bbr3` | Host | Select QUIC congestion controller (`cubic` default, `bbr3` experimental) |
| `IROH_VIEW_SCALE=<F>` | Viewer | Override HiDPI overlay scale (`0.5..4.0`) |

</details>

## Building from Source

### Dependencies

Requires a Rust toolchain (`cargo`), a C compiler, `clang`/`libclang` (for FFmpeg bindings), `pkg-config`, and development libraries for FFmpeg, Opus, PulseAudio, X11, and OpenGL.

- **Arch / Manjaro:**
  ```sh
  sudo pacman -S --needed rust clang pkgconf ffmpeg opus libpulse libx11 libxext libxcomposite libxrandr libxtst libxi libxfixes libxcursor mesa
  ```
- **Debian / Ubuntu:**
  ```sh
  sudo apt install cargo clang libclang-dev pkg-config libavcodec-dev libavfilter-dev libavformat-dev libavutil-dev libswscale-dev libopus-dev libpulse-dev libx11-dev libxext-dev libxcomposite-dev libxrandr-dev libxtst-dev libxi-dev libxfixes-dev libxcursor-dev libgl-dev libegl-dev
  ```
- **Fedora:**
  ```sh
  sudo dnf install cargo clang-devel pkgconf-pkg-config ffmpeg-free-devel opus-devel pulseaudio-libs-devel libX11-devel libXext-devel libXcomposite-devel libXrandr-devel libXtst-devel libXi-devel libXfixes-devel libXcursor-devel mesa-libGL-devel mesa-libEGL-devel
  ```
- **Windows (MSYS2 UCRT64):**
  ```sh
  pacman -S --needed mingw-w64-ucrt-x86_64-rust mingw-w64-ucrt-x86_64-ffmpeg mingw-w64-ucrt-x86_64-opus mingw-w64-ucrt-x86_64-clang mingw-w64-ucrt-x86_64-pkgconf mingw-w64-ucrt-x86_64-lld mingw-w64-ucrt-x86_64-mesa
  ```
  Run `iroh-view host` in your interactive Windows desktop session so incoming OpenSSH connections (which land in Session 0) automatically bootstrap across sessions via the user-owned Named Pipe (`\\.\pipe\iroh-view-<SID>-<session>`).

*(Hardware codecs — NVIDIA CUDA/NVENC, Intel/AMD VAAPI, Intel QSV, PipeWire, and DRM/KMS — are loaded dynamically at runtime when present.)*

### Build & Install

```sh
cargo build --release
cargo install --path . --locked
```

## Troubleshooting

- **Touch, gamepads, or lock-screen unlock need `/dev/uinput` write access on the host.** Add your user to the `input` group (or add a udev rule granting `uaccess` to `/dev/uinput`) and re-login.
- **Firefox touch scrolling on X11** requires `MOZ_USE_XINPUT2=1` in the host's environment (Chromium enables XInput2 touch automatically).
- **Check direct LAN vs relay and compression quality:** run with `--stats run.json` and check `selected_path` (`"direct"` vs `"relay"`), `path_rtt_ms`, and `host_timing[].encoded_qp` / `frame_bytes`. Host logs also print `quality-pressure:` if bitrate or VBV is tight.
- **Wayland KWin permissions:** on KDE Plasma 6, `iroh-view` automatically installs its per-user KWin screencast permission `.desktop` file on first run if needed.

## Benchmarks & Testing

- See [performance.md](performance.md) for 4K60 NVIDIA, Intel VAAPI/QSV, and AMD VAAPI benchmarks and [validation.md](validation.md) for validation coverage.
- Run the test suite (includes live `Xvfb`, `/dev/uinput`, and isolated headless `kwin_wayland` integration tests):
  ```sh
  cargo test
  ```
