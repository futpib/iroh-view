# iroh-view

Linux X11 window, application, monitor, and desktop streaming over Iroh. All project-owned runtime code is Rust. FFmpeg, Opus, PulseAudio, X11, and OpenGL are native libraries accessed through Rust bindings or Rust FFI; this is not a pure-Rust codec or graphics stack.

**Working prototype, not yet a Sunshine/Moonlight performance replacement.** On supported Xorg Intel/VAAPI and NVIDIA/CUDA drivers, capture, color conversion, encoding, decoding, and presentation stay in GPU memory. CPU capture/conversion and RGBA presentation remain fallbacks. Wayland is future work.

## Build and run

Requires Rust/Cargo, a C toolchain and libclang for generated FFmpeg bindings, pkg-config, FFmpeg development libraries, libopus, libpulse, libX11, libXext, libXcomposite, and OpenGL. The runtime also uses libXrandr and libXtst. Tested with Rust 1.99, FFmpeg 9, Mesa Intel VAAPI, and native Xorg on Linux x86-64.

Optional Intel QSV encoding requires FFmpeg's `h264_qsv` encoder and a compatible Intel hardware runtime, in addition to the MFX/oneVPL dispatcher. The tested Comet Lake GPU uses `intel-media-sdk` 23.2.2; a dispatcher alone could not initialize it. A missing or incompatible runtime retains the existing automatic encoder fallbacks. Other Intel generations have not been validated.

```sh
cargo build --release
cargo install --path . --locked
```

Run the host as the desktop's ordinary user, from its graphical terminal or an SSH shell:

```sh
iroh-view host
```

When `DISPLAY` is unset, the host first queries systemd-logind's session API and the systemd user manager's published environment over D-Bus. It verifies X11 access before attaching. If those interfaces are unavailable or lack usable credentials, it falls back to display and Xauthority paths from processes owned by the same user. The SSH shell's `XDG_SESSION_TYPE=tty` is expected and does not prevent discovery. An X11 desktop must already be logged in; this command does not start one.

Registered X11 login sessions take priority over unregistered displays. With multiple accessible candidates, select one with `DISPLAY=:N iroh-view host`. A working explicit display is preserved; if it lacks credentials, the host looks for matching credentials. An explicit `XAUTHORITY` is always honored. Discovery does not read other users' environments or elevate privileges. XWayland is excluded from automatic selection because full Wayland desktop capture is not implemented.

The host defaults to a session name derived from `DISPLAY`, such as `x11-0`. An explicit name is useful with multiple desktops:

```sh
iroh-view host --session desktop
```

| # | Connection | Example |
|---|---|---|
| 1 | Local, same user and X11 session | `iroh-view sources local --session desktop` |
| 2 | OpenSSH authentication | `iroh-view sources ssh:alice@host --session desktop` |
| 3 | OpenSSH through iroh-ssh | `iroh-view sources iroh-ssh:alice@ENDPOINT_ID --session desktop` |

For both local and remote connections, you can either run a persistent `iroh-view host` or connect directly without starting one: when `--session` is omitted (`auto`) and no live published host is running for the target session (including if only stale sockets remain), `iroh-view bootstrap` automatically discovers the graphical session and runs a one-shot host for that single connection, exiting as soon as the viewer or `sources` call finishes. For remote connections, install this binary on both machines; `--remote-binary /absolute/path/to/iroh-view` selects the remote executable. If exactly one persistent desktop is published, clients can omit `--session`. OpenSSH configuration, SSH agents, authorized keys, and host-key checking apply normally. Additional settings can be passed with repeatable `--ssh-option`, for example `--ssh-option Port=2222`.

```sh
# List IDs, app classes, and monitor names.
iroh-view sources ssh:alice@host

# One window, with keyboard and pointer forwarding enabled.
iroh-view view ssh:alice@host --window 0x400002 --input

# All mapped windows of an app in a shared canvas; follow new windows/dialogs.
iroh-view view ssh:alice@host --app Firefox

# Each source gets its own local viewer window.
iroh-view view ssh:alice@host --app Firefox --separate

# A monitor, or the whole X11 screen containing the monitor layout.
iroh-view view ssh:alice@host --screen DP-1
iroh-view view ssh:alice@host --layout --audio --input

# Local mirroring uses the same Iroh media path; --pick grabs the pointer to select a window.
iroh-view view local --pick
iroh-view view local --app Firefox
iroh-view view local --window 0x400002 --no-input
```

`--app` matches `WM_CLASS` case-insensitively and includes windows linked by `WM_TRANSIENT_FOR`. It polls mapped windows, source geometry, and stacking changes about every 250 ms; at low video rates, polling waits for the capture loop. Minimized/unmapped windows are excluded. Apps that omit both class and transient relationships cannot be grouped reliably. Separate viewers display the remote windows; dragging or resizing a viewer does not reposition or resize the remote app. Closing any viewer window ends that connection.

