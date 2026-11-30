//! Command-line mode and diagnostics, for scripts, keybindings and CI.
//!
//! - `--check` prints what this machine can record with, and why not more.
//! - `--cli` records headless until Ctrl+C, SIGTERM, or `--duration`.
//! - `--stop` stops what the running applet is recording, without opening it.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::audio;
use crate::encoder::{self};
use crate::geometry::Crop;
use crate::media;
use crate::portal;
use crate::portal::Mode;
use crate::quality::{FrameRate, Quality, QualityProfile as Profile, Resolution};
use crate::settings;

pub const USAGE: &str = "\
Usage:
  cosmic-applet-clippy-cord                 The panel applet (or a window, with --standalone)
  cosmic-applet-clippy-cord --toggle        Open the running applet, centered
  cosmic-applet-clippy-cord --stop          Stop the applet's recording and save it
  cosmic-applet-clippy-cord --check         Show what this machine can record with
  cosmic-applet-clippy-cord --cli [options] Record from the terminal until Ctrl+C
Options for --cli:
  --audio <devices>   Microphones and outputs to record, by name, comma separated
                      (see --check). Default: no audio
  --region <X,Y,WxH>  Record a part of the chosen display, in its pixels
  --out <file>        Where to save (.mp4 or .mkv). Default: Videos folder, named automatically
  --profile <p>       balanced | high | maximum        (default: balanced)
  --fps <n>           30 | 60                           (default: 30)
  --resolution <r>    native | 1080p | 720p             (default: native)
  --duration <t>      Stop by itself after t seconds (also m for minutes)
  -h, --help          Show this help
Exit codes: 0 success, 1 the recording could not be made, 2 wrong usage.";

/// What the command line asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Check,
    Stop,
    Record(Recording),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recording {
    /// Device names, as `--check` lists them.
    pub audio: Vec<String>,
    pub region: Option<Region>,
    pub out: Option<PathBuf>,
    pub quality: Quality,
    pub duration: Option<Duration>,
}

/// A rectangle of the captured display, in its stream pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    /// `X,Y,WxH`.
    pub fn parse(text: &str) -> Result<Self> {
        let message = "A region is written X,Y,WxH, for example 100,50,1280x720";
        let parts: Vec<&str> = text.split(&[',', 'x', 'X']).map(str::trim).collect();
        let [x, y, width, height] = parts.as_slice() else {
            bail!("{message} (got \"{text}\")");
        };
        let number = |value: &str| {
            value
                .parse::<u32>()
                .with_context(|| format!("{message} (got \"{text}\")"))
        };
        Ok(Self {
            left: number(x)?,
            top: number(y)?,
            width: number(width)?,
            height: number(height)?,
        })
    }

    /// The region as a crop of a stream of `size`, which it must fit.
    pub fn crop(&self, size: (u32, u32)) -> Result<Crop> {
        let (stream_width, stream_height) = size;
        let fits = self.width >= 2
            && self.height >= 2
            && u64::from(self.left) + u64::from(self.width) <= u64::from(stream_width)
            && u64::from(self.top) + u64::from(self.height) <= u64::from(stream_height);
        if !fits {
            bail!(
                "The region {},{} {}x{} does not fit the display, which is {stream_width}x{stream_height} pixels",
                self.left,
                self.top,
                self.width,
                self.height
            );
        }
        Ok(Crop {
            left: self.left,
            top: self.top,
            width: self.width & !1,
            height: self.height & !1,
        })
    }
}

fn quality_from(mut quality: Quality, flag: &str, value: &str) -> Result<Quality, String> {
    let value = value.to_ascii_lowercase();
    match flag {
        "--profile" => {
            quality.profile = match value.as_str() {
                "balanced" => Profile::Balanced,
                "high" => Profile::High,
                "maximum" | "max" => Profile::Maximum,
                other => {
                    return Err(format!(
                        "--profile is balanced, high or maximum, not \"{other}\""
                    ));
                }
            };
        }
        "--fps" => {
            quality.frame_rate = match value.as_str() {
                "30" => FrameRate::Fps30,
                "60" => FrameRate::Fps60,
                other => return Err(format!("--fps is 30 or 60, not \"{other}\"")),
            };
        }
        "--resolution" => {
            quality.resolution = match value.as_str() {
                "native" => Resolution::Native,
                "1080p" => Resolution::Cap1080p,
                "720p" => Resolution::Cap720p,
                other => {
                    return Err(format!(
                        "--resolution is native, 1080p or 720p, not \"{other}\""
                    ));
                }
            };
        }
        _ => unreachable!(),
    }
    Ok(quality)
}

