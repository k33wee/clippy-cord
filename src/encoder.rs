use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use gst::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoder {
    pub factory: &'static str,
    pub label: &'static str,
    pub conversion: &'static str,
    pub options: &'static str,
    pub hardware: bool,
}

pub const CANDIDATES: &[Encoder] = &[
    Encoder {
        factory: "nvh264enc",
        label: "NVIDIA NVENC - GPU conversion",
        conversion: "cudaupload ! cudaconvert ! video/x-raw(memory:CUDAMemory),format=NV12",
        options: "preset=hp rc-mode=cbr bitrate=12000 gop-size=60 bframes=0",
        hardware: true,
    },
    Encoder {
        factory: "vah264enc",
        label: "VA-API - GPU conversion",
        conversion: "vapostproc ! video/x-raw(memory:VAMemory),format=NV12",
        options: "bitrate=12000 key-int-max=60",
        hardware: true,
    },
    Encoder {
        factory: "qsvh264enc",
        label: "Intel Quick Sync",
        conversion: "videoconvert n-threads=2 ! video/x-raw,format=NV12",
        options: "bitrate=12000 gop-size=60",
        hardware: true,
    },
    Encoder {
        factory: "vaapih264enc",
        label: "VA-API (legacy)",
        conversion: "videoconvert n-threads=2 ! video/x-raw,format=NV12",
        options: "bitrate=12000 keyframe-period=60",
        hardware: true,
    },
    Encoder {
        factory: "nvh264enc",
        label: "NVIDIA NVENC",
        conversion: "videoconvert n-threads=2 ! video/x-raw,format=NV12",
        options: "preset=hp rc-mode=cbr bitrate=12000 gop-size=60 bframes=0",
        hardware: true,
    },
    // Used only when every GPU encoder failed. Scale first (smaller pixels,
    // then the color convert) and keep a single encode thread so this path
    // cannot pin the desktop. Frames that already fit stay at their own size.
    Encoder {
        factory: "x264enc",
        label: "CPU - light fallback",
        conversion: "videoscale n-threads=1 ! video/x-raw,width=[1,1280],height=[1,720] ! videoconvert n-threads=1 ! video/x-raw,format=I420",
        options: "speed-preset=ultrafast tune=zerolatency pass=qual quantizer=20 key-int-max=60 threads=1 sliced-threads=true qos=true",
        hardware: false,
    },
];

pub fn chain(encoder: Encoder) -> String {
    format!(
        "{} ! {} {} ! h264parse config-interval=-1",
        encoder.conversion, encoder.factory, encoder.options
    )
}

pub fn probe(encoder: Encoder) -> Result<()> {
    probe_within(encoder, 6)
}

fn probe_within(encoder: Encoder, seconds: u64) -> Result<()> {
    if gst::ElementFactory::find(encoder.factory).is_none() {
        bail!("{} is not installed", encoder.factory);
    }
    let description = format!(
        "videotestsrc num-buffers=3 ! video/x-raw,width=1280,height=720,framerate=30/1 ! {} ! fakesink sync=false",
        chain(encoder)
    );
    let pipeline = gst::parse::launch(&description)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("Invalid encoder test pipeline"))?;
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
        match probe_within(encoder, 3) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_precedes_cpu_fallback() {
        assert!(!CANDIDATES.last().unwrap().hardware);
        assert!(
            CANDIDATES[..CANDIDATES.len() - 1]
                .iter()
                .all(|e| e.hardware)
        );
    }

    #[test]
    fn cpu_encoder_produces_actual_frames() {
        gst::init().unwrap();
        probe(*CANDIDATES.last().unwrap()).unwrap();
    }
}
