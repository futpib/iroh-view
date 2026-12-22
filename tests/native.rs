#![cfg(unix)]

use serde_json::Value;
use std::{
    fs::{self, File},
    process::{Child, Command},
    sync::Mutex,
    thread::sleep,
    time::{Duration, Instant},
};

static NATIVE_DISPLAY: Mutex<()> = Mutex::new(());

struct Process(Child);
struct TestDirectory(Option<tempfile::TempDir>);
impl TestDirectory {
    fn path(&self) -> &std::path::Path {
        self.0.as_ref().unwrap().path()
    }
}
impl Drop for TestDirectory {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "native failure artifacts: {}",
                self.0.take().unwrap().keep().display()
            );
        }
    }
}
struct SessionFiles(std::path::PathBuf);
impl Drop for SessionFiles {
    fn drop(&mut self) {
        for extension in ["lock", "sock", "json"] {
            let _ = fs::remove_file(self.0.with_extension(extension));
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        unsafe {
            libc::kill(self.0.id() as i32, libc::SIGINT);
        }
        for _ in 0..50 {
            if self.0.try_wait().unwrap().is_some() {
                return;
            }
            sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_iroh-view"))
}
fn wait_file(path: &std::path::Path) -> Value {
    let start = Instant::now();
    loop {
        if let Ok(bytes) = fs::read(path)
            && let Ok(value) = serde_json::from_slice(&bytes)
        {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {}",
            path.display()
        );
        sleep(Duration::from_millis(50));
    }
}
fn spawn(command: &mut Command, log: &std::path::Path) -> Process {
    let file = File::create(log).unwrap();
    Process(
        command
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap(),
    )
}
fn profile(command: &mut Command) -> &mut Command {
    if let Ok(encoder) = std::env::var("IROH_VIEW_NATIVE_ENCODER")
        && !command.get_args().any(|arg| arg == "--encoder")
    {
        command.args(["--encoder", &encoder]);
    }
    if let Ok(qp) = std::env::var("IROH_VIEW_NATIVE_QP") {
        command.args(["--qp", &qp]);
    }
    if std::env::var_os("IROH_VIEW_NATIVE_ADAPTIVE").is_some() {
        command.arg("--adaptive-bitrate");
    }
    if let Ok(fec) = std::env::var("IROH_VIEW_NATIVE_FEC") {
        command.args(["--fec", &fec]);
    }
    command
}
fn assert_video(stats: &Value, tracks: usize) {
    if let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_DECODER") {
        assert_eq!(stats["decoder"], expected);
    }
    if let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_CONGESTION") {
        for timing in stats["host_timing"].as_array().unwrap() {
            assert_eq!(timing["congestion"], expected);
        }
    }
    if let Ok(qp) = std::env::var("IROH_VIEW_NATIVE_QP") {
        for timing in stats["host_timing"].as_array().unwrap() {
            assert_eq!(timing["qp"], qp.parse::<u8>().unwrap());
        }
    }
    if let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_LOW_POWER") {
        for timing in stats["host_timing"].as_array().unwrap() {
            let source = timing["source"].as_u64().unwrap().to_string();
            if matches!(
                stats["encoders"][&source].as_str(),
                Some("h264_vaapi" | "h264_qsv")
            ) {
                assert_eq!(timing["low_power"], expected == "1");
            }
        }
    }
    if let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_GPU_CAPTURE") {
        for timing in stats["host_timing"].as_array().unwrap() {
            let source = timing["source"].as_u64().unwrap().to_string();
            if matches!(
                stats["encoders"][&source].as_str(),
                Some("h264_vaapi" | "h264_nvenc" | "h264_qsv")
            ) {
                assert_eq!(
                    timing["capture_backend"].as_str().unwrap().contains("DRI3"),
                    expected == "1",
                    "unexpected capture path: {stats}"
                );
                if expected == "1" {
                    assert_eq!(
                        timing["hw_upload"]["count"], 0,
                        "GPU capture was uploaded again"
                    );
                    assert!(timing["hw_import"]["count"].as_u64().unwrap() > 40);
                }
            }
        }
    }
    if let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_GPU_CONVERT") {
        for timing in stats["host_timing"].as_array().unwrap() {
            let source = timing["source"].as_u64().unwrap().to_string();
            if matches!(
                stats["encoders"][&source].as_str(),
                Some("h264_vaapi" | "h264_nvenc" | "h264_qsv")
            ) {
                assert_eq!(
                    timing["gpu_conversion"],
                    expected == "1",
                    "unexpected encoder conversion path: {stats}"
                );
            }
        }
    }
    if let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_GPU_IMPORT") {
        let gpu = stats["gpu_frames"].as_u64().unwrap();
        let copied = stats["copied_frames"].as_u64().unwrap();
        if expected == "1" {
            assert!(
                gpu > 40 && copied == 0,
                "DMA-BUF path was not used: {stats}"
            );
        } else {
            assert!(
                copied > 40 && gpu == 0,
                "copy fallback was not used: {stats}"
            );
        }
    }
    assert!(
        stats["frames"].as_u64().unwrap() > 40,
        "no sustained video: {stats}"
    );
    assert!(
        stats["rendered"].as_u64().unwrap() > 20,
        "no presentation: {stats}"
    );
    assert_eq!(stats["active_sources"], tracks);
    let renderer = stats["renderer"].as_str().unwrap().to_lowercase();
    assert!(
        !renderer.contains("llvmpipe") && !renderer.contains("softpipe"),
        "native GPU required: {renderer}"
    );
}

