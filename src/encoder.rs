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
        options: "preset=hp rc-mode=cbr bitrate=12000 gop-size=60 b-frames=0",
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
        options: "preset=hp rc-mode=cbr bitrate=12000 gop-size=60 b-frames=0",
        hardware: true,
    },
    Encoder {
        factory: "x264enc",
        label: "CPU - fast fallback",
        conversion: "videoconvert n-threads=2 ! video/x-raw,format=I420",
        options: "speed-preset=ultrafast tune=zerolatency pass=qual quantizer=20 key-int-max=60 threads=2",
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
                gst::ClockTime::from_seconds(6),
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
    let _ = pipeline.set_state(gst::State::Null);
    result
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
