//! Live desktop capture test. Requires an interactive COSMIC session: it opens
//! the real portal picker, records the chosen display with mixed audio, pauses,
//! resumes, stops, and validates the published file with ffprobe.
//!
//! Run: cargo test --test live_recording -- --ignored --nocapture
//! Approve the capture dialog when it appears. ffmpeg must be installed.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use cosmic_applet_clippy_cord::audio;
use cosmic_applet_clippy_cord::geometry::Selection;
use cosmic_applet_clippy_cord::media;
use cosmic_applet_clippy_cord::portal;

fn ffprobe(path: &std::path::Path) -> serde_json::Value {
    let output = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .expect("ffprobe must be installed");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn expect_event(rx: &Receiver<&'static str>, within: Duration, what: &'static str) {
    let event = rx
        .recv_timeout(within)
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    assert_eq!(event, what, "unexpected backend event order");
}

fn partial_recordings(dir: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".clippy-cord-"))
        })
        .collect()
}

/// Scripted reproduction for frozen-frame reports: real portal video, real
/// NVENC path, USB PnP microphone plus the Scarlett monitor, one pause.
/// Run: cargo test --test live_recording live_direct -- --ignored --nocapture
/// Approve the portal once; leave background audio playing.
#[tokio::test]
#[ignore = "opens the desktop portal and records with a pause"]
async fn live_direct_pause_script() {
    let capture = portal::select(portal::Mode::Screen)
        .await
        .unwrap()
        .expect("portal approved")
        .capture;
    let (source, snapshot) = tokio::task::spawn_blocking(move || media::open(capture))
        .await
        .unwrap()
        .unwrap();

    let sources = audio::discover().await.unwrap();
    let mic = sources
        .iter()
        .find(|s| !s.output && s.label.to_lowercase().contains("usb pnp"))
        .map(|s| s.name.clone())
        .expect("USB PnP microphone not found");
    let monitor = sources
        .iter()
        .find(|s| s.output && s.label.to_lowercase().contains("scarlett"))
        .map(|s| s.name.clone())
        .expect("Scarlett monitor not found");
    let selected = vec![mic, monitor];
    eprintln!("audio sources selected: {selected:?}");

    let destination: PathBuf = PathBuf::from("/tmp/clippy-direct.mp4");
    let _ = std::fs::remove_file(&destination);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (names_tx, names_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(event) = rx.recv().await {
                let name = match event {
                    media::Event::Ready(_) => "ready",
                    media::Event::Started { .. } => "started",
                    media::Event::Paused(_) => "paused",
                    media::Event::Resumed(_) => "resumed",
                    media::Event::MicMuted(true) => "mic muted",
                    media::Event::MicMuted(false) => "mic live",
                    media::Event::Abandoned => "abandoned",
                    media::Event::Finished(_) => "finished",
                    media::Event::Failed(error) => panic!("backend failed: {error}"),
                };
                eprintln!("EVENT {name} at {:?}", std::time::Instant::now());
                if names_tx.send(name).is_err() {
                    return;
                }
            }
        });
    });
    let controller = media::spawn(tx);
    expect_event(&names_rx, Duration::from_secs(120), "ready");
    controller
        .send(media::Command::Start {
            source: std::sync::Arc::new(source),
            destination: destination.clone(),
            audio: selected,
            crop: Selection::between((0.0, 0.0), (1.0, 1.0))
                .pixels(snapshot.width, snapshot.height)
                .unwrap(),
            sample_rate: 48000,
            quality: Default::default(),
            hold: false,
        })
        .unwrap();
    expect_event(&names_rx, Duration::from_secs(30), "started");
    std::thread::sleep(Duration::from_secs(6));
    controller.send(media::Command::Pause).unwrap();
    expect_event(&names_rx, Duration::from_secs(15), "paused");
    std::thread::sleep(Duration::from_secs(3));
    controller.send(media::Command::Resume).unwrap();
    expect_event(&names_rx, Duration::from_secs(15), "resumed");
    std::thread::sleep(Duration::from_secs(6));
    controller.send(media::Command::Stop).unwrap();
    expect_event(&names_rx, Duration::from_secs(30), "finished");

    assert!(destination.exists(), "final recording missing");
    let metadata = ffprobe(&destination);
    for stream in metadata["streams"].as_array().unwrap() {
        eprintln!(
            "stream {} {} start {} dur {}",
            stream["codec_name"].as_str().unwrap_or("?"),
            stream["codec_type"].as_str().unwrap_or("?"),
            stream["start_time"].as_str().unwrap_or("?"),
            stream["duration"].as_str().unwrap_or("?")
        );
    }
    let freezedetect = std::process::Command::new("ffmpeg")
        .args(["-v", "info", "-i"])
        .arg(&destination)
        .args(["-vf", "freezedetect=n=0.001:d=1", "-f", "null", "-"])
        .output()
        .unwrap();
    eprintln!("--- freezedetect ---");
    eprintln!("{}", String::from_utf8_lossy(&freezedetect.stderr));
}