fn viewer_window() -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found = Command::new("xdotool")
            .args(["search", "--onlyvisible", "--class", "^IrohView$"])
            .output()
            .unwrap();
        if let Some(window) = String::from_utf8(found.stdout).unwrap().lines().next() {
            return window.to_owned();
        }
        assert!(Instant::now() < deadline, "viewer window did not appear");
        sleep(Duration::from_millis(20));
    }
}

fn red_marker_position() -> (f64, f64) {
    red_marker_position_at_size(640.0, 360.0)
}

fn red_marker_position_at_size(width: f64, height: f64) -> (f64, f64) {
    use x11_dl::xlib;
    let window: u64 = viewer_window().parse().unwrap();
    let x = xlib::Xlib::open().unwrap();
    unsafe {
        let display = (x.XOpenDisplay)(std::ptr::null());
        assert!(!display.is_null());
        let mut attributes: xlib::XWindowAttributes = std::mem::zeroed();
        assert_ne!(
            (x.XGetWindowAttributes)(display, window, &mut attributes),
            0
        );
        let image = (x.XGetImage)(
            display,
            window,
            0,
            0,
            attributes.width as u32,
            attributes.height as u32,
            !0,
            xlib::ZPixmap,
        );
        assert!(!image.is_null());
        assert_eq!((*image).bits_per_pixel, 32);
        let data = std::slice::from_raw_parts(
            (*image).data.cast::<u8>(),
            (*image).bytes_per_line as usize * attributes.height as usize,
        );
        let (mut count, mut sum_x, mut sum_y) = (0u64, 0u64, 0u64);
        for row in 0..attributes.height as usize {
            for col in 0..attributes.width as usize {
                let p = row * (*image).bytes_per_line as usize + col * 4;
                if data[p + 2] > 150 && data[p + 1] < 90 && data[p] < 90 {
                    count += 1;
                    sum_x += col as u64;
                    sum_y += row as u64;
                }
            }
        }
        (x.XDestroyImage)(image);
        (x.XCloseDisplay)(display);
        assert!(
            count > 5000,
            "the rendered fixture is missing its red marker"
        );
        (
            sum_x as f64 / count as f64 * width / attributes.width as f64,
            sum_y as f64 / count as f64 * height / attributes.height as f64,
        )
    }
}

