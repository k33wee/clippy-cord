use std::fmt;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use gst::prelude::*;
use gst_video::prelude::*;

use crate::encoder::Setting;
use crate::encoder::{self, Encoder};
use crate::ensure_gst_init;
use crate::geometry::Crop;
use crate::output::Output;
use crate::portal::Capture;
use crate::quality::Quality;

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

#[derive(Debug)]
pub enum Command {
    /// Attaches a shared handle to the live capture: one recording per portal
    /// selection.
    Start {
        source: Arc<Source>,
        destination: PathBuf,
        audio: Vec<String>,
        crop: Crop,
        /// Mix rate matching the selected devices (see audio::Source::rate).
        sample_rate: u32,
        /// Profile, frame rate, and resolution cap.
        quality: Quality,
        /// Start with the recording held: the encoder and audio run and are
        /// proven, but nothing is written until `Resume` releases it. Used
        /// for a countdown, so recording starts the instant it ends.
        hold: bool,
    },
    Pause,
    Resume,
    /// Mutes or unmutes every selected microphone while the recording goes
    /// on. Output monitors (system audio) are not affected.
    SetMicMuted(bool),
    Stop,
}

/// Whether a recording source is a microphone rather than an output
/// monitor. Monitors are opened through their `.monitor` name (see
/// audio::discover); the test tone takes a microphone's place.
#[must_use]
fn is_microphone(device: &str) -> bool {
    !device.ends_with(".monitor")
}

/// The audio branch's elements, and a gate per microphone that drops its
/// buffers while it is muted. The source keeps running, and the mixer's
/// silence anchor keeps the track continuous, so a muted stretch is silence
/// on the timeline rather than a hole in it.
struct Audio {
    elements: Vec<gst::Element>,
    microphones: Vec<Arc<AtomicBool>>,
}

#[derive(Clone, Debug)]
pub enum Event {
    Ready(Vec<Encoder>),
    Started {
        encoder: Encoder,
    },
    Paused(Duration),
    Resumed(Duration),
    /// The microphones are muted (true) or capturing again.
    MicMuted(bool),
    /// A held recording was stopped before it was released. Nothing was
    /// written and no file is left behind.
    Abandoned,
    Finished(PathBuf),
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Controller(mpsc::Sender<Command>);

impl Controller {
    pub fn send(&self, command: Command) -> Result<()> {
        self.0
            .send(command)
            .map_err(|_| anyhow::anyhow!("The recording service has stopped. Restart Clippy Cord."))
    }
}

/// xdg-desktop-portal-cosmic allows exactly one PipeWire remote per screencast
/// session; a second `OpenPipeWireRemote` never yields frames. The source
/// therefore opens that single remote once and keeps one pipeline alive: the
/// preview taps a tee, and the encoder branch attaches for recording.
pub struct Source {
    pipeline: gst::Pipeline,
    tee: gst::Element,
    record_pad: OnceLock<gst::Pad>,
    width: u32,
    height: u32,
    /// Negotiated capture memory. GPU frames must not go through a CPU
    /// colorspace conversion.
    frame_memory: FrameMemory,
    /// Keeps the single portal remote open for the capture's lifetime; the
    /// pipeline must reach NULL before this closes. Taken in Drop and closed
    /// on the teardown thread, after NULL, so a wedged encoder cannot block
    /// the UI thread inside Drop.
    #[allow(dead_code)] // held for lifetime only; closing happens via Drop order
    fd: Option<OwnedFd>,
    #[allow(dead_code)] // held for lifetime only; Drop closes the portal session
    capture: Option<Arc<Capture>>,
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Source")
            .field("size", &(self.width, self.height))
            .finish_non_exhaustive()
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let pipeline = self.pipeline.clone();
        let fd = self.fd.take();
        let capture = self.capture.take();
        // NULL waits for every streaming thread. A stalled NVENC never returns,
        // so the wait runs off the caller (UI or recorder) thread. The portal
        // fd stays open until that wait finishes.
        let _ = std::thread::Builder::new()
            .name("clippy-cord-teardown".into())
            .spawn(move || {
                let _ = pipeline.set_state(gst::State::Null);
                drop(fd);
                drop(capture);
            });
    }
}

fn rgba_frame(sample: &gst::Sample) -> Result<Snapshot> {
    let info =
        gst_video::VideoInfo::from_caps(sample.caps().context("Capture returned no format")?)?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(
        sample.buffer().context("Capture returned no frame")?,
        &info,
    )?;
    let stride = usize::try_from(frame.plane_stride()[0]).context("Invalid stride")?;
    let (width, height) = (info.width(), info.height());
    let row_bytes = width as usize * 4;
    let plane = frame.plane_data(0)?;
    let mut rgba = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as usize {
        rgba.extend_from_slice(
            plane
                .get(row * stride..row * stride + row_bytes)
                .context("Incomplete frame")?,
        );
    }
    Ok(Snapshot {
        width,
        height,
        rgba: rgba.into(),
    })
}

impl Snapshot {
    /// A display-sized copy. Crop math stays on the full `width`/`height`.
    pub fn thumbnail(&self, max_width: u32) -> (u32, u32, Vec<u8>) {
        let max_width = max_width.max(1);
        if self.width <= max_width || self.width == 0 || self.height == 0 {
            return (self.width, self.height, self.rgba.to_vec());
        }
        let width = max_width;
        let height =
            (u64::from(self.height) * u64::from(width) / u64::from(self.width)).max(1) as u32;
        let mut out = vec![0u8; width as usize * height as usize * 4];
        let src_w = self.width as usize;
        for y in 0..height as usize {
            let src_y = y * self.height as usize / height as usize;
            for x in 0..width as usize {
                let src_x = x * src_w / width as usize;
                let si = (src_y * src_w + src_x) * 4;
                let di = (y * width as usize + x) * 4;
                if si + 4 <= self.rgba.len() {
                    out[di..di + 4].copy_from_slice(&self.rgba[si..si + 4]);
                }
            }
        }
        (width, height, out)
    }
}

/// The recording's clock: nanoseconds of wall time since the recording
/// started or was last resumed, with pauses left out.
///
/// Both tracks are judged against it. The capture delivers a frame only when
/// the screen changes, so the old rule of "one frame step per video buffer"
/// compressed every idle stretch out of the file and, because audio was
/// allowed to run only slightly ahead of the last frame, cut the audio too.
#[derive(Debug, Default)]
struct Timeline {
    /// When the clock was last set, and the value it was set to.
    origin: std::sync::Mutex<Option<(Instant, u64)>>,
    /// Where the last video frame was placed, so a resume continues from
    /// the video's own position rather than a value from another recording.
    video: AtomicU64,
}

impl Timeline {
    fn now(&self) -> u64 {
        let mut origin = lock(&self.origin);
        match *origin {
            None => {
                *origin = Some((Instant::now(), 0));
                0
            }
            Some((at, base)) => elapsed(at, base, Instant::now()),
        }
    }

    /// Continues from `base` now, leaving out whatever came before: the
    /// stretch since the last frame (a pause) is not part of the recording.
    fn realign(&self, base: u64) {
        *lock(&self.origin) = Some((Instant::now(), base));
    }

    /// Starts over from zero, as releasing a held recording does.
    fn restart(&self) {
        self.video.store(0, Ordering::Release);
        self.realign(0);
    }

    /// Continues from the last video frame, as a resume does.
    fn realign_to_video(&self) {
        self.realign(self.video.load(Ordering::Acquire));
    }
}

fn elapsed(at: Instant, base: u64, now: Instant) -> u64 {
    base.saturating_add(
        u64::try_from(now.saturating_duration_since(at).as_nanos()).unwrap_or(u64::MAX),
    )
}

/// Where a video frame that reaches the muxer `elapsed` nanoseconds into the
/// recording is placed: the frame-grid point nearest to now, and never
/// earlier than one frame after the previous one.
#[must_use]
fn video_stamp(previous: Option<u64>, elapsed: u64, interval: u64) -> u64 {
    let interval = interval.max(1);
    let nearest = elapsed.saturating_add(interval / 2) / interval * interval;
    match previous {
        None => interval,
        Some(previous) => previous.saturating_add(interval).max(nearest),
    }
}

/// Whether an audio packet stamped `candidate` may be written: audio may run
/// a little ahead of the recording clock, never far ahead of it.
#[must_use]
fn audio_within_lead(candidate: u64, elapsed: u64) -> bool {
    candidate <= elapsed.saturating_add(AUDIO_LEAD)
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // The lock is only ever held for a few instructions; a poisoned lock
    // must not take the recording down with it.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Per-pad content clock. The first buffer seeds the clock at the shared
/// video anchor (audio pads wait for it, since USB microphones can timestamp
/// on the system monotonic clock, and keeping their raw first stamp imported
/// a multi-minute offset into the file duration). Later buffers advance by
/// the original timestamp delta clamped to real time, so a pause gap
/// collapses instead of landing in the file.
struct PadClock {
    started: AtomicBool,
    last_out: AtomicU64,
    prev_orig: AtomicU64,
}

impl PadClock {
    fn new() -> Self {
        Self {
            started: AtomicBool::new(false),
            last_out: AtomicU64::new(0),
            prev_orig: AtomicU64::new(0),
        }
    }

    /// Claims the first-buffer slot once; true only for the first caller.
    fn take_started(&self) -> bool {
        self.started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Seeds the clock at `base` and starts pacing from `orig`.
    fn begin(&self, base: u64, orig: u64) {
        self.last_out.store(base, Ordering::Release);
        self.prev_orig.store(orig, Ordering::Release);
    }

    /// The value a span advance would produce, without committing it.
    fn peek_span(&self, span: u64) -> u64 {
        self.last_out
            .load(Ordering::Acquire)
            .saturating_add(span.clamp(1_000_000, 50_000_000))
    }

    /// Forgets everything so far, as if no buffer had arrived: the next
    /// buffer is the first again. The muxer has seen none of the earlier
    /// buffers, so their stamps need not be continued.
    fn reset(&self) {
        self.started.store(false, Ordering::Release);
        self.last_out.store(0, Ordering::Release);
        self.prev_orig.store(0, Ordering::Release);
    }

    /// Moves the clock to a value computed elsewhere (video: the frame grid).
    fn set(&self, next: u64) {
        self.last_out.store(next, Ordering::Release);
    }

    /// Advances by a concrete span (audio: samples carried by the buffer).
    fn advance_span(&self, span: u64) -> u64 {
        let next = self
            .last_out
            .load(Ordering::Acquire)
            .saturating_add(span.clamp(1_000_000, 50_000_000));
        self.last_out.store(next, Ordering::Release);
        next
    }
}

/// Opens the portal stream and grabs one still for the region picker.
///
/// The pipeline stays PLAYING for the whole session: pipewiresrc can deadlock
/// on PAUSED to PLAYING resumes, so pause is implemented on the data path.
/// The still branch is removed immediately. Leaving it linked converted every
/// display frame for a picture that is never shown again.
pub fn open(capture: Arc<Capture>) -> Result<(Source, Snapshot)> {
    ensure_gst_init()?;
    let fd = capture.open_remote()?;
    let raw = fd.as_raw_fd();
    let node = capture.node.to_string();
    // Prefer the compositor's DMA-BUF. Copying 3440x1440 at the display rate
    // into system memory, then converting it, was the recording's CPU cost.
    // A played pipewiresrc owns the portal's only stream, so a failed import
    // is not opened a second time.
    let built = match build_capture(raw, &node, CapturePath::Import) {
        Ok(built) => built,
        Err(failure) => match failure.stage {
            CaptureStage::Unused => {
                eprintln!(
                    "Direct capture import is unavailable ({}). Copying frames on the CPU instead.",
                    failure.error
                );
                match build_capture(raw, &node, CapturePath::Copy) {
                    Ok(built) => built,
                    Err(failure) => return Err(failure.error),
                }
            }
            CaptureStage::Started => return Err(failure.error),
        },
    };
    let source = Source {
        pipeline: built.pipeline,
        tee: built.tee,
        record_pad: OnceLock::new(),
        width: built.snapshot.width,
        height: built.snapshot.height,
        frame_memory: built.frame_memory,
        fd: Some(fd),
        capture: Some(capture),
    };
    source.drop_preview(None);
    Ok((source, built.snapshot))
}

/// How `pipewiresrc` takes frames from the portal stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapturePath {
    /// Keep the compositor buffer on the GPU.
    Import,
    /// Copy each frame into system memory.
    Copy,
}

/// Whether a failed capture may try the other path on the same portal fd.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureStage {
    /// `pipewiresrc` never reached PLAYING, so the fd is still unused.
    Unused,
    /// The portal stream is already claimed. Another open receives nothing.
    Started,
}

struct CaptureFailure {
    stage: CaptureStage,
    error: anyhow::Error,
}

/// Samples a DMA-BUF into a 2D GL texture.
///
/// The portal buffer arrives as an `external-oes` texture. `cudaupload` and
/// `gldownload` both read that target as black. `glcolorconvert` is the pass
/// that samples it, and the result stays in GL memory.
const SAMPLED_TEXTURE: &str = concat!(
    "glupload ! glcolorconvert ! ",
    "video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D ! "
);

/// Where negotiated capture frames live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameMemory {
    Gpu,
    System,
}

struct Opened {
    pipeline: gst::Pipeline,
    tee: gst::Element,
    snapshot: Snapshot,
    frame_memory: FrameMemory,
}

fn build_capture(fd: RawFd, node: &str, path: CapturePath) -> Result<Opened, CaptureFailure> {
    use std::str::FromStr;

    let pipeline = gst::Pipeline::default();
    let prepared = (|| -> Result<gst::Element> {
        let source = gst::ElementFactory::make("pipewiresrc")
            .property("fd", fd)
            .property("path", node)
            .property("do-timestamp", true)
            .property("keepalive-time", 1000i32)
            .property("always-copy", path == CapturePath::Copy) // Copy pulls each frame into RAM.
            .property("max-buffers", 6i32)
            .build()
            .context("PipeWire capture is unavailable. Install gstreamer1.0-pipewire.")?;
        let tee = gst::ElementFactory::make("tee").build()?;
        let queue = ghost_bin(
            "queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream",
        )?;
        let preview_description = match path {
            CapturePath::Import => format!(
                "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
                 {SAMPLED_TEXTURE}gldownload ! videoconvert n-threads=1 ! \
                 video/x-raw,format=RGBA ! \
                 appsink name=preview max-buffers=1 drop=true sync=false"
            ),
            CapturePath::Copy => concat!(
                "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! ",
                "videorate drop-only=true ! video/x-raw,framerate=30/1 ! ",
                "videoconvert n-threads=1 ! video/x-raw,format=RGBA ! ",
                "appsink name=preview max-buffers=1 drop=true sync=false"
            )
            .to_string(),
        };
        let preview = ghost_bin(&preview_description)?;
        // Keeps the tee linked after the still is discarded. An unlinked tee
        // errors the capture thread, and this sink only drops the buffer.
        let keepalive = ghost_bin(
            "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! fakesink sync=false async=false",
        )?;
        pipeline.add_many([
            &source,
            queue.upcast_ref(),
            &tee,
            preview.upcast_ref(),
            keepalive.upcast_ref(),
        ])?;
        if path == CapturePath::Import {
            let filter = gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::from_str("video/x-raw(memory:DMABuf); video/x-raw")
                        .context("Invalid capture caps")?,
                )
                .build()?;
            pipeline.add(&filter)?;
            gst::Element::link_many([&source, queue.upcast_ref(), &filter, &tee])?;
        } else {
            let rate = ghost_bin(
                "videorate drop-only=true ! video/x-raw,framerate=30/1 ! videoconvert n-threads=1",
            )?;
            pipeline.add(rate.upcast_ref::<gst::Element>())?;
            gst::Element::link_many([
                &source,
                queue.upcast_ref::<gst::Element>(),
                rate.upcast_ref::<gst::Element>(),
                &tee,
            ])?;
        }
        tee.link(preview.upcast_ref::<gst::Element>())?;
        tee.link(keepalive.upcast_ref::<gst::Element>())?;
        Ok(tee)
    })();
    let tee = match prepared {
        Ok(tee) => tee,
        Err(error) => return Err(capture_failure(pipeline, CaptureStage::Unused, error)),
    };
    if let Err(error) = pipeline.set_state(gst::State::Playing) {
        return Err(capture_failure(
            pipeline,
            CaptureStage::Started,
            anyhow::anyhow!("Capture pipeline could not start: {error}"),
        ));
    }
    let appsink = match pipeline
        .by_name("preview")
        .and_then(|element| element.downcast::<gst_app::AppSink>().ok())
        .context("Preview sink missing")
    {
        Ok(appsink) => appsink,
        Err(error) => return Err(capture_failure(pipeline, CaptureStage::Started, error)),
    };
    let (timeout, blanks) = match path {
        CapturePath::Import => (Duration::from_secs(4), LeadingBlank::Skip),
        CapturePath::Copy => (Duration::from_secs(8), LeadingBlank::Keep),
    };
    let sample = match first_frame(&pipeline, &appsink, timeout, blanks) {
        Ok(sample) => sample,
        Err(error) => return Err(capture_failure(pipeline, CaptureStage::Started, error)),
    };
    let snapshot = match rgba_frame(&sample) {
        Ok(snapshot) => snapshot,
        Err(error) => return Err(capture_failure(pipeline, CaptureStage::Started, error)),
    };
    // A black import is a texture that was never sampled. The portal fd is
    // already claimed, so this stays on the failed pipeline instead of
    // opening a second one that receives nothing.
    if path == CapturePath::Import && frame_is_blank(&snapshot.rgba) {
        return Err(capture_failure(
            pipeline,
            CaptureStage::Started,
            anyhow::anyhow!("Capture frames were blank. The screen buffer could not be read."),
        ));
    }
    let caps = tee.static_pad("sink").and_then(|pad| pad.current_caps());
    if let Some(caps) = caps.as_ref() {
        eprintln!("Capture format: {caps}");
    }
    let frame_memory = if caps.as_ref().is_some_and(gpu_memory) {
        FrameMemory::Gpu
    } else {
        FrameMemory::System
    };
    Ok(Opened {
        pipeline,
        tee,
        snapshot,
        frame_memory,
    })
}

