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

For remote connections, install this binary on both machines and run the host in the remote desktop first. `--remote-binary /absolute/path/to/iroh-view` selects the remote executable. If exactly one desktop is published, remote clients can omit `--session`. OpenSSH configuration, SSH agents, authorized keys, and host-key checking apply normally. Additional settings can be passed with repeatable `--ssh-option`, for example `--ssh-option Port=2222`.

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

# Local mirroring uses the same Iroh media path.
iroh-view view local --app Firefox
```

`--app` matches `WM_CLASS` case-insensitively and includes windows linked by `WM_TRANSIENT_FOR`. It polls mapped windows, source geometry, and stacking changes about every 250 ms; at low video rates, polling waits for the capture loop. Minimized/unmapped windows are excluded. Apps that omit both class and transient relationships cannot be grouped reliably. Separate viewers display the remote windows; dragging or resizing a viewer does not reposition or resize the remote app. Closing any viewer window ends that connection.

Input is opt-in. XTest injects into the remote desktop, so keyboard focus and the pointer are shared with anyone using that session. A window receiving input is raised to keep pointer events from hitting an occluding window. Local mirroring with input can move focus away from the viewer. Full-layout local mirroring can include the viewer itself.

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
2. Local clients also check that the published X11 display and root match their current session. There is no additional password or pairing prompt; OS credentials and X11 access provide the identity boundary.
3. Remote clients execute `iroh-view bootstrap` through the real OpenSSH client. For `iroh-ssh:`, OpenSSH uses `iroh-ssh proxy` as its proxy command. The bootstrap helper reaches the already-running graphical agent without needing a remote `DISPLAY` or an Xauthority transfer.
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
| 1 | Capture | XComposite named pixmaps for windows. DRI3 GPU snapshots with VAAPI import or EGL/OpenGL-to-CUDA copies for windows, monitors, and root layouts, with MIT-SHM fallback. 8-bit TrueColor, little-endian pixels. Odd dimensions are rounded down for H.264. |
| 2 | Encode | In-process FFmpeg. `auto` prefers NVENC on an NVIDIA X11 renderer and low-power VAAPI otherwise. In bitrate mode, QSV software rate control is tried before normal-engine VAAPI; other hardware and libx264 remain fallbacks. VAAPI GPU color conversion feeds VAAPI/QSV, or CUDA RGB feeds NVENC, with CPU fallback. No B frames, short GOP, low-delay settings, keyframe requests after loss. |
| 3 | Transport | Reliable framed control messages and fragmented, unreliable QUIC datagrams. Bounded queues and reassembly, expiry of incomplete frames, rejection of stale packets. |
| 4 | Decode | In-process H.264. CUDA is preferred for NVIDIA renderers; VAAPI is preferred otherwise. Hardware-device and software fallbacks remain available. |
| 5 | Presentation | VAAPI NV12 planes use EGL DMA-BUF import. CUDA NV12 planes copy directly into OpenGL textures on the GPU. Both use shader YUV conversion, with CPU RGBA fallback. EGL and GLX, grouped canvases, and separate X11 windows are supported. |
| 6 | Audio | Optional 48 kHz stereo Opus with 10 ms packets, using PulseAudio or PipeWire's PulseAudio server. Captures the desktop monitor, not per-app audio. |

The default is 60 fps and 12,000 kbit/s **per active window/track**. Change these with `--fps`, `--bitrate`, and `--encoder auto|h264_vaapi|h264_qsv|h264_nvenc|libx264`. On a congested path, dependent frames are discarded until a keyframe arrives; sending queues are bounded to avoid accumulating old video. Many app windows multiply encoder sessions and bandwidth.

`--adaptive-bitrate` optionally reduces video bitrate when send buffers block or Iroh's RTT rises, and increases it cautiously after quiet intervals, up to `--bitrate`. It shares the estimated budget across active windows and leaves some room for audio and packet overhead. The tradeoff is lower image quality when bandwidth is constrained. Changes recreate each encoder and start a fresh keyframe; there can be a brief interruption. `host_timing[].bitrate_kbps` reports the current target. This is an initial controller, not a bandwidth or latency guarantee. It cannot be combined with `--qp`, and requires an updated host.

`--fec 20` adds Reed–Solomon recovery shards to video datagrams. The range is 0–50 percent, and the default is 0. A frame can be restored from any combination of data and recovery shards totaling its original shard count. Recovery shards are rounded up, and the final data shard is padded, so actual traffic overhead can exceed the percentage, especially for small frames. This can repair isolated losses without a keyframe round trip, but cannot repair a burst that erases too much of a frame. The extra traffic can worsen congestion; combine it with `--adaptive-bitrate` where useful. Audio retains its existing packet format. FEC requires an updated host and viewer; disabled FEC retains the original wire format. `fec_recovered_frames` counts reassembled frames repaired before decoding, not necessarily displayed frames.

The sender stops submitting a frame to Iroh after 50 ms from the start of capture, with at most 20 ms spent waiting for datagram buffer space. Expired or partially submitted video triggers keyframe recovery; dependent video is skipped in the meantime. This limits application backlog, not Iroh's internal buffers, network queues, or end-to-end latency. `capture_to_send`, `datagram_enqueue`, `expired_frames`, `send_timeouts`, and `dependent_drops` in host timings expose that behavior.

For a fast LAN, `--qp 28` selects fixed H.264 quantization instead of a bitrate target. Lower values improve quality and increase traffic; the range is 0–51. This mode has **no bitrate cap** and cannot be combined with `--bitrate`. VAAPI tries its low-power encoding engine first, then its normal engine. On the tested Intel GPU this approximately halved encoding time; availability and performance depend on the driver. `host_timing[].qp` and `low_power` report the selected mode. Fixed quantization also works with libx264 and NVENC. NVENC explicitly disables output buffering and selects CBR when a bitrate is requested. Native Quadro T1000 tests cover GPU capture, NVENC, CUDA decoding, and GPU presentation. Local 3840×2160 scrolling-window runs reached 58.1 fps at QP 28 and 58.8 fps at a 50 Mbit/s target; see [performance.md](performance.md#nvidia-gpu-capture).

Latest 60-second 4K individual-window checks with iroh-ssh, audio, input, adaptive bitrate, and FEC 20 reached 59.11 fps on NVIDIA and 41.06 fps on Intel QSV. These include the audio underrun fix and independent recorded-tone quality checks. They are same-machine capture/decode/render results using private PulseAudio sinks; the Intel window result is distinct from the faster desktop-layout result. See [the latest measurements](performance.md#audio-underrun-recovery-and-final-4k-checkpoint), including audio setup and measurement limits.

Use `IROH_VIEW_AUDIO_SOURCE=some_sink.monitor` on the host to select an audio source. Standard PulseAudio environment settings such as `PULSE_SINK` select viewer playback. Audio is off by default, including for local mirrors where feedback would otherwise be possible.

VAAPI also tries its low-power engine for bitrate-controlled encoding, retaining the normal engine if the driver rejects that mode. Intel low-power bitrate control requires suitable HuC firmware support; this machine currently reports HuC disabled and supports only fixed quantization on that engine. A bitrate request remains bitrate-controlled when falling back; it is never silently changed to uncapped fixed quantization.

In `auto` bitrate mode, failure of low-power VAAPI first tries QSV's normal engine with software rate control (ExtBRC). On this Intel GPU, that increased the matched native 4K desktop-layout result from 29.34 to 49.97 fps without enabling HuC. VAAPI surfaces are mapped into QSV without CPU pixel copies; the VAAPI decoder and renderer remain unchanged. Explicit `--encoder h264_vaapi` retains its VAAPI-only behavior, while `--encoder h264_qsv` requires QSV and also supports `--qp`. QSV uses a rate-control buffer of at least 100 ms to accommodate detailed keyframes; this allows larger bitrate bursts, but does not queue 100 ms of video. Hardware tests require immediate packet output, including forced keyframes and bitrate changes. See [the QSV measurements](performance.md#intel-qsv-software-rate-control) for the local runtime setup and limits.

For measurements:

```sh
iroh-view view ssh:alice@host --window 0x400002 \
  --fps 60 --duration 15 --stats run.json