fn assert_bootstrap_authorization(session: &str) {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        use iroh::{Endpoint, RelayMode, endpoint::presets};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let client = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let attacker = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let path = std::path::Path::new(&std::env::var("XDG_RUNTIME_DIR").unwrap())
            .join(format!("iroh-view/{session}.sock"));
        let mut socket = tokio::net::UnixStream::connect(path).await.unwrap();
        let request =
            serde_json::to_vec(&serde_json::json!({"version":1,"client":client.id()})).unwrap();
        socket.write_u32(request.len() as u32).await.unwrap();
        socket.write_all(&request).await.unwrap();
        let length = socket.read_u32().await.unwrap();
        assert!(length < 1_048_576);
        let mut response = vec![0; length as usize];
        socket.read_exact(&mut response).await.unwrap();
        let reply: Value = serde_json::from_slice(&response).unwrap();
        let address: iroh::EndpointAddr = serde_json::from_value(reply["addr"].clone()).unwrap();
        if let Ok(conn) = attacker.connect(address.clone(), b"iroh-view/1").await {
            tokio::time::timeout(Duration::from_secs(3), conn.closed())
                .await
                .expect("unauthorized Iroh identity was not rejected");
        }
        let conn = client
            .connect(address.clone(), b"iroh-view/1")
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let list = serde_json::to_vec("List").unwrap();
        send.write_u32(list.len() as u32).await.unwrap();
        send.write_all(&list).await.unwrap();
        let length = recv.read_u32().await.unwrap();
        assert!(length < 1_048_576);
        let mut response = vec![0; length as usize];
        recv.read_exact(&mut response).await.unwrap();
        let sources: Value = serde_json::from_slice(&response).unwrap();
        assert!(sources["Sources"].is_array());
        conn.close(0u32.into(), b"authorization test");
        if let Ok(conn) = client.connect(address, b"iroh-view/1").await {
            tokio::time::timeout(Duration::from_secs(3), conn.closed())
                .await
                .expect("one-use authorization was replayed");
        }
        client.close().await;
        attacker.close().await;
    });
}

fn click_viewer() {
    use x11_dl::xlib;
    let window: u64 = viewer_window().parse().unwrap();
    let x = xlib::Xlib::open().unwrap();
    unsafe {
        let display = (x.XOpenDisplay)(std::ptr::null());
        assert!(!display.is_null());
        for (kind, mask) in [
            (xlib::ButtonPress, xlib::ButtonPressMask),
            (xlib::ButtonRelease, xlib::ButtonReleaseMask),
        ] {
            let mut event: xlib::XEvent = std::mem::zeroed();
            event.button.type_ = kind;
            event.button.display = display;
            event.button.window = window;
            event.button.root = (x.XDefaultRootWindow)(display);
            event.button.x = 20;
            event.button.y = 20;
            event.button.button = 1;
            event.button.same_screen = 1;
            assert_ne!((x.XSendEvent)(display, window, 0, mask, &mut event), 0);
        }
        (x.XFlush)(display);
        (x.XCloseDisplay)(display);
    }
}

