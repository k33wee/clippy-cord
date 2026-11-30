//! The H.264 encoder ladder and its per-recording tuning.
//!
//! Encoders are tried in order and the first one that encodes real frames
//! wins. Each family is tuned with typed properties that are checked against
//! the element first: a driver that spells a knob differently, or rejects a
//! rate-control mode on real hardware, loses that knob instead of the encoder.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gst::glib::{self, value::ToValue};
use gst::prelude::*;

/// How much encoder effort to spend. Independent of resolution and frame
/// rate: each step raises quality and cost.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum Profile {
    #[default]
    Balanced,
    High,
    Maximum,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::Balanced, Profile::High, Profile::Maximum];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced",
            Self::High => "High",
            Self::Maximum => "Maximum",
        }
    }
}

/// What a recording asks of its encoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tuning {
    /// Target video bitrate. Constant-quantizer encoders ignore it.
    pub bitrate_kbps: u32,
    pub fps: u32,
    pub profile: Profile,
    /// The frame size the encoder must be fed, when it differs from the
    /// captured frame (a resolution cap). `None` keeps the frame as it is.
    pub output: Option<(u32, u32)>,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            bitrate_kbps: 12_000,
            fps: 30,
            profile: Profile::Balanced,
            output: None,
        }
    }
}

impl Tuning {
    /// Distance between keyframes in frames: two seconds, so seeking and
    /// fragmented playback stay responsive.
    fn gop(self) -> u32 {
        self.fps.max(1) * 2
    }
}

/// Encoder families tune differently, and several spell the same knob
/// differently, so each gets its own property list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    /// NVIDIA `nvh264enc`.
    Nvenc,
    /// GStreamer 1.24 `va` plugin: `vah264enc`, `vah264lpenc`.
    Va,
    /// Legacy `gstreamer-vaapi` plugin.
    Vaapi,
    /// Intel Quick Sync.
    Qsv,
    /// x264 software encoder: the preferred CPU path.
    X264,
    /// Cisco OpenH264 software encoder: the floor, it ships in plugins-bad.
    OpenH264,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoder {
    pub factory: &'static str,
    pub label: &'static str,
    pub conversion: &'static str,
    pub hardware: bool,
    family: Family,
}

const NV12: &str = "videoconvert n-threads=2 ! video/x-raw,format=NV12";
const VA_GPU: &str = "vapostproc ! video/x-raw(memory:VAMemory),format=NV12";
/// Keep a single conversion thread, so a software encoder cannot pin the
/// desktop. Scaling (the software encoders' 720p ceiling) happens ahead of
/// this chain, where the size is known exactly.
const SOFTWARE: &str = "videoconvert n-threads=1 ! video/x-raw,format=I420";

/// The preferred software encoder. `x264enc` from plugins-ugly.
pub const X264: Encoder = Encoder {
    factory: "x264enc",
    label: "CPU - x264",
    conversion: SOFTWARE,
    hardware: false,
    family: Family::X264,
};

pub const CANDIDATES: &[Encoder] = &[
    Encoder {
        factory: "nvh264enc",
        label: "NVIDIA NVENC - GPU conversion",
        conversion: "cudaupload ! cudaconvert ! video/x-raw(memory:CUDAMemory),format=NV12",
        hardware: true,
        family: Family::Nvenc,
    },
    // Intel and AMD. The low-power encoder is listed both before and after
    // the full one: on some Intel hardware it is the only one the `va`
    // plugin registers, and the probe picks whichever encodes.
    Encoder {
        factory: "vah264enc",
        label: "VA-API - GPU conversion",
        conversion: VA_GPU,
        hardware: true,
        family: Family::Va,
    },
    Encoder {
        factory: "vah264lpenc",
        label: "VA-API low power - GPU conversion",
        conversion: VA_GPU,
        hardware: true,
        family: Family::Va,
    },
    Encoder {
        factory: "vah264enc",
        label: "VA-API",
        conversion: NV12,
        hardware: true,
        family: Family::Va,
    },
    Encoder {
        factory: "vah264lpenc",
        label: "VA-API low power",
        conversion: NV12,
        hardware: true,
        family: Family::Va,
    },
    Encoder {
        factory: "qsvh264enc",
        label: "Intel Quick Sync",
        conversion: NV12,
        hardware: true,
        family: Family::Qsv,
    },
    Encoder {
        factory: "vaapih264enc",
        label: "VA-API (legacy)",
        conversion: NV12,
        hardware: true,
        family: Family::Vaapi,
    },
    // NVENC again with the frames converted on the CPU: for machines whose
    // GL texture import fails but whose NVIDIA card still encodes.
    Encoder {
        factory: "nvh264enc",
        label: "NVIDIA NVENC",
        conversion: NV12,
        hardware: true,
        family: Family::Nvenc,
    },
    X264,
    // Last resort for installs without plugins-ugly.
    Encoder {
        factory: "openh264enc",
        label: "CPU - OpenH264",
        conversion: SOFTWARE,
        hardware: false,
        family: Family::OpenH264,
    },
];