For remote connections (`ssh:` / node / ticket), keyboard and pointer input forwarding is enabled by default for all selections (`--screen`, `--layout`, `--window`, `--app`); pass `--no-input` for read-only viewing. For local `--screen`/`--layout`, input remains opt-in (`--input`) to avoid accidental mirror click loops. For local `--window`, `--app`, and `--pick`, input is enabled by default using a single session-reusable isolated XInput2 MPX master pointer and keyboard (`iroh-view`) so the real cursor stays in the viewer and core keyboard focus is not stolen; pass `--no-input` for read-only local mirroring. An occlusion guard drops injected pointer events whenever an `IrohView` viewer window sits at the target coordinate to prevent click feedback loops. On viewer disconnect, held inputs are released, MPX keyboard focus is cleared, and the idle MPX pointer is parked at the screen corner rather than removing the master via `XIRemoveMaster` (which triggers Qt 6's `QTBUG-146876` double-free in `QXcbConnection::xi2SetupDevices()`). If XInput2 MPX is unavailable, local input falls back to core XTest. On remote desktops, `InputSink` enables `XTestGrabControl` (staying impervious to `XGrabServer`) and automatically activates a Sunshine-style Linux `/dev/uinput` virtual keyboard + absolute pointer whenever a screen locker is detected or `--capture kms`/`pipewire` is active (falling back transparently to XTest if `/dev/uinput` is not writable; override with `IROH_VIEW_INPUT=uinput|xtest|auto` on the host). For normal X11 windows, XTest injects into the shared session and raises the target window to keep pointer events from hitting an occluding window.

During `--screen` and `--layout` capture, a hall-of-mirrors guard is enabled by default: any visible `IrohView` viewer window overlapping the captured region is masked out in-place with a diagonal-hatched `MIRROR GUARD` placeholder card (directly on the DRI3 GPU pixmap via tiled fill + GPU-resident badge `CopyArea`, or in the MIT-SHM buffer, respecting window stacking order so windows stacked above the viewer remain visible, and pausing/blanking KMS scanout with a full-frame placeholder while overlapped). Pass `--no-mirror-guard` (or set `IROH_VIEW_MIRROR_GUARD=0` on the host) to disable it.

Instead of showing an unexplained black screen, the viewer renders interactive status overlays for non-video states: minimized/hidden windows (including windows on inactive workspaces, with **Restore** and **Maximize** buttons plus auto-resume on restore), closed windows (**Close Viewer**), applications with no visible windows or all windows minimized (**Restore App**, **Maximize**, **Refresh**), disconnected monitors (**Refresh**), X11 screen lockers (showing live lock-screen video under a non-blocking **HOST SCREEN LOCKED** top banner so you can type or click directly to unlock via `/dev/uinput` or `XTestGrabControl`, falling back to a **Wake Screen** card before the first frame), DPMS monitor sleep (**Wake Display** via X11 DPMS + screensaver reset, plus automatic DPMS wake on remote input or keypress), initial connection before the first frame, transient capture retries (**Retry Now**), and stalled video streams (**Retry Now**). Host-side card actions work even in read-only (`--no-input`) sessions and are strictly scoped to the viewer's subscribed selection.

Live display switching and viewer hotkeys work over the existing Iroh connection without reconnecting (pass `--fullscreen` to start fullscreen, or `--screen 1` / `--screen primary` as shorthands). When no explicit selector (`--screen`, `--layout`, `--window`, `--app`, `--pick`, or config selection) is given, the viewer **auto-picks once at startup** between the best-fitting single remote monitor and the full multi-monitor layout based on the viewer's settled window size and local monitor setup (for example, choosing the primary 16:9 monitor on a laptop/16:9 window, matching portrait vs landscape monitors, or keeping the full layout on an ultrawide / multi-monitor-spanning viewer). Hotkeys default to **Moonlight/Sunshine style** (`Ctrl+Alt+Shift` chord) and can also use **Looking Glass style** (`--hotkey-style looking-glass`, `--hotkey-style both`, `--hotkey-chord <mods>`, `--escape-key ScrollLock|F12|RightCtrl|...`, or `IROH_VIEW_HOTKEY_STYLE` / `IROH_VIEW_HOTKEY_CHORD` / `IROH_VIEW_ESCAPE_KEY`):
- `Ctrl+Alt+Shift+F1..F12` or `1..9` (Looking Glass: `<Esc>+1..9`/`F1..F12`) — switch host monitor live
- `Ctrl+Alt+Shift+0` / `A` (`<Esc>+0`) — switch to full multi-monitor layout
- `Ctrl+Alt+Shift+Tab` / `[` / `]` — cycle connected monitors
- `Ctrl+Alt+Shift+M` (`<Esc>+M`) — open the interactive spatial Display Switcher overlay
- `Ctrl+Alt+Shift+Click` (in layout view) — zoom directly into the clicked monitor
- `Ctrl+Alt+Shift+X` / `F` (`<Esc>+F`) — toggle fullscreen
- `Ctrl+Alt+Shift+Z` (tap `<Esc>` / `<Esc>+Z`) — grab/ungrab keyboard & pointer (`XGrabKeyboard` + `XGrabPointer`) so OS/WM system hotkeys (`Alt+Tab`, `Super`, `Super+1..9`, `Alt+F4`, `Alt+Drag`, etc.) go straight through to the remote host; stays grabbed or released until toggled again (or pass `--grab` / `grab = true` in `config.toml` to start grabbed)
- `Ctrl+Alt+Shift+I` (`<Esc>+I`) — pause/resume remote input forwarding
- `Ctrl+Alt+Shift+V` (`<Esc>+V`) — one-shot send of local clipboard text to the remote machine (continuous local → remote sync stays off)
- `Ctrl+Alt+Shift+C` (`<Esc>+C`) — toggle per-session two-way (`local ↔ remote`) clipboard sync (always starts off on every new session and is never saved to config)
- `Ctrl+Alt+Shift+U` (`<Esc>+U`) — toggle per-session viewer microphone → remote virtual microphone forwarding (always starts off by default and is never saved to config; pass `--mic` on the CLI to start live for a single session)
- `Ctrl+Alt+Shift+H` / `/` (hold `<Esc>`) — toggle the searchable hotkey cheatsheet overlay (type to filter by action or key, `Up`/`Down` + `Enter` or click to run, `Esc` clears filter or closes; also shown briefly while connecting and for ~1 s after the first remote frame)
- `Ctrl+Alt+Shift+Q` (`<Esc>+Q`) — quit viewer

When all viewer windows are minimized, switched to another workspace, fully obscured (X11 `UnmapNotify`/`VisibilityFullyObscured`/`_NET_WM_STATE_HIDDEN`), or suspended by the Wayland compositor (`xdg_toplevel::suspended`), `iroh-view` automatically pauses video decoding/rendering and notifies the host (`SetVideoPaused`) after a 200 ms debounce so host capture, GPU/CPU encoding, and video network traffic drop to idle while audio continues unaffected; restoring visibility resumes immediately with a fresh keyframe.

## Clipboard sync

Clipboard sync is enabled by default for remote connections (disabled by default for same-display `local` targets; override with `--clipboard` / `--no-clipboard` or `clipboard = false` in `config.toml`) and uses a safe one-way default:

- **Default direction: remote → local only.** Copying text on the remote machine being viewed automatically updates the local viewer's clipboard. The local viewer's clipboard is **never** watched, read, or sent to the remote machine by default, enforced on the local viewer side in the clipboard worker, the non-UI policy controller, and a wire-level outbound gate in the QUIC control writer.
- **Local → remote is strictly opt-in per session** (always off on every new session and never persisted in `config.toml`):
  - **One-shot send:** press `Ctrl+Alt+Shift+V` (`<Esc>+V`) or click **`[V] SEND CLIPBOARD ONCE`** in the Switcher (`Ctrl+Alt+Shift+M`) to send the current local clipboard text to the remote machine once while keeping continuous local → remote sync off.
  - **Per-session two-way toggle:** press `Ctrl+Alt+Shift+C` (`<Esc>+C`) or click **`[C] LOCAL->REMOTE: OFF`** in the Switcher to enable live `local ↔ remote` sync for the current session only (turning it on never retroactively sends pre-existing local clipboard contents). While two-way is active, the viewer displays an unmistakable Amber **`CLIP: TWO-WAY  [CLICK TO STOP]`** corner pill (click to return to remote → local only) and updates the window title from `[Clip: Remote->Local]` to `[Clip: TWO-WAY!]`.
- **Read-only sessions (`--no-input`)** allow remote → local copy while blocking local → remote writes on both sides.
- **Supported vs unsupported:** plain UTF-8 text on the standard `CLIPBOARD` selection up to **256 KiB**, over native X11 (`XFixes` selection events + `INCR`) and native Wayland (`ext_data_control_manager_v1` / `zwlr_data_control_manager_v1`, with XWayland fallback). Images, file/URI lists, rich HTML/RTF formatting, and `PRIMARY` (middle-click highlight) selections are not synced and are cleanly ignored. Clipboard contents are never logged.

## Configuration file

`iroh-view` loads an optional TOML configuration file from `$XDG_CONFIG_HOME/iroh-view/config.toml` (falling back to `~/.config/iroh-view/config.toml`). Override or disable it with `--config <PATH>`, `IROH_VIEW_CONFIG=<PATH>`, `--no-config`, or `IROH_VIEW_NO_CONFIG=1`. Unknown keys are rejected loudly.

```sh
# Print the active config file path
iroh-view config path

# Write a commented starter config.toml (refuses to overwrite without --force)
iroh-view config init

# Validate and print the active configuration
iroh-view config show
```

Supported sections are `[hotkeys]`, `[view]`, `[host]`, and named `[targets.<name>]` presets (invoked via `iroh-view view <name>` or `iroh-view sources <name>`). Precedence is **explicit CLI flags > environment variables > `[targets.<name>]` > `[view]` / `[hotkeys]` / `[host]` > built-in defaults**. Boolean config options can be reversed on the CLI with `--no-fullscreen`, `--no-grab`, `--no-separate`, `--no-adaptive-bitrate`, `--no-intra-refresh`, `--no-audio`, `--no-input`, `--clipboard` / `--no-clipboard`, `--mirror-guard` / `--no-mirror-guard`, and `--relay` / `--no-relay`.

```toml
[hotkeys]
style = "moonlight"          # moonlight (default), looking-glass, both, or none
chord = "ctrl+alt+shift"
# escape_key = "F12"

[view]
fps = 60
quality = "auto"
# scale = 2.0                # UI/overlay DPI scale override (overridden by IROH_VIEW_SCALE)

[host]
# session = "desktop"
# no_relay = false
# mirror_guard = true

[targets.work]
destination = "ssh:alice@workstation"
screen = "DP-0"
fullscreen = true
bitrate = 25000
ssh_options = ["Port=2222"]

[targets.work.hotkeys]
style = "both"
escape_key = "F12"
```

Input has a separate worker and is dispatched directly from the reliable control reader. Slow capture, encoding, and media sends do not hold keyboard and pointer events behind video work. Its queue is bounded, and disconnecting releases held inputs.

Separate viewers redraw independently when their pixels, geometry, or exposure change. The viewer yields to window/input events after at most 32 complete media frames or once a batch has spent 4 ms processing. A single decode or GPU operation can exceed that budget; this is not a hard input-latency bound.

## Transport and authentication

```mermaid
flowchart LR
    C[Rust viewer] -->|local Unix socket or SSH command| B[Session bootstrap]
    B -->|authorize fresh client Iroh identity for 30 seconds| H[Rust host]
    C <-->|Iroh QUIC: reliable control + video/audio datagrams| H
```

1. The graphical host publishes a private Unix socket under `$XDG_RUNTIME_DIR/iroh-view`. The runtime directory must be owned by the user and inaccessible to other users. Both ends check Unix peer credentials.
2. Local clients execute `iroh-view bootstrap --local` directly and check that any published display and root match their current session (or start a one-shot host when none is published). There is no additional password or pairing prompt; OS credentials and graphical session access provide the identity boundary.
3. Remote clients execute `iroh-view bootstrap` through the real OpenSSH client. For `iroh-ssh:`, OpenSSH uses `iroh-ssh proxy` as its proxy command. If a persistent host is already published, the bootstrap helper forwards the authorization over its Unix socket; otherwise (in default `--session auto` mode) it runs an ephemeral one-shot host in-process for that single authenticated Iroh identity and exits when the session ends.
4. The bootstrap authorizes the client's fresh Iroh public identity once, for 30 seconds, and returns the server's Iroh address through the authenticated channel. An Iroh connection without that authorization is rejected. No reusable bearer ticket or new account database is introduced.
5. Video and audio then travel directly over Iroh, independently of the SSH connection. Iroh uses a direct path when available and may use a relay otherwise. Pass `--no-relay` to **both host and viewer** to require direct connectivity. Local viewers always disable relays.

SSH here authenticates the session and bootstrap; it is not a fallback media tunnel. If Iroh connectivity fails, the stream fails even if SSH works. The host is a per-user desktop agent, not a privileged daemon.

## Reading host logs

`Host ready` means the session is published and waiting; capture starts only after an authenticated viewer subscribes. `Encoder probe` identifies the candidate being checked. In `auto` mode, VAAPI or NVENC initialization errors can be recoverable: look for the subsequent `Encoder ready` and `Source ready` messages. `Encoder fallback` explicitly reports CPU encoding when all hardware candidates fail. An explicitly requested encoder does not fall back to another encoder.

`video started ... first encoded frame submitted to Iroh` confirms that capture, encoding, and the first complete frame submission succeeded. It does not confirm delivery or viewer presentation; use viewer statistics for those stages. Audio has its own first-packet message. Capture/audio/input errors are printed on the host as `stream error` as well as sent to the viewer. Sources without a matching mapped window are reported as waiting, and a normal disconnect reports `stream ended`.

A black viewer alone does not identify a hardware failure. Full-layout and monitor capture include the visible X11 lock screen, so a blank locker background can produce a blank stream. The host does not detect i3lock state or establish that a black image is correct. Check the host's selected source and encoder, compare with the actual host display, and use `--stats run.json` on the viewer to distinguish decoded/presented frames from a stream that never started. `IROH_VIEW_TRACE=1` enables additional capture diagnostics.

## Media implementation and performance

| # | Stage | Current implementation |
|---|---|---|
| 1 | Capture | XComposite named pixmaps & DRI3 GPU snapshots with persistent cached VAAPI and NVIDIA EGL/CUDA-GL imports for windows, monitors, and root layouts, plus opt-in Wayland ScreenCast + PipeWire zero-copy DMA-BUF (`--capture pipewire`), direct DRM/KMS CRTC capture (`--capture kms`), XFixes hardware cursor shape/position streaming, and reused-buffer MIT-SHM fallback. Odd dimensions are rounded down. |
| 2 | Encode | In-process FFmpeg (H.264, HEVC, and AV1; 8-bit NV12, 10-bit P010 / HDR10 BT.2020 PQ, and YUV 4:4:4). `auto` matches the active GPU (NVENC on NVIDIA, low-power VAAPI on Intel with QSV ExtBRC fallback in bitrate mode, VAAPI on AMD with `AMD_DEBUG=lowlatencyenc`) with libx264 fallback; `hevc` and `av1` select hardware HEVC/AV1. Overlapped 2-stage capture/convert and encode pipeline, GPU color conversion (VAAPI VPP / NVIDIA headless EGL→CUDA), infinite GOP, optional `--intra-refresh`, multi-slice 4K H.264, and keyframe requests after loss. |
| 3 | Transport | Reliable framed control messages and fragmented, unreliable QUIC datagrams with 2 MB send / 8 MB receive buffers, single-allocation frame fragmentation, batched `send_many_datagrams` submission, intra-frame burst pacing for oversized frames (> 64 KB) on non-loopback links, speculative early loss detection, and congestion-safe IDR backoff. Bounded queues and reassembly, expiry of incomplete frames, rejection of stale packets. |
| 4 | Decode | Dedicated decoder thread for H.264, HEVC, and AV1 (8-bit NV12, 10-bit P010, YUV 4:4:4), matching the viewer's OpenGL vendor (CUDA/NVDEC on NVIDIA using FFmpeg's native hwaccel-capable decoders; VAAPI on Intel/AMD with render-node discovery) with slice-threaded software fallback and `extra_hw_frames=5`. VAAPI DMA-BUF export (`vaSyncSurface`) runs off the UI thread. |
| 5 | Presentation | Zero-copy 3-slot texture ring per source: EGL DMA-BUF import (Intel/AMD VAAPI: NV12, P010 `R16`/`GR32`, 3-plane YUV444) and dynamic CUDA-GL `cuMemcpy2DAsync` interop (NVIDIA NVDEC: NV12, P010, 3-plane YUV444), converting YUV and HDR10 BT.2020 PQ→SDR tone-mapping in OpenGL with cached uniforms and `poll()` + `eventfd` wakeup, native X11 hardware cursor sync (`libXcursor` + `XDefineCursor` during interactive remote `--input`, suppressing duplicate GL cursors while automatically restoring normal/hand cursors over viewer overlays, with GL premultiplied cursor overlay in read-only mode), or opt-in direct KMS/DRM atomic async scanout (`IROH_VIEW_RENDERER=drm`). Planar YUV texture upload and GLX remain fallbacks. |
| 6 | Audio | Optional 48 kHz stereo Opus desktop output (host → viewer) plus opt-in 48 kHz mono Opus viewer microphone forwarding (viewer → host virtual `"IrohView Microphone"` via PulseAudio/PipeWire `module-null-sink` + `module-remap-source`). Both directions use 10 ms packets, silence suppression (500 ms hangover tail, zero packets/encoding during silence), and underrun recovery (`prebuf`). |
| 7 | Input & Gamepads | Keyboard, pointer, and multi-touch (`XTest` / Wayland portals / `/dev/uinput`, with virtual touchscreens created lazily on first touch so non-touch sessions stay clean), plus automatic hotplug gamepad forwarding (`evdev` + `inotify` on the viewer → lazy `/dev/uinput` virtual Xbox 360 controllers with dual-motor `FF_RUMBLE` feedback on the host; zero virtual devices created until a physical controller is plugged in, gated by focus and `--no-input` / `--no-gamepad`). |