```

Statistics include decoded frames, render passes, recovery requests, actual encoder/decoder selection, OpenGL renderer, and the selected Iroh path and its RTT at exit. Capture, color conversion, hardware upload, codec, decode, import/upload, and presentation timings expose their mean and recent p50/p95 values. `gpu_frames`, `copied_frames`, and `presentation_drops` show which presentation path actually ran. `frames / seconds` aggregates all active video tracks; it is not fps per window. Render passes can include redraws. These timings and transport RTT are not capture-to-display or input-to-photon latency. Set `IROH_VIEW_TRACE=1` for capture/X11/reassembly diagnostics.

With adaptive bitrate, the encoder's conversion/import/codec counters restart when the encoder is recreated. Capture, total encode-path, and sender counters continue for the source's lifetime. `IROH_VIEW_NATIVE_ADAPTIVE=1` runs the native suite with adaptation enabled; use it separately from `IROH_VIEW_NATIVE_QP`.

Set `IROH_VIEW_NATIVE_FEC=20` to include recovery packets in the native suite. For network simulation, `IROH_VIEW_GSO=0` on both endpoints disables UDP segmentation offload. This makes loss injected before hardware segmentation act on individual packets instead of larger batches. Normal operation keeps offload enabled. `datagram_enqueue` includes packet preparation and FEC encoding as well as waits for Iroh's send buffer.

`IROH_VIEW_CONGESTION=bbr3` selects Iroh/noq's experimental BBRv3 controller; the default remains `cubic`. Set it on the **host** to control video transmission, and optionally on the viewer for its outgoing traffic. Host timing statistics report the controller actually used. BBRv3 with FEC sustained the full requested bitrate in the tested random-loss case; that result does not establish behavior on every network. `IROH_VIEW_EXPECT_CONGESTION=bbr3` makes the native test require that actual controller.

For controlled comparisons or driver troubleshooting, set `IROH_VIEW_GPU_IMPORT=0` on the viewer to use CPU copies, or `IROH_VIEW_RENDERER=glx` to force the legacy GLX context. CUDA presentation supports both EGL and GLX; VAAPI DMA-BUF presentation requires EGL. Import failures select the CPU fallback. VAAPI frame references remain alive until GL completion fences signal. CUDA copies finish reading decoder surfaces before those surfaces are released, and GL fences protect texture reuse. NVIDIA support loads the installed CUDA driver at runtime and does not require a CUDA toolkit.

Set `IROH_VIEW_GPU_CONVERT=0` on the host to disable VAAPI GPU color conversion and CUDA GPU capture. Otherwise VAAPI uses its video processing engine for BGRA-to-NV12 conversion when supported; NVIDIA imports RGB snapshots through EGL, copies them into CUDA memory on the GPU, and lets NVENC convert the RGB input. `host_timing[].gpu_conversion` reports the active path. GPU conversion submission is asynchronous, so compare total `encode` time rather than just `color_convert` time.

Set `IROH_VIEW_GPU_CAPTURE=0` on the host to force MIT-SHM capture. GPU capture requires DRI3 1.2, XSync fences, a supported single-plane RGB DMA-BUF layout, and compatible VAAPI or NVIDIA EGL/CUDA support. It copies into owned GPU pixmaps and waits for X11 rendering completion. VAAPI keeps each snapshot leased until its encoded packet completes; the CUDA path finishes its GL read before releasing the snapshot and feeds NVENC a separate CUDA frame. It never reads a mutable application backing buffer directly. Per-source `capture_backend` and `hw_import` timings identify the actual path; `hw_upload.count` stays zero for GPU capture. Unsupported layouts, drivers, and imports fall back automatically. Cross-GPU capture falls back to MIT-SHM when the import is unsupported; libx264 uses MIT-SHM.

Native same-machine testing on an Intel UHD GPU demonstrated approximately 59 fps per 640×360 window for two simultaneous tracks. Single-window streams also passed through SSH and iroh-ssh bootstrap. This establishes working media and authentication paths, **not LAN/WAN latency or parity with Sunshine/Moonlight**. See [validation.md](validation.md) for the exact tested scope.

Further performance work includes burst-loss handling, pacing under load, and benchmarks on two machines against Sunshine/Moonlight. [Performance measurements](performance.md) track improvements against the initial prototype, including local SSH/iroh-ssh, audio, and simulated-network checks. Those changes preserve the SSH bootstrap and Iroh protocol structure. Remote cursor shapes, clipboard, HDR, per-app audio, and Wayland capture/input are not implemented. The host currently shares one X11 screen's monitor layout; multiple independent X screens require separate host sessions.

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