/// The AAC encoders tried for MP4, best first. `fdkaacenc` is clearly the
/// best of the three; `voaacenc` is the one every GStreamer install has.
const AAC_ENCODERS: &[&str] = &["fdkaacenc", "avenc_aac", "voaacenc"];

/// AAC bitrate in bits per second by profile.
#[must_use]
pub fn aac_bitrate(profile: Profile) -> u32 {
    match profile {
        Profile::Balanced => 128_000,
        Profile::High => 192_000,
        Profile::Maximum => 256_000,
    }
}

/// The AAC chain for an MP4 recording: the best encoder this install
/// provides, at the profile's bitrate.
#[must_use]
pub fn aac(profile: Profile) -> String {
    let bitrate = aac_bitrate(profile);
    let factory = AAC_ENCODERS
        .iter()
        .copied()
        .find(|factory| installed(factory))
        .unwrap_or("voaacenc");
    match factory {
        // voaacenc caps its bitrate property at 320 kbit/s.
        "voaacenc" => format!("voaacenc bitrate={bitrate}"),
        // avenc_aac and fdkaacenc emit raw AAC blocks that the parser frames.
        other => format!("{other} bitrate={bitrate} ! aacparse"),
    }
}

/// One typed encoder property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Number(&'static str, u32),
    Signed(&'static str, i32),
    Flag(&'static str, bool),
    /// Enum or flags property, by nick.
    Choice(&'static str, &'static str),
}

impl Setting {
    fn name(self) -> &'static str {
        match self {
            Self::Number(name, _) | Self::Signed(name, _) => name,
            Self::Flag(name, _) | Self::Choice(name, _) => name,
        }
    }

    /// The value this setting takes on `spec`, or `None` when the element
    /// does not have the property or cannot take this value.
    fn value(self, spec: glib::ParamSpec) -> Option<glib::Value> {
        let value = match self {
            Self::Number(_, number) => i128::from(number),
            Self::Signed(_, number) => i128::from(number),
            Self::Flag(_, flag) => {
                return (spec.value_type() == bool::static_type()).then(|| flag.to_value());
            }
            Self::Choice(_, nick) => {
                // A launch string goes through `set_property_from_str`, which
                // panics on a nick this build lacks. Look the nick up instead.
                // The same knob is an enum on one element and flags on another
                // (x264's `tune`), so both are accepted.
                if let Ok(spec) = spec.clone().downcast::<glib::ParamSpecEnum>() {
                    let class = spec.enum_class();
                    return class
                        .value_by_nick(nick)
                        .map(|value| value.to_value(&class));
                }
                let class = spec.downcast::<glib::ParamSpecFlags>().ok()?.flags_class();
                return class
                    .value_by_nick(nick)
                    .map(|value| value.to_value(&class));
            }
        };
        // Integers are coerced to the property's width and clamped to its
        // range: GObject rejects an out-of-range value instead of clamping
        // it, and the encoder would silently start with its default.
        macro_rules! integer {
            ($kind:ty, $spec:ty) => {
                if let Ok(bound) = spec.clone().downcast::<$spec>() {
                    let (low, high) = (i128::from(bound.minimum()), i128::from(bound.maximum()));
                    return Some((value.clamp(low, high) as $kind).to_value());
                }
            };
        }
        integer!(u32, glib::ParamSpecUInt);
        integer!(i32, glib::ParamSpecInt);
        integer!(u64, glib::ParamSpecUInt64);
        integer!(i64, glib::ParamSpecInt64);
        None
    }
}