By default, FPS is auto-negotiated (`min(viewer_hz, host_hz)` from XRandR / Wayland `wl_output` refresh rates, falling back to the viewer's refresh rate or 60 fps on headless displays and updating dynamically when switching remote monitors), alongside `--quality auto` and an adaptive bitrate controller that starts conservatively at 12,000 kbit/s and scales its upper **ceiling** with active resolution, FPS, and chroma format (Moonlight/Sunshine curve: 10 Mbit/s @ 720p60, 20 Mbit/s @ 1080p60, 40 Mbit/s @ 1440p60, 80 Mbit/s @ 4K60, ×2 for YUV 4:4:4; growing above 12 Mbit/s only when the link is uncongested and QP/throughput demands it, and pinning cleanly when `--bitrate` is set explicitly) **per active window/track**. Change these with `--fps`, `--bitrate`, `--encoder auto|hevc|av1|h264_vaapi|hevc_vaapi|av1_vaapi|h264_qsv|hevc_qsv|av1_qsv|h264_nvenc|hevc_nvenc|av1_nvenc|libx264`, `--quality auto|fast|balanced|high`, `--10bit`, `--hdr`, `--yuv444`, `--intra-refresh`, and `--capture auto|x11|kms|pipewire`. SDR streams encode and present in Rec.709 (BT.709). Under the default `--quality auto`, a closed-loop host controller monitors live CPU/GPU encode load (`recent_p95_ms`, producer drops, expired frames) and Iroh network conditions (RTT inflation, send backpressure, viewer recovery requests) once per second to automatically adapt the encoder quality tier (`fast` / `balanced` / `high`), bitrate up to `--bitrate` (when not in `--qp` mode), per-frame Reed–Solomon FEC (`0% → 10% → 20%`, floored at `--fec`, with zero encoder interruption), and WAN NVENC `--intra-refresh`. Passing an explicit `--quality fast|balanced|high` pins the preset tier (`balanced` matches Sunshine's NVENC two-pass default: `multipass=qres`, `profile=high`, multi-ref DPB, constrained VBR with a 500 ms zero-delay VBV burst bucket, with `spatial-aq=1` + `p4` under `high`, and `libx264 superfast` CABAC High with 500 ms VBV for software fallback). After a heavily quantized or large scene cut (e.g. switching dense 4K terminal windows), the host automatically runs a bounded static refinement burst (up to ~0.5 s at live FPS, cancelling early once QP ≤ 22 with small residual) so idle-skip never leaves text blurry before dropping back to 1 Hz keepalive. On a congested path, dependent frames are discarded until a keyframe arrives; sending queues are bounded to avoid accumulating old video. Many app windows multiply encoder sessions and bandwidth.