/// What to do with an all-black frame at the start of the stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeadingBlank {
    /// Ignore it. An unsampled DMA-BUF is black until the 2D texture exists.
    Skip,
    /// Keep it. A copied frame can be a genuinely black picture.
    Keep,
}

fn first_frame(
    pipeline: &gst::Pipeline,
    sink: &gst_app::AppSink,
    timeout: Duration,
    blanks: LeadingBlank,
) -> Result<gst::Sample> {
    let deadline = Instant::now() + timeout;
    let bus = pipeline.bus().context("Capture has no bus")?;
    let mut saw_blank = false;
    while Instant::now() < deadline {
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
            if blanks == LeadingBlank::Skip {
                let snapshot = rgba_frame(&sample)?;
                if frame_is_blank(&snapshot.rgba) {
                    saw_blank = true;
                    continue;
                }
            }
            return Ok(sample);
        }
        while let Some(message) = bus.pop() {
            if let gst::MessageView::Error(error) = message.view() {
                bail!("{} ({})", error.error(), error.debug().unwrap_or_default());
            }
        }
    }
    if saw_blank {
        bail!("Capture frames were blank. The screen buffer could not be read.");
    }
    bail!(
        "No frames arrived. If this is a window, leave it visible and choose it again. Minimized windows produce nothing."
    )
}

#[must_use]
fn frame_is_blank(frame: &[u8]) -> bool {
    let (pixels, remainder) = frame.as_chunks::<4>();
    !pixels.is_empty() && remainder.is_empty() && pixels.iter().all(|pixel| pixel[..3] == [0, 0, 0])
}

#[must_use]
fn gpu_memory(caps: &gst::Caps) -> bool {
    (0..caps.size()).any(|index| {
        caps.features(index).is_some_and(|features| {
            features.contains("memory:DMABuf") || features.contains("memory:GLMemory")
        })
    })
}

/// `set_state(NULL)` on a half-started PipeWire pipeline can block. The
/// pipeline is moved onto a short-lived thread so tearing it down cannot
/// stick the caller.
fn retire(pipeline: gst::Pipeline) {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("clippy-cord-teardown".into())
        .spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
            let _ = tx.send(());
        });
    let _ = rx.recv_timeout(Duration::from_secs(2));
}

fn capture_failure(
    pipeline: gst::Pipeline,
    stage: CaptureStage,
    error: anyhow::Error,
) -> CaptureFailure {
    retire(pipeline);
    CaptureFailure { stage, error }
}

/// Parses a bin and ghosts its free pads so the caller can link it as one element.
fn ghost_bin(description: &str) -> Result<gst::Bin> {
    Ok(gst::parse::bin_from_description(
        description,
        true, // Ghost unlinked pads.
    )?)
}

/// The bins ahead of the encoder: the queue, then whichever of the rate
/// limiter and the crop/download head apply.
///
/// Empty parts leave no dangling `!`, and a caps filter is always spelled as
/// a `capsfilter` element: the bin parser reads a bare caps segment at the
/// end of a description as an element ("no element \"GLMemory\"").
#[must_use]
fn record_prefix(rate: &str, head: &str) -> String {
    let caps = |part: &str| {
        // A media type contains '/'; an element description never does.
        if part.contains('/') && !part.starts_with("capsfilter") {
            format!("capsfilter caps={part}")
        } else {
            part.to_owned()
        }
    };
    let mut parts = vec![
        "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream".to_owned(),
    ];
    for text in [rate, head] {
        parts.extend(
            text.split('!')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(caps),
        );
    }
    parts.join(" ! ")
}

#[must_use]
fn encoder_head(
    memory: FrameMemory,
    encoder: Encoder,
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
) -> String {
    let full_frame = left == 0 && top == 0 && right == 0 && bottom == 0;
    let crop = format!("videocrop left={left} top={top} right={right} bottom={bottom} ! ");
    if memory == FrameMemory::System {
        return if full_frame { String::new() } else { crop };
    }
    // CUDA imports the sampled 2D texture directly. Other encoders, and any
    // crop, need system memory; that download is only the frames the rate
    // probe kept.
    if full_frame && encoder.conversion.starts_with("cudaupload") {
        return SAMPLED_TEXTURE.to_string();
    }
    // The plain `video/x-raw` keeps the download in system memory: without it
    // videoconvert passes the GL texture through to an encoder that accepts
    // GLMemory (cudaupload), and videocrop then refuses the non-raw caps
    // ("Downstream doesn't support crop for non-raw caps").
    let downloaded =
        format!("{SAMPLED_TEXTURE}gldownload ! video/x-raw ! videoconvert n-threads=1 ! ");
    if full_frame {
        downloaded
    } else {
        format!("{downloaded}{crop}")
    }
}

impl Source {
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[cfg(test)]
    fn set_state(&self, state: gst::State) -> Result<()> {
        self.pipeline
            .set_state(state)
            .context("Could not change capture state")?;
        self.pipeline
            .state(gst::ClockTime::from_seconds(5))
            .0
            .context("Capture state change timed out")?;
        Ok(())
    }

    fn record_pad(&self) -> Result<gst::Pad> {
        if let Some(pad) = self.record_pad.get() {
            // A failed encoder attempt may still be linked. Reusing that pad
            // makes the next attempt fail with "already linked", so ask the
            // tee for a fresh one instead.
            if pad.parent().is_some() && pad.peer().is_none() {
                return Ok(pad.clone());
            }
        }
        let pad = self
            .tee
            .request_pad_simple("src_%u")
            .context("Capture tee has no free pad")?;
        let _ = self.record_pad.set(pad.clone());
        Ok(pad)
    }

    /// Attach an encoder branch to the capture tee. Branch elements are
    /// returned so a failed encoder attempt can be torn down and retried
    /// without disturbing the single portal connection.
    #[allow(clippy::too_many_arguments)]
    fn attach(
        &self,
        attempt: usize,
        encoder: Encoder,
        crop: Crop,
        destination: &std::path::Path,
        audio: &[String],
        gate: &Arc<AtomicBool>,
        sample_rate: u32,
        quality: Quality,
        hold: bool,
    ) -> Result<Branch> {
        let (width, height) = self.dimensions();
        // The captured frame after the crop is what gets encoded, so the
        // bitrate and the output size follow it, not the whole display.
        let tuning = quality.tuning(crop.width, crop.height, encoder);
        let frame_interval = 1_000_000_000 / u64::from(tuning.fps.max(1));
        let right = width
            .checked_sub(crop.left + crop.width)
            .context("Selection exceeds the captured width")?;
        let bottom = height
            .checked_sub(crop.top + crop.height)
            .context("Selection exceeds the captured height")?;
        // System-memory frames are rate-limited by videorate. GPU buffers are
        // not: videorate makes them writable, and that downloads every kept
        // DMA-BUF. Those are dropped by a probe instead, which only unrefs.
        let head = encoder_head(
            self.frame_memory,
            encoder,
            crop.left,
            crop.top,
            right,
            bottom,
        );
        let rate = match self.frame_memory {
            // videorate makes a buffer writable, which downloads every kept DMA-BUF.
            FrameMemory::Gpu => String::new(),
            // Ends on a real element: the bin parser rejects a description
            // that trails off in a bare caps filter.
            FrameMemory::System => format!(
                "videorate drop-only=true ! capsfilter caps=video/x-raw,framerate={}/1 ! ",
                tuning.fps
            ),
        };
        // A resolution cap for a system-memory chain is applied here, to the
        // exact size worked out for the frame.
        let scale = if encoder::scales_in_prefix(encoder, tuning) {
            let (out_width, out_height) = tuning.output.unwrap_or_default();
            format!(
                "videoscale name=clippy-cord-scale n-threads={} ! capsfilter caps=video/x-raw,width={out_width},height={out_height}",
                if encoder.hardware { 2 } else { 1 }
            )
        } else {
            String::new()
        };
        let prefix = ghost_bin(&record_prefix(&rate, &format!("{head}{scale}")))?;
        if let Some(scaler) = prefix.by_name("clippy-cord-scale") {
            encoder::apply(
                &scaler,
                [Setting::Choice(
                    "method",
                    encoder::scale_method(quality.profile),
                )],
            );
        }
        let chain = encoder::build_chain(encoder, tuning)?;
        let encoder_sink = chain
            .children()
            .into_iter()
            .find(|element| {
                element
                    .factory()
                    .is_some_and(|f| f.name() == encoder.factory)
            })
            .and_then(|element| element.static_pad("sink"))
            .context("Encoder has no input")?;
        // MP4 is the default container (broadest player support); Matroska
        // stays available from the file picker. MP4 stores H.264 in avc
        // format and AAC audio, so an h264parse sits in front of the muxer.
        // The sink writes beside the destination as a ".part" file, so the
        // container is read from the double extension ("name.mp4.part").
        let name = destination.to_string_lossy().to_lowercase();
        let is_mp4 = name.ends_with(".mp4.part") || name.ends_with(".mp4");
        let mux = if is_mp4 {
            // Fragmented MP4: each second is a self-contained moof, which
            // tolerates live timestamp bases that confuse monolithic sample
            // tables, and keeps partial recordings playable after a crash.
            gst::ElementFactory::make("mp4mux")
                .name(format!("clippy-cord-mux-{attempt}"))
                .property("fragment-duration", 1000u32)
                // Wider than the audio-lead drop. The default 250ms window
                // blocks whichever track steps outside it, and a blocked
                // video pad stalls NVENC after a handful of frames.
                .property("interleave-time", 1_000_000_000u64)
                .build()?
        } else {
            gst::ElementFactory::make("matroskamux")
                .name(format!("clippy-cord-mux-{attempt}"))
                .property("writing-app", "Clippy Cord")
                .build()?
        };
        // sync=false: a file writer must never wait on the pipeline clock,
        // including when posting EOS after finalize.
        let sink = gst::ElementFactory::make("filesink")
            .property(
                "location",
                destination
                    .to_str()
                    .context("Recording path is not UTF-8")?,
            )
            .property("sync", false)
            .build()?;
        let mut elements = vec![
            prefix.clone().upcast(),
            chain.clone().upcast(),
            sink.clone().upcast(),
        ];
        self.pipeline
            .add_many([prefix.upcast_ref(), chain.upcast_ref(), &mux, &sink])?;
        if is_mp4 {
            let parse = gst::ElementFactory::make("h264parse").build()?;
            self.pipeline.add_many([&parse])?;
            gst::Element::link_many([
                prefix.upcast_ref(),
                chain.upcast_ref(),
                &parse,
                &mux,
                &sink,
            ])?;
            elements.push(parse.upcast());
        } else {
            gst::Element::link_many([prefix.upcast_ref(), chain.upcast_ref(), &mux, &sink])?;
        }
        elements.push(mux.clone().upcast());
        let audio_branch = add_audio(
            &self.pipeline,
            &mux,
            audio,
            gate,
            is_mp4,
            sample_rate,
            tuning.profile,
        )?;
        elements.extend(audio_branch.elements);
        let tee_pad = self.record_pad()?;
        let chain_sink = prefix
            .sink_pads()
            .into_iter()
            .next()
            .context("Encoder chain has no input")?;
        // Pause gate: discard raw frames before encoding while paused.
        let capture_frames = Arc::new(AtomicU64::new(0));
        chain_sink.add_probe(gst::PadProbeType::BUFFER, {
            let gate = gate.clone();
            let capture = capture_frames.clone();
            move |_, info| {
                capture.fetch_add(1, Ordering::Relaxed);
                if gate.load(Ordering::Acquire) {
                    // Consume the buffer: a Drop return leaves the pad's mini
                    // object half-referenced and trips unref assertions.
                    VIDEO_GATED.fetch_add(1, Ordering::Relaxed);
                    info.data.take();
                    gst::PadProbeReturn::Handled
                } else {
                    gst::PadProbeReturn::Ok
                }
            }
        });
        if self.frame_memory == FrameMemory::Gpu {
            // Keep one frame each 33ms. The capture stream is the display
            // rate (60 here); encoding all of it is what pinned the CPU.
            let next_pts = Arc::new(AtomicU64::new(0));
            chain_sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() else {
                    return gst::PadProbeReturn::Ok;
                };
                let Some(pts) = buffer.pts().map(|pts| pts.nseconds()) else {
                    return gst::PadProbeReturn::Ok;
                };
                let due = next_pts.load(Ordering::Acquire);
                if due != 0 && pts + 5_000_000 < due {
                    info.data.take();
                    return gst::PadProbeReturn::Handled;
                }
                next_pts.store(pts.saturating_add(frame_interval), Ordering::Release);
                gst::PadProbeReturn::Ok
            });
        }
        // Shared timeline. Both tracks start at one frame step, then advance
        // at a fixed cadence (30 fps video, one codec frame of audio). The
        // capture clock is already seconds ahead when recording begins;
        // leaving that running time on video while audio starts at 1s makes
        // mp4mux stop accepting video after its interleave window (~9 frames)
        // and the encoder looks stalled. Segment events are rewritten to
        // start at zero so those small timestamps are not clipped.
        let anchor = Arc::new(AtomicU64::new(0));
        let timeline = Arc::new(Timeline::default());
        // A held recording is stopped here, just short of the muxer: every
        // part of the branch runs and is proven to produce, yet nothing is
        // written until the hold is released.
        let hold = Arc::new(AtomicBool::new(hold));
        let audio_buffers = Arc::new(AtomicU64::new(0));
        let mut clocks = Vec::new();
        let video_frames = Arc::new(AtomicU64::new(0));
        let debug = std::env::var("CLIPPY_TRACE").is_ok();
        for pad in mux.sink_pads() {
            let is_audio = pad.name().starts_with("audio");
            let frames = video_frames.clone();
            let audio_step = is_audio.then(|| {
                (if is_mp4 { 1024_u64 } else { 960 }) * 1_000_000_000 / u64::from(sample_rate)
            });
            let video_step = frame_interval;
            let anchor = anchor.clone();
            let timeline = timeline.clone();
            let hold = hold.clone();
            let buffers = audio_buffers.clone();
            let clock = Arc::new(PadClock::new());
            clocks.push(clock.clone());
            let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let seen_p = seen.clone();
            let dbg = debug;
            fn stamp_buffer(
                clock: &PadClock,
                anchor: &AtomicU64,
                audio_step: Option<u64>,
                video_step: u64,
                timeline: &Timeline,
                orig: Option<u64>,
            ) -> Option<u64> {
                if let Some(step) = audio_step {
                    if anchor.load(Ordering::Acquire) == 0 {
                        return None;
                    }
                    if clock.take_started() {
                        let base = anchor.load(Ordering::Acquire);
                        clock.begin(base, orig.unwrap_or(base));
                        Some(base)
                    } else {
                        // The multi-pad mixer emits a few percent more audio
                        // than wall time; a track that runs ahead leaves
                        // players on a frozen last frame. Surplus past a
                        // tolerance is dropped WITHOUT advancing the clock, so
                        // the next packet is judged from the same position.
                        // The judge is the recording clock, not the last video
                        // frame: while the screen is static no frame arrives,
                        // and speech in that stretch must still be recorded.
                        let candidate = clock.peek_span(step);
                        if !audio_within_lead(candidate, timeline.now()) {
                            return None;
                        }
                        let next = clock.advance_span(step);
                        AUDIO_SPAN.store(next, Ordering::Release);
                        Some(next)
                    }
                } else {
                    // Frames are placed on the frame grid nearest to where the
                    // recording clock stands, and never before the frame
                    // before them. The capture delivers a frame only when the
                    // screen changes, so an idle stretch shows up as one long
                    // frame instead of being cut out of the timeline.
                    let next = if clock.take_started() {
                        let base = video_step;
                        anchor.store(base, Ordering::Release);
                        clock.begin(base, orig.unwrap_or(base));
                        timeline.realign(base);
                        base
                    } else {
                        let last = clock.last_out.load(Ordering::Acquire);
                        video_stamp(Some(last), timeline.now(), video_step)
                    };
                    clock.set(next);
                    timeline.video.store(next, Ordering::Release);
                    VIDEO_LAST.store(next, Ordering::Release);
                    VIDEO_SPAN.store(next, Ordering::Release);
                    Some(next)
                }
            }
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_pad, info| {
                let Some(gst::PadProbeData::Event(event)) = info.data.take() else {
                    return gst::PadProbeReturn::Ok;
                };
                if event.type_() != gst::EventType::Segment {
                    info.data = Some(gst::PadProbeData::Event(event));
                    return gst::PadProbeReturn::Ok;
                }
                let segment = gst::FormattedSegment::<gst::ClockTime>::new();
                info.data = Some(gst::PadProbeData::Event(gst::event::Segment::new(
                    segment.as_ref(),
                )));
                gst::PadProbeReturn::Ok
            });
            pad.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    let n = seen_p.fetch_add(1, Ordering::Relaxed);
                    MUX_PUSH.fetch_add(1, Ordering::Relaxed);
                    if is_audio {
                        AUDIO_PUSH.fetch_add(1, Ordering::Relaxed);
                        buffers.fetch_add(1, Ordering::Relaxed);
                    } else {
                        frames.fetch_add(1, Ordering::Release);
                    }
                    if hold.load(Ordering::Acquire) {
                        // Counted as produced (the start-up check depends on
                        // it), but never handed to the muxer.
                        info.data.take();
                        return gst::PadProbeReturn::Handled;
                    }
                    if dbg && n < 8 {
                        let detail = match info.data.as_ref() {
                            Some(gst::PadProbeData::Buffer(b)) => {
                                format!(
                                    "buf pts={:?} dts={:?} dur={:?}",
                                    b.pts(),
                                    b.dts(),
                                    b.duration()
                                )
                            }
                            Some(gst::PadProbeData::BufferList(l)) => {
                                format!(
                                    "list n={} first_pts={:?}",
                                    l.len(),
                                    l.get(0).and_then(|b| b.pts())
                                )
                            }
                            _ => "other".to_string(),
                        };
                        eprintln!(
                            "TRACE mux-pad {} push#{n} {detail}",
                            if is_audio { "audio" } else { "video" },
                        );
                    }
                    match info.data.take() {
                        // Single buffers and buffer lists both reach the
                        // muxer (h264parse, aacparse aggregate); restamp
                        // every frame onto the fixed-cadence clock.
                        Some(gst::PadProbeData::Buffer(mut buffer)) => {
                            if is_audio && anchor.load(Ordering::Acquire) == 0 {
                                return gst::PadProbeReturn::Handled;
                            }
                            if let Some(orig) = buffer.pts().map(|pts| pts.nseconds()) {
                                if is_audio {
                                    AUDIO_ORIG_FIRST
                                        .compare_exchange(
                                            0,
                                            orig,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        )
                                        .ok();
                                    AUDIO_ORIG_LAST.store(orig, Ordering::Release);
                                } else {
                                    VIDEO_ORIG_FIRST
                                        .compare_exchange(
                                            0,
                                            orig,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        )
                                        .ok();
                                    VIDEO_ORIG_LAST.store(orig, Ordering::Release);
                                }
                            }
                            let Some(nanos) = stamp_buffer(
                                &clock,
                                &anchor,
                                audio_step,
                                video_step,
                                &timeline,
                                buffer.pts().map(|pts| pts.nseconds()),
                            ) else {
                                return gst::PadProbeReturn::Handled;
                            };
                            let stamp = gst::ClockTime::from_nseconds(nanos);
                            let buffer_ref = buffer.make_mut();
                            buffer_ref.set_pts(Some(stamp));
                            buffer_ref.set_dts(Some(stamp));
                            info.data = Some(gst::PadProbeData::Buffer(buffer));
                            gst::PadProbeReturn::Ok
                        }
                        Some(gst::PadProbeData::BufferList(mut list)) => {
                            if is_audio && anchor.load(Ordering::Acquire) == 0 {
                                return gst::PadProbeReturn::Handled;
                            }
                            if let Some(step) = audio_step
                                && (anchor.load(Ordering::Acquire) == 0
                                    || !audio_within_lead(clock.peek_span(step), timeline.now()))
                            {
                                // Drop the whole list when the audio clock
                                // would run ahead: leaving entries unstamped
                                // leaks raw source timestamps into the file.
                                return gst::PadProbeReturn::Handled;
                            }
                            let list_ref = list.make_mut();
                            for index in 0..list_ref.len() {
                                let orig = list_ref
                                    .get(index)
                                    .and_then(|buffer| buffer.pts())
                                    .map(|pts| pts.nseconds());
                                let Some(nanos) = stamp_buffer(
                                    &clock, &anchor, audio_step, video_step, &timeline, orig,
                                ) else {
                                    continue;
                                };
                                let stamp = gst::ClockTime::from_nseconds(nanos);
                                if let Some(buffer) = list_ref.get_mut(index) {
                                    buffer.set_pts(Some(stamp));
                                    buffer.set_dts(Some(stamp));
                                }
                            }
                            info.data = Some(gst::PadProbeData::BufferList(list));
                            gst::PadProbeReturn::Ok
                        }
                        other => {
                            info.data = other;
                            gst::PadProbeReturn::Ok
                        }
                    }
                },
            );
        }

        // Completion is observed on the data path: an EOS event leaving the
        // muxer means the container trailer is written. Bus EOS messages are
        // unreliable here because preview appsink branches never post one.

        // Probes are already installed. CUDA negotiation fails if buffers
        // arrive while elements are still mid-transition, so reach PLAYING
        // before the tee starts feeding the branch.
        for element in &elements {
            element.sync_state_with_parent()?;
        }
        tee_pad
            .link(&chain_sink)
            .context("Could not attach encoder")?;
        let mux_eos = Arc::new(AtomicBool::new(false));
        let observed = mux_eos.clone();
        mux.static_pad("src")
            .context("Muxer has no output")?
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if info
                    .event()
                    .is_some_and(|event| event.type_() == gst::EventType::Eos)
                {
                    observed.store(true, Ordering::Release);
                }
                gst::PadProbeReturn::Ok
            });
        let audio_pads = mux
            .sink_pads()
            .iter()
            .filter(|pad| pad.name().starts_with("audio"))
            .count();
        Ok(Branch {
            elements,
            mux,
            mux_eos,
            video_frames,
            capture_frames,
            microphones: audio_branch.microphones,
            timeline,
            hold,
            encoder_sink,
            anchor,
            clocks,
            audio_buffers,
            audio_pads,
            tee_pad: tee_pad.clone(),
            chain_sink,
        })
    }
}