/// Tuned encoder properties for one recording.
fn settings(encoder: Encoder, tuning: Tuning) -> Vec<Setting> {
    let bitrate = tuning.bitrate_kbps;
    let gop = tuning.gop();
    let by_profile = |balanced: i32, high: i32, maximum: i32| match tuning.profile {
        Profile::Balanced => balanced,
        Profile::High => high,
        Profile::Maximum => maximum,
    };
    match encoder.family {
        Family::Nvenc => {
            // The high-performance preset on every profile: it keeps up with
            // a 4K desktop, where the quality presets queue frames behind the
            // encoder and trip the stall watchdog. Quality comes from
            // adaptive quantization instead.
            let mut settings = vec![
                Setting::Choice("preset", "hp"),
                Setting::Choice("rc-mode", "cbr"),
                Setting::Number("bitrate", bitrate),
                Setting::Number("gop-size", gop),
                Setting::Number("bframes", 0),
            ];
            if tuning.profile >= Profile::High {
                settings.push(Setting::Flag("spatial-aq", true));
            }
            if tuning.profile == Profile::Maximum {
                settings.push(Setting::Flag("temporal-aq", true));
            }
            settings
        }
        Family::Va => {
            // Every rate-control mode but CQP is accepted at negotiation and
            // then fails on real drivers, so quality is driven by per-frame
            // quantizers (lower is better). The low-power encoder is a fixed
            // function block: it has no CABAC and ignores the usage target.
            let low_power = encoder.factory == "vah264lpenc";
            let qp = by_profile(30, 27, 24);
            let mut settings = vec![
                Setting::Choice("rate-control", "cqp"),
                // The `va` plugin and the legacy plugin name these differently.
                Setting::Signed("qp-i", qp),
                Setting::Signed("qp-p", qp + 2),
                Setting::Number("key-int-max", gop),
                Setting::Number("b-frames", 0),
            ];
            if !low_power {
                // 1 is the slowest and best usage; 7 the fastest.
                settings.push(Setting::Number("target-usage", by_profile(7, 4, 1) as u32));
                settings.push(Setting::Flag("cabac", true));
            }
            settings
        }
        Family::Vaapi => {
            let qp = by_profile(30, 27, 24);
            vec![
                Setting::Choice("rate-control", "cqp"),
                Setting::Signed("init-qp", qp),
                // Offsets of P and B frames from the initial quantizer.
                Setting::Signed("qp-ip", 2),
                Setting::Signed("qp-ib", 2),
                Setting::Number("keyframe-period", gop),
                Setting::Number("max-bframes", 0),
                Setting::Flag("cabac", true),
            ]
        }
        Family::Qsv => vec![
            Setting::Choice("rate-control", "cbr"),
            Setting::Number("bitrate", bitrate),
            Setting::Number("gop-size", gop),
        ],
        Family::X264 => vec![
            // ultrafast cost a lot of quality; the CPU path is someone's only
            // encoder, and these three keep pace with 720p on one thread.
            Setting::Choice(
                "speed-preset",
                match tuning.profile {
                    Profile::Balanced => "veryfast",
                    Profile::High => "faster",
                    Profile::Maximum => "fast",
                },
            ),
            Setting::Choice("tune", "zerolatency"),
            Setting::Choice("pass", "qual"),
            Setting::Signed("quantizer", by_profile(23, 20, 17)),
            Setting::Number("key-int-max", gop),
            Setting::Number("threads", 1),
            Setting::Flag("sliced-threads", true),
            Setting::Flag("qos", true),
        ],
        Family::OpenH264 => vec![
            Setting::Choice("usage-type", "screen"),
            Setting::Choice("rate-control", "bitrate"),
            // openh264enc counts bits per second.
            Setting::Number("bitrate", bitrate.saturating_mul(1000)),
            Setting::Number("gop-size", gop),
            Setting::Choice(
                "complexity",
                match tuning.profile {
                    Profile::Balanced => "low",
                    Profile::High => "medium",
                    Profile::Maximum => "high",
                },
            ),
            // One slice per thread: slice parallelism keeps a frame's encode
            // short without a lookahead thread pool.
            Setting::Choice("slice-mode", "auto"),
            Setting::Number("multi-thread", threads()),
        ],
    }
}

fn threads() -> u32 {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 4) as u32
}

/// Applies a recording's tuned properties to an encoder element and returns
/// the properties that were set. Unknown names and enum nicks are skipped.
pub fn tune(element: &gst::Element, encoder: Encoder, tuning: Tuning) -> Vec<&'static str> {
    apply(element, settings(encoder, tuning))
}

/// Sets typed properties on any element, skipping the ones it does not have
/// or cannot take, and returns the names that were set.
pub fn apply(
    element: &gst::Element,
    settings: impl IntoIterator<Item = Setting>,
) -> Vec<&'static str> {
    settings
        .into_iter()
        .filter_map(|setting| {
            let name = setting.name();
            let spec = element.find_property(name)?;
            element.set_property(name, setting.value(spec)?);
            Some(name)
        })
        .collect()
}

/// Whether an encoder's source template can produce High Profile. Asking for
/// a profile the factory does not advertise fails negotiation, and no
/// recording would start.
#[must_use]
pub fn advertises_high_profile(caps: &gst::Caps) -> bool {
    static WANT: std::sync::OnceLock<gst::Caps> = std::sync::OnceLock::new();
    WANT.get_or_init(|| {
        gst::Caps::builder("video/x-h264")
            .field("profile", "high")
            .build()
    })
    .can_intersect(caps)
}

#[must_use]
pub fn high_profile(encoder: Encoder) -> bool {
    gst::ElementFactory::find(encoder.factory).is_some_and(|factory| {
        factory
            .static_pad_templates()
            .iter()
            .filter(|template| template.direction() == gst::PadDirection::Src)
            .map(|template| template.caps())
            .any(|caps| advertises_high_profile(&caps))
    })
}