#[test]
#[ignore = "requires an active native Xorg display, a window manager, and xdotool; see README"]
fn native_encoder_fallback_reports_streaming_and_fatal_errors() {
    let _display_lock = NATIVE_DISPLAY.lock().unwrap_or_else(|e| e.into_inner());
    let info = Command::new("xdpyinfo").output().unwrap();
    assert!(info.status.success());
    assert!(!String::from_utf8_lossy(&info.stdout).contains("XWAYLAND"));
    let dir = TestDirectory(Some(tempfile::tempdir().unwrap()));
    let report = dir.path().join("fixture.json");
    let _fixture = spawn(
        binary()
            .args(["fixture", "--windows", "1", "--duration", "30", "--report"])
            .arg(&report),
        &dir.path().join("fixture.log"),
    );
    let fixture = wait_file(&report);
    let window = fixture["windows"][0].as_u64().unwrap().to_string();
    let session = format!("native-fallback-{}", std::process::id());
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let session_file = std::path::Path::new(&runtime).join(format!("iroh-view/{session}"));
    let _session_files = SessionFiles(session_file.clone());
    let host_log = dir.path().join("host.log");
    let _host = spawn(
        binary()
            .args(["host", "--no-relay", "--session", &session])
            .env("LIBVA_DRIVER_NAME", "iroh_view_nonexistent_test_driver")
            .env("CUDA_VISIBLE_DEVICES", "-1"),
        &host_log,
    );
    wait_file(&session_file.with_extension("json"));
    let stats_path = dir.path().join("stats.json");
    let mut viewer = spawn(
        binary()
            .args([
                "view",
                "local",
                "--session",
                &session,
                "--window",
                &window,
                "--duration",
                "4",
                "--stats",
            ])
            .arg(&stats_path),
        &dir.path().join("viewer.log"),
    );
    viewer_window();
    sleep(Duration::from_secs(1));
    let first = red_marker_position();
    sleep(Duration::from_millis(200));
    let second = red_marker_position();
    assert!(
        (first.0 - second.0).abs() > 20.0,
        "fallback video did not advance"
    );
    assert!(viewer.0.wait().unwrap().success());
    let stats = wait_file(&stats_path);
    assert!(stats["frames"].as_u64().unwrap() > 40);
    assert!(stats["rendered"].as_u64().unwrap() > 20);
    assert_eq!(stats["active_sources"], 1);
    let renderer = stats["renderer"].as_str().unwrap().to_lowercase();
    assert!(!renderer.contains("llvmpipe") && !renderer.contains("softpipe"));
    assert!(
        stats["encoders"]
            .as_object()
            .unwrap()
            .values()
            .all(|v| v == "libx264")
    );
    let log = fs::read_to_string(&host_log).unwrap();
    assert!(
        log.contains("Host ready: waiting for an authenticated viewer"),
        "{log}"
    );
    assert!(log.contains("Encoder probe unavailable:"), "{log}");
    assert!(log.contains("Encoder ready: libx264;"), "{log}");
    assert!(
        log.contains("Encoder fallback: hardware encoding unavailable; continuing with libx264"),
        "{log}"
    );
    assert!(
        log.contains("first encoded frame submitted to Iroh"),
        "{log}"
    );
    assert!(!log.contains("stream error:"), "{log}");

    let fatal = binary()
        .args([
            "view",
            "local",
            "--session",
            &session,
            "--window",
            &window,
            "--encoder",
            "h264_nvenc",
            "--duration",
            "3",
        ])
        .output()
        .unwrap();
    fs::write(dir.path().join("fatal-viewer.log"), &fatal.stderr).unwrap();
    assert!(
        !fatal.status.success(),
        "explicit unavailable encoder must fail"
    );
    let log = fs::read_to_string(&host_log).unwrap();
    assert!(
        log.contains("stream error: capture: no usable encoder:"),
        "{log}"
    );
    eprintln!("fallback and fatal host logs:\n{log}");
}