/// The encoder half of the recording, detachable for encoder fallback.
struct Branch {
    /// While set, buffers are dropped at the muxer.
    hold: Arc<AtomicBool>,
    /// Where a keyframe can be requested from the encoder.
    encoder_sink: gst::Pad,
    /// The shared timeline start, and each pad's clock: reset together when a
    /// held recording is released.
    anchor: Arc<AtomicU64>,
    clocks: Vec<Arc<PadClock>>,
    audio_buffers: Arc<AtomicU64>,
    audio_pads: usize,
    elements: Vec<gst::Element>,
    mux: gst::Element,
    mux_eos: Arc<AtomicBool>,
    video_frames: Arc<AtomicU64>,
    /// Raw frames that reached the encoder branch. The capture only delivers
    /// one when the screen changes, so this is what tells an idle screen
    /// (nothing arrives) from a stalled encoder (frames arrive, none leave).
    capture_frames: Arc<AtomicU64>,
    microphones: Vec<Arc<AtomicBool>>,
    /// The recording's wall clock, shared by both tracks.
    timeline: Arc<Timeline>,
    tee_pad: gst::Pad,
    chain_sink: gst::Pad,
}

impl Branch {
    /// Drop this attempt without blocking the recorder thread. `set_state(NULL)`
    /// on a wedged NVENC waits forever inside the element; doing it here lets
    /// the next encoder (or the UI) proceed, and unlinks only after NULL so
    /// the tee is not stuck on the stream lock the encoder still holds.
    fn abandon(mut self, pipeline: gst::Pipeline) {
        let elements = std::mem::take(&mut self.elements);
        release_branch(
            pipeline,
            elements,
            self.tee_pad.clone(),
            self.chain_sink.clone(),
        );
    }

    /// Wait until the muxer receives an encoded video buffer; a PLAYING
    /// pipeline with a live source proves nothing on its own.
    /// Waits until the muxer emits its first output buffer. The muxer only
    /// writes once every connected sink pad (video and each audio mix input)
    /// has delivered, so this proves the whole branch is actually producing,
    /// not merely linked and PLAYING.
    fn wait_first_frame(&self) -> Result<()> {
        // A held recording never reaches the muxer's output, so it is proven
        // by what arrives at the muxer instead: an encoded video buffer, and
        // an audio buffer for the mix when one was selected.
        let held = self.hold.load(Ordering::Acquire);
        let written = Arc::new(AtomicBool::new(false));
        if !held {
            let pad = self.mux.static_pad("src").context("Muxer has no output")?;
            let observed = written.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                observed.store(true, Ordering::Release);
                gst::PadProbeReturn::Remove
            });
        }
        let produced = || {
            written.load(Ordering::Acquire)
                || (self.video_frames.load(Ordering::Acquire) != 0
                    && (self.audio_pads == 0 || self.audio_buffers.load(Ordering::Acquire) != 0))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        // pop_filtered needs no bus poll and never blocks; the deadline makes
        // this loop deterministic even if nothing ever flows.
        while !produced() {
            if let Some(message) = self
                .mux
                .bus()
                .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]))
            {
                if let Some(error) = failure_for_branch(&message, &self.elements) {
                    bail!("{error}");
                }
                if matches!(message.view(), gst::MessageView::Eos(_))
                    && concerns_active_branch(&message, &self.elements)
                {
                    bail!("The selected screen stopped producing frames.");
                }
            }
            if Instant::now() >= deadline {
                bail!("No encoded video arrived within 10 seconds.");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

fn add_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    devices: &[String],
    gate: &Arc<AtomicBool>,
    mp4: bool,
    rate: u32,
    profile: encoder::Profile,
) -> Result<Audio> {
    if devices.is_empty() {
        return Ok(Audio {
            elements: Vec::new(),
            microphones: Vec::new(),
        });
    }
    // A failed attempt's sources are removed on the teardown thread, which
    // can still be waiting on a wedged encoder when the next attempt gets
    // here. A same-named element left in the bin makes that add fail.
    for index in 0..devices.len() {
        let name = format!("audio_{index}");
        while let Some(stale) = pipeline.by_name_recurse_up(&name) {
            let _ = pipeline.remove(&stale);
        }
    }
    let sources: Vec<_> = devices
        .iter()
        .enumerate()
        .map(|(index, device)| {
            // Test recordings feed a live tone through the same mux path as
            // a microphone, including the running-time gap that stalls mp4mux.
            if device == "audiotestsrc" {
                return gst::ElementFactory::make("audiotestsrc")
                    .name(format!("audio_{index}"))
                    .property("is-live", true)
                    .property("do-timestamp", true)
                    .build()
                    .context("Audio test source is unavailable.");
            }
            gst::ElementFactory::make("pulsesrc")
                .name(format!("audio_{index}"))
                .property("device", device)
                .property("do-timestamp", true)
                .property("provide-clock", false)
                // PipeWire's stream-restore remembers volume and mute per
                // application and applies them when the stream is created.
                // A recording must never come out quiet because of a slider
                // moved once in pavucontrol, or by an older version.
                .property("mute", false)
                .property("volume", FULL_VOLUME)
                .build()
                .context("Audio capture is unavailable. Install the GStreamer PulseAudio plugin.")
        })
        .collect::<Result<Vec<_>>>()?;
    // Pause gate at the source pads, mirroring the video gate before the
    // encoder: dropping inside the muxer's collected pads leaves its buffers
    // half-consumed and floods the log with GStreamer criticals.
    for source in &sources {
        let gate = gate.clone();
        source
            .static_pad("src")
            .context("Audio source has no output")?
            .add_probe(gst::PadProbeType::BUFFER, {
                let gate = gate.clone();
                move |_, info| {
                    if gate.load(Ordering::Acquire) {
                        info.data.take();
                        gst::PadProbeReturn::Handled
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                }
            });
    }
    // Mute gates, microphones only: muting must never touch system audio.
    let mut microphones = Vec::new();
    for (source, device) in sources.iter().zip(devices) {
        if !is_microphone(device) {
            continue;
        }
        let mute = Arc::new(AtomicBool::new(false));
        source
            .static_pad("src")
            .context("Audio source has no output")?
            .add_probe(gst::PadProbeType::BUFFER, {
                let mute = mute.clone();
                move |_, info| {
                    if mute.load(Ordering::Acquire) {
                        info.data.take();
                        gst::PadProbeReturn::Handled
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                }
            });
        microphones.push(mute);
    }
    let mut added = mix_audio(pipeline, mux, &sources, mp4, gate, rate, profile)?;
    added.extend(sources.iter().cloned());
    Ok(Audio {
        elements: added,
        microphones,
    })
}

/// Mixes any live audio sources into one stereo track, attenuating each so a
/// full house of sources still cannot clip the mix.
fn mix_audio(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    sources: &[gst::Element],
    mp4: bool,
    gate: &Arc<AtomicBool>,
    rate: u32,
    profile: encoder::Profile,
) -> Result<Vec<gst::Element>> {
    // ignore-inactive-pads stays FALSE: with it enabled the mixer can close
    // its output before a slow (cold/suspended) source ever activates, which
    // makes the muxer drop the audio track entirely. Waiting for all selected
    // sources keeps the recording deterministic; explicit latency bounds it.
    let mix = gst::ElementFactory::make("audiomixer")
        .property("latency", 100_000_000u64)
        .build()?;
    let encoder = if mp4 {
        // MP4 pairs H.264 with AAC; Opus in MP4 is poorly supported.
        encoder::aac(profile)
    } else {
        "opusenc bitrate=160000".to_owned()
    };
    let tail = gst::parse::bin_from_description(
        &format!(
            "audioconvert ! audioresample ! audio/x-raw,rate={rate},channels=2 ! {encoder} ! queue"
        ),
        true,
    )?;
    pipeline.add_many([&mix, tail.upcast_ref()])?;
    gst::Element::link_many([&mix, tail.upcast_ref(), mux])?;
    let mut added = vec![mix.clone(), tail.upcast()];
    // A silent live source keeps the mix flowing even when every selected
    // device is suspended or starts late: monitor sources only produce while
    // their sink plays, and a mix that waits forever trips the MP4 muxer
    // ("could not multiplex stream") and stalls Matroska. Real sources join
    // the same mix as they wake up.
    // The silence anchor must tick at the mix rate or the mixer's output
    // cadence drifts by the resample ratio (44.1k vs 48k was +8.8%).
    let silence_description = format!(
        "audiotestsrc is-live=true wave=silence ! audio/x-raw,rate={rate} ! audioconvert ! audioresample ! audio/x-raw,rate={rate},channels=2 ! queue max-size-time=200000000 max-size-bytes=0 max-size-buffers=0"
    );
    let silence = gst::parse::bin_from_description(&silence_description, true)?;
    pipeline.add_many([&silence])?;
    let mix_sink = mix
        .request_pad_simple("sink_%u")
        .context("Audiomixer has no free input")?;
    silence
        .static_pad("src")
        .context("Silence branch has no output")?
        .link(&mix_sink)?;
    added.push(silence.upcast());
    // The silence anchor keeps the mix producing during a pause, which would
    // otherwise let the audio track run on while video freezes: gate the
    // mixer output too, so both clocks stop together.
    let gate = gate.clone();
    mix.static_pad("src")
        .context("Audiomixer has no output")?
        // audiomixer pushes buffer lists as well as single buffers; both
        // must be consumed while paused or the audio clock runs on.
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                MIX_PUSH.fetch_add(1, Ordering::Relaxed);
                if gate.load(Ordering::Acquire) {
                    MIX_GATED.fetch_add(1, Ordering::Relaxed);
                    info.data.take();
                    gst::PadProbeReturn::Handled
                } else {
                    gst::PadProbeReturn::Ok
                }
            },
        );
    for source in sources {
        let conversion = gst::parse::bin_from_description(
            &format!(
                "audioconvert ! audioresample ! audio/x-raw,rate={rate},channels=2 ! volume volume={} ! queue max-size-time=200000000 max-size-bytes=0 max-size-buffers=0",
                1.0 / sources.len() as f64,
            ),
            true,
        )?;
        pipeline.add_many([source, conversion.upcast_ref()])?;
        gst::Element::link_many([source, conversion.upcast_ref(), &mix])?;
        added.push(conversion.upcast());
    }
    Ok(added)
}

