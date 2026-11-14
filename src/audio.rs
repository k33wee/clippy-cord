use std::collections::HashSet;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub name: String,
    pub label: String,
    pub output: bool,
    /// Sample rate from the device's current specification, if reported.
    pub rate: Option<u32>,
}

#[derive(Deserialize)]
struct PulseSource {
    name: String,
    description: Option<String>,
    monitor_of_sink: Option<serde_json::Value>,
    sample_specification: Option<String>,
}

/// "s16le 2ch 48000Hz" -> 48000
fn parse_rate(spec: &str) -> Option<u32> {
    spec.split_whitespace()
        .find_map(|token| token.strip_suffix("Hz"))
        .and_then(|rate| rate.parse().ok())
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

fn parse_sources(json: &str) -> Result<Vec<Source>> {
    let sources: Vec<PulseSource> =
        serde_json::from_str(json).context("Invalid audio device list")?;
    let mut seen = HashSet::new();
    let mut result: Vec<_> = sources
        .into_iter()
        .filter(|source| !source.name.is_empty() && seen.insert(source.name.clone()))
        .map(|source| {
            let output = source.name.ends_with(".monitor")
                || source
                    .monitor_of_sink
                    .as_ref()
                    .is_some_and(|value| match value {
                        serde_json::Value::String(value) => value != "4294967295" && value != "n/a",
                        serde_json::Value::Number(value) => {
                            value.as_u64().is_some_and(|value| value != u32::MAX as u64)
                        }
                        _ => false,
                    });
            let description = shorten(
                &source
                    .description
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| source.name.clone()),
            );
            Source {
                name: source.name,
                // "Input/Output" hid the USB PnP microphone under a clipped
                // speaker-monitor row with almost the same name.
                label: format!(
                    "{} - {description}",
                    if output { "Speakers" } else { "Microphone" }
                ),
                output,
                rate: source.sample_specification.as_deref().and_then(parse_rate),
            }
        })
        .collect();
    // Microphones first: they are the sources people come here to enable.
    result.sort_by(|a, b| a.output.cmp(&b.output).then_with(|| a.label.cmp(&b.label)));
    Ok(result)
}

/// PipeWire's PulseAudio compatibility service exposes both microphones and
/// output monitors, including virtual devices such as EasyEffects.
pub async fn discover() -> Result<Vec<Source>> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("pactl")
            .args(["--format=json", "list", "sources"])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Audio discovery timed out. Check that PipeWire is running.")?
    .context("Cannot list audio devices. Install pactl (pulseaudio-utils).")?;
    if !output.status.success() {
        bail!(
            "Cannot connect to audio: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    parse_sources(std::str::from_utf8(&output.stdout).context("Audio device names are not UTF-8")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_monitors_microphones_and_virtual_devices() {
        let sources = parse_sources(r#"[
            {"name":"mic", "description":"USB microphone", "monitor_of_sink":4294967295},
            {"name":"speaker.monitor", "description":"Monitor of speakers", "monitor_of_sink":42},
            {"name":"easyeffects_source", "description":"Processed microphone", "monitor_of_sink":"4294967295"},
            {"name":"mic", "description":"Duplicate"}
        ]"#).unwrap();
        assert_eq!(sources.len(), 3);
        assert!(!sources[0].output);
        assert!(sources.last().unwrap().output);
        assert_eq!(sources.iter().filter(|source| !source.output).count(), 2);
    }

    #[test]
    fn handles_missing_description_and_empty_lists() {
        assert!(parse_sources("[]").unwrap().is_empty());
        assert_eq!(
            parse_sources(r#"[{"name":"mic"}]"#).unwrap()[0].label,
            "Microphone - mic"
        );
        assert!(parse_sources("not json").is_err());
    }
}
