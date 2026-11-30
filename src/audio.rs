use std::collections::HashSet;

use anyhow::{Context, Result};
use gst::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub label: String,
    pub output: bool,
    /// Sample rate from the device's current specification, if reported.
    pub rate: Option<u32>,
    /// The server's default microphone or output. Sorted first in its group.
    pub default: bool,
}

/// What the device monitor reports about one audio node. Plain data so the
/// source mapping is testable without a running audio server.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Facts {
    output: bool,
    node_name: Option<String>,
    description: Option<String>,
    rate: Option<u32>,
    default: bool,
}

impl Facts {
    fn from_device(device: &gst::Device) -> Self {
        // Audio/Sink nodes are outputs; their monitor is what a recording captures.
        let output = device.device_class() == "Audio/Sink";
        let properties = device.properties();
        let get = |name: &str| {
            properties
                .as_ref()
                .and_then(|properties| properties.get::<String>(name).ok())
        };
        // The caps describe the node's current format. A range means the node
        // follows whatever the server is running, which is not a fixed rate.
        let rate = device
            .caps()
            .and_then(|caps| {
                caps.structure(0)
                    .and_then(|structure| structure.get::<i32>("rate").ok())
            })
            .and_then(|rate| u32::try_from(rate).ok())
            .filter(|rate| *rate > 0);
        Self {
            output,
            node_name: get("node.name"),
            description: get("node.description"),
            rate,
            default: properties
                .as_ref()
                .is_some_and(|properties| properties.get::<bool>("is-default").unwrap_or(false)),
        }
    }
}

fn shorten(text: &str) -> String {
    let mut chars = text.chars();
    let short: String = chars.by_ref().take(42).collect();
    if chars.next().is_some() {
        format!("{short}...")
    } else {
        short
    }
}

/// Maps monitored nodes onto the names `pulsesrc` opens. `node.name` is the
/// exact `device=` string; an output is recorded through its `.monitor`.
fn map_devices(facts: impl IntoIterator<Item = Facts>) -> Vec<Source> {
    let mut seen = HashSet::new();
    let mut result: Vec<Source> = facts
        .into_iter()
        .filter_map(|facts| {
            let node = facts.node_name.filter(|node| !node.trim().is_empty())?;
            let name = if facts.output {
                format!("{node}.monitor")
            } else {
                node.clone()
            };
            if !seen.insert(name.clone()) {
                return None;
            }
            let description = shorten(
                &facts
                    .description
                    .filter(|description| !description.trim().is_empty())
                    .unwrap_or(node),
            );
            Some(Source {
                // "Input/Output" hid the USB PnP microphone under a clipped
                // speaker-monitor row with almost the same name.
                label: format!(
                    "{} - {description}",
                    if facts.output {
                        "Speakers"
                    } else {
                        "Microphone"
                    }
                ),
                output: facts.output,
                rate: facts.rate,
                default: facts.default,
                name,
            })
        })
        .collect();
    // Microphones first: they are the sources people come here to enable.
    // The server default leads its group so it is never lost in a long list.
    result.sort_by(|a, b| {
        a.output
            .cmp(&b.output)
            .then_with(|| b.default.cmp(&a.default))
            .then_with(|| a.label.cmp(&b.label))
    });
    result
}

/// Lists the microphones and output monitors `pulsesrc` can open.
///
/// GStreamer's device monitor asks the PipeWire PulseAudio service directly,
/// which is the same list `pactl list sources` prints, without a subprocess or
/// the `pulseaudio-utils` package.
pub fn list() -> Result<Vec<Source>> {
    crate::ensure_gst_init()?;
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Audio/Source"), None);
    monitor.add_filter(Some("Audio/Sink"), None);
    monitor
        .start()
        .context("Cannot list audio devices. Check that PipeWire is running.")?;
    // A monitor that is dropped while started trips a GStreamer assertion.
    struct Running(gst::DeviceMonitor);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    let monitor = Running(monitor);
    Ok(map_devices(
        monitor.0.devices().iter().map(Facts::from_device),
    ))
}

/// PipeWire's PulseAudio compatibility service exposes both microphones and
/// output monitors, including virtual devices such as EasyEffects.
pub async fn discover() -> Result<Vec<Source>> {
    tokio::task::spawn_blocking(list)
        .await
        .context("Audio discovery was cancelled")?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(output: bool, node: &str, description: &str, default: bool) -> Facts {
        Facts {
            output,
            node_name: Some(node.to_owned()),
            description: Some(description.to_owned()),
            rate: Some(48000),
            default,
        }
    }

    #[test]
    fn discovers_monitors_microphones_and_virtual_devices() {
        let sources = map_devices([
            facts(false, "alsa_input.mic", "USB microphone", false),
            facts(true, "alsa_output.speakers", "Built-in Audio Stereo", true),
            facts(false, "easyeffects_source", "Processed microphone", false),
            facts(true, "alsa_output.speakers", "Duplicate sink", true),
        ]);
        assert_eq!(sources.len(), 3);
        // Microphones first, labels keeping their order inside the group.
        assert_eq!(sources[0].name, "easyeffects_source");
        assert_eq!(sources[0].label, "Microphone - Processed microphone");
        assert!(!sources[0].default);
        assert_eq!(sources[1].name, "alsa_input.mic");
        assert_eq!(sources[1].label, "Microphone - USB microphone");
        assert_eq!(sources[2].name, "alsa_output.speakers.monitor");
        assert_eq!(sources[2].label, "Speakers - Built-in Audio Stereo");
        assert!(sources[2].default);
        assert_eq!(sources.iter().filter(|source| !source.output).count(), 2);
    }

    #[test]
    fn defaults_lead_their_group_and_ties_fall_back_to_the_label() {
        let sources = map_devices([
            facts(false, "a_mic", "A microphone", false),
            facts(false, "z_mic", "Z microphone", true),
            facts(true, "a_out", "A output", false),
            facts(true, "z_out", "Z output", false),
        ]);
        let names: Vec<&str> = sources.iter().map(|source| source.name.as_str()).collect();
        assert_eq!(names, ["z_mic", "a_mic", "a_out.monitor", "z_out.monitor"]);
    }

    #[test]
    fn handles_missing_metadata_and_empty_lists() {
        assert!(map_devices(Vec::new()).is_empty());
        let sources = map_devices([
            Facts {
                output: false,
                node_name: Some("mic".to_owned()),
                description: None,
                rate: None,
                default: false,
            },
            Facts {
                output: true,
                node_name: None,
                description: Some("No node name".to_owned()),
                rate: Some(44100),
                default: true,
            },
            Facts {
                output: false,
                node_name: Some("  ".to_owned()),
                description: None,
                rate: None,
                default: false,
            },
        ]);
        let [mic] = &sources[..] else {
            panic!("a node without a usable name cannot be opened: {sources:?}");
        };
        assert_eq!(mic.label, "Microphone - mic");
        assert_eq!(
            mic.rate, None,
            "an unknown rate keeps the 48 kHz default path"
        );
    }

    /// Compares the device monitor against this session's audio server.
    /// Run with: cargo test matches_the_audio_server -- --ignored --nocapture
    #[test]
    #[ignore = "needs a running PipeWire or PulseAudio server"]
    fn lists_the_sessions_devices() {
        let sources = list().unwrap();
        eprintln!("{sources:#?}");
        assert!(
            sources.iter().any(|source| !source.output),
            "no microphone listed"
        );
        for source in &sources {
            assert!(
                !source.name.is_empty() && !source.label.starts_with(" - "),
                "malformed source {source:?}"
            );
        }
    }
}