/// `30`, `30s`, `2m`, `1.5s`: a duration for `--duration`.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim().to_ascii_lowercase();
    // A trailing "m" is minutes; "s" or nothing is seconds.
    let (number, minutes) = match text.strip_suffix('m') {
        Some(number) => (number, 60.0),
        None => (text.strip_suffix('s').unwrap_or(&text), 1.0),
    };
    let seconds = number.parse::<f64>().map_err(|_| {
        format!("--duration is a number of seconds, like 30 or 90s or 2m, not \"{text}\"")
    })? * minutes;
    if !seconds.is_finite() || seconds < 1.0 {
        return Err(format!(
            "--duration must be at least one second, not \"{text}\""
        ));
    }
    Ok(Duration::from_secs_f64(seconds))
}

/// Reads the command line. `None` when it names no command-line mode: the
/// applet runs. An unknown option or a bad value is a usage error.
pub fn parse(arguments: impl IntoIterator<Item = String>) -> Result<Option<Command>, String> {
    let mut arguments = arguments.into_iter();
    let Some(first) = arguments.next() else {
        return Ok(None);
    };
    let command = match first.as_str() {
        "--help" | "-h" => Command::Help,
        "--check" => Command::Check,
        "--stop" => Command::Stop,
        "--cli" => {
            return parse_recording(arguments).map(|recording| Some(Command::Record(recording)));
        }
        "--standalone" | "--toggle" | "-t" => return Ok(None),
        other => return Err(format!("Unknown option: {other}. Use --help for usage.")),
    };
    if let Some(extra) = arguments.next() {
        return Err(format!(
            "{extra} is not an option of this command. Use --help for usage."
        ));
    }
    Ok(Some(command))
}

fn parse_recording(arguments: impl Iterator<Item = String>) -> Result<Recording, String> {
    parse_recording_options(arguments).map_err(|message| format!("{message} Use --help for usage."))
}

fn parse_recording_options(arguments: impl Iterator<Item = String>) -> Result<Recording, String> {
    let mut recording = Recording {
        audio: Vec::new(),
        region: None,
        out: None,
        quality: Quality::default(),
        duration: None,
    };
    let mut arguments = arguments;
    fn value(flag: &str, arguments: &mut impl Iterator<Item = String>) -> Result<String, String> {
        arguments
            .next()
            .ok_or_else(|| format!("{flag} needs a value. Use --help for usage."))
    }
    while let Some(flag) = arguments.next() {
        match flag.as_str() {
            "--audio" => {
                let names = value("--audio", &mut arguments)?;
                // Repeating the option adds devices to the list.
                recording.audio.extend(
                    names
                        .split(',')
                        .map(str::trim)
                        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("none"))
                        .map(ToOwned::to_owned),
                );
            }
            "--region" => {
                recording.region = Some(
                    Region::parse(&value("--region", &mut arguments)?)
                        .map_err(|e| format!("{e:#}"))?,
                );
            }
            "--out" => recording.out = Some(PathBuf::from(value("--out", &mut arguments)?)),
            "--profile" | "--fps" | "--resolution" => {
                recording.quality =
                    quality_from(recording.quality, &flag, &value(&flag, &mut arguments)?)?;
            }
            "--duration" => {
                recording.duration = Some(parse_duration(&value("--duration", &mut arguments)?)?);
            }
            "-h" | "--help" => return Err(USAGE.trim_end().to_owned()),
            other => return Err(format!("Unknown option: {other}. Use --help for usage.")),
        }
    }
    Ok(recording)
}

/// What the diagnostics found about one encoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The factory is not registered: a plugin is missing.
    NotInstalled,
    /// The factory is there but did not encode real frames.
    Fails(String),
    /// It encoded a real test frame.
    Encodes,
}

impl Verdict {
    fn note(&self) -> String {
        match self {
            Self::NotInstalled => "not installed".to_owned(),
            Self::Fails(reason) => format!("present, but does not encode: {reason}"),
            Self::Encodes => "present, encodes".to_owned(),
        }
    }
}