fn concerns_active_branch(message: &gst::Message, elements: &[gst::Element]) -> bool {
    let Some(src) = message.src() else {
        return true;
    };
    let mut current = src.clone();
    loop {
        if elements.iter().any(|element| {
            std::ptr::eq(
                element.upcast_ref::<gst::Object>().as_ptr(),
                current.as_ptr(),
            )
        }) {
            return true;
        }
        if current.name().starts_with("pipewiresrc") {
            return true;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return false,
        }
    }
}

fn failure_for_branch(message: &gst::Message, elements: &[gst::Element]) -> Option<String> {
    if !matches!(message.view(), gst::MessageView::Error(_)) {
        return None;
    }
    if !concerns_active_branch(message, elements) {
        if let gst::MessageView::Error(error) = message.view() {
            eprintln!(
                "Ignoring error from an abandoned encoder branch: {}",
                error.error()
            );
        }
        return None;
    }
    message_error(message)
}

fn message_error(message: &gst::Message) -> Option<String> {
    if let gst::MessageView::Error(error) = message.view() {
        eprintln!(
            "Recording error from {:?}: {} ({:?})",
            message.src().map(|source| source.path_string()),
            error.error(),
            error.debug()
        );
        Some(format!("{}", error.error()))
    } else {
        None
    }
}

struct Active {
    source: Arc<Source>,
    branch: Branch,
    output: Output,
    audio: Vec<String>,
    elapsed: Duration,
    resumed: Option<Instant>,
    paused_since: Option<Instant>,
    video_frames_seen: u64,
    /// Raw frames seen at the last watchdog tick.
    capture_frames_seen_at: u64,
    video_progress_at: Instant,
    gate: Arc<AtomicBool>,
    /// Set while the recording is started but held: nothing reaches the
    /// muxer, and the watchdog does not run.
    held: bool,
}

fn pad_feeds_preview(pad: &gst::Pad) -> bool {
    let Some(peer) = pad.peer() else {
        return false;
    };
    let Some(parent) = peer
        .parent()
        .and_then(|parent| parent.downcast::<gst::Element>().ok())
    else {
        return false;
    };
    parent.name() == "preview"
        || parent
            .downcast_ref::<gst::Bin>()
            .is_some_and(|bin| bin.by_name("preview").is_some())
}

impl Source {
    /// Drops the still-frame branch. `keep` is the encoder pad, when one
    /// is already linked, so a later call does not detach the recording.
    fn drop_preview(&self, keep: Option<&gst::Pad>) {
        for pad in self.tee.src_pads() {
            if keep.is_some_and(|keep| pad == *keep) || !pad_feeds_preview(&pad) {
                continue;
            }
            let Some(peer) = pad.peer() else {
                continue;
            };
            // Block the pad so the streaming thread cannot push through the
            // unlink, then detach and park the branch; releasing the request
            // pad wakes the blocked thread. Canonical dynamic-pipeline
            // teardown for tee branches.
            let _ = pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                gst::PadProbeReturn::Ok
            });
            let _ = pad.unlink(&peer);
            let mut element = peer
                .parent()
                .and_then(|p| p.downcast::<gst::Element>().ok());
            while let Some(current) = element {
                let is_pipeline_child = current
                    .parent()
                    .is_some_and(|p| p.downcast_ref::<gst::Pipeline>().is_some());
                if is_pipeline_child {
                    let _ = current.set_state(gst::State::Ready);
                    break;
                }
                element = current
                    .parent()
                    .and_then(|p| p.downcast::<gst::Element>().ok());
            }
            self.tee.release_request_pad(&pad);
        }
    }
}

impl Active {
    #[allow(clippy::too_many_arguments)]
    fn start(
        source: Arc<Source>,
        destination: &std::path::Path,
        audio: &[String],
        crop: Crop,
        sample_rate: u32,
        encoders: &[Encoder],
        quality: Quality,
        hold: bool,
    ) -> Result<(Self, Encoder)> {
        let mut errors = Vec::new();
        let gate = Arc::new(AtomicBool::new(false));
        for (attempt, &encoder) in encoders.iter().enumerate() {
            let output = Output::new(destination)?;
            let branch = match source.attach(
                attempt,
                encoder,
                crop,
                output.path(),
                audio,
                &gate,
                sample_rate,
                quality,
                hold,
            ) {
                Ok(branch) => branch,
                Err(error) => {
                    eprintln!("Cannot start {}: {error:#}", encoder.label);
                    errors.push(format!("{}: {error:#}", encoder.label));
                    continue;
                }
            };
            if let Err(error) = branch.wait_first_frame() {
                eprintln!("Cannot start {}: {error:#}", encoder.label);
                errors.push(format!("{}: {error:#}", encoder.label));
                branch.abandon(source.pipeline.clone());
                continue;
            }
            source.drop_preview(Some(&branch.tee_pad));
            // Stream-restore applies its remembered state when a stream
            // reaches PLAYING, which overrides the values set at creation.
            // The branch is producing by now, so assert them once more.
            let pinned = full_volume_everywhere(&source.pipeline, audio.len());
            if pinned != audio.len() {
                eprintln!(
                    "Audio capture: {pinned} of {} sources confirmed at full volume.",
                    audio.len()
                );
            }
            let video_frames_seen = branch.video_frames.load(Ordering::Acquire);
            return Ok((
                Self {
                    source,
                    branch,
                    output,
                    audio: audio.to_vec(),
                    elapsed: Duration::ZERO,
                    resumed: Some(Instant::now()),
                    paused_since: None,
                    video_frames_seen,
                    capture_frames_seen_at: 0,
                    video_progress_at: Instant::now(),
                    gate,
                    held: hold,
                },
                encoder,
            ));
        }
        bail!("Recording could not start. {}", errors.join("\n"));
    }

    fn audio_error(&self) -> Option<String> {
        for (index, expected) in self.audio.iter().enumerate() {
            let Some(source) = self
                .source
                .pipeline
                .by_name_recurse_up(&format!("audio_{index}"))
            else {
                continue;
            };
            // Only a PulseAudio source can be moved to another device.
            if source.find_property("current-device").is_none() {
                continue;
            }
            let current = source.property::<String>("current-device");
            if !current.is_empty() && current != *expected {
                return Some(format!(
                    "Audio source {expected} disconnected or was moved to {current}. Recording stopped to avoid capturing a different device."
                ));
            }
        }
        None
    }

    /// Opens a held recording: everything from here on is written, and the
    /// timeline starts now, as if the held stretch had not happened.
    fn release(&mut self) -> Result<Duration> {
        if !self.held {
            return Ok(self.elapsed);
        }
        self.branch.timeline.restart();
        self.branch.anchor.store(0, Ordering::Release);
        for clock in &self.branch.clocks {
            clock.reset();
        }
        // The encoder's opening keyframe was dropped with everything else
        // in the hold, and a container starts its first fragment only at a
        // keyframe. Without this, a recording stopped before the encoder's
        // next keyframe would come out empty.
        self.branch
            .encoder_sink
            .send_event(gst::event::CustomDownstream::new(
                gst::Structure::builder("GstForceKeyUnit").build(),
            ));
        self.elapsed = Duration::ZERO;
        self.resumed = Some(Instant::now());
        self.paused_since = None;
        self.video_frames_seen = self.branch.video_frames.load(Ordering::Acquire);
        self.capture_frames_seen_at = self.branch.capture_frames.load(Ordering::Relaxed);
        self.video_progress_at = Instant::now();
        // Last: nothing is dropped from the next buffer on.
        self.held = false;
        self.branch.hold.store(false, Ordering::Release);
        Ok(Duration::ZERO)
    }

    /// Stops a held recording. Nothing was written, so nothing is kept: no
    /// recording, no partial file.
    fn discard(mut self) {
        // The capture is over as well (the target is dropped by the caller),
        // so the whole pipeline goes to NULL, bounded like a finished one.
        let elements = std::mem::take(&mut self.branch.elements);
        teardown_bounded(self.source.pipeline.clone(), elements, TEARDOWN_WAIT);
    }

    /// Mutes or unmutes the recording's microphones. Returns whether there
    /// is a microphone to mute; system audio is never touched.
    fn set_mic_muted(&mut self, muted: bool) -> bool {
        for mute in &self.branch.microphones {
            mute.store(muted, Ordering::Release);
        }
        !self.branch.microphones.is_empty()
    }

    fn pause(&mut self) -> Result<Duration> {
        if let Some(resumed) = self.resumed {
            self.elapsed += resumed.elapsed();
            self.resumed = None;
            self.paused_since = Some(Instant::now());
            self.gate.store(true, Ordering::Release);
        }
        Ok(self.elapsed)
    }

    fn resume(&mut self) -> Result<Duration> {
        if let Some(paused_since) = self.paused_since.take() {
            let _ = paused_since;
            self.gate.store(false, Ordering::Release);
            self.resumed = Some(Instant::now());
            self.video_frames_seen = self.branch.video_frames.load(Ordering::Acquire);
            self.capture_frames_seen_at = self.branch.capture_frames.load(Ordering::Relaxed);
            self.video_progress_at = Instant::now();
            // The clock continues from the last video frame, so the pause is
            // not part of the recording; audio goes on from its own position.
            self.branch.timeline.realign_to_video();
        }
        Ok(self.elapsed)
    }

    /// True when encoded video has not reached the muxer for `VIDEO_STALL`
    /// while the recording is running. Pause gaps are not stalls: the gate
    /// drops frames on purpose.
    /// True when the encoder has stopped producing video for `VIDEO_STALL`
    /// while frames keep arriving from the capture.
    ///
    /// A static screen is not a stall: the capture delivers a frame only when
    /// the screen changes, so a paused video, a page being read, or hands off
    /// the mouse produce nothing at all, and that is fine. Only frames that
    /// arrive and never come back out mean the encoder is wedged. Pauses are
    /// not stalls either: the gate drops frames on purpose.
    fn video_stalled(&mut self) -> bool {
        let now = Instant::now();
        let pace = if self.paused_since.is_some() || self.held {
            RecordingPace::Paused
        } else {
            RecordingPace::Running
        };
        let (frames, captures) = (
            self.branch.video_frames.load(Ordering::Acquire),
            self.branch.capture_frames.load(Ordering::Relaxed),
        );
        let progress = classify(
            pace,
            frames,
            self.video_frames_seen,
            captures,
            self.capture_frames_seen_at,
        );
        self.video_frames_seen = frames;
        self.capture_frames_seen_at = captures;
        let trips = watchdog_trips(progress, self.video_progress_at, now);
        self.video_progress_at = progressed_at(progress, now, self.video_progress_at);
        trips
    }

    fn finish(mut self, stream_end: StreamEnd) -> Result<PathBuf> {
        if std::env::var("CLIPPY_TRACE").is_ok() {
            eprintln!(
                "TRACE totals: video_gated={} mix_gated={} mix_push={} mux_push={} audio_push={}",
                VIDEO_GATED.load(Ordering::Relaxed),
                MIX_GATED.load(Ordering::Relaxed),
                MIX_PUSH.load(Ordering::Relaxed),
                MUX_PUSH.load(Ordering::Relaxed),
                AUDIO_PUSH.load(Ordering::Relaxed)
            );
            eprintln!(
                "TRACE orig spans: video={:.3}s audio={:.3}s",
                (VIDEO_ORIG_LAST
                    .load(Ordering::Relaxed)
                    .saturating_sub(VIDEO_ORIG_FIRST.load(Ordering::Relaxed)))
                    as f64
                    / 1e9,
                (AUDIO_ORIG_LAST
                    .load(Ordering::Relaxed)
                    .saturating_sub(AUDIO_ORIG_FIRST.load(Ordering::Relaxed)))
                    as f64
                    / 1e9,
            );
        }
        let pipeline = self.source.pipeline.clone();
        let mux_eos = Arc::clone(&self.branch.mux_eos);
        let branch_elements = self.branch.elements.clone();
        let result = (|| {
            if stream_end == StreamEnd::Request {
                // EOS on every muxer sink, each from its own thread. A single
                // send_event blocks on the pad's stream lock: if one stream is
                // inside the muxer waiting for the other, the recorder thread
                // never reaches the timeout and the UI stays on "Finishing".
                send_eos_detached(&self.branch.mux);
                wait_for_eos(&mux_eos, FINISH_WAIT, || {
                    if let Some(message) = pipeline
                        .bus()
                        .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
                        && let Some(error) = failure_for_branch(&message, &branch_elements)
                    {
                        bail!("{error}");
                    }
                    Ok(())
                })?;
            }
            Ok(())
        })();
        let elements = std::mem::take(&mut self.branch.elements);
        // Bound NULL. A stalled encoder makes the state change wait forever;
        // the teardown thread keeps going after we return to the UI.
        let _ = teardown_bounded(pipeline, elements, TEARDOWN_WAIT);
        let output = self.output;
        drop(self.source);
        match result {
            Ok(()) => output.finish(),
            Err(error) => Err(with_recovery(error, output)),
        }
    }

    /// Stop without waiting for EOS. Used when the encoder has already stopped
    /// producing video: sending EOS would block on the same wedged element.
    fn abort(mut self, error: anyhow::Error) -> anyhow::Error {
        let elements = std::mem::take(&mut self.branch.elements);
        release_branch(
            self.source.pipeline.clone(),
            elements,
            self.branch.tee_pad.clone(),
            self.branch.chain_sink.clone(),
        );
        drop(self.source);
        with_recovery(error, self.output)
    }

    fn fail(self, error: anyhow::Error) -> anyhow::Error {
        self.abort(error)
    }