`--adaptive-bitrate` enables network bitrate adaptation even when `--quality` is pinned to `fast`, `balanced`, or `high` (it is already active by default under `--quality auto` unless `--qp` is set). It reduces video bitrate when send buffers block or Iroh's RTT rises, and increases it cautiously after quiet intervals, up to `--bitrate`, sharing the estimated budget across active windows and leaving room for audio, FEC, and packet overhead. Bitrate-only updates on NVENC and `libx264` reconfigure the active encoder in-place without tearing down capture or GPU contexts; tier or `intra_refresh` changes (and bitrate changes on VAAPI/QSV) batch into a single encoder recreate. `host_timing[].bitrate_kbps`, `host_timing[].quality`, and `host_timing[].fec` report the live state. It cannot be combined with `--qp`, and requires an updated host.

`--fec 20` sets a fixed (or under `--quality auto`, minimum floor) Reed–Solomon recovery shard percentage for video datagrams. The range is 0–50 percent, and the default is 0. A frame can be restored from any combination of data and recovery shards totaling its original shard count. Recovery shards are rounded up, and the final data shard is padded, so actual traffic overhead can exceed the percentage, especially for small frames. This can repair isolated losses without a keyframe round trip, but cannot repair a burst that erases too much of a frame. Under `--quality auto`, FEC scales up dynamically per frame without recreating the encoder when packet loss triggers recovery requests, and steps back down after clean intervals. Audio retains its existing packet format. FEC requires an updated host and viewer; disabled FEC retains the original wire format. `fec_recovered_frames` counts reassembled frames repaired before decoding, not necessarily displayed frames.