/// Factories that advertise High Profile on their pad template but did not
/// deliver it when asked. Advertising is not the same as producing: an
/// encoder whose template lists `high` can still emit Constrained Baseline,
/// and the request then fails negotiation.
fn undelivered_high_profile() -> &'static Mutex<HashSet<&'static str>> {
    static REJECTED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    REJECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether a chain asks this encoder for High Profile: only where the
/// factory advertises it and an encode has not shown that it cannot deliver.
#[must_use]
pub fn requests_high_profile(encoder: Encoder) -> bool {
    crate::ensure_gst_init().is_ok()
        && high_profile(encoder)
        && !undelivered_high_profile()
            .lock()
            .is_ok_and(|rejected| rejected.contains(encoder.factory))
}

/// The frame conversion ahead of an encoder, at the size the recording asks
/// for. GPU chains scale on the GPU (CUDA or VA post-processing) so frames
/// never leave VRAM; system-memory chains are scaled ahead of the chain, in
/// the recording prefix, where the captured size is known exactly.
#[must_use]
pub fn conversion(encoder: Encoder, tuning: Tuning) -> String {
    let Some((width, height)) = tuning.output else {
        return encoder.conversion.to_owned();
    };
    match encoder.family {
        Family::Nvenc if encoder.conversion.starts_with("cudaupload") => format!(
            "cudaupload ! cudaconvertscale ! video/x-raw(memory:CUDAMemory),format=NV12,width={width},height={height}"
        ),
        Family::Va if encoder.conversion == VA_GPU => format!(
            "vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={width},height={height}"
        ),
        _ => encoder.conversion.to_owned(),
    }
}

/// Whether a resolution cap for this recording is applied ahead of the
/// encoder chain (on the CPU, in the recording prefix) rather than inside it
/// on the GPU.
#[must_use]
pub fn scales_in_prefix(encoder: Encoder, tuning: Tuning) -> bool {
    tuning.output.is_some() && conversion(encoder, tuning) == encoder.conversion
}

/// The `videoscale` method for a profile. Better methods cost more CPU, which
/// only matters on the CPU paths.
#[must_use]
pub fn scale_method(profile: Profile) -> &'static str {
    match profile {
        Profile::Balanced => "bilinear",
        Profile::High => "catrom",
        Profile::Maximum => "lanczos",
    }
}

/// Builds the encoder chain for one recording: frame conversion, the tuned
/// encoder, the parser, and the High Profile request.
pub fn build_chain(encoder: Encoder, tuning: Tuning) -> Result<gst::Bin> {
    crate::ensure_gst_init()?;
    if gst::ElementFactory::find(encoder.factory).is_none() {
        bail!("{} is not installed", encoder.factory);
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        "clippy-cord-encoder-{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let profile = if requests_high_profile(encoder) {
        " ! capsfilter caps=video/x-h264,profile=high"
    } else {
        ""
    };
    // Ghost pads: the chain is linked into the pipeline as one element.
    let bin = gst::parse::bin_from_description(
        &format!(
            "{} ! {} name={name} ! h264parse config-interval=-1{profile}",
            conversion(encoder, tuning),
            encoder.factory
        ),
        true,
    )?;
    let element = bin
        .by_name(&name)
        .context("Encoder is missing from its chain")?;
    tune(&element, encoder, tuning);
    Ok(bin)
}

/// The text of an encoder chain, for diagnostics.
#[must_use]
pub fn chain(encoder: Encoder) -> String {
    format!(
        "{} ! {} ! h264parse config-interval=-1",
        encoder.conversion, encoder.factory
    )
}

pub fn probe(encoder: Encoder) -> Result<()> {
    probe_within(encoder, Tuning::default(), 6)
}

fn probe_within(encoder: Encoder, tuning: Tuning, seconds: u64) -> Result<()> {
    crate::ensure_gst_init()?;
    let asked_high = requests_high_profile(encoder);
    let result = encode(encoder, tuning, seconds);
    if result.is_ok() || !asked_high {
        return result;
    }
    // The only thing unverified in that chain is the profile request, so
    // try once without it before declaring the encoder unusable.
    if let Ok(mut rejected) = undelivered_high_profile().lock() {
        rejected.insert(encoder.factory);
    }
    match encode(encoder, tuning, seconds) {
        Ok(()) => {
            eprintln!(
                "Encoder {} advertises High Profile but does not produce it; recording without the request.",
                encoder.label
            );
            Ok(())
        }
        Err(error) => {
            if let Ok(mut rejected) = undelivered_high_profile().lock() {
                rejected.remove(encoder.factory);
            }
            Err(error)
        }
    }
}

fn encode(encoder: Encoder, tuning: Tuning, seconds: u64) -> Result<()> {
    let chain = build_chain(encoder, tuning)?;
    let pipeline = gst::Pipeline::new();
    let source = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", 3i32)
        .build()?;
    // A capped encode is fed a frame that needs the cap: half again as large.
    let (width, height) = tuning
        .output
        .map_or((1280, 720), |(w, h)| (w * 3 / 2, h * 3 / 2));
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", width as i32)
                .field("height", height as i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()?;
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()?;
    pipeline.add_many([&source, &caps, chain.upcast_ref(), &sink])?;
    gst::Element::link_many([&source, &caps, chain.upcast_ref(), &sink])?;
    let result = (|| {
        pipeline
            .set_state(gst::State::Playing)
            .context("Encoder could not start")?;
        let bus = pipeline.bus().context("Encoder has no message bus")?;
        let message = bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(seconds),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .context("Encoder did not produce frames in time")?;
        match message.view() {
            gst::MessageView::Eos(_) => Ok(()),
            gst::MessageView::Error(error) => bail!(
                "{}: {} ({})",
                encoder.label,
                error.error(),
                error.debug().unwrap_or_default()
            ),
            _ => unreachable!(),
        }
    })();
    // A wedged NVENC session never finishes NULL. Bound it so the probe cannot
    // pin the recorder thread the way a stalled recording used to.
    null_bounded(pipeline, Duration::from_secs(2));
    result
}

fn null_bounded(pipeline: gst::Pipeline, timeout: Duration) {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("clippy-cord-teardown".into())
        .spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
            let _ = tx.send(());
        });
    let _ = rx.recv_timeout(timeout);
}