#[tokio::test]
#[ignore = "opens the desktop portal and records a short clip with a microphone"]
async fn live_mic_recording_lands_on_the_video_timeline() {
    // USB microphones timestamp on the system monotonic clock; a recording
    // that keeps that base ended up minutes long (regression guard).
    let capture = portal::select(portal::Mode::Screen)
        .await
        .unwrap()
        .expect("portal approved")
        .capture;
    let (source, snapshot) = tokio::task::spawn_blocking(move || media::open(capture))
        .await
        .unwrap()
        .unwrap();

    let sources = audio::discover().await.unwrap();
    let selected: Vec<String> = sources
        .iter()
        .filter(|s| !s.output && s.label.to_lowercase().contains("usb pnp"))
        .take(1)
        .map(|s| s.name.clone())
        .collect();
    eprintln!("microphone selected: {selected:?} of {}", sources.len());
    assert_eq!(selected.len(), 1, "USB PnP microphone not visible");

    let output_dir = tempfile::tempdir().unwrap();
    let mp4 = std::env::var("CLIPPY_MP4").is_ok();
    let destination: PathBuf = output_dir.path().join(if mp4 {
        "clippy-cord-mic.mp4"
    } else {
        "clippy-cord-mic.mkv"
    });
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (names_tx, names_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(event) = rx.recv().await {
                let name = match event {
                    media::Event::Ready(_) => "ready",
                    media::Event::Started { .. } => "started",
                    media::Event::Paused(_) => "paused",
                    media::Event::Resumed(_) => "resumed",
                    media::Event::MicMuted(true) => "mic muted",
                    media::Event::MicMuted(false) => "mic live",
                    media::Event::Abandoned => "abandoned",
                    media::Event::Finished(_) => "finished",
                    media::Event::Failed(error) => panic!("backend failed: {error}"),
                };
                eprintln!("EVENT {name}");
                if names_tx.send(name).is_err() {
                    return;
                }
            }
        });
    });
    let controller = media::spawn(tx);
    expect_event(&names_rx, Duration::from_secs(120), "ready");
    controller
        .send(media::Command::Start {
            source: std::sync::Arc::new(source),
            destination: destination.clone(),
            audio: selected,
            crop: Selection::between((0.0, 0.0), (1.0, 1.0))
                .pixels(snapshot.width, snapshot.height)
                .unwrap(),
            sample_rate: 48000,
            quality: Default::default(),
            hold: false,
        })
        .unwrap();
    expect_event(&names_rx, Duration::from_secs(30), "started");
    std::thread::sleep(Duration::from_secs(6));
    controller.send(media::Command::Stop).unwrap();
    expect_event(&names_rx, Duration::from_secs(30), "finished");

    assert!(destination.exists(), "final recording missing");
    let _ = std::fs::copy(&destination, "/tmp/clippy-cord-mic-failed.mkv");
    let metadata = ffprobe(&destination);
    let streams = metadata["streams"].as_array().unwrap();
    assert!(
        streams.iter().any(|s| s["codec_name"] == "opus"),
        "expected opus microphone track"
    );
    let duration: f64 = metadata["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse().ok())
        .expect("ffprobe duration");
    assert!(
        (4.0..15.0).contains(&duration),
        "duration {duration}s outside the 6s recording window; the microphone timestamp base leaked into the file"
    );
}