#[test]
#[ignore = "requires an active native Xorg display, a window manager, and xdotool; see README"]
fn native_capture_render_input_and_source_lifecycle() {
    let _display_lock = NATIVE_DISPLAY.lock().unwrap_or_else(|e| e.into_inner());
    let display = std::env::var("DISPLAY").expect("set DISPLAY to a native Xorg server");
    assert!(display.starts_with(':'), "requires local Xorg");
    let info = Command::new("xdpyinfo").output().unwrap();
    assert!(info.status.success());
    assert!(
        !String::from_utf8_lossy(&info.stdout).contains("XWAYLAND"),
        "XWayland is not native Xorg coverage"
    );
    let dir = TestDirectory(Some(tempfile::tempdir().unwrap()));
    let report = dir.path().join("fixture.json");
    let _fixture = spawn(
        binary()
            .args(["fixture", "--duration", "120", "--report"])
            .arg(&report),
        &dir.path().join("fixture.log"),
    );
    let fixture = wait_file(&report);
    let window = fixture["windows"][0].as_u64().unwrap().to_string();
    let session = format!("native-test-{}", std::process::id());
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
    let _session_files =
        SessionFiles(std::path::Path::new(&runtime).join(format!("iroh-view/{session}")));
    let mut host = spawn(
        binary()
            .args(["host", "--no-relay", "--session", &session])
            .env_remove("DISPLAY")
            .env_remove("XAUTHORITY")
            .env_remove("WAYLAND_DISPLAY")
            .env("XDG_SESSION_TYPE", "tty"),
        &dir.path().join("host.log"),
    );
    let published = std::path::Path::new(&runtime).join(format!("iroh-view/{session}.json"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !published.exists() {
        if host.0.try_wait().unwrap().is_some() {
            let error = fs::read_to_string(dir.path().join("host.log")).unwrap();
            assert!(
                error.contains("multiple accessible X11 desktops"),
                "{error}"
            );
            assert!(
                error.contains(&display),
                "the native test display was not discovered: {error}"
            );
            eprintln!(
                "Discovery reported multiple desktops; selecting {display} without XAUTHORITY"
            );
            host = spawn(
                binary()
                    .args(["host", "--no-relay", "--session", &session])
                    .env("DISPLAY", &display)
                    .env_remove("XAUTHORITY")
                    .env_remove("WAYLAND_DISPLAY")
                    .env("XDG_SESSION_TYPE", "tty"),
                &dir.path().join("host-selected.log"),
            );
            wait_file(&published);
            break;
        }
        assert!(Instant::now() < deadline, "desktop discovery timed out");
        sleep(Duration::from_millis(20));
    }
    let _host = host;
    sleep(Duration::from_millis(500));
    assert_bootstrap_authorization(&session);
    let list = binary()
        .args(["sources", "--session", &session])
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    let monitor = list["Sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "screen")
        .unwrap()["title"]
        .as_str()
        .unwrap();
    for (index, (selection, tracks)) in [
        (vec!["--window", &window], 1),
        (vec!["--app", "IrohViewFixture"], 2),
        (vec!["--app", "IrohViewFixture", "--separate"], 2),
        (vec!["--screen", monitor], 1),
        (vec!["--layout"], 1),
        (vec!["--window", &window, "--encoder", "libx264"], 1),
    ]
    .into_iter()
    .enumerate()
    {
        let stats_path = dir.path().join(format!("stats-{index}.json"));
        let log = dir.path().join(format!("viewer-{index}.log"));
        let mut command = binary();
        command
            .args(["view", "--session", &session, "--duration", "3", "--stats"])
            .arg(&stats_path)
            .args(selection);
        if index == 0 {
            command.arg("--input");
        }
        let mut viewer = spawn(profile(&mut command), &log);
        if index == 0 {
            sleep(Duration::from_secs(1));
            let first = red_marker_position();
            sleep(Duration::from_millis(200));
            let second = red_marker_position();
            assert!(
                (first.0 - second.0).abs() > 20.0,
                "decoded frames were not visibly advancing"
            );
            assert!(
                (175.0..285.0).contains(&second.1),
                "video orientation is wrong: {second:?}"
            );
            click_viewer();
        }
        assert!(
            viewer.0.wait().unwrap().success(),
            "{}",
            fs::read_to_string(log).unwrap()
        );
        let stats = wait_file(&stats_path);
        assert_video(&stats, tracks);
        if index != 5
            && let Ok(expected) = std::env::var("IROH_VIEW_EXPECT_ENCODER")
        {
            for encoder in stats["encoders"].as_object().unwrap().values() {
                assert_eq!(encoder, &expected);
            }
        }
        if index == 0 {
            assert!(
                wait_file(&report)["buttons"].as_u64().unwrap() > 0,
                "remote mouse click did not reach the fixture"
            );
            let pixel = stats["last_display_pixel"].as_array().unwrap();
            assert!(
                pixel[2].as_u64().unwrap() > 60 && pixel[0].as_u64().unwrap() < 40,
                "fixture was not displayed: {pixel:?}"
            );
        }
        eprintln!("native scenario {index}: {stats}");
    }
    let stats_path = dir.path().join("dynamic.json");
    let mut viewer = spawn(
        profile(
            binary()
                .args([
                    "view",
                    "--session",
                    &session,
                    "--app",
                    "IrohViewFixture",
                    "--input",
                    "--duration",
                    "8",
                    "--stats",
                ])
                .arg(&stats_path),
        ),
        &dir.path().join("dynamic.log"),
    );
    sleep(Duration::from_secs(1));
    let id = viewer_window();
    assert!(
        Command::new("xdotool")
            .args(["key", "--delay", "100", "--window", &id, "a"])
            .status()
            .unwrap()
            .success()
    );
    let key_deadline = Instant::now() + Duration::from_secs(3);
    while wait_file(&report)["keys"].as_u64().unwrap() == 0 {
        assert!(
            Instant::now() < key_deadline,
            "remote key was not delivered before any focus change"
        );
        sleep(Duration::from_millis(20));
    }
    assert!(
        Command::new("xdotool")
            .args(["windowsize", &window, "800", "450"])
            .status()
            .unwrap()
            .success()
    );
    let extra_report = dir.path().join("extra.json");
    let extra = spawn(
        binary()
            .args([
                "fixture",
                "--windows",
                "1",
                "--duration",
                "120",
                "--parent",
                &window,
                "--report",
            ])
            .arg(&extra_report),
        &dir.path().join("extra.log"),
    );
    wait_file(&extra_report);
    sleep(Duration::from_secs(2));
    drop(extra);
    assert!(
        viewer.0.wait().unwrap().success(),
        "{}",
        fs::read_to_string(dir.path().join("dynamic.log")).unwrap()
    );
    let stats = wait_file(&stats_path);
    assert_video(&stats, 2);
    assert_eq!(stats["sources_seen"].as_array().unwrap().len(), 3);
    let fixture = wait_file(&report);
    assert!(
        fixture["keys"].as_u64().unwrap() > 0,
        "remote key was not delivered: {fixture}"
    );
    eprintln!("native lifecycle and input: {stats}");

    let keys_before = fixture["keys"].as_u64().unwrap();
    let mut viewer = spawn(
        binary().args([
            "view",
            "--session",
            &session,
            "--window",
            &window,
            "--input",
            "--fps",
            "1",
            "--bitrate",
            "1000",
            "--duration",
            "3",
        ]),
        &dir.path().join("slow-video.log"),
    );
    let id = viewer_window();
    sleep(Duration::from_millis(400));
    let sent = Instant::now();
    let mut key = Process(
        Command::new("xdotool")
            .args(["key", "--delay", "100", "--window", &id, "a"])
            .spawn()
            .unwrap(),
    );
    while wait_file(&report)["keys"].as_u64().unwrap() == keys_before
        && sent.elapsed() < Duration::from_millis(300)
    {
        sleep(Duration::from_millis(5));
    }
    let delivered = sent.elapsed();
    assert!(key.0.wait().unwrap().success());
    assert!(
        delivered < Duration::from_millis(300),
        "input waited for a slow video frame"
    );
    eprintln!("input delivery with 1 fps video: {delivered:?}");
    assert!(
        viewer.0.wait().unwrap().success(),
        "{}",
        fs::read_to_string(dir.path().join("slow-video.log")).unwrap()
    );
    if std::env::var_os("IROH_VIEW_NATIVE_4K").is_some() {
        let report = dir.path().join("4k-fixture.json");
        let _fixture = spawn(
            binary()
                .args(["fixture", "--stress", "--windows", "1", "--report"])
                .arg(&report),
            &dir.path().join("4k-fixture.log"),
        );
        let source = wait_file(&report)["windows"][0]
            .as_u64()
            .unwrap()
            .to_string();
        assert!(
            Command::new("xdotool")
                .args(["windowsize", "--sync", &source, "3840", "2160"])
                .status()
                .unwrap()
                .success()
        );
        let stats_path = dir.path().join("4k-stats.json");
        let log = dir.path().join("4k-viewer.log");
        let mut command = binary();
        command
            .args([
                "view",
                "--session",
                &session,
                "--window",
                &source,
                "--duration",
                "8",
                "--stats",
            ])
            .arg(&stats_path);
        let mut viewer = spawn(profile(&mut command), &log);
        let window = viewer_window();
        for args in [
            vec!["windowsize", "--sync", &window, "3840", "2160"],
            vec!["windowmove", "--sync", &window, "0", "0"],
        ] {
            assert!(
                Command::new("xdotool")
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        sleep(Duration::from_millis(700));
        let first = red_marker_position_at_size(3840.0, 2160.0);
        sleep(Duration::from_millis(200));
        let second = red_marker_position_at_size(3840.0, 2160.0);
        assert!(
            (first.0 - second.0).abs() > 20.0,
            "4K pixels did not advance: {first:?} -> {second:?}"
        );
        assert!(
            (1970.0..2090.0).contains(&second.1),
            "4K orientation is wrong: {second:?}"
        );
        assert!(
            viewer.0.wait().unwrap().success(),
            "{}",
            fs::read_to_string(log).unwrap()
        );
        let stats = wait_file(&stats_path);
        assert_video(&stats, 1);
        assert_eq!(
            stats["decoded_sizes"][&source],
            serde_json::json!([3840, 2160])
        );
        assert_eq!(
            stats["presentation_sizes"]["0"],
            serde_json::json!([3840, 2160])
        );
        assert!(stats["video_bytes"].as_u64().unwrap() > 0);
        eprintln!("native 4K scrolling pattern: {stats}");
    }
}