The sender stops submitting a frame to Iroh after 50 ms from the start of capture, with at most 20 ms spent waiting for datagram buffer space. Expired or partially submitted video triggers keyframe recovery; dependent video is skipped in the meantime. This limits application backlog, not Iroh's internal buffers, network queues, or end-to-end latency. `capture_to_send`, `datagram_enqueue`, `expired_frames`, `send_timeouts`, and `dependent_drops` in host timings expose that behavior.

For a fast LAN, `--qp 28` selects fixed H.264 quantization instead of a bitrate target. Lower values improve quality and increase traffic; the range is 0–51. This mode has **no bitrate cap** and cannot be combined with `--bitrate`. VAAPI tries its low-power encoding engine first, then its normal engine. On the tested Intel GPU this approximately halved encoding time; availability and performance depend on the driver. `host_timing[].qp` and `low_power` report the selected mode. Fixed quantization also works with libx264 and NVENC. NVENC explicitly disables output buffering and selects constrained VBR (`rc=vbr`, capped by `rc_max_rate` + zero-delay VBV) when a bitrate is requested. Native Quadro T1000 tests cover GPU capture, NVENC, CUDA decoding, and GPU presentation. Local 3840×2160 scrolling-window runs reached 58.1 fps at QP 28 and 58.8 fps at a 50 Mbit/s target; see [performance.md](performance.md#nvidia-gpu-capture).

Latest 60-second 4K individual-window checks with iroh-ssh, audio, input, adaptive bitrate, and FEC 20 reached 59.11 fps on NVIDIA and 41.06 fps on Intel QSV. These include the audio underrun fix and independent recorded-tone quality checks. They are same-machine capture/decode/render results using private PulseAudio sinks; the Intel window result is distinct from the faster desktop-layout result. See [the latest measurements](performance.md#audio-underrun-recovery-and-final-4k-checkpoint), including audio setup and measurement limits.

Use `IROH_VIEW_AUDIO_SOURCE=some_sink.monitor` on the host to select an audio source. Standard PulseAudio environment settings such as `PULSE_SINK` select viewer playback. Desktop audio (host → viewer) is **enabled by default for remote hosts** (with `--no-audio` to opt out, and graceful video-only fallback if PulseAudio/PipeWire is unavailable) and **disabled by default for local, loopback, and same-hostname targets** to prevent audio feedback loops (override with `--audio`). Viewer microphone forwarding (viewer → host) is **always off by default** and never persisted in `config.toml` so sensitive local audio is never leaked to the host; opt in per session via `Ctrl+Alt+Shift+U` (`<Esc>+U`), the **`[U] MIC->REMOTE: OFF`** button in the Switcher (`Ctrl+Alt+Shift+M`), or `--mic` on the CLI (blocked in read-only `--no-input` sessions, with `IROH_VIEW_MIC_SOURCE` to select a specific viewer mic). While live, the host creates a temporary virtual microphone (`IrohView Microphone`) and tears it down immediately on mute or disconnect, and the viewer displays a Coral **`MIC: LIVE  [CLICK TO MUTE]`** corner badge and `[Mic: LIVE!]` window title tag; muting immediately closes the viewer's capture stream. Both directions apply silence suppression (500 ms hangover tail, zero Opus encoding or QUIC packets while silent, lazy playback open + 250 ms idle flush); set `IROH_VIEW_AUDIO_IDLE_SKIP=0` (or `IROH_VIEW_IDLE_SKIP=0`) to force constant-rate audio transmission for benchmarks.

VAAPI also tries its low-power engine for bitrate-controlled encoding, retaining the normal engine if the driver rejects that mode. Intel low-power bitrate control requires suitable HuC firmware support; this machine currently reports HuC disabled and supports only fixed quantization on that engine. A bitrate request remains bitrate-controlled when falling back; it is never silently changed to uncapped fixed quantization.

In `auto` bitrate mode, failure of low-power VAAPI first tries QSV's normal engine with software rate control (ExtBRC). On this Intel GPU, that increased the matched native 4K desktop-layout result from 29.34 to 49.97 fps without enabling HuC. VAAPI surfaces are mapped into QSV without CPU pixel copies; the VAAPI decoder and renderer remain unchanged. Explicit `--encoder h264_vaapi` retains its VAAPI-only behavior, while `--encoder h264_qsv` requires QSV and also supports `--qp`. QSV uses a rate-control buffer of at least 100 ms to accommodate detailed keyframes; this allows larger bitrate bursts, but does not queue 100 ms of video. Hardware tests require immediate packet output, including forced keyframes and bitrate changes. See [the QSV measurements](performance.md#intel-qsv-software-rate-control) for the local runtime setup and limits.

For measurements:

```sh
iroh-view view ssh:alice@host --window 0x400002 \
  --fps 60 --duration 15 --stats run.json
```

Statistics include decoded frames, render passes, recovery requests, actual encoder/decoder selection, OpenGL renderer, and the selected Iroh path and its RTT at exit. Capture, color conversion, hardware upload, codec, decode, import/upload, and presentation timings expose their mean and recent p50/p95 values, and `host_timing[]` also records per-track `fps`, `vbv_kbytes`, `keyframes`, `idle_skipped`, `refine_frames`, `frame_bytes`, and `encoded_qp` distributions (plus rate-limited `quality-pressure:` host log lines whenever QP ≥ 34 or a frame hits ≥ 80% of VBV). `gpu_frames`, `copied_frames`, and `presentation_drops` show which presentation path actually ran. `frames / seconds` aggregates all active video tracks; it is not fps per window. Render passes can include redraws. These timings and transport RTT are not capture-to-display or input-to-photon latency. Set `IROH_VIEW_TRACE=1` for capture/X11/reassembly diagnostics.

With adaptive bitrate, the encoder's conversion/import/codec counters restart when the encoder is recreated. Capture, total encode-path, and sender counters continue for the source's lifetime. `IROH_VIEW_NATIVE_ADAPTIVE=1` runs the native suite with adaptation enabled; use it separately from `IROH_VIEW_NATIVE_QP`.

Set `IROH_VIEW_NATIVE_FEC=20` to include recovery packets in the native suite. For network simulation, `IROH_VIEW_GSO=0` on both endpoints disables UDP segmentation offload. This makes loss injected before hardware segmentation act on individual packets instead of larger batches. Normal operation keeps offload enabled. `datagram_enqueue` includes packet preparation and FEC encoding as well as waits for Iroh's send buffer.

`IROH_VIEW_CONGESTION=bbr3` selects Iroh/noq's experimental BBRv3 controller; the default remains `cubic`. Set it on the **host** to control video transmission, and optionally on the viewer for its outgoing traffic. Host timing statistics report the controller actually used. BBRv3 with FEC sustained the full requested bitrate in the tested random-loss case; that result does not establish behavior on every network. `IROH_VIEW_EXPECT_CONGESTION=bbr3` makes the native test require that actual controller.

For controlled comparisons or driver troubleshooting, set `IROH_VIEW_GPU_IMPORT=0` on the viewer to use CPU copies, `IROH_VIEW_RENDERER=glx` to force the legacy GLX context, or `IROH_VIEW_RENDERER=drm` to use direct KMS/DRM atomic scanout (`DRM_MODE_PAGE_FLIP_ASYNC` when supported on a Linux VT). CUDA presentation supports both EGL and GLX; VAAPI DMA-BUF presentation requires EGL. Import failures select the planar YUV upload fallback. VAAPI frame references remain alive until GL completion fences signal. CUDA copies finish reading decoder surfaces before those surfaces are released, and GL fences protect texture reuse in the 3-slot ring. NVIDIA, VAAPI, DRM/KMS, XFixes, and PipeWire support load their system libraries dynamically at runtime.

Set `IROH_VIEW_GPU_CONVERT=0` on the host to disable VAAPI GPU color conversion and CUDA GPU capture. Otherwise VAAPI uses its video processing engine for BGRA-to-NV12 conversion when supported; NVIDIA imports RGB snapshots through EGL, copies them into CUDA memory on the GPU, and lets NVENC convert the RGB input. `host_timing[].gpu_conversion` reports the active path. GPU conversion submission is asynchronous, so compare total `encode` time rather than just `color_convert` time.

Set `IROH_VIEW_GPU_CAPTURE=0` on the host to force MIT-SHM capture (or `IROH_VIEW_GPU_CAPTURE=1` to force DRI3 GPU capture). On NVIDIA Xorg (`0x10de`), X11 DRI3 `dri3_buffers_from_pixmap` capture is disabled by default to avoid a persistent NVIDIA Xorg driver VRAM leak (surviving FD close, `FreePixmap`, and client exit); instead, NVIDIA Xorg hosts use zero-copy `GLX_EXT_texture_from_pixmap` (`XComposite/GLX-TFP (GPU snapshot)` → GLSL BGRA-to-NV12/P010/YUV444P → CUDA → NVENC) without calling `dri3_buffers_from_pixmap`, automatically falling back to leak-free MIT-SHM + headless EGL CUDA-GL + NVENC if GLX TFP is unavailable (override with `IROH_VIEW_GPU_CAPTURE=1` for DRI3 or `IROH_VIEW_GPU_CAPTURE=0` for MIT-SHM). On X11, the host uses `XDamage` to skip capturing/encoding unchanged static frames (dropping to a ~1 Hz keepalive heartbeat and resuming 60 fps on the first damaged pixel, filtered to the active monitor region); set `IROH_VIEW_IDLE_SKIP=0` on the host to force constant-rate capture for benchmarks. GPU capture requires either `GLX_EXT_texture_from_pixmap` + XSync fences + NVIDIA GLX/CUDA (on NVIDIA Xorg) or DRI3 1.2 + XSync fences + a supported single-plane RGB DMA-BUF layout + compatible VAAPI/NVIDIA EGL (on Intel/AMD Xorg or Wayland). It copies into owned GPU pixmaps and waits for X11 rendering completion. VAAPI keeps each snapshot leased until its encoded packet completes; the CUDA path finishes its GL read before releasing the snapshot and feeds NVENC a separate CUDA frame. It never reads a mutable application backing buffer directly. Per-source `capture_backend` and `hw_import` timings identify the actual path; `hw_upload.count` stays zero for GPU capture. Unsupported layouts, drivers, and imports fall back automatically. Cross-GPU capture falls back to MIT-SHM when the import is unsupported; libx264 uses MIT-SHM.

Native same-machine testing on an Intel UHD GPU demonstrated approximately 59 fps per 640×360 window for two simultaneous tracks. Single-window streams also passed through SSH and iroh-ssh bootstrap. This establishes working media and authentication paths, **not LAN/WAN latency or parity with Sunshine/Moonlight**. See [validation.md](validation.md) for the exact tested scope.

[Performance measurements](performance.md) track improvements against the initial prototype, including local SSH/iroh-ssh, audio, simulated-network checks, and 4K60 multi-vendor benchmarks (8-bit, 10-bit P010/HDR10, YUV 4:4:4, AV1 CUDA decode, and WAN loss recovery). Those changes preserve the SSH bootstrap and Iroh protocol structure. Wayland input injection (EIS/RemoteDesktop portal) and per-app audio are not implemented yet. The host currently shares one X11 screen's monitor layout (or one Wayland ScreenCast portal stream); multiple independent X screens require separate host sessions.

## Verification

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all --check
```

The real desktop test is opt-in because it opens windows and injects a test key into its own fixture. Use an **active native Xorg display with a window manager**, Xauthority access, `xdpyinfo`, and `xdotool`:

```sh
DISPLAY=:0 XAUTHORITY=/path/to/authorized/cookie \
  cargo test --test native -- --ignored --nocapture
```

It checks displayed colors, orientation and visible animation, hardware OpenGL, all selection/presentation modes, software encoding fallback, transient-dialog addition/removal, resizing, held-key and mouse delivery, unauthorized Iroh identity rejection, and one-use authorization. `IROH_VIEW_EXPECT_GPU_IMPORT=1` additionally requires GPU presentation without CPU copies; `IROH_VIEW_EXPECT_GPU_IMPORT=0` requires the copy fallback. `IROH_VIEW_EXPECT_GPU_CONVERT=1` requires the VAAPI/CUDA GPU path; `0` requires its fallback. `IROH_VIEW_EXPECT_GPU_CAPTURE=1` requires DRI3 capture without uploads; `0` requires MIT-SHM. Set `IROH_VIEW_NATIVE_QP=28` to exercise fixed quantization, and `IROH_VIEW_EXPECT_LOW_POWER=1` to require the VAAPI low-power engine. XWayland is rejected and a software OpenGL renderer fails the test. It does not switch VTs, grant device permissions, or start a window manager for you. Unit tests cover datagram reassembly and real codec round trips in both rate-control modes. Temporary session processes and files are cleaned up by the test; diagnostic logs are retained on failure.

Set `IROH_VIEW_NATIVE_4K=1` to add a 3840×2160 scrolling-pattern capture and presentation check. The active Xorg framebuffer must have enough room for that viewer and its window decorations (4096×2304 was tested). This checks actual decoded and viewer dimensions, visible motion, and orientation. It does not require or establish physical 4K scanout.

Set `IROH_VIEW_NATIVE_ENCODER=h264_nvenc` to exercise NVENC in the native suite; its explicit libx264 case still tests software fallback. Set `IROH_VIEW_NATIVE_ENCODER=auto` and `IROH_VIEW_EXPECT_ENCODER=h264_nvenc` or `h264_vaapi` to check automatic encoder selection. Set `IROH_VIEW_EXPECT_DECODER="H264 CUDA"` or `"H264 VAAPI"` to require the actual decoder. On an NVIDIA machine, `cargo test --bin iroh-view nvenc_emits_each_frame_without_delay -- --ignored` additionally checks immediate packet output, CUDA decoding and pixel download, forced keyframes, and encoder recreation in both bitrate and fixed-QP modes.

On a VAAPI machine, `cargo test --bin iroh-view vaapi_emits_each_frame_without_delay -- --ignored` runs the corresponding hardware codec checks in both rate-control modes, including low-power selection or normal-engine fallback.

With a compatible Intel QSV runtime, `cargo test --bin iroh-view qsv_ -- --ignored` checks both rate-control modes, immediate packets, forced keyframes, bitrate changes, decoded pixels, and a detailed 4K keyframe bitrate budget. Use `IROH_VIEW_NATIVE_ENCODER=h264_qsv`, or `auto` with `IROH_VIEW_EXPECT_ENCODER=h264_qsv`, for the full native feature suite. The QSV path uses the normal engine, so its expected `low_power` value is `0`.

`iroh-view fixture --stress` animates a detailed pattern across the whole window and follows window resizing. With `--stats`, the viewer records each source's latest `decoded_sizes`, final `presentation_sizes`, and `video_bytes` submitted to the decoder. The byte count excludes transport headers, FEC, and frames discarded before decoding; it is not wire bandwidth. [4K measurements](performance.md#4k-baseline-and-measurement-coverage) distinguish the source, encoded stream, viewport, and physical display resolutions.