/// What the diagnostics found, before it is worded for the terminal.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Findings {
    /// The elements a recording needs: name, whether it is registered, and
    /// the package that provides it.
    pub elements: Vec<(&'static str, bool, &'static str)>,
    /// Each encoder of the ladder with its factory and verdict.
    pub encoders: Vec<(&'static str, &'static str, Verdict)>,
    pub audio: Vec<String>,
}

/// The package that provides an encoder, for the user to install.
#[must_use]
pub fn package_for(factory: &str) -> &'static str {
    match factory {
        "nvh264enc" => "gstreamer1.0-plugins-bad for NVIDIA, with CUDA (nvidia driver)",
        "vah264enc" | "vah264lpenc" => {
            "gstreamer1.0-plugins-bad with VA-API (intel-media-driver or mesa)"
        }
        "vaapih264enc" => "gstreamer1.0-vaapi",
        "qsvh264enc" => "gstreamer1.0-plugins-bad with Intel oneVPL (intel-media-driver)",
        "x264enc" => "gstreamer1.0-plugins-ugly",
        "openh264enc" => "gstreamer1.0-plugins-bad with the OpenH264 library",
        "fdkaacenc" => "gstreamer1.0-plugins-bad with libfdk-aac",
        "avenc_aac" => "gstreamer1.0-libav",
        "voaacenc" => "gstreamer1.0-plugins-bad",
        _ => "the GStreamer plugin set",
    }
}

const ELEMENTS: &[(&str, &str)] = &[
    ("pipewiresrc", "gstreamer1.0-pipewire"),
    (
        "pulsesrc",
        "gstreamer1.0-pipewire (it provides the PulseAudio sources too)",
    ),
    ("audiotestsrc", "gstreamer1.0-plugins-base"),
    ("audiomixer", "gstreamer1.0-plugins-base"),
    ("voaacenc", "gstreamer1.0-plugins-bad"),
    ("mp4mux", "gstreamer1.0-plugins-good"),
    ("matroskamux", "gstreamer1.0-plugins-good"),
    ("h264parse", "gstreamer1.0-plugins-bad"),
];

/// Words the findings for the terminal.
#[must_use]
pub fn compose(findings: &Findings) -> String {
    let mut out = String::new();
    out.push_str("Elements a recording needs:\n");
    for (name, present, package) in &findings.elements {
        out.push_str(&format!(
            "  {name:<16} {}",
            if *present { "present" } else { "MISSING" }
        ));
        if !present {
            out.push_str(&format!("  - install {package}"));
        }
        out.push('\n');
    }
    let missing: Vec<&str> = findings
        .elements
        .iter()
        .filter(|(_, present, _)| !present)
        .map(|(name, _, _)| *name)
        .collect();
    if !missing.is_empty() {
        out.push_str(&format!(
            "\nRecordings cannot start without: {}. Install them first.\n",
            missing.join(", ")
        ));
        return out;
    }
    out.push_str("\nH.264 encoders (each one is tried with a real encode):\n");
    for (label, factory, verdict) in &findings.encoders {
        out.push_str(&format!("  {label:<34} {factory:<13} {}", verdict.note()));
        out.push('\n');
    }
    let selected = findings
        .encoders
        .iter()
        .find(|(_, _, verdict)| matches!(verdict, Verdict::Encodes));
    match selected {
        Some((label, _, _)) => out.push_str(&format!("\nRecordings use: {label}.\n")),
        None => {
            out.push_str("\nNo H.264 encoder works on this machine, so nothing can be recorded.\n");
            let hint = findings
                .encoders
                .iter()
                .find(|(_, _, verdict)| matches!(verdict, Verdict::NotInstalled))
                .map(|(_, factory, _)| package_for(factory));
            if let Some(hint) = hint {
                out.push_str(&format!("The easiest fix is to install {hint}.\n"));
            }
        }
    }
    out.push_str("\nAudio devices (for --audio):\n");
    if findings.audio.is_empty() {
        out.push_str("  none found. Check that PipeWire is running.\n");
    } else {
        for device in &findings.audio {
            out.push_str(&format!("  {device}\n"));
        }
    }
    out
}