#[tokio::test]
#[ignore = "opens the desktop portal and records the real screen"]
async fn live_portal_recording_with_pause_and_mixed_audio() {
    // Approve the portal dialog for one display when it appears.
    let capture = portal::select(portal::Mode::Screen)
        .await
        .unwrap()
        .expect("portal approved")
        .capture;
    let (source, snapshot) = tokio::task::spawn_blocking(move || media::open(capture))
        .await
        .unwrap()
        .unwrap();
    assert!(
        snapshot.width >= 640 && snapshot.height >= 480,
        "captured frame {}x{} looks wrong",
        snapshot.width,
        snapshot.height
    );

    let sources = audio::discover().await.unwrap();
    assert!(
        !sources.is_empty(),
        "no audio devices visible to the device monitor"
    );
    // One real output monitor if present: silence still exercises the mix path.
    let selected: Vec<String> = sources
        .iter()
        .filter(|source| source.output)
        .take(1)
        .map(|source| source.name.clone())
        .collect();
    eprintln!("audio sources selected: {selected:?} of {}", sources.len());

    // A private directory keeps the partial-file checks immune to leftovers
    // from earlier runs or other tests.
    let output_dir = tempfile::tempdir().unwrap();
    let destination: PathBuf = output_dir.path().join("clippy-cord-live.mkv");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (names_tx, names_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            while let Some(event) = rx.recv().await {
                let name = match event {
                    media::Event::Ready(_) => "ready",
                    media::Event::Started { .. } => "started",
                    media::Event::Paused(_) => "paused",
                    media::Event::Resumed(_) => "resumed",
                    media::Event::MicMuted(true) => "mic muted",
                    media::Event::MicMuted(false) => "mic live",
                    media::Event::Abandoned => "abandoned",
                    media::Event::Finished(_) => "finished",
                    media::Event::Failed(error) => {
                        eprintln!("EVENT failed: {error}");
                        panic!("backend failed: {error}")
                    }
                };
                eprintln!("EVENT {name} at {:?}", std::time::Instant::now());
                if names_tx.send(name).is_err() {
                    return;
                }
            }
        });
    });

    let controller = media::spawn(tx);
    expect_event(&names_rx, Duration::from_secs(120), "ready");

    let request = media::Command::Start {
        source: std::sync::Arc::new(source),
        destination: destination.clone(),
        audio: selected,
        crop: Selection::between((0.0, 0.0), (1.0, 1.0))
            .pixels(snapshot.width, snapshot.height)
            .unwrap(),
        sample_rate: 48000,
        quality: Default::default(),
        hold: false,
    };
    controller.send(request).unwrap();
    expect_event(&names_rx, Duration::from_secs(30), "started");

    std::thread::sleep(Duration::from_secs(8));
    controller.send(media::Command::Pause).unwrap();
    expect_event(&names_rx, Duration::from_secs(15), "paused");

    let partials = partial_recordings(output_dir.path());
    assert_eq!(
        partials.len(),
        1,
        "expected exactly one active partial, got {partials:?}"
    );
    let paused_size = std::fs::metadata(&partials[0]).unwrap().len();

    std::thread::sleep(Duration::from_secs(4));
    controller.send(media::Command::Resume).unwrap();
    expect_event(&names_rx, Duration::from_secs(15), "resumed");
    std::thread::sleep(Duration::from_secs(5));
    controller.send(media::Command::Stop).unwrap();
    expect_event(&names_rx, Duration::from_secs(30), "finished");

    assert!(destination.exists(), "final recording missing");
    // Keep a copy for post-mortem inspection when assertions below fail.
    let _ = std::fs::copy(&destination, "/tmp/clippy-cord-live-failed.mkv");
    let metadata = ffprobe(&destination);
    let streams = metadata["streams"].as_array().unwrap();
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video")
        .expect("video stream");
    assert_eq!(video["codec_name"], "h264");
    assert_eq!(video["width"].as_i64(), Some(snapshot.width as i64));
    assert_eq!(video["height"].as_i64(), Some(snapshot.height as i64));
    assert!(
        streams.iter().any(|s| s["codec_name"] == "opus"),
        "expected mixed opus audio track"
    );
    let duration: f64 = metadata["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // 13s of recording minus pause tolerance; paused time must not leak in.
    assert!(
        (10.0..17.0).contains(&duration),
        "duration {duration}s outside expected range"
    );
    let decode = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&destination)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        decode.status.success(),
        "{}",
        String::from_utf8_lossy(&decode.stderr)
    );
    assert!(
        partial_recordings(output_dir.path()).is_empty(),
        "partial file must be gone after publishing"
    );
    let _ = std::fs::remove_file("/tmp/clippy-cord-live-failed.mkv");
    eprintln!(
        "live recording OK: {}x{} h264+opus {duration}s (paused size {paused_size}B)",
        snapshot.width, snapshot.height
    );
}