    fn abort_stalled(self) -> Event {
        eprintln!("Video encoder stalled; stopping the recording.");
        Event::Failed(format!(
            "{}",
            self.abort(anyhow::anyhow!(
                "Video encoder stalled and stopped producing frames. Recording stopped instead of hanging."
            ))
        ))
    }
}

fn with_recovery(error: anyhow::Error, output: Output) -> anyhow::Error {
    match output.recover() {
        Ok(Some(path)) => anyhow::anyhow!(
            "{error:#}\nPartial recording preserved at {}",
            path.display()
        ),
        Ok(None) => error,
        Err(recovery) => {
            anyhow::anyhow!("{error:#}\nCould not preserve the partial recording: {recovery:#}")
        }
    }
}

/// Unity gain. The mix still attenuates each source (see `mix_audio`).
const FULL_VOLUME: f64 = 1.0;

/// Puts one audio source at full volume and unmuted, typed rather than by a
/// parse string. Returns whether the source has both controls; the tone used
/// by tests has neither.
fn full_volume(source: &gst::Element) -> bool {
    let mute = source
        .find_property("mute")
        .is_some_and(|spec| spec.value_type() == bool::static_type());
    let volume = source
        .find_property("volume")
        .is_some_and(|spec| spec.value_type() == f64::static_type());
    if mute {
        source.set_property("mute", false);
    }
    if volume {
        source.set_property("volume", FULL_VOLUME);
    }
    mute && volume
}

/// Re-asserts full volume on the recording's sources, which the recorder
/// thread reaches by name, and returns how many were confirmed. A source
/// that is still muted or quiet afterwards is reported: the user cannot see
/// capture levels anywhere in the UI.
fn full_volume_everywhere(pipeline: &gst::Pipeline, count: usize) -> usize {
    (0..count)
        .filter_map(|index| pipeline.by_name_recurse_up(&format!("audio_{index}")))
        .filter(full_volume)
        .inspect(|source| {
            let muted = source.property::<bool>("mute");
            let volume = source.property::<f64>("volume");
            if muted || volume < 0.5 * FULL_VOLUME {
                eprintln!(
                    "Audio capture is {} (volume {volume:.2}); the recording may be silent.",
                    if muted { "muted" } else { "very quiet" }
                );
            }
        })
        .count()
}

const AUDIO_LEAD: u64 = 250_000_000;
const VIDEO_STALL: Duration = Duration::from_secs(4);
const FINISH_WAIT: Duration = Duration::from_secs(5);
const TEARDOWN_WAIT: Duration = Duration::from_secs(2);

/// Whether encoded video is expected to keep arriving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingPace {
    Running,
    Paused,
}

/// Whether the muxer still needs an end-of-stream event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamEnd {
    /// Ask the muxer to finish, then wait for its end-of-stream.
    Request,
    /// An end-of-stream message already arrived on the bus.
    Reached,
}

/// What one watchdog tick says about the video track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    /// An encoded frame reached the muxer since the last tick.
    Encoded,
    /// Nothing arrived from the capture either: the screen is static.
    Idle,
    /// Frames arrived from the capture and none was encoded. The only case
    /// that means the encoder is wedged.
    WaitingForEncoder,
}

#[must_use]
fn classify(
    pace: RecordingPace,
    frames: u64,
    frames_seen: u64,
    captures: u64,
    captures_seen: u64,
) -> Progress {
    if pace == RecordingPace::Paused {
        Progress::Idle
    } else if frames != frames_seen {
        Progress::Encoded
    } else if captures != captures_seen {
        Progress::WaitingForEncoder
    } else {
        Progress::Idle
    }
}

/// The watchdog timer: it only runs while frames keep arriving and none is
/// encoded; any other tick restarts it.
#[must_use]
fn progressed_at(progress: Progress, now: Instant, previous: Instant) -> Instant {
    if progress == Progress::WaitingForEncoder {
        previous
    } else {
        now
    }
}

/// Whether the encoder has been wedged for the full stall window.
#[must_use]
fn watchdog_trips(progress: Progress, progressed: Instant, now: Instant) -> bool {
    progress == Progress::WaitingForEncoder
        && now.saturating_duration_since(progressed) >= VIDEO_STALL
}