/// One more pass over NVENC when the startup probe ran while the GPU was busy.
/// Stops at the first encoder that produces frames so recording is not stuck
/// on the CPU fallback for the rest of the session.
pub fn retry_nvidia() -> Vec<Encoder> {
    let mut found = Vec::new();
    for encoder in CANDIDATES
        .iter()
        .copied()
        .filter(|encoder| encoder.factory == "nvh264enc")
    {
        match probe_within(encoder, Tuning::default(), 3) {
            Ok(()) => {
                found.push(encoder);
                break;
            }
            Err(error) => {
                eprintln!("Encoder {} still unavailable: {error:#}", encoder.label);
            }
        }
    }
    found
}

/// Factory presence is insufficient: drivers/plugins can exist without a
/// usable GPU. Encode real frames before advertising hardware support.
pub fn available() -> Vec<Encoder> {
    CANDIDATES
        .iter()
        .copied()
        .filter(|encoder| match probe(*encoder) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("Encoder {} unavailable: {error:#}", encoder.label);
                false
            }
        })
        .collect()
}

#[must_use]
pub fn installed(factory: &str) -> bool {
    gst::ElementFactory::find(factory).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;
    use std::sync::Arc;

    fn software(factory: &str) -> Option<Encoder> {
        installed(factory)
            .then(|| CANDIDATES.iter().copied().find(|e| e.factory == factory))
            .flatten()
    }

    /// Reads an integer value of any width.
    fn number(value: Option<glib::Value>) -> Option<i128> {
        let value = value?;
        value
            .get::<u32>()
            .map(i128::from)
            .or_else(|_| value.get::<i32>().map(i128::from))
            .or_else(|_| value.get::<u64>().map(i128::from))
            .or_else(|_| value.get::<i64>().map(i128::from))
            .ok()
    }

    /// The single profile named by negotiated caps.
    fn profile_of(caps: &gst::Caps) -> Option<String> {
        let text = caps.to_string();
        let rest = text.split("profile=(string)").nth(1)?;
        Some(
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect(),
        )
    }

    /// The H.264 profile an encoder actually negotiates, whatever its pad
    /// template advertises.
    fn emits_high_profile(encoder: Encoder) -> bool {
        crate::ensure_gst_init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=3 ! video/x-raw,width=1280,height=720,framerate=30/1 ! \
             {} ! {} name=probe-encoder ! h264parse name=probe-parse ! fakesink sync=false",
            encoder.conversion, encoder.factory
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        tune(
            &pipeline.by_name("probe-encoder").unwrap(),
            encoder,
            Tuning::default(),
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("the encoder answered");
        let caps = pipeline
            .by_name("probe-parse")
            .and_then(|parse| parse.static_pad("src"))
            .and_then(|pad| pad.current_caps());
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(message.view(), gst::MessageView::Eos(_)),
            "{} did not encode: {:?}",
            encoder.label,
            message.view()
        );
        profile_of(caps.as_ref().expect("the parser negotiated caps")).is_some_and(|p| p == "high")
    }

    #[test]
    fn hardware_precedes_software_and_the_plugin_bad_floor_is_last() {
        let first_software = CANDIDATES
            .iter()
            .position(|encoder| !encoder.hardware)
            .expect("there is a software encoder");
        assert!(
            CANDIDATES[..first_software]
                .iter()
                .all(|encoder| encoder.hardware)
        );
        assert!(
            CANDIDATES[first_software..]
                .iter()
                .all(|encoder| !encoder.hardware)
        );
        // x264 (plugins-ugly) is preferred; OpenH264 (plugins-bad) covers
        // installs without it.
        assert!(CANDIDATES.contains(&X264));
        assert_eq!(CANDIDATES.last().unwrap().factory, "openh264enc");
        let factories: Vec<&str> = CANDIDATES.iter().map(|encoder| encoder.factory).collect();
        for missing in ["vah264lpenc", "openh264enc", "vah264enc", "vaapih264enc"] {
            assert!(
                factories.contains(&missing),
                "{missing} is not in the ladder"
            );
        }
        // A machine with only the low-power VA encoder must reach it without
        // leaving the hardware rungs.
        let low_power = CANDIDATES
            .iter()
            .position(|encoder| encoder.factory == "vah264lpenc")
            .unwrap();
        assert!(CANDIDATES[low_power].hardware);
    }

    #[test]
    fn software_encoders_produce_actual_frames() {
        crate::ensure_gst_init().unwrap();
        probe(X264).unwrap();
        if let Some(openh264) = software("openh264enc") {
            probe(openh264).unwrap();
        }
    }

    /// The model is cosmic-recorder's `every_profile_actually_encodes`: every
    /// profile must encode real frames on every encoder this machine has,
    /// because a tuning that only fails at encode time is indistinguishable
    /// from a broken encoder to the user.
    #[test]
    fn every_present_encoder_encodes_with_every_profile() {
        crate::ensure_gst_init().unwrap();
        let mut checked = Vec::new();
        for encoder in CANDIDATES {
            if !installed(encoder.factory) || checked.contains(&encoder.factory) {
                continue;
            }
            checked.push(encoder.factory);
            for profile in Profile::ALL {
                let tuning = Tuning {
                    profile,
                    bitrate_kbps: 12_000,
                    fps: 30,
                    ..Tuning::default()
                };
                probe_within(*encoder, tuning, 6).unwrap_or_else(|error| {
                    panic!(
                        "{} at {:?} did not encode: {error:#}",
                        encoder.label, profile
                    )
                });
                // ...and with a resolution cap, which every chain that
                // scales on the GPU has to accept.
                let capped = Tuning {
                    output: Some((1280, 720)),
                    ..tuning
                };
                if !scales_in_prefix(*encoder, capped) {
                    encode(*encoder, capped, 6).unwrap_or_else(|error| {
                        panic!(
                            "{} at {:?} did not scale on the GPU: {error:#}",
                            encoder.label, profile
                        )
                    });
                }
            }
        }
        assert!(
            checked.contains(&"x264enc"),
            "the test machine needs the x264 encoder"
        );
    }

    #[test]
    fn unknown_properties_and_enum_nicks_are_skipped_not_fatal() {
        crate::ensure_gst_init().unwrap();
        let element = gst::ElementFactory::make("x264enc").build().unwrap();
        let applied = tune(&element, X264, Tuning::default());
        for name in ["speed-preset", "tune", "pass", "key-int-max", "threads"] {
            assert!(applied.contains(&name), "{name} was skipped: {applied:?}");
        }
        assert_eq!(element.property::<u32>("key-int-max"), 60);
        assert_eq!(element.property::<u32>("threads"), 1);
        // Only x264's own knobs (bitrate, gop-size, b-frames) can answer the
        // NVENC list; the NVENC-specific ones must change nothing.
        let nvenc_knobs = Encoder {
            family: Family::Nvenc,
            ..X264
        };
        let leaked = tune(&element, nvenc_knobs, Tuning::default());
        for name in ["preset", "rc-mode", "spatial-aq", "temporal-aq"] {
            assert!(
                !leaked.contains(&name),
                "{name} leaked onto x264: {leaked:?}"
            );
        }
        assert_eq!(tune(&element, nvenc_knobs, Tuning::default()), leaked);
        let spec = element.find_property("speed-preset").unwrap();
        assert!(
            Setting::Choice("speed-preset", "not-a-preset")
                .value(spec.clone())
                .is_none()
        );
        // x264's `tune` is flags here and an enum on other builds; the nick
        // must land either way, because without `zerolatency` x264 buffers
        // frames behind a lookahead.
        let tune_spec = element.find_property("tune").unwrap();
        assert!(
            Setting::Choice("tune", "zerolatency")
                .value(tune_spec.clone())
                .is_some(),
            "tune is {:?}",
            tune_spec.type_()
        );
        assert!(
            Setting::Choice("tune", "ZeroLatency")
                .value(tune_spec)
                .is_none()
        );
        assert!(
            Setting::Number("speed-preset", 4)
                .value(spec.clone())
                .is_none()
        );
        assert!(Setting::Flag("speed-preset", true).value(spec).is_none());
        assert!(
            tune(&element, X264, Tuning::default()) == applied,
            "tuning is deterministic"
        );
    }

    #[test]
    fn out_of_range_and_mismatched_numbers_follow_the_property() {
        crate::ensure_gst_init().unwrap();
        let x264 = gst::ElementFactory::make("x264enc").build().unwrap();
        // Whatever integer width the property uses, a u32 setting lands on it.
        assert_eq!(
            number(Setting::Number("threads", 3).value(x264.find_property("threads").unwrap())),
            Some(3)
        );
        // x264 `quantizer` tops out well below this; the value is clamped, so
        // the encoder does not start with its default instead.
        let quantizer = x264.find_property("quantizer").unwrap();
        // Whichever integer width this build uses, the ceiling is the property's.
        let high = match quantizer.clone().downcast::<glib::ParamSpecUInt>() {
            Ok(bound) => i128::from(bound.maximum()),
            Err(quantizer) => quantizer
                .downcast::<glib::ParamSpecInt>()
                .map(|bound| i128::from(bound.maximum()))
                .unwrap(),
        };
        assert_eq!(
            number(Setting::Signed("quantizer", i32::MAX).value(quantizer)),
            Some(high)
        );
        if installed("voaacenc") {
            let aac = gst::ElementFactory::make("voaacenc").build().unwrap();
            // voaacenc caps its bitrate at 320 kbit/s.
            assert_eq!(
                number(
                    Setting::Number("bitrate", 999_999)
                        .value(aac.find_property("bitrate").unwrap())
                ),
                Some(320_000)
            );
        }
    }

    #[test]
    fn high_profile_is_requested_only_where_advertised() {
        crate::ensure_gst_init().unwrap();
        assert!(advertises_high_profile(
            &gst::Caps::from_str("video/x-h264,profile=high").unwrap()
        ));
        assert!(advertises_high_profile(
            &gst::Caps::from_str("video/x-h264,profile={ baseline, main, high }").unwrap()
        ));
        assert!(
            !advertises_high_profile(
                &gst::Caps::from_str("video/x-h264,profile={ constrained-baseline, main }")
                    .unwrap()
            ),
            "an unadvertised profile would fail negotiation"
        );
        assert!(
            !advertises_high_profile(
                &gst::Caps::from_str("video/x-h264,profile=high-4:4:4").unwrap()
            ),
            "\"high-4:4:4\" only looks like High Profile to a text search"
        );
        // x264 advertises it, so its chain asks for it.
        assert!(high_profile(X264));
        let chain = build_chain(X264, Tuning::default()).unwrap();
        assert!(
            chain
                .children()
                .iter()
                .filter(|element| element.factory().is_some_and(|f| f.name() == "capsfilter"))
                .any(|element| element
                    .property::<gst::Caps>("caps")
                    .to_string()
                    .contains("profile=(string)high")),
            "the High Profile request is missing from the chain"
        );
    }

    /// A factory can advertise High Profile on its pad template and still
    /// emit another profile. The request then fails negotiation, so it is
    /// verified by encoding and dropped where it is not delivered.
    #[test]
    fn a_high_profile_request_is_verified_by_encoding() {
        crate::ensure_gst_init().unwrap();
        if let Some(openh264) = software("openh264enc") {
            assert!(
                high_profile(openh264),
                "the test relies on the advertisement"
            );
            probe(openh264).expect("openh264enc must stay usable either way");
            assert_eq!(
                requests_high_profile(openh264),
                emits_high_profile(openh264),
                "the chain asks for High Profile exactly when the encoder produces it"
            );
        }
        assert!(requests_high_profile(X264) && emits_high_profile(X264));
        assert!(!high_profile(Encoder {
            factory: "no-such-encoder",
            ..X264
        }));
    }

    /// The tunings this machine may not have the hardware for are still
    /// checked, so the rate-control findings stay in the source.
    #[test]
    fn every_family_has_a_sensible_tuning() {
        let tuning = Tuning {
            profile: Profile::Maximum,
            bitrate_kbps: 12_000,
            fps: 60,
            ..Tuning::default()
        };
        let names = |encoder: Encoder| {
            settings(encoder, tuning)
                .iter()
                .map(|setting| setting.name())
                .collect::<Vec<_>>()
        };
        let find = |factory: &str| CANDIDATES.iter().copied().find(|e| e.factory == factory);
        let va = find("vah264enc").unwrap();
        let low_power = find("vah264lpenc").unwrap();
        let vaapi = find("vaapih264enc").unwrap();
        // Rate-control modes other than CQP are accepted and then fail on
        // real VA drivers, so no bitrate is involved.
        for encoder in [va, low_power, vaapi] {
            let list = names(encoder);
            assert!(
                list.contains(&"rate-control") && !list.contains(&"bitrate"),
                "{list:?}"
            );
            assert!(
                settings(encoder, tuning).contains(&Setting::Choice("rate-control", "cqp")),
                "{:?} is not driven by constant quantizer",
                encoder.label
            );
        }
        assert!(names(va).contains(&"cabac"));
        assert!(
            !names(low_power).contains(&"cabac"),
            "the low-power block has no CABAC"
        );
        assert!(names(vaapi).contains(&"init-qp") && names(vaapi).contains(&"keyframe-period"));
        // Two seconds of keyframes at the recording's frame rate.
        for encoder in [find("nvh264enc").unwrap(), X264, low_power] {
            let list = settings(encoder, tuning);
            let gop = list.iter().find_map(|setting| match setting {
                Setting::Number(name, value) if matches!(*name, "gop-size" | "key-int-max") => {
                    Some(*value)
                }
                _ => None,
            });
            assert_eq!(gop, Some(120), "{:?}", encoder.label);
        }
        // The software floor uses content and slice threading settings.
        let openh264 = names(find("openh264enc").unwrap());
        for name in [
            "usage-type",
            "rate-control",
            "bitrate",
            "gop-size",
            "slice-mode",
        ] {
            assert!(openh264.contains(&name), "{name} missing: {openh264:?}");
        }
        // x264 is no longer pinned to ultrafast, and threads stay single.
        let x264 = names(X264);
        assert!(x264.contains(&"speed-preset") && x264.contains(&"threads"));
        assert!(settings(X264, tuning).contains(&Setting::Choice("speed-preset", "fast")));
    }

    /// Caps events arriving on a pad, in order.
    fn caps_on(pad: &gst::Pad) -> Arc<Mutex<Vec<String>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let collected = seen.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(caps) = info
                .event()
                .and_then(|event| event.structure())
                .and_then(|structure| structure.get::<gst::Caps>("caps").ok())
            {
                collected.lock().unwrap().push(caps.to_string());
            }
            gst::PadProbeReturn::Ok
        });
        seen
    }

    /// The recorder's head for GPU frames, as `record_prefix` spells it: the
    /// DMA-BUF is sampled into a 2D GL texture, which CUDA imports directly.
    const GL_TEXTURE: &str = "glupload ! glcolorconvert ! capsfilter caps=video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D";

    /// The NVENC GPU path: a GL texture is handed to CUDA and scaled there,
    /// so a resolution cap never costs a CPU download.
    #[test]
    fn nvenc_scales_a_gl_texture_on_the_gpu() {
        crate::ensure_gst_init().unwrap();
        let nvidia = CANDIDATES[0];
        let needed = [
            "glupload",
            "glcolorconvert",
            "cudaupload",
            "cudaconvertscale",
            nvidia.factory,
        ];
        if !needed.iter().all(|factory| installed(factory)) {
            eprintln!("skipped: no NVIDIA encoder or GL/CUDA elements on this machine");
            return;
        }
        let tuning = Tuning {
            output: Some((1280, 720)),
            ..Tuning::default()
        };
        assert!(
            !scales_in_prefix(nvidia, tuning),
            "the scale belongs inside the chain"
        );
        assert!(conversion(nvidia, tuning).contains("cudaconvertscale"));
        assert_eq!(conversion(nvidia, Tuning::default()), nvidia.conversion);
        // Built exactly the way the recorder builds it.
        assert!(!GL_TEXTURE.ends_with('!'));
        let prefix = gst::parse::bin_from_description(
            "queue ! glupload ! glcolorconvert ! capsfilter caps=video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D",
            true,
        )
        .unwrap();
        let chain = build_chain(nvidia, tuning).unwrap();
        let encoder = chain
            .children()
            .into_iter()
            .find(|element| {
                element
                    .factory()
                    .is_some_and(|f| f.name() == nvidia.factory)
            })
            .unwrap();
        let into_chain = caps_on(&prefix.static_pad("src").unwrap());
        let into_encoder = caps_on(&encoder.static_pad("sink").unwrap());
        let pipeline = gst::Pipeline::new();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("num-buffers", 30i32)
            .build()
            .unwrap();
        let size = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 1920i32)
                    .field("height", 1080i32)
                    .build(),
            )
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline
            .add_many([
                &source,
                &size,
                prefix.upcast_ref(),
                chain.upcast_ref(),
                &sink,
            ])
            .unwrap();
        gst::Element::link_many([
            &source,
            &size,
            prefix.upcast_ref(),
            chain.upcast_ref(),
            &sink,
        ])
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(30),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("the encoder answered");
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(message.view(), gst::MessageView::Eos(_)),
            "{:?}",
            message.view()
        );
        let into_encoder = into_encoder.lock().unwrap();
        assert!(
            into_encoder.iter().any(|caps| {
                caps.contains("CUDAMemory")
                    && caps.contains("width=(int)1280")
                    && caps.contains("height=(int)720")
            }),
            "the encoder was not fed a 1280x720 CUDA frame: {into_encoder:?}"
        );
        let into_chain = into_chain.lock().unwrap();
        assert!(
            into_chain
                .iter()
                .any(|caps| caps.contains("GLMemory") && caps.contains("width=(int)1920")),
            "the full frame must reach the chain as a GL texture: {into_chain:?}"
        );
    }

    #[test]
    fn aac_uses_the_best_installed_encoder_at_the_profile_bitrate() {
        crate::ensure_gst_init().unwrap();
        for profile in Profile::ALL {
            let description = aac(profile);
            let factory = description.split_whitespace().next().unwrap();
            assert!(
                AAC_ENCODERS.contains(&factory) && installed(factory),
                "{description}"
            );
            let bitrate: String = description
                .split("bitrate=")
                .nth(1)
                .unwrap()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            assert_eq!(bitrate, aac_bitrate(profile).to_string(), "{description}");
            let chosen = AAC_ENCODERS.iter().position(|f| *f == factory).unwrap();
            for better in &AAC_ENCODERS[..chosen] {
                assert!(
                    !installed(better),
                    "{better} should have been chosen over {factory}"
                );
            }
        }
        // The chain parses and builds on this install.
        gst::parse::bin_from_description(
            &format!(
                "audioconvert ! audio/x-raw,rate=48000,channels=2 ! {}",
                aac(Profile::High)
            ),
            true,
        )
        .unwrap();
    }
}
