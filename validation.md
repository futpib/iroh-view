# Validation record

This records the initial prototype. Subsequent GPU capture, conversion, presentation, and regression-test results are recorded in [performance.md](performance.md).

Checked on 2026-12-09, on one Linux x86-64 host with a native Xorg 1920×1080 display, Openbox, Mesa Intel UHD Graphics (CML GT2), and an NVIDIA Quadro T1000 Max-Q. Rust 1.99 and FFmpeg 9 were used. Sender and viewer ran on the same machine; Iroh media used a direct path. This is a functional validation and short throughput sample, not a controlled latency benchmark.

## Automated checks

- `cargo test`: seven unit tests passed, covering session-name validation/canonicalization, SSH executable quoting, reordered/duplicate/stale/oversized media fragments, and a real H.264 encode/decode round trip with a forced keyframe.
- `cargo clippy --all-targets -- -D warnings` and `cargo fmt --all --check`: passed.
- `cargo test --release --test native -- --ignored --nocapture`: passed on the active hardware Xorg display, not XWayland or Xvfb.

The native test checks the viewer's OpenGL pixel output against an animated fixture; verifies real mouse and keyboard events at the source; resizes a source; adds and removes a transient window with a different `WM_CLASS`; and confirms the remaining streams continue. An unauthenticated Iroh identity and a second connection attempting to reuse a consumed grant are rejected, while the authorized connection successfully lists sources.

## Native streaming samples

These are three-second release-build samples, requested at 60 fps. Initialization is included. Total decoded frames aggregate every track. The grouped/separate rows each contain two 640×360 windows; their average per-track rate is half the aggregate rate.

| # | Source/presentation | Decoded frames | Duration | Aggregate decoded fps |
|---|---|---:|---:|---:|
| 1 | One 640×360 window, VAAPI | 179 | 3.005 s | 59.6 |
| 2 | Two windows, grouped canvas | 355 | 3.005 s | 118.1 |
| 3 | Two separate viewer windows | 348 | 3.004 s | 115.9 |
| 4 | One 1920×1080 monitor | 146 | 3.009 s | 48.5 |
| 5 | Full 1920×1080 X11 layout | 146 | 3.007 s | 48.6 |
| 6 | One 640×360 window, libx264 | 179 | 3.011 s | 59.5 |
| 7 | One 640×360 window, NVENC | 156 | 3.003 s | 51.9 |

VAAPI decoding and hardware OpenGL were active in these samples. The separate-window sample requested two recovery keyframes. The lifecycle test ran eight seconds, observed the transient third source, and finished with the original two sources active. Full-display local mirroring can include the viewer and uses the same GPU for capture, encoding, decoding, and presentation; it is not equivalent to a two-machine workload.

The 1080p and NVENC results do **not** establish sustained 60 fps. The CPU readback/upload paths, presentation scheduling, hardware initialization, and concurrent use of the same machine need profiling before performance claims.

## Remote bootstrap and audio

Ordinary SSH and SSH through `iroh-ssh proxy` were each exercised against a temporary loopback-only SSH server with temporary authorized keys and a pinned temporary host key. Release-build runs decoded 238 frames in 4.004 seconds through SSH bootstrap and 239 frames in 4.005 seconds through iroh-ssh bootstrap. Both reported a direct Iroh media path. These tests validate real SSH authentication, remote command execution, and iroh-ssh integration; they do not prove cross-machine LAN behavior, NAT traversal, or relay performance.

Audio was checked with two temporary null sinks, without playback through the host speakers. A four-second 440 Hz tone was played into the host capture sink. The viewer decoded Opus and played it into the second sink, whose monitor was independently recorded. Over a seven-second stream the viewer received 697 audio packets and decoded 415 video frames. Recorded playback had a peak amplitude of 10,146 and RMS of approximately 3,395 in signed 16-bit samples, confirming non-silent delivery through capture, encoding, transport, decoding, and playback.

The original VT was restored after each graphics run. Temporary Openbox, streaming, SSH, and iroh-ssh processes were stopped; temporary SSH keys and audio devices were removed. Input used XTest, so no `/dev/uinput` permission change was needed.

## Unverified or unimplemented at the initial prototype

- Two physical machines, real LAN/WAN loss and congestion, NAT traversal, and relay fallback.
- Input-to-photon/capture-to-display latency and a matched Sunshine/Moonlight comparison.
- Sustained high-motion workloads, long-running sessions, audio/video synchronization, many simultaneous app windows, and GPU/driver combinations beyond this host.
- Zero-copy GPU capture/presentation, adaptive bitrate, FEC, Wayland, cursor-shape streaming, clipboard, HDR, and per-app audio.

Current results support calling this a working X11 prototype. They do not support claiming Sunshine/Moonlight performance parity.
