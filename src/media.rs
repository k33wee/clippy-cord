use std::fmt;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use gst::prelude::*;
use gst_video::prelude::*;

use crate::encoder::{self, Encoder};
use crate::geometry::Crop;
use crate::output::Output;
use crate::portal::Capture;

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
    },
    Pause,
    Resume,
    Stop,
}

#[derive(Clone, Debug)]
pub enum Event {
    Ready(Vec<Encoder>),
    Started { encoder: Encoder },
    Paused(Duration),
    Resumed(Duration),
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
    let downloaded = format!("{SAMPLED_TEXTURE}gldownload ! videoconvert n-threads=1 ! ");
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
    ) -> Result<Branch> {
        let (width, height) = self.dimensions();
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
            FrameMemory::Gpu => "",
            FrameMemory::System => "videorate drop-only=true ! video/x-raw,framerate=30/1 ! ",
        };
        let description = format!(
            "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! {rate}{head}{}",
            encoder::chain(encoder),
        );
        let chain = ghost_bin(&description)?;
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
        let mut elements = vec![chain.clone().upcast(), sink.clone().upcast()];
        self.pipeline.add_many([chain.upcast_ref(), &mux, &sink])?;
        if is_mp4 {
            let parse = gst::ElementFactory::make("h264parse").build()?;
            self.pipeline.add_many([&parse])?;
            gst::Element::link_many([chain.upcast_ref(), &parse, &mux, &sink])?;
            elements.push(parse.upcast());
        } else {
            gst::Element::link_many([chain.upcast_ref(), &mux, &sink])?;
        }
        elements.push(mux.clone().upcast());
        elements.extend(add_audio(
            &self.pipeline,
            &mux,
            audio,
            gate,
            is_mp4,
            sample_rate,
        )?);
        let tee_pad = self.record_pad()?;
        let chain_sink = chain
            .sink_pads()
            .into_iter()
            .next()
            .context("Encoder chain has no input")?;
        // Pause gate: discard raw frames before encoding while paused.
        chain_sink.add_probe(gst::PadProbeType::BUFFER, {
            let gate = gate.clone();
            move |_, info| {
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
                next_pts.store(pts.saturating_add(33_333_333), Ordering::Release);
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
        let video_frames = Arc::new(AtomicU64::new(0));
        let debug = std::env::var("CLIPPY_TRACE").is_ok();
        for pad in mux.sink_pads() {
            let is_audio = pad.name().starts_with("audio");
            let frames = video_frames.clone();
            let audio_step = is_audio.then(|| {
                (if is_mp4 { 1024_u64 } else { 960 }) * 1_000_000_000 / u64::from(sample_rate)
            });
            let video_step = 33_333_333u64;
            let anchor = anchor.clone();
            let clock = Arc::new(PadClock::new());
            let seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let seen_p = seen.clone();
            let dbg = debug;
            fn stamp_buffer(
                clock: &PadClock,
                anchor: &AtomicU64,
                audio_step: Option<u64>,
                video_step: u64,
                orig: Option<u64>,
            ) -> Option<u64> {
                if let Some(step) = audio_step {
                    let video_base = anchor.load(Ordering::Acquire);
                    if video_base == 0 {
                        return None;
                    }
                    if clock.take_started() {
                        clock.begin(video_base, orig.unwrap_or(video_base));
                        Some(video_base)
                    } else {
                        // The multi-pad mixer emits a few percent more audio
                        // than wall time; tracks that run ahead of the video
                        // leave players on a frozen last frame. Surplus past a
                        // tolerance is dropped WITHOUT advancing the clock, so
                        // the next packet is judged from the same position.
                        let candidate = clock.peek_span(step);
                        let audio_span = candidate.saturating_sub(video_base);
                        let video_span = VIDEO_SPAN.load(Ordering::Acquire);
                        if video_span != 0 && audio_span > video_span.saturating_add(AUDIO_LEAD) {
                            return None;
                        }
                        Some(clock.advance_span(step))
                    }
                } else if clock.take_started() {
                    let first_orig = orig.unwrap_or(video_step);
                    let base = video_step;
                    anchor.store(base, Ordering::Release);
                    clock.begin(base, first_orig);
                    VIDEO_LAST.store(base, Ordering::Release);
                    VIDEO_SPAN.store(video_step, Ordering::Release);
                    Some(base)
                } else {
                    let next = clock.advance_span(video_step);
                    VIDEO_LAST.store(next, Ordering::Release);
                    VIDEO_SPAN.fetch_add(video_step, Ordering::AcqRel);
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
                    } else {
                        frames.fetch_add(1, Ordering::Release);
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
                            if let Some(step) = audio_step {
                                // Drop the whole list when the audio clock
                                // would run ahead: leaving entries unstamped
                                // leaks raw source timestamps into the file.
                                let video_base = anchor.load(Ordering::Acquire);
                                if video_base == 0 {
                                    return gst::PadProbeReturn::Handled;
                                }
                                let candidate = clock.peek_span(step);
                                let audio_span = candidate.saturating_sub(video_base);
                                let video_span = VIDEO_SPAN.load(Ordering::Acquire);
                                if video_span != 0
                                    && audio_span > video_span.saturating_add(AUDIO_LEAD)
                                {
                                    return gst::PadProbeReturn::Handled;
                                }
                            }
                            let list_ref = list.make_mut();
                            for index in 0..list_ref.len() {
                                let orig = list_ref
                                    .get(index)
                                    .and_then(|buffer| buffer.pts())
                                    .map(|pts| pts.nseconds());
                                let Some(nanos) =
                                    stamp_buffer(&clock, &anchor, audio_step, video_step, orig)
                                else {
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
        Ok(Branch {
            elements,
            mux,
            mux_eos,
            video_frames,
            tee_pad: tee_pad.clone(),
            chain_sink,
        })
    }
}

/// The encoder half of the recording, detachable for encoder fallback.
struct Branch {
    elements: Vec<gst::Element>,
    mux: gst::Element,
    mux_eos: Arc<AtomicBool>,
    video_frames: Arc<AtomicU64>,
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
        let pad = self.mux.static_pad("src").context("Muxer has no output")?;
        let got_frame = Arc::new(AtomicBool::new(false));
        let observed = got_frame.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            observed.store(true, Ordering::Release);
            gst::PadProbeReturn::Remove
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        // pop_filtered needs no bus poll and never blocks; the deadline makes
        // this loop deterministic even if nothing ever flows.
        while !got_frame.load(Ordering::Acquire) {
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
) -> Result<Vec<gst::Element>> {
    if devices.is_empty() {
        return Ok(Vec::new());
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
    let mut added = mix_audio(pipeline, mux, &sources, mp4, gate, rate)?;
    added.extend(sources.iter().cloned());
    Ok(added)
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
        "voaacenc bitrate=160000 ! aacparse"
    } else {
        "opusenc bitrate=160000"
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
    video_progress_at: Instant,
    gate: Arc<AtomicBool>,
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
    fn start(
        source: Arc<Source>,
        destination: &std::path::Path,
        audio: &[String],
        crop: Crop,
        sample_rate: u32,
        encoders: &[Encoder],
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
                    video_progress_at: Instant::now(),
                    gate,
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
            let current = source.property::<String>("current-device");
            if !current.is_empty() && current != *expected {
                return Some(format!(
                    "Audio source {expected} disconnected or was moved to {current}. Recording stopped to avoid capturing a different device."
                ));
            }
        }
        None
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
            self.video_progress_at = Instant::now();
        }
        Ok(self.elapsed)
    }

    /// True when encoded video has not reached the muxer for `VIDEO_STALL`
    /// while the recording is running. Pause gaps are not stalls: the gate
    /// drops frames on purpose.
    fn video_stalled(&mut self) -> bool {
        let now = Instant::now();
        let frames = self.branch.video_frames.load(Ordering::Acquire);
        let pace = if self.paused_since.is_some() {
            RecordingPace::Paused
        } else {
            RecordingPace::Running
        };
        if pace == RecordingPace::Paused || frames != self.video_frames_seen {
            self.video_frames_seen = frames;
            self.video_progress_at = now;
            return false;
        }
        frames_stalled(
            pace,
            frames,
            self.video_frames_seen,
            self.video_progress_at,
            now,
        )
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

#[must_use]
fn frames_stalled(
    pace: RecordingPace,
    frames: u64,
    seen: u64,
    progressed: Instant,
    now: Instant,
) -> bool {
    pace == RecordingPace::Running
        && frames == seen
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
static VIDEO_SPAN: AtomicU64 = AtomicU64::new(0);
static VIDEO_ORIG_FIRST: AtomicU64 = AtomicU64::new(0);
static VIDEO_ORIG_LAST: AtomicU64 = AtomicU64::new(0);
static AUDIO_ORIG_FIRST: AtomicU64 = AtomicU64::new(0);
static AUDIO_ORIG_LAST: AtomicU64 = AtomicU64::new(0);

fn ensure_gst_init() -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| gst::init().map_err(|error| error.to_string()))
        .clone()
        .map_err(|error| anyhow::anyhow!("Cannot initialize GStreamer: {error}"))
}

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
                        match Active::start(source, &destination, &audio, crop, sample_rate, &encoders) {
                            Ok((recording, encoder)) => {
                                active = Some(recording);
                                Some(Event::Started { encoder })
                            }
                            Err(error) => Some(Event::Failed(format!("{error:#}"))),
                        }
                    }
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
                    Ok(Command::Stop) => match active.take() {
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
    use std::str::FromStr;

    #[test]
    fn stall_watchdog_trips_only_when_frames_stop() {
        let start = Instant::now();
        assert!(
            !frames_stalled(
                RecordingPace::Paused,
                1,
                1,
                start,
                start + Duration::from_secs(5)
            ),
            "a paused recording is not a stall"
        );
        assert!(
            !frames_stalled(
                RecordingPace::Running,
                2,
                1,
                start,
                start + Duration::from_secs(5)
            ),
            "new frames mean the encoder is still producing output"
        );
        assert!(
            !frames_stalled(
                RecordingPace::Running,
                1,
                1,
                start,
                start + Duration::from_secs(1)
            ),
            "one second is inside the stall window"
        );
        assert!(
            frames_stalled(RecordingPace::Running, 1, 1, start, start + VIDEO_STALL),
            "the stall window has elapsed without a new frame"
        );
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
                "glupload ! glcolorconvert ! video/x-raw(memory:GLMemory),format=BGRA,texture-target=2D ! gldownload ! videoconvert"
            ),
            "a crop has to sample and download before videocrop, got {cropped}"
        );
        assert!(
            cropped.contains("videocrop left=8 top=4 right=2 bottom=6"),
            "crop margins were dropped, got {cropped}"
        );
        assert!(
            !cropped.contains("cudaupload"),
            "the crop runs before CUDA sees the frame, got {cropped}"
        );
        let cpu = encoder::CANDIDATES
            .last()
            .copied()
            .expect("the encoder list ends with the CPU fallback");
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
        let chain = format!(
            "queue max-size-buffers=3 max-size-bytes=0 max-size-time=0 leaky=downstream ! {head}{}",
            encoder::chain(nvidia)
        );
        if gst::ElementFactory::find("cudaupload").is_some() {
            super::ghost_bin(&chain).expect("gpu record chain parses");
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
            &[encoder::CANDIDATES[encoder::CANDIDATES.len() - 1]],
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
            &[encoder::CANDIDATES[encoder::CANDIDATES.len() - 1]],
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
                encoder::CANDIDATES[encoder::CANDIDATES.len() - 1]
            }],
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
        let duration: f64 = metadata["format"]["duration"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1.1..1.9).contains(&duration), "pause leaked: {duration}s");
        // MP4 pairs the video track with AAC audio; this run has none
        // selected, so only the container/codec shape is asserted here.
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
            &[encoder::CANDIDATES[encoder::CANDIDATES.len() - 1]],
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
                "stream=codec_type,duration",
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