fn wait_for_eos(
    flag: &AtomicBool,
    timeout: Duration,
    mut poll: impl FnMut() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !flag.load(Ordering::Acquire) {
        poll()?;
        if flag.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() >= deadline {
            bail!("Timed out while finishing the recording");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn send_eos_detached(mux: &gst::Element) {
    for pad in mux.sink_pads() {
        let _ = std::thread::Builder::new()
            .name("clippy-cord-eos".into())
            .spawn(move || {
                let _ = pad.send_event(gst::event::Eos::new());
            });
    }
}

fn teardown_bounded(
    pipeline: gst::Pipeline,
    elements: Vec<gst::Element>,
    timeout: Duration,
) -> bool {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("clippy-cord-teardown".into())
        .spawn(move || {
            let _ = pipeline.set_state(gst::State::Null);
            for element in &elements {
                let _ = pipeline.remove(element);
            }
            let _ = tx.send(());
        });
    rx.recv_timeout(timeout).is_ok()
}

fn release_branch(
    pipeline: gst::Pipeline,
    elements: Vec<gst::Element>,
    tee_pad: gst::Pad,
    chain_sink: gst::Pad,
) {
    let _ = std::thread::Builder::new()
        .name("clippy-cord-teardown".into())
        .spawn(move || {
            for element in &elements {
                let _ = element.set_state(gst::State::Null);
            }
            let _ = tee_pad.unlink(&chain_sink);
            if let Some(tee) = tee_pad
                .parent()
                .and_then(|parent| parent.downcast::<gst::Element>().ok())
            {
                tee.release_request_pad(&tee_pad);
            }
            for element in &elements {
                let _ = pipeline.remove(element);
            }
        });
}

static VIDEO_GATED: AtomicU64 = AtomicU64::new(0);
static MIX_GATED: AtomicU64 = AtomicU64::new(0);
static MUX_PUSH: AtomicU64 = AtomicU64::new(0);
static MIX_PUSH: AtomicU64 = AtomicU64::new(0);
static AUDIO_PUSH: AtomicU64 = AtomicU64::new(0);
static VIDEO_LAST: AtomicU64 = AtomicU64::new(0);
static AUDIO_SPAN: AtomicU64 = AtomicU64::new(0);
static VIDEO_SPAN: AtomicU64 = AtomicU64::new(0);
static VIDEO_ORIG_FIRST: AtomicU64 = AtomicU64::new(0);
static VIDEO_ORIG_LAST: AtomicU64 = AtomicU64::new(0);
static AUDIO_ORIG_FIRST: AtomicU64 = AtomicU64::new(0);
static AUDIO_ORIG_LAST: AtomicU64 = AtomicU64::new(0);

pub fn spawn(events: tokio::sync::mpsc::UnboundedSender<Event>) -> Controller {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("clippy-cord-recorder".into())
        .spawn(move || {
            if let Err(error) = ensure_gst_init() {
                let _ = events.send(Event::Failed(format!("{error:#}")));
                return;
            }
            let mut encoders = encoder::available();
            if encoders.is_empty() {
                let _ = events.send(Event::Failed("No H.264 encoder is usable. Install the GStreamer ugly/bad plugins or your GPU encoding driver, then restart Clippy Cord.".into()));
                return;
            }
            let _ = events.send(Event::Ready(encoders.clone()));
            let mut active: Option<Active> = None;
            loop {
                let command = match &active {
                    Some(_) => rx.recv_timeout(Duration::from_millis(100)),
                    None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                let event = match command {
                    Ok(Command::Start {
                        source,
                        destination,
                        audio,
                        crop,
                        sample_rate,
                        quality,
                        hold,
                    }) if active.is_none() => {
                        if !encoders.iter().any(|encoder| encoder.hardware) {
                            let mut nvidia = encoder::retry_nvidia();
                            if !nvidia.is_empty() {
                                if let Some(cpu) =
                                    encoders.iter().copied().find(|encoder| !encoder.hardware)
                                {
                                    nvidia.push(cpu);
                                }
                                encoders = nvidia;
                                let _ = events.send(Event::Ready(encoders.clone()));
                            }
                        }
                        match Active::start(
                            source,
                            &destination,
                            &audio,
                            crop,
                            sample_rate,
                            &encoders,
                            quality,
                            hold,
                        ) {
                            Ok((recording, encoder)) => {
                                active = Some(recording);
                                Some(Event::Started { encoder })
                            }
                            Err(error) => Some(Event::Failed(format!("{error:#}"))),
                        }
                    }
                    // A held recording is not recording yet; there is nothing to pause.
                    Ok(Command::Pause) if active.as_ref().is_some_and(|recording| recording.held) => None,
                    Ok(Command::Pause) => match active.as_mut() {
                        Some(recording) => match recording.pause() {
                            Ok(elapsed) => Some(Event::Paused(elapsed)),
                            Err(error) => {
                                let recording = active
                                    .take()
                                    .expect("pause failed on the recording that is running");
                                Some(Event::Failed(format!("{}", recording.fail(error))))
                            }
                        },
                        None => None,
                    },
                    Ok(Command::Resume) => match active.as_mut() {
                        Some(recording) if recording.held => match recording.release() {
                            Ok(elapsed) => Some(Event::Resumed(elapsed)),
                            Err(error) => Some(Event::Failed(format!("{error:#}"))),
                        },
                        Some(recording) => match recording.resume() {
                            Ok(elapsed) => Some(Event::Resumed(elapsed)),
                            Err(error) => {
                                let recording = active
                                    .take()
                                    .expect("resume failed on the recording that is running");
                                Some(Event::Failed(format!("{}", recording.fail(error))))
                            }
                        },
                        None => None,
                    },
                    Ok(Command::SetMicMuted(muted)) => match active.as_mut() {
                        Some(recording) => recording
                            .set_mic_muted(muted)
                            .then_some(Event::MicMuted(muted)),
                        None => None,
                    },
                    Ok(Command::Stop) => match active.take() {
                        Some(recording) if recording.held => {
                            recording.discard();
                            Some(Event::Abandoned)
                        }
                        Some(mut recording) => {
                            if recording.video_stalled() {
                                Some(recording.abort_stalled())
                            } else {
                                Some(match recording.finish(StreamEnd::Request) {
                                    Ok(path) => Event::Finished(path),
                                    Err(error) => Event::Failed(format!("{error:#}")),
                                })
                            }
                        }
                        None => None,
                    },
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if let Some(recording) = active.take() {
                            let _ = recording.finish(StreamEnd::Request);
                        }
                        return;
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    let _ = events.send(event);
                }
                if let Some(recording) = active.take_if(|recording| recording.video_stalled()) {
                    let _ = events.send(recording.abort_stalled());
                    continue;
                }
                if let Some(error) = active.as_ref().and_then(Active::audio_error) {
                    let recording = active
                        .take()
                        .expect("an audio error belongs to the recording that is running");
                    let _ = events.send(Event::Failed(format!(
                        "{}",
                        recording.fail(anyhow::anyhow!(error))
                    )));
                    continue;
                }
                let decision = if let Some(recording) = active.as_ref() {
                    let bus = recording
                        .source
                        .pipeline
                        .bus()
                        .expect("a started capture pipeline has a bus");
                    bus.pop_filtered(&[gst::MessageType::Eos, gst::MessageType::Error])
                        .and_then(|message| {
                            if matches!(message.view(), gst::MessageView::Error(_)) {
                                failure_for_branch(&message, &recording.branch.elements).map(Err)
                            } else if concerns_active_branch(
                                &message,
                                &recording.branch.elements,
                            ) {
                                Some(Ok(()))
                            } else {
                                None
                            }
                        })
                } else {
                    None
                };
                if let Some(decision) = decision {
                    let recording = active
                        .take()
                        .expect("a bus message belongs to the recording that is running");
                    let event = match decision {
                        Err(error) => {
                            Event::Failed(format!("{}", recording.fail(anyhow::anyhow!(error))))
                        }
                        Ok(()) => match recording.finish(StreamEnd::Reached) {
                            Ok(path) => Event::Finished(path),
                            Err(error) => Event::Failed(format!("{error:#}")),
                        },
                    };
                    let _ = events.send(event);
                }
            }
        })
        .expect("recording worker thread could not start");
    Controller(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::{FrameRate, Quality, Resolution};
    use std::str::FromStr;

    /// A stand-in for the portal capture: live test frames of a chosen size
    /// and rate, a tee, and a preview branch.
    fn live_source(width: i32, height: i32, fps: i32) -> Arc<Source> {
        let pipeline = gst::Pipeline::default();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let size = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", width)
                    .field("height", height)
                    .field("framerate", gst::Fraction::new(fps, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let preview = gst::parse::bin_from_description(
            "queue ! videoconvert ! video/x-raw,format=RGBA ! appsink max-buffers=1 drop=true sync=false",
            true,
        )
        .unwrap();
        pipeline
            .add_many([&source, &size, &convert, &tee, preview.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&source, &size, &convert, &tee, preview.upcast_ref()]).unwrap();
        let record_source = Source {
            pipeline: pipeline.clone(),
            tee,
            record_pad: OnceLock::new(),
            width: width as u32,
            height: height as u32,
            frame_memory: FrameMemory::System,
            fd: Some(std::fs::File::open("/dev/null").unwrap().into()),
            capture: None,
        };
        record_source.set_state(gst::State::Playing).unwrap();
        Arc::new(record_source)
    }

    /// [`live_source`] with a valve ahead of the tee, which stands in for a
    /// compositor that delivers a frame only when the screen changes.
    fn valved_source(width: i32, height: i32, fps: i32) -> (Arc<Source>, gst::Element) {
        let plain = live_source(width, height, fps);
        let pipeline = plain.pipeline.clone();
        let tee = plain.tee.clone();
        let convert = tee
            .static_pad("sink")
            .and_then(|pad| pad.peer())
            .and_then(|pad| pad.parent())
            .and_then(|parent| parent.downcast::<gst::Element>().ok())
            .expect("the convert feeds the tee");
        convert.unlink(&tee);
        let valve = gst::ElementFactory::make("valve")
            .property("drop", false)
            .build()
            .unwrap();
        pipeline.add(&valve).unwrap();
        gst::Element::link_many([&convert, &valve, &tee]).unwrap();
        valve.sync_state_with_parent().unwrap();
        (plain, valve)
    }

    fn run<F: FnOnce(&Controller)>(
        destination: PathBuf,
        source: Arc<Source>,
        audio: Vec<String>,
        hold: bool,
        script: F,
    ) -> Event {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let controller = spawn(tx);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let event = rx.recv().await.unwrap();
                assert!(matches!(event, Event::Ready(_)), "{event:?}");
                controller
                    .send(Command::Start {
                        source,
                        destination,
                        audio,
                        crop: Crop {
                            left: 0,
                            top: 0,
                            width: 320,
                            height: 240,
                        },
                        sample_rate: 48000,
                        quality: Quality::default(),
                        hold,
                    })
                    .unwrap();
                script(&controller);
                loop {
                    let event = rx.recv().await.expect("the recorder thread ended");
                    eprintln!("event {event:?}");
                    match event {
                        Event::Started { .. } | Event::Paused(_) | Event::Resumed(_) => {}
                        Event::MicMuted(_) => {}
                        outcome => break outcome,
                    }
                }
            })
    }

    /// A recording destination only this call uses: tests run in parallel
    /// inside one process, so the process id alone is not enough.
    fn scratch_file(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "clippy-cord-{name}-{}-{}.mp4",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Remove a finished file after it has been inspected.
    struct Remove(pub PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// The acceptance case from the report: a recording holding a long
    /// stretch of static screen is as long as wall time, its audio is
    /// continuous through the stretch, and it is not aborted as "stalled".
    #[test]
    fn a_static_screen_is_recorded_at_wall_length_without_dropping_audio() {
        gst::init().unwrap();
        for (take, audio) in [vec!["audiotestsrc".to_owned()], Vec::new()]
            .into_iter()
            .enumerate()
        {
            let (source, valve) = valved_source(320, 240, 30);
            let event = run(
                scratch_file(&format!("static-{take}")),
                source,
                audio,
                false,
                |controller| {
                    std::thread::sleep(Duration::from_millis(2000));
                    // Nothing arrives from the screen for longer than the stall window.
                    valve.set_property("drop", true);
                    std::thread::sleep(Duration::from_millis(4000));
                    valve.set_property("drop", false);
                    std::thread::sleep(Duration::from_millis(2000));
                    controller.send(Command::Stop).unwrap();
                },
            );
            let path = match event {
                Event::Finished(path) => path,
                Event::Failed(error) => panic!("the static screen was not survived: {error}"),
                other => panic!("{other:?}"),
            };
            let _remove = Remove(path.clone());
            let metadata = recorded(&path);
            let streams = metadata["streams"].as_array().unwrap();
            let duration = |field: &str| -> f64 {
                metadata["format"][field]
                    .as_str()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_default()
            };
            // (Before the fix this came out about 4 s long, or aborted at 6 s.)
            assert!(
                (7.2..9.0).contains(&duration("duration")),
                "the idle stretch changed the length: {} s",
                duration("duration")
            );
            let mut lengths: Vec<f64> = streams
                .iter()
                .map(|stream| {
                    stream["duration"]
                        .as_str()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0.0)
                })
                .collect();
            lengths.sort_by(f64::total_cmp);
            assert_eq!(
                streams.len(),
                1 + usize::from(!streams.is_empty() && streams.len() == 2)
            );
            if streams.len() == 2 {
                let (shortest, longest) = (lengths[0], lengths[1]);
                assert!(longest - shortest < 0.6, "tracks diverged: {lengths:?}");
                assert!(
                    shortest > 7.4,
                    "audio was dropped in the stretch: {lengths:?}"
                );
            }
            let decoded = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&path)
                .args(["-f", "null", "-"])
                .output()
                .unwrap();
            assert!(
                decoded.status.success(),
                "{}",
                String::from_utf8_lossy(&decoded.stderr)
            );
        }
    }

    /// An encoder that stops producing while frames keep arriving is still a
    /// stall, and the watchdog still stops the recording instead of hanging.
    #[test]
    fn a_wedged_encoder_still_trips_the_watchdog() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("wedged.mp4");
        let (active, _) = Active::start(
            live_source(320, 240, 30),
            &destination,
            &[],
            Crop {
                left: 0,
                top: 0,
                width: 320,
                height: 240,
            },
            48000,
            &[encoder::X264],
            Quality::default(),
            false,
        )
        .unwrap();
        let mut active = active;
        // Swallow every encoded frame: the capture keeps delivering.
        let parser = active
            .branch
            .elements
            .iter()
            .find(|element| element.factory().is_some_and(|f| f.name() == "h264parse"))
            .expect("MP4 recordings parse the stream before the muxer");
        parser
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, info| {
                info.data.take();
                gst::PadProbeReturn::Handled
            });
        let wedged = Instant::now();
        assert!(!active.video_stalled(), "the window has not elapsed");
        loop {
            assert!(
                wedged.elapsed() < VIDEO_STALL + Duration::from_secs(2),
                "the watchdog did not trip"
            );
            if active.video_stalled() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let after = wedged.elapsed();
        assert!(after >= VIDEO_STALL, "tripped early after {after:?}");
        assert!(
            after < VIDEO_STALL + Duration::from_secs(2),
            "tripped late after {after:?}"
        );
    }

    /// One microphone and one output monitor: only the microphone gets a
    /// mute gate.
    #[test]
    fn muting_is_offered_for_microphones_only_never_for_system_audio() {
        gst::init().unwrap();
        assert!(
            is_microphone("audiotestsrc"),
            "the tone stands in for a mic"
        );
        assert!(is_microphone("alsa_input.usb-headset.mono-fallback"));
        assert!(!is_microphone("alsa_output.speakers.analog-stereo.monitor"));
        assert!(!is_microphone("easyeffects_sink.monitor"));
        if gst::ElementFactory::find("pulsesrc").is_none() {
            eprintln!("skipped: no PulseAudio plugin on this machine");
            return;
        }
        let pipeline = gst::Pipeline::new();
        // A real muxer, never played: no audio server is needed for this.
        let mux = gst::ElementFactory::make("matroskamux").build().unwrap();
        pipeline.add(&mux).unwrap();
        let branch = add_audio(
            &pipeline,
            &mux,
            &[
                "alsa_output.speakers.monitor".to_owned(),
                "audiotestsrc".to_owned(),
            ],
            &Arc::new(AtomicBool::new(false)),
            false,
            48000,
            encoder::Profile::Balanced,
        )
        .unwrap();
        assert_eq!(
            branch.microphones.len(),
            1,
            "system audio must not be mutable"
        );
        // Nothing is played, so no audio server is needed.
        let _ = pipeline.set_state(gst::State::Null);
        let silent = add_audio(
            &pipeline,
            &mux,
            &[],
            &Arc::new(AtomicBool::new(false)),
            false,
            48000,
            encoder::Profile::Balanced,
        )
        .unwrap();
        assert!(silent.microphones.is_empty() && silent.elements.is_empty());
    }

    /// Muting mid-recording turns the track silent and back without a gap,
    /// and a new recording starts unmuted.
    #[test]
    fn the_microphone_can_be_muted_and_unmuted_while_recording() {
        gst::init().unwrap();
        let source = live_source(320, 240, 30);
        let event = run(
            scratch_file("mute"),
            source,
            vec!["audiotestsrc".to_owned()],
            false,
            |controller| {
                std::thread::sleep(Duration::from_millis(600));
                controller.send(Command::SetMicMuted(true)).unwrap();
                std::thread::sleep(Duration::from_millis(1000));
                controller.send(Command::SetMicMuted(false)).unwrap();
                std::thread::sleep(Duration::from_millis(700));
                controller.send(Command::Stop).unwrap();
            },
        );
        let path = match event {
            Event::Finished(path) => path,
            other => panic!("{other:?}"),
        };
        let _remove = Remove(path.clone());
        let pcm = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-vn", "-ac", "1", "-ar", "48000", "-f", "f32le", "-"])
            .output()
            .unwrap();
        assert!(pcm.status.success());
        let samples: Vec<f64> = pcm
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes) as f64)
            .collect();
        assert_eq!(samples.len() % 2, 0);
        // Loudness of the track between two times.
        let level = |from: f64, to: f64| -> f64 {
            let (from, to) = (
                (from * 48000.0) as usize,
                ((to * 48000.0) as usize).min(samples.len()),
            );
            assert!(from < to, "the recording is shorter than {to}s");
            (samples[from..to].iter().map(|s| s * s).sum::<f64>() / (to - from) as f64).sqrt()
        };
        eprintln!(
            "levels: {:.4} muted {:.4} live again {:.4}",
            level(0.25, 0.5),
            level(0.85, 1.4),
            level(1.8, 2.1)
        );
        assert!(level(0.25, 0.5) > 0.05, "the tone was never recorded");
        assert!(level(0.85, 1.4) < 0.005, "the microphone was not muted");
        assert!(level(1.8, 2.1) > 0.05, "the microphone did not come back");
        // The track is continuous: it spans the muted stretch too.
        let metadata = recorded(&path);
        let seconds: f64 = metadata["format"]["duration"]
            .as_str()
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        assert!((1.9..2.8).contains(&seconds), "recorded {seconds}s");
    }

    /// The colour of the first frame of a recording, as RGB.
    fn first_frame_rgb(path: &std::path::Path) -> [u8; 3] {
        let rgb = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        assert!(
            rgb.status.success(),
            "{}",
            String::from_utf8_lossy(&rgb.stderr)
        );
        let mut first = [0u8; 3];
        first.copy_from_slice(&rgb.stdout[..3]);
        first
    }

    /// A held recording is proven and ready but writes nothing. What was on
    /// screen during the hold (the countdown, the closing popup) is not in
    /// the file, and the timeline starts when it is released.
    #[test]
    fn a_held_recording_starts_at_the_moment_it_is_released() {
        gst::init().unwrap();
        let source = live_source(320, 240, 30);
        let test_source = source
            .pipeline
            .children()
            .into_iter()
            .find(|element| {
                element
                    .factory()
                    .is_some_and(|f| f.name() == "videotestsrc")
            })
            .expect("the stand-in shows test frames");
        // White while held, green from the moment the countdown ends.
        test_source.set_property_from_str("pattern", "white");
        let event = run(
            scratch_file("held"),
            source,
            Vec::new(),
            true,
            |controller| {
                // Longer than a countdown: nothing of it may reach the file.
                std::thread::sleep(Duration::from_millis(2500));
                // As the applet does: the surface is gone, the dismissal window
                // passes, and only then is the recording released.
                test_source.set_property_from_str("pattern", "green");
                std::thread::sleep(Duration::from_millis(400));
                controller.send(Command::Resume).unwrap();
                std::thread::sleep(Duration::from_millis(1200));
                controller.send(Command::Stop).unwrap();
            },
        );
        let path = match event {
            Event::Finished(path) => path,
            other => panic!("{other:?}"),
        };
        let _remove = Remove(path.clone());
        let metadata = recorded(&path);
        let seconds: f64 = metadata["format"]["duration"]
            .as_str()
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        assert!(
            (0.9..2.0).contains(&seconds),
            "the held stretch leaked into the file: {seconds}s"
        );
        let [red, green, blue] = first_frame_rgb(&path);
        assert!(
            green > 200 && red < 80 && blue < 80,
            "the first frame is not the one from the release: rgb {red} {green} {blue}"
        );
    }

    #[test]
    fn stopping_a_held_recording_leaves_no_file_behind() {
        gst::init().unwrap();
        // A folder of its own: other tests record into /tmp at the same time.
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("cancelled.mp4");
        let event = run(
            destination.clone(),
            live_source(320, 240, 30),
            Vec::new(),
            true,
            |controller| {
                std::thread::sleep(Duration::from_millis(1500));
                controller.send(Command::Stop).unwrap();
            },
        );
        assert!(
            matches!(event, Event::Abandoned),
            "Esc during the countdown: {event:?}"
        );
        assert!(!destination.exists(), "a cancelled recording was published");
        // The teardown runs on its own thread; give it a moment.
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::fs::read_dir(dir.path()).unwrap().next().is_some() {
            assert!(Instant::now() < deadline, "a .part file was left behind");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The command-line recorder, on the part that needs no portal: it
    /// records for `--duration`, then stops and saves a playable file with
    /// the requested audio.
    #[tokio::test]
    async fn the_cli_records_for_its_duration_then_saves() {
        gst::init().unwrap();
        let source = live_source(320, 240, 30);
        let snapshot = Snapshot {
            width: 320,
            height: 240,
            rgba: Arc::from(vec![]),
        };
        let tone = crate::audio::Source {
            name: "audiotestsrc".to_owned(),
            label: "Microphone - test tone".to_owned(),
            output: false,
            rate: Some(48000),
            default: false,
        };
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("cli.mkv");
        let recording = crate::cli::Recording {
            audio: vec!["audiotestsrc".to_owned()],
            region: Some(crate::cli::Region {
                left: 32,
                top: 24,
                width: 256,
                height: 192,
            }),
            out: Some(destination.clone()),
            quality: Quality::default(),
            duration: Some(Duration::from_millis(2000)),
        };
        let started = Instant::now();
        let path = crate::cli::capture(&recording, source, snapshot, std::slice::from_ref(&tone))
            .await
            .unwrap();
        assert_eq!(path, destination, "the last line of --cli is this path");
        // It stopped by itself when the duration was up.
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the duration did not stop it: {:?}",
            started.elapsed()
        );
        let metadata = recorded(&path);
        let streams = metadata["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        assert_eq!(
            (video["width"].as_i64(), video["height"].as_i64()),
            (Some(256), Some(192))
        );
        assert!(streams.iter().any(|s| s["codec_type"] == "audio"));
        let seconds: f64 = metadata["format"]["duration"]
            .as_str()
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        assert!((1.7..3.5).contains(&seconds), "recorded {seconds}s");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no .part file is left beside the recording"
        );
    }

    /// `--cli` without a duration runs until the process is told to stop:
    /// SIGTERM ends it the way Ctrl+C does, with a saved file.
    #[tokio::test]
    async fn the_cli_stops_and_saves_on_sigterm() {
        gst::init().unwrap();
        let source = live_source(320, 240, 30);
        let snapshot = Snapshot {
            width: 320,
            height: 240,
            rgba: Arc::from(vec![]),
        };
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("cli-sigterm.mkv");
        let recording = crate::cli::Recording {
            audio: Vec::new(),
            region: None,
            out: Some(destination.clone()),
            quality: Quality::default(),
            duration: None,
        };
        // Handle SIGTERM from the first moment: were the signal to arrive
        // before the recorder listens for it, the default action would end
        // the whole test run. Every listener gets its own copy.
        let guard =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        // A neighbour waits until the recording is being written, gives it a
        // couple of seconds, then sends this process SIGTERM.
        let mut neighbour = std::process::Command::new("sh")
            .args([
                "-c",
                "until ls -A \"$1\" | grep -q .; do sleep 0.1; done; sleep 2.5; kill -TERM $PPID",
                "neighbour",
            ])
            .arg(dir.path())
            .spawn()
            .unwrap();
        let started = Instant::now();
        let path = crate::cli::capture(&recording, source, snapshot, &[])
            .await
            .unwrap();
        neighbour.wait().unwrap();
        drop(guard);
        assert_eq!(path, destination);
        // It ran for the stretch after the file appeared, and no longer.
        assert!(
            started.elapsed() >= Duration::from_millis(2500),
            "it did not wait for the signal: {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the signal did not stop it: {:?}",
            started.elapsed()
        );
        let metadata = recorded(&path);
        let seconds: f64 = metadata["format"]["duration"]
            .as_str()
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        assert!(
            seconds > 1.8,
            "it did not record for the stretch before the signal: {seconds}s"
        );
        assert!(seconds < 8.0, "the signal did not stop it: {seconds}s");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// `--cli` refuses what it cannot do before opening the portal's stream
    /// for recording: an unknown device, a region off the display, a file
    /// that already exists.
    #[tokio::test]
    async fn the_cli_refuses_what_it_cannot_record() {
        gst::init().unwrap();
        let snapshot = Snapshot {
            width: 320,
            height: 240,
            rgba: Arc::from(vec![]),
        };
        let dir = tempfile::tempdir().unwrap();
        let base = crate::cli::Recording {
            audio: Vec::new(),
            region: None,
            out: Some(dir.path().join("refused.mkv")),
            quality: Quality::default(),
            duration: Some(Duration::from_secs(1)),
        };
        let mut recording = base.clone();
        recording.audio = vec!["no-such-device".to_owned()];
        let error =
            crate::cli::capture(&recording, live_source(320, 240, 30), snapshot.clone(), &[])
                .await
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Unknown audio device(s): no-such-device"),
            "{error:#}"
        );

        let mut recording = base.clone();
        recording.region = Some(crate::cli::Region {
            left: 300,
            top: 0,
            width: 300,
            height: 200,
        });
        let error =
            crate::cli::capture(&recording, live_source(320, 240, 30), snapshot.clone(), &[])
                .await
                .unwrap_err();
        assert!(
            error.to_string().contains("does not fit the display"),
            "{error:#}"
        );

        let recording = base;
        std::fs::write(recording.out.as_ref().unwrap(), "earlier").unwrap();
        let error =
            crate::cli::capture(&recording, live_source(320, 240, 30), snapshot.clone(), &[])
                .await
                .unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error:#}");
        assert_eq!(
            std::fs::read(dir.path().join("refused.mkv")).unwrap(),
            b"earlier"
        );
    }

    /// ffprobe's view of one recorded file.
    fn recorded(path: &std::path::Path) -> serde_json::Value {
        let probe = std::process::Command::new("ffprobe")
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
            .expect("Install ffmpeg for media tests");
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        serde_json::from_slice(&probe.stdout).unwrap()
    }

    fn record(source: Arc<Source>, name: &str, quality: Quality) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(name);
        let crop = Crop {
            left: 0,
            top: 0,
            width: source.width,
            height: source.height,
        };
        let (active, encoder) = Active::start(
            source,
            &destination,
            &[],
            crop,
            48000,
            &[encoder::X264],
            quality,
            false,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let path = active.finish(StreamEnd::Request).unwrap();
        let metadata = recorded(&path);
        eprintln!(
            "{}: {metadata}",
            metadata["streams"]
                .as_array()
                .unwrap()
                .iter()
                .map(|stream| stream["codec_type"].as_str().unwrap_or("?").to_owned())
                .collect::<Vec<_>>()
                .join("+")
        );
        assert!(!encoder.hardware);
        metadata
    }

    /// The frame rate and resolution settings reach the file: a 1080p60
    /// capture capped at 720p is encoded at 1280x720, and the default keeps
    /// 30 fps. The software encoder is capped at 720p whatever the setting.
    #[test]
    fn records_at_the_chosen_frame_rate_and_resolution() {
        gst::init().unwrap();
        let full = record(
            live_source(1920, 1080, 60),
            "quality-60.mkv",
            Quality {
                profile: encoder::Profile::High,
                frame_rate: FrameRate::Fps60,
                resolution: Resolution::Cap720p,
            },
        );
        let video = full["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        assert_eq!(
            (video["width"].as_i64(), video["height"].as_i64()),
            (Some(1280), Some(720))
        );
        assert_eq!(video["r_frame_rate"], "60/1");
        assert_eq!(
            video["avg_frame_rate"], "60/1",
            "frames were dropped or added"
        );
        let seconds: f64 = full["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1.2..2.5).contains(&seconds), "recorded {seconds}s");

        let default = record(
            live_source(1920, 1080, 60),
            "quality-default.mkv",
            Quality::default(),
        );
        let video = default["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        assert_eq!(video["r_frame_rate"], "30/1");
        assert_eq!(video["avg_frame_rate"], "30/1");
        // Native still means 720p for a software encoder.
        assert_eq!(
            (video["width"].as_i64(), video["height"].as_i64()),
            (Some(1280), Some(720))
        );

        // A frame that fits is passed through untouched.
        let small = record(
            live_source(640, 480, 30),
            "quality-small.mkv",
            Quality::default(),
        );
        let video = small["streams"]
            .as_array()
            .unwrap()
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .unwrap();
        assert_eq!(
            (video["width"].as_i64(), video["height"].as_i64()),
            (Some(640), Some(480))
        );
    }

    #[test]
    fn recording_sources_are_pinned_at_full_volume_whatever_was_remembered() {
        gst::init().unwrap();
        if gst::ElementFactory::find("pulsesrc").is_none() {
            eprintln!("skipped: no PulseAudio plugin on this machine");
            return;
        }
        // What stream-restore hands a new stream: the state it remembered.
        let mic = gst::ElementFactory::make("pulsesrc")
            .name("audio_0")
            .property("mute", true)
            .property("volume", 0.1)
            .build()
            .unwrap();
        let monitor = gst::ElementFactory::make("pulsesrc")
            .name("audio_1")
            .property("mute", true)
            .property("volume", 2.0)
            .build()
            .unwrap();
        assert!(full_volume(&mic) && full_volume(&monitor));
        for source in [&mic, &monitor] {
            assert!(!source.property::<bool>("mute"));
            assert_eq!(source.property::<f64>("volume"), FULL_VOLUME);
        }
        // Re-asserting is idempotent, as it must be: it runs after PLAYING.
        assert!(full_volume(&mic));
        assert_eq!(mic.property::<f64>("volume"), FULL_VOLUME);

        // Sources are found by name, even inside a nested bin, and only the
        // sources with both controls count as confirmed.
        let pipeline = gst::Pipeline::new();
        let bin = gst::Bin::new();
        // A source with neither control (the stand-in used for a missing
        // plugin) is left exactly as it is.
        let plain = gst::ElementFactory::make("fakesrc")
            .name("audio_2")
            .property("num-buffers", 7i32)
            .build()
            .unwrap();
        pipeline
            .add_many([
                mic.upcast_ref::<gst::Element>(),
                monitor.upcast_ref::<gst::Element>(),
                bin.upcast_ref::<gst::Element>(),
            ])
            .unwrap();
        bin.add(plain.upcast_ref::<gst::Element>()).unwrap();
        assert!(!full_volume(&plain), "no controls, nothing confirmed");
        assert_eq!(plain.property::<i32>("num-buffers"), 7);
        assert_eq!(full_volume_everywhere(&pipeline, 3), 2);
        assert_eq!(full_volume_everywhere(&pipeline, 0), 0);
        // Missing sources are skipped rather than fatal.
        assert_eq!(full_volume_everywhere(&pipeline, 9), 2);
    }

    /// A real recording through the audio server: the sources sit at full
    /// volume once the recording has started, i.e. after stream-restore has
    /// applied whatever it remembered.
    /// Run: cargo test a_real_recording_starts -- --ignored --nocapture
    #[test]
    #[ignore = "needs a running PipeWire or PulseAudio server"]
    fn a_real_recording_starts_with_its_source_at_full_volume() {
        gst::init().unwrap();
        let sources = crate::audio::list().unwrap();
        let Some(monitor) = sources.iter().find(|source| source.output) else {
            eprintln!("skipped: no output monitor on this machine");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("full-volume.mkv");
        let source = live_source(320, 240, 30);
        let (active, _) = Active::start(
            source,
            &destination,
            std::slice::from_ref(&monitor.name),
            Crop {
                left: 0,
                top: 0,
                width: 320,
                height: 240,
            },
            48000,
            &[encoder::X264],
            Quality::default(),
            false,
        )
        .unwrap();
        let pulsesrc = active
            .source
            .pipeline
            .by_name_recurse_up("audio_0")
            .expect("the monitor source is in the pipeline");
        assert!(
            !pulsesrc.property::<bool>("mute"),
            "the monitor started muted"
        );
        assert_eq!(pulsesrc.property::<f64>("volume"), FULL_VOLUME);
        std::thread::sleep(Duration::from_millis(500));
        let path = active.finish(StreamEnd::Request).unwrap();
        let metadata = recorded(&path);
        assert!(
            metadata["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|stream| stream["codec_type"] == "audio"),
            "the monitor's track is in the file"
        );
    }

    #[test]
    fn watchdog_trips_only_when_frames_arrive_and_none_is_encoded() {
        let start = Instant::now();
        let later = |seconds: u64| start + Duration::from_secs(seconds);
        let running = RecordingPace::Running;
        // A paused recording drops frames on purpose.
        assert_eq!(
            classify(RecordingPace::Paused, 1, 1, 50, 40),
            Progress::Idle
        );
        // An encoded frame: the encoder is fine.
        assert_eq!(classify(running, 2, 1, 50, 50), Progress::Encoded);
        // Nothing arrives from the capture: the screen is static, not stuck.
        // This is the case that used to abort the recording.
        assert_eq!(classify(running, 1, 1, 40, 40), Progress::Idle);
        // Frames arrive and nothing is encoded: the encoder is wedged.
        assert_eq!(classify(running, 1, 1, 99, 40), Progress::WaitingForEncoder);

        // A static screen never trips, however long it lasts.
        let idle = classify(running, 7, 7, 90, 90);
        assert!(!watchdog_trips(
            idle,
            progressed_at(idle, later(1), start),
            later(30)
        ));
        // A wedged encoder trips once the window has elapsed...
        let waiting = classify(running, 7, 7, 400, 90);
        let progressed = progressed_at(waiting, later(1), start);
        // The window runs from the last tick that was not waiting.
        assert!(!watchdog_trips(
            waiting,
            progressed,
            later(4) - Duration::from_millis(1)
        ));
        assert!(watchdog_trips(waiting, progressed, later(4)));
        // ...even if a frame trickles in between (a blinking cursor): the
        // window is measured from the last encoded frame.
        let trickle = classify(running, 7, 7, 401, 400);
        let progressed = progressed_at(waiting, later(1), start);
        let progressed = progressed_at(trickle, later(3), progressed);
        assert!(watchdog_trips(trickle, progressed, later(5)));
        // One encoded frame in between clears it.
        let encoded = classify(running, 8, 7, 401, 400);
        let progressed = progressed_at(encoded, later(3), progressed);
        assert!(!watchdog_trips(encoded, progressed, later(3) + VIDEO_STALL));
    }

    /// Video follows wall time. An idle screen is one long frame, not a
    /// stretch cut out of the recording, and frames never step back.
    #[test]
    fn video_frames_are_placed_on_the_frame_grid_nearest_to_wall_time() {
        let step = 33_333_333u64;
        assert_eq!(
            video_stamp(None, 0, step),
            step,
            "the first frame is one step in"
        );
        // Steady 30 fps: a frame every 33 ms lands on the next grid point.
        let mut last = step;
        for tick in 1..=90u64 {
            let elapsed = tick * step;
            last = video_stamp(Some(last), elapsed, step);
            // The first frame sits one step in, so tick N lands on N + 1.
            assert_eq!(last, elapsed + step, "jitter at tick {tick}");
        }
        // The same frames arriving a little late or early stay in order and
        // stay near wall time rather than drifting with the jitter.
        // A few milliseconds late still rounds to the same grid point...
        let jittered = video_stamp(Some(last), last + step + 5_000_000, step);
        assert_eq!(jittered, last + step, "small jitter is absorbed");
        // ...and half a frame late is the next one, so no drift builds up.
        let late = video_stamp(Some(last), last + step + step / 2 + 1, step);
        assert_eq!(late, last + 2 * step, "late frames keep wall time");
        let early = video_stamp(Some(last), last - 2_000_000, step);
        assert_eq!(
            early,
            last + step,
            "an early frame is still one frame later"
        );
        // 20 seconds of static screen: the next frame is 20 s later.
        let idle = video_stamp(Some(last), last + 20_000_000_000, step);
        assert!((idle - last).abs_diff(20_000_000_000) <= step);
        // So a 60 s recording holding a 20 s pause inside it is 60 s long.
        let whole = video_stamp(Some(step), 60_000_000_000, step);
        assert!(whole.abs_diff(60_000_000_000) <= step, "{whole}");
        // 60 fps grid.
        let fast = 16_666_667;
        assert_eq!(video_stamp(Some(fast), 2 * fast, fast), 2 * fast);
        // A degenerate interval still moves forward.
        assert_eq!(video_stamp(Some(100), 100, 0), 101);
        assert_eq!(video_stamp(Some(5), 100, 0), 100);
    }

    #[test]
    fn audio_is_judged_against_the_clock_not_the_last_video_frame() {
        // Audio may lead the recording by the tolerance, and no further.
        assert!(audio_within_lead(0, 0));
        assert!(audio_within_lead(
            10_000_000_000 + AUDIO_LEAD,
            10_000_000_000
        ));
        assert!(!audio_within_lead(
            10_000_000_000 + AUDIO_LEAD + 1,
            10_000_000_000
        ));
        // While the screen is static the video track does not advance, but
        // the clock does, so speech in that stretch is kept.
        let timeline = Timeline::default();
        let first = timeline.now();
        assert_eq!(first, 0);
        std::thread::sleep(Duration::from_millis(60));
        let later = timeline.now();
        assert!(later >= 50_000_000, "the clock advanced by {later} ns");
        assert!(audio_within_lead(later, later));
    }

    #[test]
    fn the_clock_leaves_pauses_out() {
        let start = Instant::now();
        assert_eq!(elapsed(start, 0, start), 0);
        assert_eq!(
            elapsed(start, 5_000_000_000, start + Duration::from_secs(3)),
            8_000_000_000
        );
        // A clock before its first reading starts at zero...
        let timeline = Timeline::default();
        assert_eq!(timeline.now(), 0);
        // ...and one realigned continues from the given value, dropping
        // everything before it.
        timeline.realign(7_500_000_000);
        let now = timeline.now();
        assert!((7_500_000_000..7_600_000_000).contains(&now), "{now}");
    }

    #[test]
    fn finish_wait_gives_up_when_eos_never_arrives() {
        gst::init().unwrap();
        let flag = AtomicBool::new(false);
        let started = Instant::now();
        let error = wait_for_eos(&flag, Duration::from_millis(200), || Ok(())).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "finish watchdog blocked for {:?}",
            started.elapsed()
        );
        assert!(error.to_string().contains("Timed out"), "{error}");
    }

    #[test]
    fn teardown_returns_while_a_pad_blocks() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::default();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add_many([&source, &sink]).unwrap();
        gst::Element::link_many([&source, &sink]).unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&release);
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                gst::PadProbeReturn::Ok
            });
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let started = Instant::now();
        let _ = teardown_bounded(
            pipeline.clone(),
            vec![source, sink],
            Duration::from_millis(400),
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pipeline teardown waited on a wedged pad for {:?}",
            started.elapsed()
        );
        release.store(true, Ordering::Release);
        let _ = pipeline.state(gst::ClockTime::from_seconds(2));
    }

    #[test]
    fn content_clock_keeps_tracks_together_and_drops_pause_gaps() {
        let video = PadClock::new();
        let audio = PadClock::new();
        // Fixed cadence: video advances one 30 fps step per frame from its
        // own first timestamp (always inside the pad segment, which muxers
        // clip against).
        assert!(video.take_started());
        video.begin(7_489_000_000, 7_489_000_000);
        assert_eq!(video.advance_span(33_333_333), 7_522_333_333);
        assert_eq!(video.advance_span(33_333_333), 7_555_666_666);
        // Audio starts at the video anchor plus one nanosecond and advances
        // one codec frame per buffer, regardless of the clock the microphone
        // timestamps on.
        assert!(audio.take_started());
        audio.begin(7_489_000_001, 68_400_000_000_000);
        assert_eq!(audio.advance_span(21_333_333), 7_510_333_334);
    }

    #[test]
    fn dma_frames_are_sampled_into_a_2d_texture_before_cuda_reads_them() {
        gst::init().unwrap();
        let nvidia = encoder::CANDIDATES[0];
        let head = super::encoder_head(FrameMemory::Gpu, nvidia, 0, 0, 0, 0);
        assert_eq!(
            head,
            "glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D ! "
        );
        assert!(
            !head.contains("gldownload"),
            "full frames stay in GL memory until CUDA imports the 2D texture, got {head}"
        );
        assert!(
            !super::frame_is_blank(&[]),
            "an empty buffer is not a captured frame"
        );
        assert!(
            super::frame_is_blank(&[0, 0, 0, 255]),
            "opaque black is the failed DMA-BUF import"
        );
        assert!(
            !super::frame_is_blank(&[0, 0, 1, 255]),
            "one colored pixel means the import has content"
        );
        let cropped = super::encoder_head(FrameMemory::Gpu, nvidia, 8, 4, 2, 6);
        assert!(
            cropped.starts_with(
                "glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D ! gldownload ! video/x-raw ! videoconvert"
            ),
            "a crop has to sample and download to system memory before videocrop, got {cropped}"
        );
        assert!(
            cropped.contains("videocrop left=8 top=4 right=2 bottom=6"),
            "crop margins were dropped, got {cropped}"
        );
        assert!(
            !cropped.contains("cudaupload"),
            "the crop runs before CUDA sees the frame, got {cropped}"
        );
        let cpu = encoder::X264;
        assert_eq!(
            super::encoder_head(FrameMemory::System, cpu, 0, 0, 0, 0),
            ""
        );
        let cpu_crop = super::encoder_head(FrameMemory::System, cpu, 1, 0, 0, 0);
        assert!(
            cpu_crop.starts_with("videocrop"),
            "system-memory crops stay on videocrop, got {cpu_crop}"
        );
        let caps = gst::Caps::from_str("video/x-raw(memory:DMABuf),format=RGBA").unwrap();
        assert!(super::gpu_memory(&caps));
        let plain = gst::Caps::from_str("video/x-raw,format=RGBA").unwrap();
        assert!(!super::gpu_memory(&plain));
        if gst::ElementFactory::find("cudaupload").is_some() {
            let prefix = super::ghost_bin(&super::record_prefix("", head.as_str()))
                .expect("gpu record prefix parses");
            let encoder = encoder::build_chain(nvidia, encoder::Tuning::default()).unwrap();
            gst::Pipeline::default()
                .add_many([
                    prefix.upcast_ref::<gst::Element>(),
                    encoder.upcast_ref::<gst::Element>(),
                ])
                .unwrap();
            gst::Element::link_many([
                prefix.upcast_ref::<gst::Element>(),
                encoder.upcast_ref::<gst::Element>(),
            ])
            .expect("the tuned encoder chain links after the GPU prefix");
        }
    }

    #[test]
    fn record_prefix_never_ends_in_a_dangling_separator() {
        gst::init().unwrap();
        // System memory, full frame: no rate limiter tail and no crop head.
        let plain = record_prefix("", "");
        assert_eq!(
            plain,
            "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream"
        );
        assert_eq!(
            record_prefix("", "videocrop left=8 top=0 right=0 bottom=0 ! "),
            "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! videocrop left=8 top=0 right=0 bottom=0"
        );
        let both = record_prefix(
            "videorate drop-only=true ! video/x-raw,framerate=30/1 ! ",
            "glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D ! ",
        );
        assert_eq!(
            both,
            "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! videorate drop-only=true ! capsfilter caps=video/x-raw,framerate=30/1 ! glupload ! glcolorconvert ! capsfilter caps=video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D"
        );
        let cases = [
            plain,
            both,
            // The GPU path that hands a GL texture straight to CUDA.
            record_prefix("", SAMPLED_TEXTURE),
            // An already explicit caps filter is not wrapped twice.
            record_prefix(
                "videorate ! capsfilter caps=video/x-raw,framerate=60/1 ! ",
                "",
            ),
        ];
        for description in &cases {
            ghost_bin(description).unwrap_or_else(|error| panic!("{description}: {error}"));
        }
        assert_eq!(
            cases[3],
            "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! videorate ! capsfilter caps=video/x-raw,framerate=60/1"
        );
        // Why the wrapping exists: a bare caps filter at the end does not parse.
        assert!(
            ghost_bin("queue ! videorate drop-only=true ! video/x-raw,framerate=30/1").is_err()
        );
        assert!(ghost_bin(&format!("queue ! {SAMPLED_TEXTURE}")).is_err());
        // The real GPU heads from encoder_head all parse on their own.
        let nvidia = encoder::CANDIDATES[0];
        for (memory, encoder, margins) in [
            (FrameMemory::Gpu, nvidia, (0, 0, 0, 0)),
            (FrameMemory::Gpu, nvidia, (8, 4, 2, 6)),
            (FrameMemory::Gpu, encoder::X264, (0, 0, 0, 0)),
            (FrameMemory::System, encoder::X264, (0, 0, 0, 0)),
            (FrameMemory::System, encoder::X264, (8, 4, 2, 6)),
        ] {
            let head = encoder_head(memory, encoder, margins.0, margins.1, margins.2, margins.3);
            let description = record_prefix("", head.as_str());
            let prefix =
                ghost_bin(&description).unwrap_or_else(|error| panic!("{description}: {error}"));
            if gst::ElementFactory::find(encoder.factory).is_some() {
                let chain = encoder::build_chain(encoder, encoder::Tuning::default()).unwrap();
                gst::Pipeline::default()
                    .add_many([prefix.upcast_ref::<gst::Element>(), chain.upcast_ref()])
                    .unwrap();
                gst::Element::link_many([prefix.upcast_ref::<gst::Element>(), chain.upcast_ref()])
                    .unwrap_or_else(|error| panic!("linking {description}: {error}"));
            }
        }
    }

    #[test]
    fn thumbnail_shrinks_wide_frames_and_keeps_small_ones() {
        let snapshot = Snapshot {
            width: 4,
            height: 2,
            rgba: Arc::from(vec![
                1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
                23, 24, 25, 26, 27, 28, 29, 30, 31, 32,
            ]),
        };
        let (width, height, pixels) = snapshot.thumbnail(2);
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels.len(), 8);
        let (width, height, pixels) = snapshot.thumbnail(8);
        assert_eq!((width, height), (4, 2));
        assert_eq!(pixels.len(), snapshot.rgba.len());
    }

    /// Full record path minus the portal: attach an encoder branch with mixed
    /// audio, pause, resume, stop, and validate the file with ffprobe.
    #[test]
    fn records_crops_pauses_and_finalizes() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("test.mkv");

        // A stand-in source shaped like the portal preview: test frames, tee,
        // and a paused parked state before recording.
        let pipeline = gst::Pipeline::default();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let preview = gst::parse::bin_from_description(
            "queue ! videoconvert ! video/x-raw,format=RGBA ! appsink max-buffers=1 drop=true sync=false",
            true,
        )
        .unwrap();
        pipeline
            .add_many([&source, &convert, &tee, preview.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&source, &convert, &tee, preview.upcast_ref()]).unwrap();
        let record_source = Source {
            pipeline: pipeline.clone(),
            tee: tee.clone(),
            record_pad: OnceLock::new(),
            width: 320,
            height: 240,
            frame_memory: FrameMemory::System,
            fd: Some(std::fs::File::open("/dev/null").unwrap().into()),
            capture: None,
        };
        record_source.set_state(gst::State::Playing).unwrap();

        let audio: Vec<String> = Vec::new();
        let (active, encoder) = Active::start(
            Arc::new(record_source),
            &destination,
            &audio,
            Crop {
                left: 32,
                top: 24,
                width: 256,
                height: 192,
            },
            48000,
            &[encoder::X264],
            Quality::default(),
            false,
        )
        .unwrap();
        assert!(!encoder.hardware);

        let mut active = active;
        std::thread::sleep(Duration::from_millis(700));
        active.pause().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        active.resume().unwrap();
        std::thread::sleep(Duration::from_millis(700));

        let path = active.finish(StreamEnd::Request).unwrap();
        let _ = std::fs::copy(&path, "/tmp/clippy-mp4-unit.mp4");
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .expect("Install ffmpeg for media tests");
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = metadata["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["width"], 256);
        assert_eq!(video["height"], 192);
        let duration: f64 = metadata["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1.1..1.9).contains(&duration), "pause leaked: {duration}s");
        let decoded = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
    }

    /// Real microphone through the full attach path with an MP4 destination
    /// and a synthetic video stand-in: reproduces the container/audio
    /// interaction without the desktop portal. Run with:
    /// CLIPPY_TRACE=1 cargo test records_mp4_with_real_mic -- --ignored --nocapture
    #[test]
    #[ignore = "uses the real USB microphone"]
    fn records_mp4_with_real_mic() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("test-mic.mp4");
        let pipeline = gst::Pipeline::default();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let preview = gst::parse::bin_from_description(
            "queue ! videoconvert ! video/x-raw,format=RGBA ! appsink max-buffers=1 drop=true sync=false",
            true,
        )
        .unwrap();
        pipeline
            .add_many([&source, &convert, &tee, preview.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&source, &convert, &tee, preview.upcast_ref()]).unwrap();
        let record_source = Source {
            pipeline: pipeline.clone(),
            tee: tee.clone(),
            record_pad: OnceLock::new(),
            width: 320,
            height: 240,
            frame_memory: FrameMemory::System,
            fd: Some(std::fs::File::open("/dev/null").unwrap().into()),
            capture: None,
        };
        record_source.set_state(gst::State::Playing).unwrap();
        let audio = vec!["alsa_input.usb-0c76_USB_PnP_Audio_Device-00.mono-fallback".to_string()];
        let (mut active, _) = Active::start(
            Arc::new(record_source),
            &destination,
            &audio,
            Crop {
                left: 0,
                top: 0,
                width: 320,
                height: 240,
            },
            48000,
            &[encoder::X264],
            Quality::default(),
            false,
        )
        .unwrap();
        std::thread::sleep(Duration::from_secs(2));
        active.pause().unwrap();
        std::thread::sleep(Duration::from_secs(3));
        active.resume().unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let path = active.finish(StreamEnd::Request).unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&path)
            .output()
            .unwrap();
        eprintln!("{}", String::from_utf8_lossy(&probe.stdout));
        let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let mut durations: Vec<f64> = Vec::new();
        for stream in metadata["streams"].as_array().unwrap() {
            eprintln!(
                "stream {} {} start {} dur {}",
                stream["codec_name"].as_str().unwrap_or("?"),
                stream["codec_type"].as_str().unwrap_or("?"),
                stream["start_time"].as_str().unwrap_or("?"),
                stream["duration"].as_str().unwrap_or("?")
            );
            durations.push(
                stream["duration"]
                    .as_str()
                    .and_then(|d| d.parse().ok())
                    .unwrap_or_default(),
            );
        }
        let spread = durations.iter().cloned().fold(0.0f64, f64::max)
            - durations.iter().cloned().fold(f64::INFINITY, f64::min);
        assert!(
            spread < 1.5,
            "tracks drifted {spread}s apart across the pause: {durations:?}"
        );
    }

    /// MP4 container: h264parse in front of the muxer, MP4-shaped output.
    #[test]
    fn records_mp4_with_aac_and_finalizes() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("test.mp4");

        // A stand-in source shaped like the portal preview: test frames, tee,
        // and a paused parked state before recording.
        let pipeline = gst::Pipeline::default();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let preview = gst::parse::bin_from_description(
            "queue ! videoconvert ! video/x-raw,format=RGBA ! appsink max-buffers=1 drop=true sync=false",
            true,
        )
        .unwrap();
        pipeline
            .add_many([&source, &convert, &tee, preview.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&source, &convert, &tee, preview.upcast_ref()]).unwrap();
        let record_source = Source {
            pipeline: pipeline.clone(),
            tee: tee.clone(),
            record_pad: OnceLock::new(),
            width: 320,
            height: 240,
            frame_memory: FrameMemory::System,
            fd: Some(std::fs::File::open("/dev/null").unwrap().into()),
            capture: None,
        };
        record_source.set_state(gst::State::Playing).unwrap();

        let audio: Vec<String> = Vec::new();
        let (active, encoder) = Active::start(
            Arc::new(record_source),
            &destination,
            &audio,
            Crop {
                left: 32,
                top: 24,
                width: 256,
                height: 192,
            },
            48000,
            &[if std::env::var("CLIPPY_ENC").as_deref() == Ok("nvenc") {
                encoder::CANDIDATES[0]
            } else {
                encoder::X264
            }],
            Quality::default(),
            false,
        )
        .unwrap();
        assert!(!encoder.hardware);

        let mut active = active;
        std::thread::sleep(Duration::from_millis(700));
        active.pause().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        active.resume().unwrap();
        std::thread::sleep(Duration::from_millis(700));

        let path = active.finish(StreamEnd::Request).unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .expect("Install ffmpeg for media tests");
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let streams = metadata["streams"].as_array().unwrap();
        let video = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        assert_eq!(video["codec_name"], "h264");
        assert_eq!(video["width"], 256);
        assert_eq!(video["height"], 192);
        // High Profile was requested, and x264 advertises it.
        assert_eq!(video["profile"], "High");
        let duration: f64 = metadata["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1.1..1.9).contains(&duration), "pause leaked: {duration}s");
        assert_eq!(
            metadata["format"]["format_name"].as_str().unwrap(),
            "mov,mp4,m4a,3gp,3g2,mj2"
        );
        let decoded = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            decoded.status.success(),
            "{}",
            String::from_utf8_lossy(&decoded.stderr)
        );
    }

    /// Capture is already running, so video PTS is seconds ahead of a fresh
    /// audio segment. The muxer must keep accepting video instead of blocking
    /// the encoder after a few frames.
    #[test]
    fn mp4_keeps_encoding_after_the_capture_clock_has_advanced() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("running-clock.mp4");
        let pipeline = gst::Pipeline::default();
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let preview = gst::parse::bin_from_description(
            "queue ! videoconvert ! video/x-raw,format=RGBA ! appsink max-buffers=1 drop=true sync=false",
            true,
        )
        .unwrap();
        pipeline
            .add_many([&source, &convert, &tee, preview.upcast_ref()])
            .unwrap();
        gst::Element::link_many([&source, &convert, &tee, preview.upcast_ref()]).unwrap();
        let record_source = Source {
            pipeline: pipeline.clone(),
            tee: tee.clone(),
            record_pad: OnceLock::new(),
            width: 320,
            height: 240,
            frame_memory: FrameMemory::System,
            fd: Some(std::fs::File::open("/dev/null").unwrap().into()),
            capture: None,
        };
        record_source.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let (active, encoder) = Active::start(
            Arc::new(record_source),
            &destination,
            &["audiotestsrc".to_string()],
            Crop {
                left: 0,
                top: 0,
                width: 320,
                height: 240,
            },
            48000,
            &[encoder::X264],
            Quality::default(),
            false,
        )
        .unwrap();
        assert!(!encoder.hardware);
        std::thread::sleep(Duration::from_secs(3));
        let path = active.finish(StreamEnd::Request).unwrap();
        let probe = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,duration",
                "-of",
                "json",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let metadata: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        let mut video = 0.0;
        let mut audio = 0.0;
        for stream in metadata["streams"].as_array().unwrap() {
            if stream["codec_type"] == "audio" {
                assert_eq!(
                    stream["codec_name"], "aac",
                    "MP4 carries the AAC track from the encoder ladder"
                );
            }
            let duration = stream["duration"]
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0);
            match stream["codec_type"].as_str() {
                Some("video") => video = duration,
                Some("audio") => audio = duration,
                _ => {}
            }
        }
        assert!(
            video > 2.0,
            "video stopped early ({video}s); audio {audio}s"
        );
        assert!(
            (video - audio).abs() < 0.75,
            "tracks diverged: video {video}s audio {audio}s"
        );
    }

    /// Multiple simultaneous audio sources are mixed into one stereo track at
    /// safe levels, and a muxer finalized via its sink pads publishes a
    /// decodable file without a pipeline-wide EOS.
    #[test]
    fn mixes_multiple_audio_sources_into_one_track() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("audio-only.mkv");
        let output = crate::output::Output::new(&destination).unwrap();
        let pipeline = gst::Pipeline::default();
        let mux = gst::ElementFactory::make("matroskamux").build().unwrap();
        let sink = gst::ElementFactory::make("filesink")
            .property("location", output.path().to_str().unwrap())
            .build()
            .unwrap();
        pipeline.add_many([&mux, &sink]).unwrap();
        gst::Element::link_many([&mux, &sink]).unwrap();
        let sources: Vec<_> = [440.0, 880.0]
            .into_iter()
            .map(|frequency| {
                gst::ElementFactory::make("audiotestsrc")
                    .property("is-live", true)
                    .property("freq", frequency)
                    .build()
                    .unwrap()
            })
            .collect();
        let _ = mix_audio(
            &pipeline,
            &mux,
            &sources,
            false,
            &Arc::new(AtomicBool::new(false)),
            48000,
            encoder::Profile::Balanced,
        )
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        pipeline.set_state(gst::State::Paused).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(3)).0.unwrap();
        std::thread::sleep(Duration::from_millis(300));
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        for pad in mux.sink_pads() {
            assert!(pad.send_event(gst::event::Eos::new()));
        }
        let bus = pipeline.bus().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(message) =
                bus.pop_filtered(&[gst::MessageType::Eos, gst::MessageType::Error])
            {
                assert!(matches!(message.view(), gst::MessageView::Eos(_)));
                break;
            }
            assert!(Instant::now() < deadline, "audio EOS never arrived");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = pipeline.set_state(gst::State::Null);
        let path = output.finish().unwrap();

        let pcm = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-vn", "-ac", "1", "-ar", "48000", "-f", "f32le", "-"])
            .output()
            .unwrap();
        assert!(pcm.status.success());
        let samples: Vec<f64> = pcm
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes) as f64)
            .collect();
        let window = &samples[samples.len() / 2..];
        for frequency in [440.0, 880.0] {
            let (sin, cos) = window
                .iter()
                .enumerate()
                .fold((0.0, 0.0), |(sin, cos), (i, s)| {
                    let phase = std::f64::consts::TAU * frequency * i as f64 / 48000.0;
                    (sin + s * phase.sin(), cos + s * phase.cos())
                });
            let amplitude = 2.0 * sin.hypot(cos) / window.len() as f64;
            assert!(
                amplitude > 0.1,
                "mixed source {frequency}Hz missing: {amplitude}"
            );
        }
    }
}
