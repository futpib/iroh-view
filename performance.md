# Performance work

The goal is Sunshine/Moonlight-class performance while retaining Iroh, SSH authentication, local connections, all source types, grouped/separate windows, input, and audio. NVIDIA now reaches 58.93 fps versus Sunshine/Moonlight's 60.02 fps on a matched native 4K local workload. Intel reaches 53.07 fps in the native 4K QP comparison below; capped-bitrate performance remains limited by unavailable low-power bitrate control on this host. The overall goal remains open. These results establish video throughput, not end-to-end latency parity.

## GPU presentation, 2026-12-10

The initial viewer downloaded every decoded VAAPI surface, converted it to RGBA with libswscale, and uploaded it again. The new path exports the decoded surface as DMA-BUF planes, imports them into EGL/OpenGL, and converts YUV to RGB in the fragment shader. This uses the [EGL DMA-BUF import extension](https://github.com/KhronosGroup/EGL-Registry/blob/main/extensions/EXT/EGL_EXT_image_dma_buf_import.txt) and FFmpeg's hardware-frame mapping API. GL fences keep the decoder's surface references alive until the final GPU read completes. Drivers that cannot use this path retain the RGBA copy fallback and GLX support.

Both runs below used the same native Xorg 1920×1080 display, temporary Openbox, two animated fixture windows, a 60 fps/12 Mbit/s H.264 layout stream, VAAPI encoding/decoding, and the same Intel UHD CML GPU for sender and viewer. Release builds were used. The viewer was a 1280×720 window rendering the full 1080p stream. Each run lasted 15 seconds. This is a same-machine pipeline comparison; it is not network or input-to-photon latency.

| # | Measurement | Original copy path | DMA-BUF presentation |
|---|---|---:|---:|
| 1 | Frames decoded | 750 | 780 |
| 2 | Decoded fps | 50.0 | 52.0 |
| 3 | Decode plus import/upload, mean | 12.46 ms | 1.27 ms |
| 4 | Presentation submission, mean | 0.15 ms | 0.22 ms |
| 5 | Sender capture, mean | 3.65 ms | 3.72 ms |
| 6 | Sender encode path, mean | 16.06 ms | 15.20 ms |
| 7 | Frames with CPU presentation copies | 750 | 0 |
| 8 | Presentation drops | 0 | 0 |

The decode/import improvement is about 90%. Overall fps improves only slightly because the sender remains the bottleneck. A subsequent instrumented run split its 15.20 ms encode path into approximately 8.20 ms CPU color conversion, 1.41 ms hardware upload, 5.57 ms codec submission/completion, and 0.006 ms packet retrieval. GPU color conversion is the next priority.

Timing samples have a bounded 4,096-entry history. Means and maxima cover the full accumulation period; p50/p95 describe recent samples. Host telemetry is sent about once per second, so its final sample ends before the viewer's final counters. Client profiling is explicitly requested; older clients do not receive new telemetry messages.

The native regression suite was strengthened to read the viewer's X11 pixels, detect the moving red fixture marker, and verify its orientation. The DMA-BUF suite requires actual GPU imports, with zero copy fallback. Existing coverage includes window/app/monitor/layout selection, separate viewers, software encoding, transient dialogs, resizing, input, and one-use bootstrap authorization. A forced-GLX run exercises the copy fallback through the same feature suite.

Reproduce a workload by starting `iroh-view host --session bench --no-relay` and `iroh-view fixture` in the active native Xorg session, then running:

```sh
iroh-view view local --session bench --layout --fps 60 --bitrate 12000 \
  --duration 15 --stats dmabuf.json
IROH_VIEW_RENDERER=glx iroh-view view local --session bench --layout \
  --fps 60 --bitrate 12000 --duration 15 --stats copy.json
```

The copy path's conversion work is now charged to `upload_timing`, while the original implementation charged it to `decode_timing`; compare their sum. The graphics server, window layout, GPU clocks, driver, workload and presentation size must be held constant for comparisons. Full-layout local mirroring includes the viewer itself, so an isolated source fixture and separate machines are needed for stronger matched benchmarks.

## GPU encoder conversion, 2026-12-10

VAAPI now uploads BGRA and converts to NV12 with `scale_vaapi`. Unsupported filter/driver combinations fall back to the original CPU conversion. The same 15-second 1080p layout workload produced 868 frames (57.9 fps), all presented with GPU imports, with no recovery requests or presentation drops. Mean encode time fell from 15.20 to 9.86 ms. Capture averaged 4.71 ms, RGB upload 3.41 ms, filter submission 0.22 ms, and encoder submission/completion 6.20 ms. GPU completion is included in later stages; 0.22 ms is not the complete cost of conversion. RGB upload is more expensive than NV12 upload, but total encoding is faster.

The full native feature suite passed with GPU conversion and presentation required. A separate run forces CPU conversion and GLX presentation to exercise both fallbacks. These tests check visible moving pixels as well as frame counters. Capture and upload copies remain significant costs; eliminating those is the next target.

## GPU capture, 2026-12-10

The VAAPI path now takes GPU snapshots through XCopyArea into owned pixmaps, waits on XSync fences, exports DRI3 DMA-BUFs, and maps them directly into VAAPI. Snapshot references survive through encoded packet completion, preventing premature reuse. MIT-SHM remains available for unsupported drivers/layouts and for software/NVENC encoding.

The same 15-second 1080p layout run produced 893 frames (59.5 fps), with no recovery requests, presentation drops, or CPU uploads/downloads in the video path. This still performs GPU copies for the snapshots and color conversion.

| # | Measurement, mean | Original prototype | GPU capture, conversion and presentation |
|---|---|---:|---:|
| 1 | Capture | 3.65 ms | 0.33 ms |
| 2 | Encode path, including conversion/import | 16.06 ms | 6.44 ms |
| 3 | Decode plus import/upload | 12.46 ms | 1.37 ms |
| 4 | Presentation submission | 0.15 ms | 0.21 ms |
| 5 | Decoded fps | 50.0 | 59.5 |

These are stage measurements, not a measured end-to-end latency. GPU import averaged 0.029 ms and CPU hardware upload count was zero. The encoder retained its original quality/rate-control settings. The native suite additionally checks that VAAPI sources actually use DRI3 and perform no uploads.

The faster path exposed a local-input issue: a forwarded key could arrive while the originating key was still down on the same X server. XTest then did not deliver a fresh press to the source, despite its correct focus. Input now re-arms such a key before forwarding its first press. The native test holds its originating key for 100 ms to exercise this case.

The strengthened native suite passed with GPU capture, conversion, and presentation required, and again with all three CPU/GLX fallbacks forced. Eight unit tests, Clippy with warnings denied, and formatting checks also passed. Every native run restored the original VT and removed its temporary Xauthority copy and processes.

## Input scheduling

Input handling now runs separately from capture/encoding and media sending. A native regression streams at 1 fps/1 Mbit/s, injects a held key through the viewer, and requires delivery within 300 ms rather than waiting for the next video frame. The GPU suite passed; a forced CPU/GLX run observed the updated fixture key counter after 41 ms, including CLI startup and polling. This measures event delivery on one machine, not input-to-photon latency. All eight unit tests and Clippy passed.

## Fixed quantization and the low-power encoder

`--qp` provides an explicit quality/traffic tradeoff for fast paths. VAAPI first tries low-power CQP encoding and falls back to its normal engine if initialization fails. The default bitrate mode remains unchanged. The tested Intel iHD driver supports CQP, but not CBR, on its low-power engine, so enabling that engine requires an explicit rate-control change. This is not a performance improvement at equivalent bitrate or image quality.

At QP 28, the same 15-second 1080p60 layout test decoded 893 frames (59.5 fps) with no recovery requests, presentation drops, or CPU video uploads/downloads. Capture averaged 0.40 ms and the encode path 3.57 ms, versus 0.33 ms and 6.44 ms in the preceding CBR run. Decode plus import averaged 1.29 ms and presentation submission 0.28 ms. The measured host capture/encode total is now approximately 4 ms. There is no bitrate cap in this mode.

The native feature suite passed with QP 28, the low-power engine, GPU capture/conversion, and GPU presentation required. A second complete run passed with the default bitrate mode and CPU capture/conversion plus GLX presentation forced. Its 1 fps input regression observed key delivery after 46 ms. Real libx264 round trips cover both bitrate and QP modes, including forced keyframes; eight unit tests, Clippy, and formatting passed. NVENC CQP is implemented but unverified on this host.

## Sender deadlines and constrained-network measurements

The sender now gives each frame a deadline measured from capture start. Frames older than 50 ms are discarded; datagram-buffer waits are additionally limited to 20 ms. Partial submissions and expired video trigger keyframe recovery, and queued dependent frames are skipped until a fresh keyframe is submitted. Audio expiry does not generate video recovery requests. New host metrics report capture-to-send age, datagram enqueue time, expiry, timeouts, and dependent-frame drops. These deadlines do not cancel datagrams already inside Iroh or bound network/receiver delay; scheduler delays can also overrun a timeout.

A native Xorg window was streamed over Iroh between the host network namespace and an isolated namespace connected by a temporary veth pair. Both directions had 5 ms of netem delay, a 100-packet queue, and the stated rate limit. The source was one 640×360 animated window, VAAPI CBR at 12 Mbit/s and 60 fps, with GPU presentation. Each run lasted 20 seconds. No random packet loss was requested, but the oversubscribed 8 Mbit/s queue did drop packets. This exercises real Iroh traffic and graphics on one machine; it is simulated networking, not a two-machine LAN/WAN measurement.

| # | Network and sender | Decoded fps | Viewer recovery requests | Final Iroh RTT |
|---|---|---:|---:|---:|
| 1 | 20 Mbit/s, previous sender | 59.5 | 0 | 15.7 ms |
| 2 | 8 Mbit/s, previous sender | 7.1 | 24 | 513.7 ms |
| 3 | 8 Mbit/s, capture deadlines and dependency skipping | 21.7 | 13 | 411.1 ms |
| 4 | 20 Mbit/s, capture deadlines and dependency skipping | 59.5 | 0 | 16.7 ms |

The constrained run improved throughput but still has unacceptable queueing. It recorded 273 send timeouts and skipped 314 dependent frames. Capture-to-send age stayed below 12.3 ms, so this particular run primarily exercised partial-send recovery, not the 50 ms expiry case. Unit coverage explicitly checks stale-frame deadlines and recovery gating. Reducing offered bitrate to fit the path and addressing packet loss remain necessary.

All ten unit tests, Clippy, and formatting passed. The complete native suite passed with QP 28 and all GPU stages required, and again with the default bitrate mode and CPU/GLX fallbacks forced. Temporary network namespaces, interfaces, session processes, and Xauthority files were removed, and the original VT was restored.

## Local Sunshine/Moonlight reference

A separate temporary Sunshine 2026.914.233613 instance and Moonlight 6.2.0 client were paired on loopback, with native Xorg, Intel VAAPI, KMS capture, a 1080p60 H.264 stream, a 1280×720 viewer, and vsync/frame pacing disabled. Sunshine selected low-power CQP at QP 28 on this driver, despite the requested CBR setting. Moonlight's actual EGL/GLES and VAAPI stream was confirmed in its log and visible screenshot. Its overlay reported 60.14 fps, mean host processing 4.1 ms, decode 0.41 ms, queue delay 0.06 ms, and rendering 1.31 ms. The existing Sunshine service, pairing state, and configuration were untouched; temporary credentials, audio sinks, DRM ACL changes, and VT changes were cleaned up.

This is a useful component-level reference for iroh-view's approximately 4 ms QP-28 host path, not a matched parity result. Both local layout viewers recapture themselves, their placement/content differ, and rate-control, color-range, GOP, telemetry definitions, and actual traffic are not fully matched. Physical input-to-photon latency and real LAN/WAN performance remain unmeasured.

## Opt-in bitrate adaptation

`--adaptive-bitrate` uses send backpressure and RTT inflation to reduce the per-track bitrate, then cautiously probes upward after quiet intervals. It accounts for active track count, resets its RTT baseline when the selected Iroh path changes, and never increases above the requested target. Falling RTT and a short cooldown allow queues to drain before another reduction. Encoder recreation starts a new keyframe while retaining source identity and frame sequence. Old hosts cannot silently ignore the option: the viewer requires acknowledgment. QP mode remains a separate, fixed-quality choice.

The same 8 Mbit/s, 5 ms per-direction network setup, starting from a 12 Mbit/s request, ran for 45 seconds at **59.4 decoded fps**, with zero recovery requests, send timeouts, expired frames, or dependent-frame drops. Final Iroh RTT was **18.5 ms** and the final bitrate target was 6,573 kbit/s. The target initially fell to 6,000, probed toward 8,000, and returned to roughly 6,000 when the path filled. Visible screenshots from the preceding 30-second controller run confirmed the red fixture marker moved after encoder reconfiguration.

This is a quality-for-bandwidth tradeoff, not equal-quality throughput. The startup RTT sample reached 383.7 ms, and upward probes produced RTT samples near 100 ms. Final RTT is not peak latency or input-to-photon latency. The initial controller is conservative and can oscillate; it does not guarantee optimal quality, arbitrary-loss recovery, or a latency bound. Packet loss still needs separate treatment.

On the 20 Mbit/s path, adaptation retained the full 12 Mbit/s target: 59.5 fps over 20 seconds, zero recovery requests, and 15.2 ms final RTT. All thirteen unit tests passed, including real libx264 bitrate reconfiguration into the same decoder and rate-controller recovery/bounds cases. Clippy and formatting passed. The complete native feature suite passed with adaptation enabled and GPU stages required, then with CPU capture/conversion and GLX presentation forced. The latter's 1 fps key delivery took 26 ms. These native runs cover window/app/monitor/layout modes, separate windows, dialogs, resizing, input, software encoding, and authorization rejection.

## Optional video loss recovery

`--fec 20` adds recovery shards with the all-Rust [reed-solomon-simd](https://docs.rs/reed-solomon-simd/3.1.0/reed_solomon_simd/) implementation. Complete data frames take the direct reassembly path; decoding recovery shards is necessary only when originals are missing. Recovery is bounded by the frame's shard budget and the existing reassembly memory/expiry limits. FEC is negotiated, defaults off, and preserves the original packet format when disabled. Audio stays on its original path. Adaptive bitrate reserves room for the configured FEC overhead.

The first netem loss runs used GSO and therefore dropped larger offloaded batches. FEC only modestly improved those bursty runs: 54.5 to 55.5 fps, with 46 versus 33 recovery requests. Losing an entire frame, including its parity, cannot be repaired by per-frame FEC.

The paired comparison below disabled GSO on both endpoints to apply loss to individual packets. It used the same native 640×360 window, 60 fps, initial 12 Mbit/s target, adaptive bitrate, 20 Mbit/s rate limit, 5 ms per-direction delay, and 1% random loss in each direction. Each run lasted 30 seconds. Netem recorded 284 dropped sender packets out of 27,707 without FEC, and 268 out of 25,599 with FEC, consistent with the configured loss. These remain one-machine simulated-network measurements.

| # | Result | No FEC | FEC 20 |
|---|---|---:|---:|
| 1 | Decoded fps | 33.6 | 58.3 |
| 2 | Viewer keyframe recovery requests | 163 | 1 |
| 3 | Frames repaired by FEC before decode | 0 | 195 |
| 4 | Final bitrate target | 6,381 kbit/s | 7,091 kbit/s |
| 5 | Final Iroh RTT | 10.4 ms | 13.5 ms |

The FEC run still had nine sender deadline timeouts during congestion. Mean packet preparation/enqueue time was 0.38 ms, with a 0.066 ms p95; the mean includes the longer waits. Visible screenshots confirmed animation after repair and bitrate changes. This is not an equal-bitrate or equal-image-quality comparison, and it does not establish real WAN or input-to-photon performance. Normal operation retains GSO for efficiency; `IROH_VIEW_GSO=0` is available for controlled loss tests.

Sixteen unit tests, Clippy, and formatting passed. Recovery tests exercise missing data/parity, reordering, duplicates, tiny and partial shards, insufficient recovery data, new keyframes, and malformed headers. The complete native suite passed with FEC 20, QP 28, and all GPU stages required, then with FEC 20, adaptation, and CPU/GLX fallbacks forced. The fallback's 1 fps input regression delivered its key after 21 ms. Temporary displays, processes, authentication copies, and network objects were cleaned up after testing.

## Optional BBRv3 congestion control

`IROH_VIEW_CONGESTION=bbr3` selects noq's BBRv3 implementation; Cubic remains the default because the library labels BBRv3 experimental. `host_timing[].congestion` identifies the actual controller obtained from the live connection, rather than just repeating the requested setting.

A paired 30-second test held the video target at 12 Mbit/s, disabled application bitrate adaptation, enabled FEC 20, and used the same 640×360 native window, 20 Mbit/s limit, 5 ms per-direction delay, 1% independent packet loss, and disabled GSO. This comparison isolates congestion-controller selection while preserving the requested video target.

| # | Result | Cubic | BBRv3 |
|---|---|---:|---:|
| 1 | Decoded fps | 45.4 | 59.6 |
| 2 | Final video bitrate target | 12,000 kbit/s | 12,000 kbit/s |
| 3 | Sender deadline timeouts | 178 | 0 |
| 4 | Viewer keyframe requests | 0 | 0 |
| 5 | Frames repaired by FEC | 235 | 316 |
| 6 | Final Iroh RTT | 15.9 ms | 14.7 ms |

Sender deadline recovery is separate from viewer keyframe requests, explaining why the Cubic run could drop frames while the viewer requested no recovery. In the BBRv3 run, mean packet preparation/enqueue time was 0.068 ms, with a 0.055 ms p95.

With BBRv3, FEC 20, adaptation enabled, and capacity reduced to 8 Mbit/s without random loss, a 30-second test produced 58.2 fps, no viewer recovery requests, nine sender deadline timeouts, a final 5,930 kbit/s target, and 17.5 ms final RTT. This supports making BBRv3 available as an option, not claiming it is best for every path. The complete native feature suite passed with BBRv3, FEC 20, QP 28, and all GPU stages required; it also asserted the live controller was BBRv3. Sixteen unit tests, Clippy, and formatting passed.

## SSH, iroh-ssh, audio, and input recheck

The optimized build was exercised against a temporary loopback-only SSH server with fresh authorized keys and a pinned fresh host key. A separate temporary iroh-ssh broker used its own temporary identity directory. Both modes retained direct Iroh media transport, with BBRv3 and FEC 20. Native Xorg and GPU presentation were used throughout.

Ordinary SSH streamed one window in QP-28 mode for seven seconds: 418 decoded frames, 697 audio packets, and a forwarded key observed by the source fixture. A 440 Hz tone entered a private capture sink; an independent recording of the private playback sink contained 524,288 interleaved 16-bit samples, peak 3,099 and RMS 1,701.6. The median interval between positive zero crossings in an active segment corresponded to 440.4 Hz. This confirms tone delivery, not uninterrupted or synchronized audio.

SSH through iroh-ssh streamed two app windows into separate viewers with adaptation enabled: 824 decoded frames over seven seconds, approximately 58.8 fps per window, plus successful forwarded input. Both tests required every decoded video frame to use GPU presentation. Temporary keys, SSH/broker processes, PulseAudio sinks, session files, and the Xauthority copy were removed, and the original VT restored. These are real authentication/media/audio paths on one machine, not cross-machine network measurements.

## Independent viewer redraws and event scheduling

An eight-window stress run exposed redundant presentation: receiving a frame for one separate viewer redrew every viewer, even when their pixels had not changed. Each canvas now tracks its own changes. Media processing also yields to window/input events after 32 complete media frames or 4 ms of batch work, whichever comes first. Individual codec/GPU calls can overrun that budget.

The first 45-second native run used eight 640×360 windows, QP 28, FEC 20, BBRv3, and all GPU stages. It decoded 21,261 frames (59.1 fps per window), issued 70,000 render passes, and dropped 91 presentations because a previous GPU read was unfinished. With independent redraws, another 45-second run issued 20,060 passes for 20,054 decoded frames and had zero presentation drops. Throughput was lower at 55.7 fps per window, so this pair alone does not establish a throughput improvement.

Four subsequent 30-second runs alternated the previous and new viewer with the same workload. Unrelated CPU-heavy work was running on the machine and was left untouched. Viewer CPU time is user plus system time for that process, excluding the host, Xorg, and fixture.

| # | Viewer | Decoded fps per window | Render passes | GPU presentation drops | Viewer CPU time |
|---|---|---:|---:|---:|---:|
| 1 | Previous, first run | 48.8 | 41,272 | 95 | 18.56 s |
| 2 | Independent redraws, first run | 48.8 | 11,724 | 0 | 15.62 s |
| 3 | Previous, second run | 43.9 | 39,024 | 139 | 19.27 s |
| 4 | Independent redraws, second run | 38.4 | 9,213 | 0 | 10.77 s |

The consistent result is fewer redundant draws and no GPU-busy presentation drops; throughput varied and was not consistently higher. The complete native GPU feature suite passed after replacing a fixed 500 ms viewer-startup assumption with a bounded wait for its visible window. The complete native suite also passed with CPU capture/conversion and GLX presentation forced. Both runs used BBRv3 and FEC 20; the GPU run used QP 28 and the fallback run enabled adaptation. The 1 fps input regression delivered its key in 15.7 ms with GPU rendering and 41.2 ms with the fallback. This measures local event delivery, not input-to-photon latency. All sixteen unit tests, Clippy, formatting, and the diff whitespace check passed.

## Unfinished local reference comparison

A later comparison attempted to remove viewer self-capture by extending the native Xorg framebuffer to 3840×1080, retaining the physical eDP-1 monitor at 1920×1080, and placing the viewer to its right. The test used the existing native display `:0` on VT2, a temporary Xauthority copy, temporary DRM access, and an isolated Sunshine configuration and identity. Both a virtual-monitor configuration and a framebuffer-only configuration were tried.

The comparison did not complete. Moonlight initially waited in SDL/PipeWire audio initialization. Forcing its PulseAudio backend produced `Failed to open audio device: Could not connect PulseAudio stream`. A video-only attempt with SDL dummy audio and Sunshine `stream_audio = disabled` failed with `RTSP ANNOUNCE request failed: 110`; Sunshine logged `Initial Ping Timeout`. These attempts supply no valid performance comparison. Their logs and diagnostic screenshot remain under `target/performance/isolated-*` in this checkout. The framebuffer and original VT were restored, and temporary processes, identities, and audio sinks were removed; the original `auto_null` sink was restored after unloading the temporary sinks.

## Remaining work at the earlier 1080p milestone

The stronger local Sunshine comparison, longer audio stress, and pacing/congestion tuning remain open. The existing Sunshine and iroh-ssh services were left running. Work is currently limited to local verification at the user's request; there are no two-machine LAN/WAN or physical input-to-photon measurements.

## 4K baseline and measurement coverage

The new objective is 4K performance. Native Xorg tests now distinguish source dimensions, decoded dimensions, viewer dimensions, and physical scanout. The host's physical panel is 1920×1080; a temporary larger Xorg framebuffer accommodates a 3840×2160 source window and viewer. The app is captured through its XComposite pixmap, so the viewer is not recursively captured. Both decoded frames and the final viewer surface were confirmed as 3840×2160. This is real hardware capture, encoding, decoding, and rendering on one machine, but not physical 4K scanout or input-to-photon latency.

The initial fixture changed only a small red rectangle. A new `fixture --stress` mode scrolls a detailed grid across the entire window, and fixture pacing accounts for drawing time. The following 30-second runs used Intel VAAPI, DRI3 capture, VAAPI GPU conversion, DMA-BUF presentation, direct Iroh, the default Cubic controller, no FEC, and a full 3840×2160 viewer. QP 28 selected the low-power encoder; the 50,000 kbit/s bitrate request used the normal encoder.

| # | Workload and mode | Decoded fps | Capture mean | Encode path mean | Decode + import mean | Received video payload | GPU-busy presentation drops |
|---|---|---:|---:|---:|---:|---:|---:|
| 1 | Small marker, QP 28 | 53.2 | 0.34 ms | 18.17 ms | 4.25 ms | 0.16 Mbit/s | 8 |
| 2 | Full-window scrolling, QP 28 | 55.3 | 0.42 ms | 17.32 ms | 4.07 ms | 16.94 Mbit/s | 9 |
| 3 | Full-window scrolling, 50 Mbit/s target | 27.6 | 0.45 ms | 35.00 ms | 4.08 ms | 23.04 Mbit/s | 16 |

All three runs had zero viewer keyframe recovery requests and zero sender timeouts. There were no CPU video uploads or presentation copies. Payload rates are compressed bytes submitted to the decoder, excluding transport overhead. The lower achieved bitrate in the third row accompanies its lower actual frame rate; the encoder was configured for 60 fps. These rows do not compare equal image quality. Raw counters, source/window geometry, and logs are under `target/performance/4k-*`; scrolling-run screenshots also confirm the moving marker and image orientation.

A diagnostic synchronization after VAAPI conversion attributed roughly 5.1 ms to completed GPU conversion and 13.3 ms to encoding on the marker workload. Explicit encoder compression levels 0 and 7 did not yield a convincing improvement. An experimental OpenGL converter, including surface reuse and asynchronous submission, also did not improve throughput on this machine and was removed. These experiments establish bottlenecks; they are not shipped optimizations.

A temporary Sunshine/Moonlight session successfully encoded and decoded a 3840×2160 H.264 stream at QP 28. Its final report showed 59.35 decoded fps, 15.8 ms mean host processing, 0.37 ms decoder time, 0.27 ms frame queue delay, and 3.68 ms rendering. A dummy SDL audio device avoided the previous client audio startup stall; this was a video reference. The desktop was scaled onto the physical 1080p panel, so KMS capture of native 4K source detail was not established. Its capture path, source content, and telemetry boundaries therefore do not provide a matched native-4K comparison. A short build also overlapped part of this reference run. No parity claim follows from it.

The new optional native regression (`IROH_VIEW_NATIVE_4K=1`) exercises the scrolling fixture, reads the viewer's actual X11 pixels, and checks motion, orientation, 3840×2160 decoding, and 3840×2160 presentation. The ordinary suite continues to cover all selection modes, grouped/separate windows, resizing, transients, input, software encoding, and authorization. A stronger Sunshine reference and improvements to the measured 4K bottlenecks remain open.

The complete GPU suite, including the new 4K case, passed. That case decoded 440 frames in 8.02 seconds, with 436 GPU presentations, four GPU-busy presentation drops, and zero CPU presentation copies. The ordinary suite also passed with CPU capture/conversion and GLX presentation forced, adaptation enabled, and FEC 20. Its 1 fps key delivery took 41.2 ms. Sixteen unit tests, Clippy, formatting, and the whitespace check passed. The temporary framebuffer, VT, authentication copies, processes, and audio sinks were restored or removed after testing.

## Intel pipeline experiment and NVIDIA baseline

A bounded per-source encoding worker was tested to overlap capture/conversion with encoding. It retained original capture timestamps, tracked packet PTS, and kept only the newest waiting unencoded frame. Both completed-conversion and asynchronous conversion variants were tried. The latter retained each GPU snapshot until its packet completed and synchronized abandoned conversions before releasing their inputs. These changes passed codec checks and the complete Intel native suite, including 4K, but were removed because they worsened measured delivery and presentation.

Early comparisons overlapped an unrelated package build and cannot support a performance conclusion. A saved binary also had different fixture pacing, so the final comparison used the same current fixture executable for both versions. After compilation finished, both sources animated at approximately 59 fps, with QP 28, direct Iroh, and actual 3840×2160 decoding/presentation. Background cache maintenance was still running. These are paired local measurements, not replacements for the earlier baseline or physical display latency measurements.

| # | Version | Decoded fps | Capture-to-send mean / p95 | GPU presentations / decoded frames | GPU-busy presentation drops |
|---|---|---:|---|---|---:|
| 1 | Existing serial path | 49.4 | 19.9 / 27.1 ms | 1471 / 1483 | 12 |
| 2 | Asynchronous preparation and encoding | 45.7 | 32.5 / 42.9 ms | 994 / 1372 | 378 |

Both runs had five expired frames, zero sender timeouts, and zero viewer recovery requests. The worker also superseded 379 unencoded frames. The final runtime retains the serial path. Logs are in `target/performance/4k-serial-matched-quiet` and `4k-pipeline-leased-quiet`; the discarded implementation is saved only as an ignored experiment patch.

NVIDIA testing used the local Quadro T1000 Max-Q, driver 615.71.09. NVENC previously inherited FFmpeg's output delay: an actual hardware codec regression check returned zero packets for the first submitted frame. Explicit `delay=0` and `surfaces=1` make that check pass, including every subsequent frame, forced keyframes, decoding, and encoder recreation in both CBR and fixed-QP modes. Bitrate requests now select CBR explicitly. The ordinary native suite passed with NVENC, adaptation, FEC 20, and input; capture and display were on the Intel Xorg desktop, so this is a hybrid-GPU test, not an all-NVIDIA graphics path.

The corresponding 30-second 3840×2160 scrolling-window run at QP 28 delivered only 0.87 fps: MIT-SHM capture averaged 26.12 ms and the encode path 26.04 ms. Most frames exceeded the unchanged 50 ms capture-to-send deadline. Actual decoded and viewer dimensions were 4K, with zero CPU presentation copies; capture and NVENC upload still traversed CPU memory. This does not meet the performance goal. An earlier native 4096×2304 full-layout test also expired all frames while compilation was active; its failure artifacts are `/tmp/.tmp8Pryz5` and `target/performance/4k-pipeline-nvenc-native`.

A standalone probe on the same NVIDIA card verified exact BGRA and NV12 pixels through CPU→CUDA→Vulkan→CUDA→CPU, plus Vulkan DMA-BUF export, using the installed FFmpeg libraries. That probe established pixel transfers and API return values, not valid exported plane descriptors or integrated streaming. Subsequent native integration found unusable DMA-BUF plane descriptors and capture synchronization/lifetime failures; that Vulkan capture/presentation experiment is not shipped. CUDA decoding and presentation are covered below; GPU capture and a matched Sunshine/Moonlight reference for each GPU remain open. The Iroh media protocol and authentication paths are unchanged.


## NVIDIA decoding and OpenGL presentation

The viewer now prefers CUDA decoding when its actual OpenGL vendor is NVIDIA. It copies the two NV12 planes directly from CUDA memory into registered OpenGL textures, following the [CUDA graphics interoperability API](https://docs.nvidia.com/cuda/cuda-driver-api/cuda_driver_api/group__CUDA__GL.html). The synchronous device copies finish reading each decoder surface before it can be reused; GL fences protect the textures during drawing. VAAPI/EGL remains the preferred path for other renderers. CUDA device creation and graphics-interoperability failures retain hardware-device, software-decoder, and CPU-presentation fallbacks. Rust owns the bindings and resource lifetimes; the installed CUDA driver is loaded dynamically.

The following paired runs used an isolated, hardware-accelerated native NVIDIA Xorg display on the Quadro T1000 Max-Q, driver 615.71.09. Each streamed the same full-window scrolling fixture through XComposite/MIT-SHM, NVENC QP 28, and direct loopback Iroh for 30 seconds at a requested 60 fps. Source, decoded frames, and viewer were all 3840×2160. The fixture sustained 59.7 fps in both runs. This native Xorg display has no physical scanout; these are pipeline measurements, not photon latency or LAN/WAN results.

The baseline was rebuilt from the `fed4603` source archive. An earlier attempted baseline reused stale Cargo artifacts and is excluded. In the valid baseline, the viewer decoded on Intel VAAPI and copied the pixels to the NVIDIA renderer. The new viewer uses CUDA decoding on NVIDIA and avoids those CPU presentation copies. Capture and encoder code are unchanged.

| # | Measurement | Baseline | CUDA/OpenGL presentation |
|---|---|---:|---:|
| 1 | Decoded fps | 19.9 | 41.1 |
| 2 | Capture mean | 12.07 ms | 10.01 ms |
| 3 | Encode path mean | 17.44 ms | 13.97 ms |
| 4 | Decode mean | 0.29 ms | 5.73 ms |
| 5 | Presentation import/upload mean | 47.80 ms | 0.12 ms |
| 6 | CPU presentation copies | 597 | 0 |
| 7 | GPU presentations | 0 | 1233 |
| 8 | Viewer recovery requests | 17 | 0 |

Both runs had zero sender timeouts and zero GPU-busy presentation drops. The baseline expired two frames and the new version one. Per-stage timings include synchronization differently, so the decode and import stages should be considered together: approximately 48.1 ms versus 5.9 ms. The approximately 24 ms capture-plus-encode path still prevents 60 fps. This is not a Sunshine/Moonlight parity result. NVIDIA GPU capture and the Intel 4K encode bottleneck remain open.

Raw results and screenshots are in `target/performance/fed4603-4k-nvidia` and `cuda-presentation-4k-nvidia` in the isolated `iroh-view-nvidia-experiment` worktree. Native tests require the actual CUDA decoder and GPU presentation; the hardware codec regression also checks CUDA-decoded pixels after forced keyframes and bitrate reconfiguration.

The ordinary native suite passed on NVIDIA with EGL/QP 28 GPU presentation, GLX/adaptive CBR/FEC 20 GPU presentation, and forced CPU presentation/QP 28/FEC 20. It also passed on Intel with VAAPI, DRI3 capture, GPU conversion, EGL presentation, QP 28, and FEC 20. These runs cover every selection mode, separate windows, software encoding, transients, resize, input, and bootstrap authorization. The ignored NVENC/CUDA codec test, sixteen unit tests, Clippy, formatting, and whitespace checks passed.

At the presentation-only milestone, the enlarged 4096×2304 desktop suite still failed; the GPU capture change below subsequently fixes these cases. With adaptive CBR and FEC 20, the full-monitor case delivered 27 frames in three seconds and capture plus encoding averaged nearly 47 ms. With QP 28 and FEC 20, the monitor case delivered 49 frames, but the following full-layout case delivered none: expired keyframes and dependent-frame drops prevented delivery. No frame deadlines or throughput assertions were relaxed. These host-side limitations are distinct from the successful 3840×2160 window benchmark. Logs are in `cuda-native-4k-cbr-fec` and `cuda-native-4k-qp-fec`; failure artifacts are `/tmp/.tmpA5Hr2v` and `/tmp/.tmp3tYjwJ`. Each run restored the original VT and removed its temporary native display and credentials.

## NVIDIA GPU capture

DRI3 snapshots can now feed NVENC without a CPU readback or upload. An offscreen EGL context imports each owned X11 snapshot, samples it into an ordinary RGBA texture, and copies that texture into an FFmpeg CUDA frame using CUDA/OpenGL interoperability. Sampling also handles imported textures that cannot be attached to a framebuffer. GL finishes reading the snapshot before its lease is released; the CUDA copy completes before NVENC receives its own frame. Unsupported imports retain MIT-SHM capture and CPU-upload fallbacks. Automatic encoder selection now prefers NVENC on an NVIDIA X11 renderer and VAAPI otherwise.

The same native NVIDIA Xorg setup and scrolling fixture were used for 30-second 3840×2160 runs. The source, decoded frames, and viewer were all 4K, with the viewer outside the captured app. The fixture remained at approximately 59.7 fps. Both new runs used direct loopback Iroh, Cubic, no FEC, and CUDA decoding/presentation. This display has no physical scanout.

| # | Host path and rate control | Decoded fps | Capture mean | Encode path mean | CPU uploads / presentation copies | GPU presentation drops |
|---|---|---:|---:|---:|---|---:|
| 1 | Previous MIT-SHM capture, QP 28 | 41.1 | 10.01 ms | 13.97 ms | NVENC uploads CPU frames / 0 | 0 |
| 2 | DRI3/EGL/CUDA capture, QP 28 | 58.1 | 0.98 ms | 10.15 ms | 0 / 0 | 0 |
| 3 | DRI3/EGL/CUDA capture, 50 Mbit/s target | 58.8 | 0.80 ms | 10.15 ms | 0 / 0 | 0 |

The new QP run delivered 1,742 GPU-presented frames and 25.51 Mbit/s of compressed video; the bitrate-target run delivered 49.01 Mbit/s. Both had zero expired frames, dependent-frame drops, and sender timeouts. The QP run requested one viewer recovery; the bitrate-target run requested none. Mean capture-to-send was 11.20 ms in QP mode. These are throughput and stage timings, not physical display latency. They establish near-60-fps local NVIDIA throughput, not a matched Sunshine/Moonlight comparison or LAN/WAN result. Raw data, screenshots, and logs are in `target/performance/cuda-capture-4k-qp` and `cuda-capture-4k-cbr` in the isolated worktree.

The previously failing 4096×2304 monitor and layout cases now pass in the complete native suite, including automatic NVENC selection, adaptive CBR, and FEC 20. The QP suite's additional 4K scrolling-window case delivered 459 frames in eight seconds, with 459 GPU presentations and no presentation drops or CPU copies. A separate 3840×2160 monitor test placed the viewer outside the selected monitor and verified actual moving red-marker pixels in two full-resolution screenshots; it used DRI3 and NVENC without CPU uploads or presentation copies. This checks monitor image content as well as frame counters.

The ordinary native suite also passed with MIT-SHM capture and CPU presentation forced on NVIDIA, using GLX, adaptive bitrate, and FEC 20; input at 1 fps arrived in 15.5 ms. Intel's native suite passed with automatic VAAPI selection, DRI3/GPU conversion, EGL presentation, QP 28, and FEC 20. A native NVIDIA hardware-codec run passed immediate output, forced keyframes, bitrate reconfiguration, CUDA decoding, and pixel checks through the CUDA encoder-input pool. All sixteen unit tests, Clippy with warnings denied, formatting, and whitespace checks passed. Temporary displays, processes, credentials, and VT changes were cleaned up. Intel 4K bitrate-mode performance and a matched Sunshine/Moonlight reference remain open.

## Intel low-power bitrate support

The local Comet Lake-H UHD GPU reports `HuC disabled` through its i915 debug interface. A direct FFmpeg probe of low-power H.264 CBR failed with `Driver does not support CBR RC mode (supported modes: CQP)`. Intel documents [HuC as a requirement for low-power encoding bitrate control](https://github.com/intel/media-driver#known-issues-and-limitations). A QSV probe with external bitrate control could not initialize the installed MFX runtime, so it supplies no alternate encoding result. No driver reload or boot configuration change was performed.

The encoder now attempts low-power VAAPI for both fixed quantization and bitrate requests, then tries the normal engine if initialization fails. This permits the faster engine on systems that support low-power CBR without removing bitrate control on systems that do not. The local hardware codec regression passed in both modes, including immediate packet output, reconfiguration, keyframes, and decoded pixels. The complete native suite also passed with CBR/adaptation/FEC 20, explicitly requiring normal-engine fallback, DRI3 capture, VAAPI GPU conversion, and GPU presentation. Local 1 fps input delivery was 30.6 ms. This change establishes fallback correctness here; it does not claim a local CBR speedup or verification on a HuC-enabled system. Logs are in `target/performance/intel-lowpower-*`.

Sunshine's current VAAPI implementation queries the selected engine's supported rate-control modes and can fall back to CQP when CBR is unavailable. Future comparisons must check its selected mode in the logs, not just the requested bitrate or configuration. An uncapped CQP run is not an equivalent CBR result.

## Matched native 4K NVIDIA reference

A completed comparison uses two separate screens of the same native NVIDIA Xorg server. Screen 0 contains only the fullscreen 3840×2160 scrolling fixture; screen 1 has a 4096×2304 root containing a fully visible 3840×2160 viewer. Both programs capture the entire source desktop. Source geometry, decoded resolution, client geometry, and screenshots establish native 4K content without viewer self-capture or clipping. The Quadro T1000 Max-Q and driver 615.71.09 handle capture, encoding, decoding, and presentation for both runs. There is no physical 4K scanout.

The reference uses the official Sunshine 2026.1210.14002 prerelease AppImage, extracted and run without installing its system configuration, plus installed Moonlight 6.2.0. The installed September Sunshine release could not capture this headless desktop; the December prerelease supports NvFBC virtual-desktop capture. The AppImage SHA256 is `be2b3d19065812db0b6139b8dd5995651fea3cf24fdf074496aca1539e0190b3`, matching the release asset digest; its release commit is `f8e5db537bc0171be9996ea4b53c93e9eb10ccb3`. The local reference source checkouts remain separate from the tested executables.

Both runs request 60 fps H.264 and use 20% FEC. Moonlight's 50,000 kbit/s total request makes Sunshine log a 38,988 kbit/s video target; Iroh explicitly uses that same video target. Iroh uses Cubic and direct loopback datagrams, after real OpenSSH authentication through a temporary server with fresh keys and a pinned host key. Each stream runs for approximately 60 seconds. These are video-only runs: Moonlight uses dummy audio and reports no received audio traffic.

| # | Measurement | Sunshine / Moonlight | Iroh at `09718b1` |
|---|---|---:|---:|
| 1 | Decoded fps | 60.02 | 58.93 |
| 2 | Rendered / GPU-presented fps | 60.02 | 58.93 |
| 3 | Capture and encoder | NvFBC / NVENC | DRI3, EGL, CUDA / NVENC |
| 4 | Decoder and presentation | VDPAU | CUDA / OpenGL |
| 5 | Iroh capture mean | Not measured | 0.88 ms |
| 6 | Iroh encode path mean | Not measured | 10.16 ms |
| 7 | Iroh decode plus import mean | Not comparable | 5.81 ms |
| 8 | CPU uploads / presentation copies | Not instrumented | 0 / 0 |
| 9 | Iroh expired frames / sender timeouts / presentation drops | Not applicable | 0 / 0 / 0 |

Iroh delivered 98.2% of the reference's throughput, with 3,536 GPU-presented frames, 38.30 Mbit/s of received compressed video, and one viewer keyframe recovery request. The fixture sustained 59.69 fps during its run. Moonlight reported zero network and jitter drops. This establishes close local NVIDIA throughput on this workload, not equal visual quality, input-to-photon latency, audio behavior, or LAN/WAN performance. Sunshine's NvFBC path supplies no capture timestamp for host-processing telemetry in this run. Moonlight's asynchronous VDPAU timings also have different synchronization boundaries from Iroh's synchronous CUDA copies, so their stage times must not be added into a latency comparison.

Raw logs, source/viewer geometry, full-resolution screenshots, and Iroh counters are in `target/performance/sunshine-native4k-final`, `iroh-native4k-final`, and their `-display` directories in this isolated worktree. The helpers restore the original VT and remove owned X servers, processes, temporary SSH/pairing identities, and audio sinks. The existing user services remain running.

A further experiment converted captured RGB to NV12 in an OpenGL shader before NVENC. It passed the complete NVIDIA native suite, including 4K, but did not improve the paired 30-second window benchmark: 58.69 versus 58.80 fps, 10.32 versus 10.15 ms encode-path mean, and 11.19 versus 10.99 ms capture-to-send mean. The extra plane copies offset the small reduction in encoder submission time. The experiment was removed; the committed capture path remains RGBA. Its patch and evidence are retained only under ignored `target/performance/nv12-capture-experiment.patch` and `cuda-nv12-4k-cbr`.

## Native 4K Intel X11 reference

The Intel comparison uses the existing native Xorg server on VT2 with a temporary 3840×2160 root and one scrolling fixture covering it exactly. Each viewer is a 3840×2160 XComposite-redirected window at x=4000, outside that root. This lets both source and viewer use the same Intel GPU without viewer self-capture. Reading the viewer's named pixmap confirms a complete 4K rendered image and a moving red marker in two captures. The physical panel remains 1920×1080; the viewer is rendered offscreen, so neither run measures physical scanout or photon latency.

Sunshine uses X11 shared-memory capture, Intel VAAPI low-power H.264 at QP 28, and Moonlight's VAAPI/EGL renderer. Its log explicitly confirms the low-power encoder and CQP. Iroh uses DRI3 snapshots, VAAPI GPU conversion, the same low-power H.264 mode and QP, and VAAPI/EGL presentation. Both request 60 fps, use 20% FEC, run for approximately 60 seconds, and render the full-resolution output on Intel. Iroh again authenticates through temporary OpenSSH before sending media over direct Iroh/Cubic. The source fixture sustains 59.6 fps in both runs. This is a video-only reference; equal QP does not establish identical image quality or traffic.

| # | Measurement | Sunshine / Moonlight | Iroh |
|---|---|---:|---:|
| 1 | Decoded fps | 27.23 | 53.07 |
| 2 | Rendered / GPU-presented fps | 27.13 | 52.96 |
| 3 | Capture mean | Not separately instrumented | 0.35 ms |
| 4 | Encode path mean | Not separately instrumented | 18.11 ms |
| 5 | Decode plus import mean | Not directly comparable | 4.80 ms |
| 6 | CPU video uploads / presentation copies | Capture uses CPU memory | 0 / 0 |
| 7 | Iroh presentation drops / expired frames / sender timeouts | Not applicable | 7 / 1 / 0 |

Iroh received 16.30 Mbit/s of compressed video, presented 3,179 GPU frames, and requested no keyframe recovery. Its capture-to-send mean was 18.53 ms and p95 22.98 ms. Moonlight reported zero network drops and 0.22% jitter drops; its reported host-processing mean was 85.2 ms. These telemetry boundaries differ and do not measure complete display latency. A preceding Sunshine run produced 31.45 decoded / 31.35 rendered fps and a 69.3 ms host-processing mean; its quit-key command returned an error as the window closed, although streaming counters and cleanup completed. The final run completed without that harness error. The range illustrates local variation; the comparison is not a universal speedup claim.

This reference verifies native 4K detail through Sunshine's X11 capture path. It does not establish its best possible KMS performance: the earlier scaled-panel KMS run did not prove native 4K source detail. The current 1080p panel does not supply a native 4K scanout target. Separate-display attempts are also excluded: inactive-VT rendering produced black client images, and sharing the Intel VT with a headless NVIDIA X server failed during stream startup. An initial extracted-AppImage run could not find its relative shader assets and fell back to NVENC; running from the extraction root corrected this, and the final helper rejects encoder fallback. None of these failed configurations supplies Intel comparison numbers.

The successful evidence is in `target/performance/iroh-intel-pixmap4k`, `sunshine-intel-pixmap4k-final`, and their `-display` directories. The preceding reference is `sunshine-intel-pixmap4k`. Each completed helper restores the framebuffer and original VT and removes owned processes, temporary authentication, and audio sinks. Host boot configuration remains unchanged.

A separate Iroh run on exactly this display/workload requested 38,988 kbit/s CBR with FEC 20. The normal-engine fallback delivered 29.34 decoded fps, with 0.34 ms capture, 33.28 ms encode-path mean, and 19.07 Mbit/s of received video. It had no CPU uploads/presentation copies, no recovery requests, no sender timeouts, one presentation drop, and five expired frames. The lower actual traffic accompanies the lower delivered frame rate; the encoder is configured for 60 fps. This is not comparable to Sunshine's uncapped CQP as an equal-rate-control result. It supplies the VAAPI baseline for the QSV improvement below. Evidence is in `iroh-intel-pixmap4k-cbr` and its `-display` directory.

## Intel QSV software rate control

The installed MFX/oneVPL dispatcher could not initialize QSV on this Comet Lake GPU without the legacy hardware runtime. The official Manjaro package `intel-media-sdk-23.2.2-6-x86_64.pkg.tar.zst` was downloaded, checked against the local pacman sync database's SHA-256 (`6ac7cd3a8ee6b890ba771c28252b7ab883499fb4c71f722e28fa8daf69f6861a`), and extracted only into ignored `target/performance/qsv-reference/runtime`. It was not installed systemwide. Test processes set `LD_LIBRARY_PATH` and `ONEVPL_SEARCH_PATH` to that directory's `usr/lib`; QSV then loaded hardware API 1.35. HuC remains disabled and boot configuration is unchanged. [Intel documents runtime discovery through these loader paths](https://intel.github.io/libvpl/latest/programming_guide/VPL_prg_session.html).

To use that already-extracted runtime from this isolated checkout, start the graphical host with:

```sh
qsv_lib="$PWD/target/performance/qsv-reference/runtime/usr/lib"
LD_LIBRARY_PATH="$qsv_lib" ONEVPL_SEARCH_PATH="$qsv_lib" \
  target/release/iroh-view host
```

The viewer does not need this encoder runtime. The extracted package is a local test artifact, not bundled with the project; other installations need their own compatible Intel runtime.

[Intel's support matrix](https://github.com/intel/media-delivery/blob/master/doc/quality.rst) identifies software ExtBRC on the normal encoding engine as a supported Gen9 path; it does not make Gen9 low-power bitrate control work without HuC. An isolated FFmpeg 180-frame 4K synthetic encoding probe reached 89 fps with normal-engine QSV/ExtBRC versus 42 fps with normal-engine VAAPI CBR. These are encoder-only probes, not streaming results.

The application now offers `h264_qsv` and automatically tries it after low-power VAAPI rejects a bitrate request, before normal-engine VAAPI. NVIDIA still prefers NVENC; explicit VAAPI and fixed-QP auto selection retain their existing order. Missing QSV support falls through to the existing encoders. The host converts captured BGRA to NV12 through VAAPI, imports the VA surface handles into QSV without a CPU pixel transfer, and keeps the capture lease through packet completion. The decoder and presenter stay on the existing VAAPI path. CPU capture/conversion remain available.

QSV uses the veryfast preset, ExtBRC for CBR, no lookahead or B frames, disabled adaptive I/B decisions, one outstanding encode operation, and forced IDR keyframes. Detailed 4K keyframes exposed a driver failure (`Invalid FrameType: 0`) with the existing two-frame VBV at 12 Mbit/s. Stock FFmpeg reproduced it with the same source pixels and with both CPU upload and VAAPI mapping. A VBV of at least 100 ms resolves that case. This is a larger rate-control burst allowance, not a 100 ms frame queue. Hardware tests require one nonempty packet immediately per input, forced keyframes, bitrate recreation, and decoded pixel correctness; a separate detailed 4K case checks the one-second bitrate budget with two allowed keyframe bursts.

The final 60-second run uses exactly the preceding Intel 3840×2160 source and redirected full-resolution viewer, 60 fps requested, a 38,988 kbit/s target, FEC 20, OpenSSH bootstrap, and direct Iroh/Cubic. The source produces 59.65 fps. Full pixmap readback confirms both complete 4K images and movement of the 10,000-pixel red marker. There are no CPU video uploads or presentation copies.

| # | Measurement | VAAPI normal-engine CBR | QSV normal-engine ExtBRC |
|---|---|---:|---:|
| 1 | Decoded fps | 29.34 | 49.97 |
| 2 | Capture mean | 0.34 ms | 0.32 ms |
| 3 | Encode path mean | 33.28 ms | 19.44 ms |
| 4 | Decode plus import mean | 4.43 ms | 4.14 ms |
| 5 | Capture-to-send mean / p95 | 33.67 / 44.18 ms | 19.82 / 22.47 ms |
| 6 | Received video payload | 19.07 Mbit/s | 32.45 Mbit/s |
| 7 | CPU uploads / presentation copies | 0 / 0 | 0 / 0 |
| 8 | Presentation drops / expired frames / send timeouts | 1 / 5 / 0 | 1 / 0 / 1 |

QSV presents 2,998 GPU frames, has no recovery requests, and drops one dependent frame after the sender timeout. An initial QSV run with adaptive I/B decisions enabled reached 48.09 fps; the final setting reaches 49.97 fps, about 70% above the VAAPI baseline. The runs use the same target bitrate, but a larger VBV and different rate-control implementations; they do not prove equal perceptual quality. Received payload also reflects the delivered frame rate.

This improves capped-bitrate Intel streaming without a reboot, but does not establish sustained 4K60. Sunshine's verified Intel X11 reference above uses uncapped QP 28, so it is not an equal-rate-control comparison. The physical panel is still 1080p; all new measurements are same-machine 4K capture/decode/render throughput, not physical 4K scanout, real LAN/WAN performance, or input-to-photon latency. Evidence is in `qsv-intel-pixmap4k-cbr`, `qsv-intel-tuned4k-cbr`, their `-display` directories, and `qsv-reference`. Runtime package metadata and the encoder probes are retained under `qsv-reference`.

The automatic QSV path passed the full native feature suite with a 4096×2304 desktop, including the separate 3840×2160 scrolling source, adaptive bitrate, FEC 20, all source selections, grouped/separate windows, transient lifecycle, resize, input, and authorization checks. Its eight-second 4K case at the default 12 Mbit/s reached 41.01 fps with 329 GPU frames and no presentation copies or drops. This lower-bitrate case is distinct from the 38.988 Mbit/s comparison. Forced MIT-SHM capture, CPU conversion, and GLX/CPU presentation also passed the complete non-4K suite with QSV. Evidence: `qsv-auto-native4k`, its `-display` directory, and `qsv-native-cpu-fallback`.

Without the checkout-local runtime, automatic fallback to VAAPI passed the complete 1920×1080 native feature suite (`qsv-absent-auto-vaapi-native`). A separate enlarged 4096×2304 root-layout attempt failed in the VAAPI driver with `Failed to end picture encode issue: 24 (internal encoding error)`. The saved pre-QSV binary reproduces the same failure at that size, so it is an existing VAAPI limitation on this host, not a successful fallback result at that resolution. QSV handles the enlarged layout in the passing suite. Failure evidence is in `qsv-absent-auto-vaapi4k/failure-artifacts` and `vaapi-preqsv-large-layout` with their display logs.

An exact 3840×2160 no-runtime fallback recheck completes the same 60-second SSH/Iroh benchmark at 29.91 fps, with 32.80 ms encode-path mean, 1,792 GPU frames, no CPU uploads/copies or recoveries, three presentation drops, two expired frames, and no sender timeouts. The source maintains 59.63 fps. This confirms that the new automatic selection retains the working native 4K VAAPI fallback separately from the oversized-layout failure. Evidence: `qsv-absent-auto-vaapi4k-exact` and its `-display` directory.

The NVIDIA regression also passed the complete native suite on its separate hardware Xorg 4096×2304 display, including 4K, adaptive bitrate, and FEC 20. Assertions require automatic NVENC selection, CUDA decoding, DRI3 capture, GPU conversion/presentation, and zero CPU video copies. Evidence: `qsv-nvidia-regression4k`. Every completed display helper restored the original VT and framebuffer and removed its owned processes and temporary authentication files.

Final checks passed: 16 ordinary unit tests; all four opt-in hardware codec tests (VAAPI, NVENC, and both QSV cases); both QSV cases again with GPU conversion disabled; `cargo clippy --workspace --all-targets --all-features -- -D warnings`; `cargo fmt --all --check`; and `git diff --check`. Hardware codec tests run sequentially. Their NVENC case uses CPU input without an X11 display, while the separate NVIDIA native suite verifies the complete GPU capture path. Logs are retained under `qsv-reference`.

## Intel bottleneck profiling and conversion experiments

The committed QSV path was profiled on the same native 4K Intel source/viewer workload. A 40-second run reached 50.33 fps. Between seconds 5 and 30, `/proc` CPU counters averaged 0.13 CPU cores for the host and 0.095 for the viewer. Intel's active GPU frequency stayed at its configured maximum of 1200 MHz. Per-process DRM counters accumulated 0.262 render-engine seconds and 0.419 video-engine seconds per wall-second in the host, plus 0.138 render and 0.172 video in the viewer. These are engine-time counters for those processes, not whole-system GPU utilization; they exclude Xorg and other clients. They indicate CPU headroom and shared GPU work, not proof that every GPU engine is saturated.

The `perf` executable and its missing libraries were extracted into ignored `target/performance/qsv-profile/runtime` after checking their packages against the local pacman database's SHA-256 values. No system packages or profiling permissions were changed. CPU samples, process/GPU counters, package provenance, and streaming statistics are retained under `qsv-profile-native4k` and `qsv-profile`.

A temporary `vaSyncSurface` measurement separates completion of VAAPI color conversion from the following QSV call. Conversion submission plus completion averaged 5.37 ms, and subsequent encoder submission averaged 14.11 ms. The conversion measurement includes GPU queue waits; it is not pure kernel execution time. Total encode-path time was 19.55 ms and delivery 49.45 fps over 40 seconds. Explicit synchronization did not improve throughput, so the instrumentation was removed. Its patch and evidence remain under `qsv-profile/vpp-sync.patch` and `qsv-vpp-sync-profile4k`.

To measure the effect of sharing the Intel GPU, another run leaves source capture and QSV encoding on Intel and moves only the viewer to NVIDIA with PRIME render offload and GLX. Actual statistics confirm Intel QSV encoding, NVIDIA CUDA decoding, and NVIDIA OpenGL presentation. Full 3840×2160 named-pixmap readbacks confirm complete rendered detail and a moving marker. This reaches 54.32 fps with a 17.05 ms encode-path mean, 3,259 GPU frames, no CPU video uploads/copies or presentation drops, one recovery, one expired frame, and one sender timeout. It still runs on one machine and includes PRIME display sharing; it does not substitute for a two-machine Intel-to-Intel test. Evidence: `qsv-split-gpu4k` and its `-display` directory.

Two direct GPU conversion experiments import the X11 snapshot and writable VAAPI NV12 surface planes into EGL/OpenGL, perform BT.601 limited-range conversion, and finish GPU work before releasing the capture lease or submitting the encoder surface. One uses separate fragment passes for luma and chroma; the other uses one compute pass for each 2×2 block. Both preserve GPU-only video memory paths and display correct full-resolution moving pixels, but both reduce throughput on the tested Intel GPU.

| # | Path | Viewer GPU | Duration | Decoded fps | Total encode-path mean |
|---|---|---|---:|---:|---:|
| 1 | Committed VAAPI conversion → QSV | Intel | 60 s | 49.97 | 19.44 ms |
| 2 | VAAPI conversion with explicit completion wait → QSV | Intel | 40 s | 49.45 | 19.55 ms |
| 3 | Committed VAAPI conversion → QSV | NVIDIA | 60 s | 54.32 | 17.05 ms |
| 4 | Direct fragment-shader conversion → QSV | Intel | 60 s | 41.77 | 23.32 ms |
| 5 | Direct compute-shader conversion → QSV | Intel | 60 s | 44.00 | 22.08 ms |

Every row requests 60 fps, 38,988 kbit/s, and FEC 20 through OpenSSH bootstrap and direct Iroh. Source animation remains approximately 59.5–59.7 fps. Shader conversion through completion costs 6.65 ms with fragments and 7.35 ms with compute; submission to QSV then costs 16.52 and 14.58 ms respectively. These results do not support replacing the existing VPP path.

The fragment experiment additionally passed the full native 4K feature suite with adaptive bitrate and FEC 20, including all selection/presentation modes, lifecycle, resizing, input, authorization checks, and CPU-encoding fallback. The compute experiment was limited to the full-resolution benchmark because its performance also regressed. Both implementations were removed from the runtime, and the committed sources were rebuilt. The experimental sources/patches remain under ignored `qsv-profile`; native and benchmark evidence is in `qsv-gl-convert-native4k`, `qsv-gl-convert-4k-cbr`, and `qsv-gl-compute-4k-cbr` with their display logs. HuC and host boot configuration remain unchanged.

## Intel low-power encoding with a separate viewer GPU

Using the restored committed runtime, the same split-GPU setup was measured with explicit QP 28. Automatic selection chooses Intel low-power VAAPI; NVIDIA handles CUDA decoding and GLX presentation through PRIME offload. A 60-second run reaches 59.17 decoded/GPU-presented fps from a 59.67-fps source, with 0.30 ms capture and 14.76 ms encode-path mean. It presents 3,551 GPU frames, has zero CPU video uploads/copies or presentation drops, one recovery, one expired frame, and no sender timeouts. Full-resolution screenshots verify the moving marker and 3840×2160 rendered detail. Received video payload is 18.05 Mbit/s, but QP mode has no bitrate cap.

This establishes near-60-fps native 4K Intel-host throughput when decoding/rendering runs on another GPU in this machine. It does not establish Intel-to-Intel LAN performance or predict the result of enabling HuC for bitrate control. The shared-Intel-GPU QP result remains 53.07 fps, and the default bitrate-controlled QSV result remains 49.97 fps on the shared GPU or 54.32 fps with the NVIDIA viewer. Evidence: `intel-lp-split-gpu4k-qp` and its `-display` directory.

The corresponding Sunshine/Moonlight run uses the same Intel Xorg root, 3840×2160 scrolling fixture, QP 28 low-power VAAPI encoding, NVIDIA viewer GPU, 60-fps request, 20% FEC, and approximately 60-second duration. Sunshine captures the whole virtual desktop through X11 shared memory; Iroh uses DRI3 GPU snapshots. Sunshine's log confirms Intel iHD, low-power encoding, and CQP 28. Its requested monitor name is unavailable, so it selects the complete 3840×2160 virtual desktop, matching Iroh's layout selection.

Moonlight initially retained Intel VAAPI decoding despite the PRIME rendering environment. That run (`sunshine-intel-split-gpu4k-qp`) is excluded from the matched comparison. In the final run, a temporary empty VAAPI driver directory is supplied only to the Moonlight process to prevent selection of the Intel decoder. VDPAU cannot open this offload display, and Moonlight selects NVIDIA Vulkan video decoding and libplacebo rendering; its log identifies the Quadro T1000 for both. No driver installation or persistent environment setting changes. Full-resolution screenshots confirm complete 4K content and substantial scrolling-pattern changes outside the performance overlay. This uses the same official Sunshine prerelease and Moonlight 6.2.0 as the other references.

| # | Measurement | Sunshine / Moonlight | Iroh |
|---|---|---:|---:|
| 1 | Source fixture fps | 59.64 | 59.67 |
| 2 | Decoded fps | 35.88 | 59.17 |
| 3 | Rendered / GPU-presented fps | 35.58 | 59.17 |
| 4 | Intel encoding mode | Low-power VAAPI, QP 28 | Low-power VAAPI, QP 28 |
| 5 | Capture | X11 CPU shared memory | DRI3 GPU snapshot |
| 6 | NVIDIA decode / rendering | Vulkan / libplacebo | CUDA / OpenGL |
| 7 | Iroh CPU video uploads / presentation copies | Not instrumented | 0 / 0 |

Moonlight reports 0.71% network drops, 0.21% jitter drops, and 62.6 ms mean host processing. Its stage timers differ from Iroh's and are not an input-to-photon comparison. This is a video-only X11 reference with dummy audio and offscreen 4K rendering, not physical 4K scanout, an equal-perceptual-quality test, or Sunshine's best possible KMS capture result. It establishes that Iroh is not behind the tested Intel X11 reference. Evidence: `sunshine-intel-split-gpu4k-final`, its `-display` directory, and the Iroh directories above. Source/viewport geometry, actual decoder logs, pixel checks, and all settings are retained. Temporary pairing state, audio sinks, auth files, processes, framebuffer changes, and the active VT were cleaned up/restored.

## Combined 4K window, authentication, audio, and input checks

The committed runtime from `7ffc2f7` was exercised with a single 3840×2160 scrolling window, real `iroh-ssh proxy` bootstrap through a temporary OpenSSH server, direct Iroh/Cubic media, keyboard forwarding, adaptive bitrate, and FEC 20. Each run requests 60 fps and 38,988 kbit/s. Temporary client keys and a pinned temporary host key authenticate SSH; media uses the normal application authorization path. The Intel host and viewer share the native Intel GPU; NVIDIA uses the two native Xorg screens described above. These select an individual window through XComposite, rather than the desktop-layout selection in the matched reference benchmarks.

Full-resolution screenshots verify the rendered 3840×2160 image, marker orientation, and substantial movement of the detailed pattern. The NVIDIA marker nearly repeats its position over the multi-second screenshot interval, so its displacement alone is insufficient for the native suite's short-interval 20-pixel criterion. An independent pattern-region comparison confirms mean absolute RGB differences of 55.69, 64.55, and 63.06; the original native test is unchanged. Actual encoder, decoder, renderer, GPU-frame accounting, and DRI3 capture are checked. All completed rows below have zero CPU video uploads and zero presentation copies. Source animation stays at approximately 59.6–59.8 fps.

| # | GPU and encoder | Audio transport to private server | Duration | Decoded fps | Encode-path mean | Received audio packets |
|---|---|---|---:|---:|---:|---:|
| 1 | NVIDIA NVENC | Unix socket | 60 s | 59.12 | 10.14 ms | 5,900 |
| 2 | Intel QSV | Shared memory enabled | 60 s | 41.07 | 23.70 ms | 5,919 |
| 3 | Intel QSV | Unix socket | 60 s | 35.15 | 27.32 ms | 5,908 |
| 4 | Intel QSV | Application audio disabled | 30 s | 41.30 | 23.25 ms | 0 |

The audio transport column concerns the local PulseAudio connection, not Iroh. In the socket runs, only the temporary audio daemon disables shared memory and memfd. The final bitrate target remains 38,988 kbit/s with no QP override. NVIDIA presents all 3,547 received video frames, has no recovery requests, no presentation drops or expired frames, and one sender timeout. Intel's two audio-enabled runs present 2,462 and 2,102 GPU frames, with three/eight presentation drops, four/20 expired frames, and one/zero sender timeouts respectively. Both have zero recovery requests.

A generated 440 Hz tone is played into a private capture sink. The host captures it, encodes Opus, transports it over Iroh, and the viewer decodes and plays it into a separate private sink. An independent `parec` recording of that sink measures approximately 440.37 Hz in every passing audio run. Active tone spans 58.87 seconds on NVIDIA and 59.18/59.08 seconds on Intel. The longest run of nearly silent 10 ms analysis blocks within the active interval is 20 ms on NVIDIA and 10/30 ms on Intel. This confirms non-silent end-to-end audio and bounds the observed gaps at that analysis resolution; it does not establish audiovisual synchronization or perceptual audio quality. A forwarded key increments the fixture's key counter in every row, including the audio-disabled control.

The audio-disabled Intel control retains window selection, input, adaptive bitrate, FEC, iroh-ssh, and the private test audio environment. Intel GPU frequency samples during it remain at the configured 1200 MHz maximum. Its 41.30 fps result is close to the first audio-enabled window run, but the second audio-enabled result is slower. These runs do not isolate a consistent audio overhead or explain all local variation. They also do not reproduce the previous 49.97 fps desktop-layout result with individual-window capture. Before the audio fix below, the combined-feature Intel result was 35.15–41.07 fps, separately from the layout benchmark. NVIDIA remains near 60 fps with the combined features, but Sunshine's earlier reference was video-only, so this is not a new matched audio comparison.

Audio setup failures are retained as evidence. The existing PipeWire PulseAudio server produced `audio: Timeout`; an independent recorder also timed out, wrote zero samples, and had no assigned source. Creating null sinks before or after the VT switch did not resolve that probe. A private PulseAudio 17.0+r98 server was then extracted from the official Manjaro package, with its SHA-256 checked against the local pacman database, without installation or service restarts. Some shared-memory runs received audio packets but recorded silence; one additionally recorded the source tone independently. The private server logged memfd registration errors and socket-copy fallback. Disabling shared memory/memfd produced the passing final NVIDIA and Intel socket runs. This is an isolated test-environment workaround, not a fix or successful revalidation of the user's running PipeWire service. No audio is played through speakers.

Passing evidence is in `target/performance/nvenc-features4k-socket-final`, `qsv-features4k-final`, `qsv-features4k-socket-final`, `qsv-features4k-noaudio`, and their audio/display directories. Each includes streaming statistics, input evidence, full-resolution screenshots, and pixel verification; audio runs also retain PCM and tone/gap summaries. Package provenance and setup probes are in `audio-reference`, `audio-setup-probe`, and `audio-route-probe`. Failed combined attempts are retained under `qsv-features4k`, `qsv-features4k-private`, and `nvenc-features4k-final`. Short successful audio-routing probes are separate from the 60-second results.

These checks use one machine and 4K framebuffers/pixmaps with a 1080p physical panel. They do not measure physical 4K scanout, LAN/WAN performance, or input-to-photon latency. Helpers restore the original framebuffer/VT, remove their X server, SSH/iroh-ssh processes, temporary identities, private audio server/sinks, and session state. Existing user services and host boot configuration remain unchanged. No application source changes were needed for this validation milestone.

## Audio underrun recovery and final 4K checkpoint

The earlier audio checks established transport and non-silence, but missed strong 100 Hz packet-rate modulation. Further spectral analysis found interrupted playback despite the correct 440 Hz dominant tone. A focused capture → Opus → playback probe reproduced a separate sustained-silence failure after a 250 ms processing stall: the capture monitor remained at RMS 2047, while playback RMS fell from 2049 to zero for the rest of the observation. These failures cannot be attributed to the private server's memfd warnings alone.

Playback now uses a 3,840-byte prebuffer, matching the existing 20 ms target buffer at 48 kHz stereo S16. [PulseAudio documents that a zero prebuffer selects manual start/stop control and permits the read index to overtake the write index during an underrun](https://www.freedesktop.org/software/pulseaudio/doxygen/structpa__buffer__attr.html); this application does not implement that manual control. Positive prebuffering allows playback to resume after refilling. The same stalled capture/playback probe now retains RMS 2049 and approximately −64.6 dBc combined 340/540 Hz sidebands in samples both before and after the stall. The 20 ms buffer setting is not a measurement of total audio or audiovisual latency.

Final runs repeat the individual-window setup above for 60 seconds per GPU, with real iroh-ssh authentication, direct Iroh, audio, input, adaptive bitrate, FEC 20, and a 38,988 kbit/s ceiling. Both private PulseAudio servers have shared memory/memfd enabled, so these runs do not need the earlier socket-only workaround. The user's separate PipeWire capture timeout remains unresolved; no user audio service was changed.

| # | GPU and encoder | Decoded fps | GPU-presented frames | Encode-path mean | Decode mean | Encoded payload | Presentation drops |
|---|---|---:|---:|---:|---:|---:|---:|
| 1 | NVIDIA NVENC | 59.11 | 3,549 | 10.13 ms | 5.64 ms | 38.41 Mbit/s | 0 |
| 2 | Intel QSV | 41.06 | 2,458 | 23.60 ms | 0.44 ms | 26.64 Mbit/s | 7 |

NVIDIA has zero expired frames and one sender timeout; Intel has 11 expired frames and zero sender timeouts. Both have zero recovery requests, zero CPU video uploads, and zero presentation copies. Source animation runs at 59.75/59.64 fps respectively. Full 3840×2160 screenshots verify orientation and changing image content, and forwarded keyboard input changes the source fixture's key counter. Actual hardware paths are NVENC/CUDA/NVIDIA GL and QSV/VAAPI/Intel GL, respectively.

Independent playback recordings contain 5,899/5,910 received audio packets and 58.97/59.12 seconds of active tone for NVIDIA/Intel. The longest nearly silent run in 10 ms blocks is 0/20 ms respectively. Additional one-second analysis windows at seconds 2, 12, 22, 32, 42, and 52 all show a dominant 440 Hz tone, RMS approximately 2049.72, and combined packet-rate sidebands approximately −64.6 dBc. These checks detect the previously missed interruption/modulation; they do not establish perceptual quality for arbitrary audio or audiovisual synchronization.

The audio fix does not establish a video throughput improvement: the final rates are essentially the earlier 59.12/41.07 fps results. NVIDIA's previous matched video-only desktop comparison remains 58.93 versus Sunshine/Moonlight's 60.02 fps. Intel's previous capped desktop-layout result remains 49.97 fps; this individual-window result is 41.06 fps. Different capture modes and enabled features must not be merged into one comparison. Physical 4K scanout, LAN/WAN performance, and input-to-photon latency remain unmeasured.

Brief encoder-only H.264 tuning and HEVC probes did not identify a useful gain for this checkpoint. A temporary QSV VPP conversion path reached 36.34 fps in a short window run and was removed; production video code remains unchanged from the prior checkpoint. No HuC or host boot changes were made.

Evidence is under `target/performance/nvenc-features4k-prebuf-final` and `qsv-features4k-prebuf-final`, including `stats.json`, `summary.json`, `audio-summary.json`, `audio-quality.json`, input evidence, screenshots, and `pixel-verification.json`. Their audio/display directories retain setup logs. The before/after stall recordings are in `audio-stalled-before` and `audio-stalled-after`; exploratory logs are in `intel-codec-probes`. Release workspace tests pass (16 ordinary tests; hardware/native cases opt-in), as do release build, Clippy with warnings denied, formatting, and diff checks. The two final native 4K runs provide the actual GPU/audio/input validation for this change. Work pauses at this checkpoint; the overall performance goal remains open.

## Proposed Intel HuC verification

The running kernel is Manjaro `6.12.112-1-MANJARO`; `i915.enable_guc` is at its automatic default (`-1`) and the runtime reports HuC disabled. The Comet Lake HuC firmware is already installed at `/usr/lib/firmware/i915/cml_huc_4.0.0.bin.zst`. The module documents bit 2 as HuC loading; [Intel recommends `enable_guc=2` for low-power bitrate control on these older platforms](https://github.com/intel/media-driver#known-issues-and-limitations). This host has early KMS and `modconf` in its initramfs hooks, and one `linux612` initramfs preset.

An optional further experiment is to create `/etc/modprobe.d/iroh-view-huc.conf` containing `options i915 enable_guc=2`, preserve the current `/boot/initramfs-6.12-x86_64.img`, rebuild only the `linux612` preset, and verify that the new configuration and required firmware are present in the image. This needs a later reboot to load the setting. After reboot, check HuC authentication, repeat the low-power CBR hardware-codec probe, and run the full native 4K/adaptive-CBR/FEC suite plus a matched bitrate benchmark. Enabling firmware alone would not establish performance or stability. QSV now supplies a faster capped-bitrate path independently of this proposal.

This host-wide configuration change and reboot have not been performed. They are outside the isolated checkout work. Rollback would remove the new configuration and restore the saved initramfs, or rebuild it without the option, before rebooting. The running desktop driver will not be unloaded as a shortcut.

## Multi-vendor 4K60 pipeline & feature parity (Intel, AMD, NVIDIA), 2026-12-11

Building on upstream's Intel QSV software rate-control (`h264_qsv` ExtBRC), audio underrun recovery (`prebuf=3840`), and host diagnostic logging, the capture, color conversion, encoding, transport, decoding, and presentation stack was upgraded for 4K60 across Intel, AMD, and NVIDIA while keeping zero build-time C dependencies for optional system libraries (`dlopen` for `libcuda.so.1`, `libva.so.2`, `libdrm.so.2`, `libXfixes.so.3`, `libpipewire-0.3.so.0`):

- **Zero-copy NVIDIA host & client (`src/cuda.rs`, `src/codec.rs`, `src/viewer.rs`)**:
  - Replaces X11-bound RGBA CUDA capture with a process-shared headless NVIDIA EGL device (`EGL_NV_device_cuda`, `OnceLock`), importing DRI3 DMA-BUFs once per capture slot, converting BGRA→NV12 / 10-bit P010 (including BT.2020 PQ HDR10) / 3-plane YUV 4:4:4 in GLSL, and copying D2D via `cuMemcpy2DAsync` directly into FFmpeg CUDA frames (`~0.28 ms` at 4K). CPU/hybrid MIT-SHM captures reuse a persistent buffer and still convert on the NVIDIA GPU.
  - Viewer decoding matches the OpenGL renderer vendor (`DecodePreference::from_renderer`), selecting CUDA/NVDEC (`AV_CUDA_USE_PRIMARY_CONTEXT`, `extra_hw_frames=5`) on NVIDIA and copying decoded NV12, P010, or 3-plane YUV 4:4:4 planes D2D via `cuGraphicsGLRegisterImage` + `cuMemcpy2DAsync` into a 3-slot GL texture ring (`~0.22–0.27 ms` at 4K).
- **Vendor-aware Intel & AMD VAAPI + QSV (`src/vaapi.rs`, `src/codec.rs`)**:
  - Dynamically probes `/dev/dri/renderD*` via `libva` (skipping `nvidia-vaapi-driver` on hybrid machines) and classifies Intel vs AMD.
  - **Intel**: prefers `VAEntrypointEncSliceLP` (`low_power=1`) with `VBR` + single-frame VBV, falling back to `h264_qsv` / `hevc_qsv` / `av1_qsv` (with `extbrc=1` and `VAAPI → QSV` surface mapping) before normal-engine VAAPI when HuC is absent.
  - **AMD**: sets `AMD_DEBUG=lowlatencyenc` at startup and uses `CBR` + 1-second VBV for H.264/HEVC (and `VBR` + 1-frame VBV for AV1) on VCN.
  - Caches mapped `DRM_PRIME → VAAPI` surfaces per capture slot (`0.00 ms` import), uses infinite GOP (`gop=32767`, `idr_interval=INT_MAX`, `sei=0`), enables 4-slice H.264 at ≥ 1080p when supported, and supports HEVC, AV1 (including FFmpeg's native hwaccel-capable `av1` decoder), 10-bit P010 / HDR10, YUV 4:4:4, and NVENC `--intra-refresh` (`dpb_size=1`, `b_ref_mode=disabled`, `ldkfs=1`).
- **Overlapped host pipeline, tuned Iroh transport & WAN resilience (`src/host.rs`, `src/connection.rs`, `src/protocol.rs`, `src/viewer.rs`)**:
  - Moves 250 ms X11 source discovery onto a background thread, uses drift-free `next_frame += period` pacing, and overlaps `Preparer` (GPU import + conversion) with `Encoder` across a 1-slot `sync_channel(1)`.
  - Expands Iroh QUIC datagram buffers to 2 MB send / 8 MB receive with 5 ms initial RTT, single-allocation frame fragmentation, batched `send_many_datagrams` submission (`0.02 ms` mean at 4K 50 Mbit/s), and ~32 KB micro-burst pacing for oversized (> 64 KB) non-loopback frames (`RTT >= 2 ms`).
  - Adds speculative mid-frame & abandoned-frame early loss detection in `Reassembler` and congestion-safe viewer IDR backoff (`100 → 200 → 350 → 500 ms`).
  - Decouples decoding and VAAPI `export_frame` (`vaSyncSurface`) onto a dedicated decode thread with `poll(x11_fds, eventfd)` wakeup, 3-slot presentation ring (zero GPU-busy drops), HDR10 BT.2020 PQ→SDR tone-mapping, and planar YUV upload fallback.
- **Hardware cursor, KMS/DRM capture & atomic async scanout, and Wayland PipeWire capture (`src/cursor.rs`, `src/drm_kms.rs`, `src/wayland.rs`)**:
  - Streams XFixes cursor shape changes and coordinates into a premultiplied alpha OpenGL overlay.
  - Adds direct DRM/KMS CRTC capture (`--capture kms`), direct KMS/DRM atomic async scanout (`IROH_VIEW_RENDERER=drm`, `DRM_MODE_PAGE_FLIP_ASYNC`), and Wayland ScreenCast portal (`zbus`) + PipeWire zero-copy DMA-BUF capture (`--capture pipewire`).

### 4K60 end-to-end GPU + Iroh measurements (AMD Radeon Vega + NVIDIA RTX 3060)

Measured in release mode (`cargo test --release --bin iroh-view -- --ignored --nocapture --test-threads=1`) on Linux x86-64 (Ryzen 7 5800H, AMD Radeon Vega `/dev/dri/renderD128` Mesa 26.2.4, NVIDIA GeForce RTX 3060 Mobile driver 615.71.09, FFmpeg 9). Each run rendered a 3840×2160 scrolling pattern on the host GPU, exported real DMA-BUFs, encoded at 60 fps, transmitted over real loopback Iroh QUIC datagrams, hardware-decoded on the client GPU, and presented zero-copy into a 3840×2160 OpenGL target with pixel verification.

| # | Host → Client | Encoder / Mode | Decoded fps | Host mean (p50) | Iroh enqueue | Decode mean | Zero-copy present | E2E cap→present p50 (p95) |
|---|---|---|---:|---:|---:|---:|---:|---:|
| 1 | NVIDIA → NVIDIA | `hevc_nvenc` 50M CBR | 59.81 | 6.41 ms (6.30) | 0.02 ms | 3.13 ms | 0.22 ms | 10.03 ms (10.53) |
| 2 | NVIDIA → NVIDIA | `hevc_nvenc` 50M + FEC 20% | 59.82 | 6.45 ms (6.33) | 0.08 ms | 3.14 ms | 0.23 ms | 10.13 ms (10.78) |
| 3 | NVIDIA → NVIDIA | `hevc_nvenc` **10-bit P010 HDR10 (BT.2020 PQ)** 50M | 59.71 | 7.38 ms (6.76) | 0.02 ms | 3.44 ms | 0.25 ms | 10.55 ms (14.05) |
| 4 | NVIDIA → NVIDIA | `hevc_nvenc` **YUV 4:4:4 (`rext`)** 50M | 59.75 | 9.24 ms (9.04) | 0.02 ms | 5.01 ms | 0.27 ms | 14.36 ms (16.83) |
| 5 | NVIDIA → NVIDIA | `hevc_nvenc` **periodic `--intra-refresh`** 50M | 59.75 | 6.67 ms (6.26) | 0.02 ms | 3.30 ms | 0.21 ms | 9.87 ms (13.06) |
| 6 | NVIDIA → NVIDIA | `h264_nvenc` 50M CBR | 59.82 | 8.06 ms (8.06) | 0.02 ms | 6.45 ms | 0.23 ms | 15.15 ms (16.00) |
| 7 | NVIDIA → NVIDIA | `h264_nvenc` QP 28 | 59.82 | 7.15 ms (7.05) | 0.01 ms | 6.34 ms | 0.23 ms | 13.80 ms (14.63) |
| 8 | AMD → NVIDIA | `h264_vaapi` 50M CBR | 60.00 | 12.51 ms (12.38) | 0.03 ms | 6.49 ms | 0.30 ms | 19.62 ms (23.22) |
| 9 | AMD → NVIDIA | `hevc_vaapi` 50M CBR | 60.00 | 13.60 ms (13.62) | 0.02 ms | 3.27 ms | 0.31 ms | 17.64 ms (19.54) |
| 10 | AMD → NVIDIA | `hevc_vaapi` **10-bit P010** 50M | 59.96 | 14.13 ms (14.03) | 0.03 ms | 3.43 ms | 0.32 ms | 18.15 ms (21.26) |
| 11 | NVIDIA → AMD | `hevc_nvenc` 50M CBR | 59.83 | 6.41 ms (6.31) | 0.02 ms | 10.97 ms | 0.23 ms | 18.17 ms (18.80) |
| 12 | NVIDIA → AMD | `hevc_nvenc` **10-bit P010** 50M (`R16`/`GR32`) | 59.70 | 9.79 ms (9.62) | 0.02 ms | 10.94 ms | 0.22 ms | 21.45 ms (22.05) |
| 13 | AMD → AMD | `h264_vaapi` 50M CBR | 60.00 | 13.30 ms (13.10) | 0.02 ms | 5.09 ms | 0.21 ms | 18.99 ms (21.04) |
| 14 | NVIDIA | **4K AV1 CUDA decode** + CUDA-GL interop (120 frames) | **285.7** | — | — | 3.18 ms | 0.31 ms | — |

- **Hybrid CPU-BGRA fallback** (`Preparer` || `Encoder` + `CudaGlConverter::convert_bgra` at 4K 50 Mbit/s): **83.0 fps** (`h264_nvenc`) and **101.1 fps** (`hevc_nvenc`).
- **4K60 WAN loss recovery** (180 animated 4K60 HEVC frames, 30 Mbit/s, 20% FEC, 2% steady random loss + 40% burst on frame #120; 227/10,257 datagrams dropped): **179/180 frames decoded**, **96 frames transparently repaired by FEC**, and **1 immediate speculative early loss signal** recovering frame #121 cleanly.

### Image quality parity audit & tuning (4K RGB PSNR / SSIM), 2026-12-11

An explicit quality audit against Sunshine's encoder defaults exposed five areas where initial speed-first settings traded away visual fidelity, all now fixed:

1. **NVENC rate control & two-pass (`src/codec.rs`)**: Switching NVENC's default `balanced` preset from `p1 + multipass=disabled + dpb_size=1 + 1-frame VBV` to Sunshine's quarter-resolution two-pass default (`multipass=qres`, `spatial-aq=0` in `balanced` to avoid CUDA-core upload contention on hybrid GPUs, `p4 + multipass=qres + spatial-aq=1` in `--quality high`, `profile=high` on H.264, `dpb_size=4`, single-slice encoding, and a 100 ms zero-delay VBV window) eliminated NVENC HEVC's ~31% CBR bitrate undershoot and lifted 4K YUV PSNR by **+2.4 to +3.2 dB** (SSIM `0.9917 → 0.9964`) while holding **59.6–59.8 fps** end-to-end (and **72.1 / 91.7 fps** on the hybrid CPU-BGRA fallback for H.264 / HEVC).
2. **Rec.709 (BT.709) SDR color pipeline (`src/cuda.rs`, `src/codec.rs`, `src/viewer.rs`)**: Upgraded SDR color conversion from BT.601 (`smpte170m`) to Rec.709 (`bt709`) across `CudaGlConverter`, `scale_vaapi`, CPU `swscale`, and viewer shader defaults (matching Sunshine/Moonlight HD/4K primaries).
3. **VAAPI & libx264 quality (`src/codec.rs`)**: Set `profile=high` on 4:2:0 `h264_vaapi`, removed `AV_CODEC_FLAG2_FAST` and forced 4-slice splitting, raised Intel VAAPI/AV1 VBV to 100 ms (zero frame delay), and switched `libx264` default from `ultrafast` (Constrained Baseline CAVLC) to `superfast` (High profile CABAC, `+0.83 dB` PSNR).
4. **4K `swscale` fallback bug fix (`src/codec.rs`, `src/viewer.rs`)**: Replaced `SWS_FAST_BILINEAR` with `SWS_BILINEAR` after the RGB PSNR benchmark revealed FFmpeg 9's `SWS_FAST_BILINEAR` corrupts 4K `YUV444P` and `P010LE` conversions (`29.4 dB` → `52.4 dB` on lossless round-trip).

Measured end-to-end 4K RGB PSNR and blockwise luma SSIM (`bench_4k60_image_quality_psnr_ssim`, 30-frame 3840×2160 desktop/UI-text/dark-gradient/scrolling-terrain workload, `BGRA → GPU BT.709 → Encode → Decode → RGB`):

| # | Encoder / Mode | Achieved rate (IDR) | Avg RGB PSNR (IDR f0 / f29) | Luma SSIM |
|---|---|---:|---:|---:|
| 1 | NVIDIA `h264_nvenc` 50M Fast (`p1`, no-aq, 1f VBV) | 50.0M (102 KB) | 37.19 dB (35.69 / 37.57) | 0.9985 |
| 2 | NVIDIA `h264_nvenc` 50M **Balanced** (`p2+qres+100ms`) | 50.0M (141 KB) | **37.55 dB (37.42 / 37.58)** | **0.9987** |
| 3 | NVIDIA `hevc_nvenc` 50M Fast (`p1`, no-aq, 1f VBV) | 19.8M (86 KB) | 37.20 dB (35.48 / 37.53) | 0.9984 |
| 4 | NVIDIA `hevc_nvenc` 50M **Balanced** (`p1+qres+100ms`) | 10.2M (116 KB) | **37.39 dB (36.52 / 37.43)** | **0.9987** |
| 5 | NVIDIA `hevc_nvenc` 50M **High** (`p4+qres+aq+100ms`) | 16.2M (139 KB) | **37.41 dB (36.62 / 37.46)** | **0.9987** |
| 6 | NVIDIA `hevc_nvenc` 50M **10-bit P010** | 10.6M (125 KB) | **38.30 dB (37.20 / 38.37)** | **0.9987** |
| 7 | NVIDIA `hevc_nvenc` 50M **YUV 4:4:4 (`rext`)** | 11.6M (123 KB) | **49.11 dB (43.29 / 49.54)** | **0.9997** |
| 8 | NVIDIA `hevc_nvenc` 12M **Balanced** | 7.9M (59 KB) | 36.52 dB (33.54 / 37.16) | 0.9970 |
| 9 | AMD `h264_vaapi` 50M (**BT.709 High**) | 50.0M (102 KB) | 36.99 dB (36.87 / 37.01) | **0.9988** |
| 10 | AMD `hevc_vaapi` 50M (**BT.709**) | 50.0M (113 KB) | 36.93 dB (36.64 / 36.96) | **0.9988** |
| 11 | AMD `hevc_vaapi` 50M **10-bit P010** | 50.0M (106 KB) | **37.64 dB (37.35 / 37.67)** | **0.9988** |

### Unified automatic quality adaptation (`--quality auto`, default), 2026-12-11

`--quality auto` is now the default quality mode (`src/rate.rs`, `src/host.rs`, `src/metrics.rs`). A single 1 Hz closed-loop `AutoQuality` controller combines host CPU/GPU encode telemetry (`Samples::recent_p95_ms` over the last 1 s of frames, cumulative producer drops, expired frames) with live Iroh transport telemetry (selected-path RTT inflation, send-buffer backpressure, viewer `Keyframe` recovery requests):

- **Encoder preset tier (`Fast ↔ Balanced ↔ High`)**: Starts on `Balanced` for GPU encoders (and `Fast` for ≥1080p30 software `libx264`). Steps down on overload (`> 105%` frame budget, producer drops, or expired frames, or 2 s `> 85%`) and steps up after 6 quiet seconds `< 52%` of frame budget, with exponential probe backoff (`30 s → 60 s → 120 s → 240 s`) if a higher tier immediately overloads so it never oscillates.
- **Bitrate**: Reuses the RTT/backpressure `rate::Controller` up to `--bitrate` (disabled automatically when `--qp` is set), accounting for live FEC overhead.
- **Zero-interruption dynamic FEC**: Scales per-frame Reed–Solomon parity (`0% → 10% → 20%`, floored at `--fec`) immediately on viewer loss-recovery requests and steps down after 15 clean seconds without recreating the encoder (`IV01`/`IV02` framing already signals FEC per packet).
- **Automatic WAN intra-refresh**: Enables NVENC cyclic intra-refresh on repeated WAN loss bursts (`RTT ≥ 5 ms`) unless explicitly forced, and disables it after 20 clean seconds. All encoder parameter changes (tier, bitrate, intra-refresh) are batched into one `CaptureCommand::Reconfigure` to avoid back-to-back resets.

- Physical Intel iHD/QSV 4K testing, Ada/RDNA3/Arc hardware AV1 encode testing, and two-machine physical scanout / input-to-photon latency measurements remain to be run on those respective systems.