/// Gathers what this machine can record with. Encoders are tried with a
/// real encode, which takes a moment.
pub fn inspect() -> Findings {
    crate::ensure_gst_init().expect("GStreamer could not be initialized");
    let elements = ELEMENTS
        .iter()
        .map(|(name, package)| (*name, encoder::installed(name), *package))
        .collect();
    // Distinct factories only: the ladder lists some twice (GPU and system
    // memory), and one real encode answers for both.
    let mut encoders: Vec<(&'static str, &'static str, Verdict)> = Vec::new();
    for encoder in encoder::CANDIDATES {
        if encoders
            .iter()
            .any(|(_, factory, _)| *factory == encoder.factory)
        {
            continue;
        }
        let verdict = if !encoder::installed(encoder.factory) {
            Verdict::NotInstalled
        } else {
            match encoder::probe(*encoder) {
                Ok(()) => Verdict::Encodes,
                Err(error) => Verdict::Fails(first_line(&format!("{error:#}"))),
            }
        };
        encoders.push((encoder.label, encoder.factory, verdict));
    }
    let audio = audio::list()
        .map(|sources| {
            sources
                .into_iter()
                .map(|source| {
                    format!(
                        "{}  {:<9} {}",
                        source.name,
                        if source.output {
                            "speakers"
                        } else {
                            "microphone"
                        },
                        source.label
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Findings {
        elements,
        encoders,
        audio,
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_owned()
}

/// `--check`.
pub fn check() -> String {
    compose(&inspect())
}

/// Stops the running applet's recording. Returns whether there was one.
pub fn stop() -> Result<bool> {
    crate::ipc::send_stop().map_err(anyhow::Error::new)
}

/// `--cli`: records until interrupted, and returns the saved file.
pub async fn record(recording: &Recording) -> Result<PathBuf> {
    let grant = portal::select(Mode::Screen)
        .await?
        .context("No display was chosen.")?;
    let granted = grant.capture;
    let (source, snapshot) = tokio::task::spawn_blocking(move || media::open(granted))
        .await
        .map_err(anyhow::Error::from)??;
    let devices = audio::list().context("Cannot list audio devices")?;
    capture(recording, std::sync::Arc::new(source), snapshot, &devices).await
}

/// Records an opened capture: everything after the display was chosen.
///
/// Returns when the recording is interrupted (Ctrl+C, SIGTERM), when
/// `--duration` is up, or when the recorder ends it by itself.
pub async fn capture(
    recording: &Recording,
    source: std::sync::Arc<media::Source>,
    snapshot: media::Snapshot,
    devices: &[audio::Source],
) -> Result<PathBuf> {
    let crop = match &recording.region {
        Some(region) => region.crop((snapshot.width, snapshot.height))?,
        None => crate::geometry::Selection::between((0.0, 0.0), (1.0, 1.0))
            .pixels(snapshot.width, snapshot.height)
            .context("The display reports no usable size")?,
    };
    let (sample_rate, selected) = match recording.audio.as_slice() {
        [] => (48000, Vec::new()),
        names => {
            let mut unknown = Vec::new();
            let mut selected = Vec::new();
            for name in names {
                match devices.iter().find(|device| &device.name == name) {
                    Some(device) => {
                        selected.push(device.name.clone());
                    }
                    None => unknown.push(name.clone()),
                }
            }
            if !unknown.is_empty() {
                bail!(
                    "Unknown audio device(s): {}. Run --check to list them.",
                    unknown.join(", ")
                );
            }
            let rate = devices
                .iter()
                .filter(|device| selected.contains(&device.name))
                .find_map(|device| device.rate)
                .unwrap_or(48000);
            (rate, selected)
        }
    };
    let destination = match &recording.out {
        Some(path) => path.clone(),
        // The saved folder, else the Videos folder.
        None => settings::automatic_destination(settings::load().folder.as_deref()),
    };
    portal::validate_destination(&destination)?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let controller = media::spawn(tx);
    let mut encoders = match rx.recv().await {
        Some(media::Event::Ready(encoders)) => encoders,
        Some(media::Event::Failed(error)) => bail!("{error}"),
        other => bail!("The recorder stopped before it was ready: {other:?}"),
    };
    if !encoders.iter().any(|encoder| encoder.hardware) {
        // The startup probe may have run while the GPU was busy.
        let mut nvidia = encoder::retry_nvidia();
        if !nvidia.is_empty() {
            if let Some(cpu) = encoders.iter().copied().find(|encoder| !encoder.hardware) {
                nvidia.push(cpu);
            }
            encoders = nvidia;
        }
    }
    drop(encoders);
    let width = crop.width;
    let height = crop.height;
    controller.send(media::Command::Start {
        source,
        destination: destination.clone(),
        audio: selected,
        crop,
        sample_rate,
        quality: recording.quality,
        hold: false,
    })?;
    match rx.recv().await {
        Some(media::Event::Started { encoder }) => {
            eprintln!(
                "Recording {width}x{height} with {} to {}",
                encoder.label,
                destination.display()
            );
        }
        Some(media::Event::Failed(error)) => bail!("{error}"),
        other => bail!("The recorder stopped before recording began: {other:?}"),
    }
    let interrupted = interrupted();
    tokio::pin!(interrupted);
    // Set when the recorder reported the recording over by itself.
    let mut over = None;
    tokio::select! {
        result = &mut interrupted => result.context("Cannot wait for Ctrl+C or SIGTERM")?,
        _ = async {
            match recording.duration {
                Some(duration) => tokio::time::sleep(duration).await,
                None => std::future::pending::<()>().await,
            }
        } => {},
        event = rx.recv() => over = event,
    }
    let path = match over {
        // The recording ended by itself before it was stopped.
        Some(media::Event::Finished(path)) => path,
        Some(media::Event::Failed(error)) => bail!("{error}"),
        Some(_) => bail!("The recording stopped on its own."),
        None => {
            eprintln!("Stopping...");
            controller.send(media::Command::Stop)?;
            match rx.recv().await {
                Some(media::Event::Finished(path)) => path,
                Some(media::Event::Failed(error)) => bail!("{error}"),
                _ => bail!("The recorder stopped before saving."),
            }
        }
    };
    Ok(path)
}

/// Resolves when the user interrupts: Ctrl+C, or SIGTERM.
async fn interrupted() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(arguments: &[&str]) -> Vec<String> {
        arguments.iter().map(ToString::to_string).collect()
    }

    fn parse(arguments: &[&str]) -> Result<Option<Command>, String> {
        super::parse(words(arguments))
    }

    fn error(arguments: &[&str]) -> String {
        parse(arguments).expect_err("it should be a usage error")
    }

    #[test]
    fn without_a_mode_the_applet_runs_and_shortcut_flags_stay_its_own() {
        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(parse(&["--toggle"]), Ok(None));
        assert_eq!(parse(&["-t"]), Ok(None));
        assert_eq!(parse(&["--standalone"]), Ok(None));
        // An unknown option is reported, not ignored.
        assert!(error(&["--bogus"]).contains("Unknown option: --bogus"));
        assert!(error(&["--stop", "extra"]).contains("extra is not an option"));
    }

    #[test]
    fn the_modes_are_recognised_and_take_no_further_options() {
        assert_eq!(parse(&["--help"]), Ok(Some(Command::Help)));
        assert_eq!(parse(&["-h"]), Ok(Some(Command::Help)));
        assert_eq!(parse(&["--check"]), Ok(Some(Command::Check)));
        assert_eq!(parse(&["--stop"]), Ok(Some(Command::Stop)));
        assert_eq!(
            parse(&["--cli"]),
            Ok(Some(Command::Record(Recording {
                audio: Vec::new(),
                region: None,
                out: None,
                quality: Quality::default(),
                duration: None,
            })))
        );
    }

    #[test]
    fn recording_options_are_read_and_defaults_are_sane() {
        let recording = |arguments: &[&str]| match parse(arguments) {
            Ok(Some(Command::Record(recording))) => recording,
            other => panic!("{other:?}"),
        };
        let full = recording(&[
            "--cli",
            "--audio",
            "alsa_input.mic, speakers.monitor ,",
            "--region",
            "100,50,1280x720",
            "--out",
            "/tmp/take.mkv",
            "--profile",
            "Maximum",
            "--fps",
            "60",
            "--resolution",
            "1080p",
            "--duration",
            "2m",
        ]);
        assert_eq!(full.audio, ["alsa_input.mic", "speakers.monitor"]);
        assert_eq!(
            full.region,
            Some(Region {
                left: 100,
                top: 50,
                width: 1280,
                height: 720
            })
        );
        assert_eq!(
            full.out.as_deref(),
            Some(std::path::Path::new("/tmp/take.mkv"))
        );
        assert_eq!(full.quality.profile, Profile::Maximum);
        assert_eq!(full.quality.frame_rate, FrameRate::Fps60);
        assert_eq!(full.quality.resolution, Resolution::Cap1080p);
        assert_eq!(full.duration, Some(Duration::from_secs(120)));
        // Repeating --audio adds devices; "none" and blanks mean silent.
        let more = recording(&["--cli", "--audio", "a", "--audio", "none,b"]);
        assert_eq!(more.audio, ["a", "b"]);
        // A default recording is silent, full screen, balanced, 30 fps, until stopped.
        let plain = recording(&["--cli"]);
        assert!(plain.audio.is_empty() && plain.region.is_none() && plain.out.is_none());
        assert!(plain.duration.is_none());
        assert_eq!(plain.quality, Quality::default());
    }

    #[test]
    fn bad_values_are_usage_errors_that_say_what_was_expected() {
        let cases: [(&[&str], &str); 9] = [
            (
                &["--cli", "--profile", "ultra"],
                "--profile is balanced, high or maximum",
            ),
            (&["--cli", "--fps", "50"], "--fps is 30 or 60"),
            (
                &["--cli", "--resolution", "4k"],
                "--resolution is native, 1080p or 720p",
            ),
            (&["--cli", "--region", "1280x720"], "X,Y,WxH"),
            (&["--cli", "--region", "a,b,1x1"], "X,Y,WxH"),
            (&["--cli", "--duration", "soon"], "number of seconds"),
            (&["--cli", "--duration", "0"], "at least one second"),
            (&["--cli", "--audio"], "--audio needs a value"),
            (&["--cli", "--nope"], "Unknown option: --nope"),
        ];
        for (arguments, expected) in cases {
            let message = error(arguments);
            assert!(message.contains(expected), "{arguments:?}: {message}");
            assert!(
                message.contains("--help"),
                "it points at the help: {message}"
            );
        }
    }

    #[test]
    fn a_region_is_parsed_and_must_fit_the_display() {
        let region = Region::parse("10, 20, 300x200").unwrap();
        assert_eq!(
            region,
            Region {
                left: 10,
                top: 20,
                width: 300,
                height: 200
            }
        );
        assert!(Region::parse("10,20,300").is_err());
        assert!(Region::parse("").is_err());
        assert!(Region::parse("1,2,3x4x5").is_err());
        assert!(Region::parse("-1,2,3x4").is_err());
        // Odd sizes are evened for the encoder, like a drawn region.
        assert_eq!(
            region.crop((1920, 1080)).unwrap(),
            Crop {
                left: 10,
                top: 20,
                width: 300,
                height: 200
            }
        );
        assert_eq!(
            Region::parse("0,0,301x199")
                .unwrap()
                .crop((1920, 1080))
                .unwrap()
                .width,
            300
        );
        // A region off the display, or too small to encode, is refused.
        for text in ["1800,0,200x100", "0,1000,100x200", "0,0,1x1", "0,0,1921x10"] {
            let error = Region::parse(text).unwrap().crop((1920, 1080)).unwrap_err();
            assert!(
                error.to_string().contains("does not fit"),
                "{text}: {error}"
            );
        }
        let exactly = Region::parse("0,0,1920x1080").unwrap().crop((1920, 1080));
        assert!(exactly.is_ok());
    }

    #[test]
    fn durations_accept_seconds_minutes_and_fractions() {
        assert_eq!(parse_duration("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(
            parse_duration(" 1.5S ").unwrap(),
            Duration::from_millis(1500)
        );
        assert!(parse_duration("m").is_err());
        assert!(parse_duration("-5").is_err());
        assert!(parse_duration("inf").is_err());
        assert!(parse_duration("nan").is_err());
    }

    fn findings() -> Findings {
        Findings {
            elements: ELEMENTS
                .iter()
                .map(|(name, package)| (*name, true, *package))
                .collect(),
            encoders: vec![
                (
                    "NVIDIA NVENC - GPU conversion",
                    "nvh264enc",
                    Verdict::NotInstalled,
                ),
                (
                    "VA-API - GPU conversion",
                    "vah264enc",
                    Verdict::Fails("no device".to_owned()),
                ),
                ("CPU - x264", "x264enc", Verdict::Encodes),
            ],
            audio: vec!["mic  microphone  Microphone - USB".to_owned()],
        }
    }

    #[test]
    fn the_report_names_the_encoder_that_will_be_used_and_why_the_others_do_not() {
        let report = compose(&findings());
        assert!(report.contains("Recordings use: CPU - x264."), "{report}");
        assert!(report.contains("nvh264enc     not installed"));
        assert!(report.contains("present, but does not encode: no device"));
        // Every element is listed as present, so nothing is asked for.
        assert!(!report.contains("MISSING"), "{report}");
        assert!(report.contains("mic  microphone  Microphone - USB"));
        // Columns line up even for the longest label.
        let lines: Vec<&str> = report
            .lines()
            .filter(|line| line.contains("nvh264enc"))
            .collect();
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn the_report_says_what_to_install_when_an_element_is_missing() {
        let mut findings = findings();
        findings.elements[0] = ("pipewiresrc", false, ELEMENTS[0].1);
        let report = compose(&findings);
        assert!(report.contains("pipewiresrc      MISSING"), "{report}");
        assert!(report.contains("install gstreamer1.0-pipewire"));
        assert!(report.contains("Recordings cannot start without: pipewiresrc"));
        // Nothing else is worth reporting until that is fixed.
        assert!(!report.contains("H.264 encoders"));
    }

    #[test]
    fn the_report_points_at_the_easiest_encoder_to_install_when_none_works() {
        let mut findings = findings();
        findings.encoders[2] = ("CPU - x264", "x264enc", Verdict::NotInstalled);
        let report = compose(&findings);
        assert!(report.contains("No H.264 encoder works"), "{report}");
        assert!(
            report.contains("The easiest fix is to install gstreamer1.0-plugins-bad for NVIDIA")
        );
        assert!(!report.contains("Recordings use"));
        // With every encoder installed but failing, there is no install hint.
        findings.encoders[0] = (
            "NVIDIA NVENC",
            "nvh264enc",
            Verdict::Fails("busy".to_owned()),
        );
        findings.encoders[2] = ("CPU - x264", "x264enc", Verdict::Fails("busy".to_owned()));
        let report = compose(&findings);
        assert!(!report.contains("easiest fix"), "{report}");
        // And no audio devices is said plainly.
        findings.audio.clear();
        let report = compose(&findings);
        assert!(report.contains("none found. Check that PipeWire is running."));
    }

    #[test]
    fn every_encoder_has_a_package_to_install() {
        for encoder in encoder::CANDIDATES {
            let package = package_for(encoder.factory);
            assert!(
                !package.contains("the GStreamer plugin set"),
                "{}",
                encoder.factory
            );
            assert!(package.contains("gstreamer1.0"), "{package}");
        }
        for factory in ["fdkaacenc", "avenc_aac", "voaacenc"] {
            assert!(package_for(factory).contains("gstreamer1.0"));
        }
        assert_eq!(package_for("something-else"), "the GStreamer plugin set");
    }

    /// The real machine: every encoder of the ladder is reported, the one
    /// that will be used is named, and this test needs one to exist.
    #[test]
    fn check_reports_this_machine_truthfully() {
        let report = check();
        let findings = inspect();
        let mut missing = Vec::new();
        for (name, present, _) in &findings.elements {
            let line = report
                .lines()
                .find(|line| line.trim_start().starts_with(name))
                .unwrap_or_else(|| panic!("{name} is not listed"));
            assert_eq!(line.contains("MISSING"), !present, "{line}");
            if !present {
                missing.push(*name);
            }
        }
        assert!(report.ends_with('\n'));
        // Without every element nothing can be recorded, so the report says
        // what to install and stops there: no encoders or devices.
        if !missing.is_empty() {
            let tail = format!(
                "\nRecordings cannot start without: {}. Install them first.\n",
                missing.join(", ")
            );
            assert!(report.ends_with(&tail), "{report}");
            assert!(!report.contains("H.264 encoders"), "{report}");
            return;
        }
        for encoder in encoder::CANDIDATES {
            assert!(
                report.contains(encoder.factory),
                "{} is not reported",
                encoder.factory
            );
        }
        // The encoder the recorder would pick is the first that encodes,
        // in ladder order.
        let first = encoder::CANDIDATES
            .iter()
            .find(|encoder| encoder::probe(**encoder).is_ok())
            .map(|encoder| encoder.label);
        match first {
            Some(label) => assert!(
                report.contains(&format!("Recordings use: {label}.")),
                "{report}"
            ),
            None => assert!(report.contains("No H.264 encoder works"), "{report}"),
        }
        // Devices are listed by the name --audio takes.
        for device in audio::list().unwrap() {
            assert!(report.contains(&format!("  {}", device.name)), "{report}");
        }
        assert!(report.ends_with('\n'));
    }
}
