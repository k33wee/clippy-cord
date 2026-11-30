//! User settings that survive a restart: capture mode, audio selection,
//! recording quality, and the folder automatic recordings go to.
//!
//! Stored as one small JSON document. Every field has a default, so a config
//! written by an older version simply gains the new fields on load, and an
//! unknown field is ignored. Saving is best-effort: a failure is logged and
//! never gets in the way of recording.
//!
//! The audio selection is restored as names. It is only trusted once the
//! device list has arrived: the applet prunes names that no longer exist
//! before a recording can start.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::audio::Source;
use crate::portal::Mode;
use crate::quality::Quality;

pub const FILE_NAME: &str = "config.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    /// Names of the selected microphones and output monitors.
    pub audio: Vec<String>,
    /// Where recordings with an automatic name are saved. `None` is the
    /// Videos folder. A "Save to" choice is per recording and is not kept.
    pub folder: Option<PathBuf>,
    pub quality: Quality,
    /// Whether a countdown runs before a recording starts.
    pub countdown: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            audio: Vec::new(),
            folder: None,
            quality: Quality::default(),
            // A countdown is the safer default: a recording that starts a
            // moment too late costs nothing, one that starts too early is
            // missing its first moment for good.
            countdown: true,
        }
    }
}

/// Whether a countdown runs for a recording of `mode`.
///
/// A countdown gives the user time to get their first action in place, which
/// matters for a screen. A window is recorded wherever it is on the desktop,
/// typically away from this app, so it starts at once.
#[must_use]
pub fn countdown_applies(countdown: bool, mode: Mode) -> bool {
    countdown && mode != Mode::Window
}

impl Settings {
    /// `config.json` under the per-user configuration root.
    #[must_use]
    pub fn path_in(config_root: &Path) -> PathBuf {
        config_root.join("clippy-cord").join(FILE_NAME)
    }

    /// Reads the config at `path`. A missing file is the default settings;
    /// anything else that goes wrong is an error the caller may show.
    pub fn load_from(path: &Path) -> Result<Self> {
        let json = match std::fs::read_to_string(path) {
            Ok(json) => json,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(anyhow::Error::new(error)
                    .context(format!("Cannot read the settings at {}", path.display())));
            }
        };
        Self::parse(&json)
    }

    /// Parses a config document and drops anything unusable in it.
    pub fn parse(json: &str) -> Result<Self> {
        let unreadable = || "The saved settings could not be read; the defaults are used instead";
        // A struct can be deserialized field by field from a JSON array, so
        // a truncated or foreign file would quietly load as defaults.
        let value: serde_json::Value = serde_json::from_str(json).context(unreadable())?;
        if !value.is_object() {
            return Err(anyhow::anyhow!(unreadable()));
        }
        serde_json::from_value::<Self>(value)
            .map(Self::sanitized)
            .context(unreadable())
    }

    /// Writes the config atomically: a temp file beside it, then a rename, so
    /// an interrupted save never leaves a half-written document behind.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Cannot create the settings folder {}", parent.display()))?;
        let json = serde_json::to_string_pretty(self).context("Cannot encode the settings")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("Cannot write the settings in {}", parent.display()))?;
        use std::io::Write;
        file.write_all(json.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)
            .with_context(|| format!("Cannot save the settings to {}", path.display()))?;
        Ok(())
    }

    /// The parts of the config that can be acted on: each audio device once,
    /// and a folder only if it is an existing directory.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let mut seen = HashSet::new();
        let audio = self
            .audio
            .into_iter()
            .filter(|name| !name.trim().is_empty() && seen.insert(name.clone()))
            .collect();
        let folder = self
            .folder
            .filter(|folder| folder.is_absolute() && folder.is_dir());
        Self {
            audio,
            folder,
            ..self
        }
    }
}

/// The per-user configuration root: `$XDG_CONFIG_HOME`, or `~/.config`.
#[must_use]
pub fn config_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME")
        && Path::new(&dir).is_absolute()
    {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| home.join(".config"))
}

/// The config path in the per-user configuration root, if there is one.
#[must_use]
pub fn path() -> Option<PathBuf> {
    config_root().map(|root| Settings::path_in(&root))
}

/// The saved settings, or the defaults. A config that cannot be read is
/// reported and then ignored: recording must not be blocked by it.
pub fn load() -> Settings {
    load_at(path().as_deref())
}

/// [`load`], for a known path, so tests do not touch the real config.
pub fn load_at(path: Option<&Path>) -> Settings {
    let Some(path) = path else {
        return Settings::default();
    };
    match Settings::load_from(path) {
        Ok(settings) => settings,
        Err(error) => {
            eprintln!("{error:#}");
            Settings::default()
        }
    }
}

/// Saves the settings, reporting instead of failing.
pub fn save(settings: &Settings) {
    if let Some(path) = path()
        && let Err(error) = settings.save_to(&path)
    {
        eprintln!("{error:#}");
    }
}

/// Drops the selected audio devices that are no longer present, and returns
/// how many were dropped.
pub fn prune_missing(selected: &mut HashSet<String>, available: &[Source]) -> usize {
    let before = selected.len();
    selected.retain(|name| available.iter().any(|source| &source.name == name));
    before - selected.len()
}

/// The folder recordings are saved in when none was chosen for this one.
#[must_use]
pub fn default_folder(folder: Option<&Path>) -> PathBuf {
    if let Some(folder) = filter_existing(folder) {
        return folder;
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let videos = home.join("Videos");
    if videos.is_dir() { videos } else { home }
}

/// A new recording's path: the folder recordings are saved in, a timestamped
/// name, bumped past any existing file so nothing is ever overwritten.
#[must_use]
pub fn automatic_destination(folder: Option<&Path>) -> PathBuf {
    let folder = default_folder(folder);
    unique_destination(
        &folder,
        &format!(
            "Clippy Cord {}.mp4",
            chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
        ),
    )
}

/// `folder/name`, or `folder/name (2)`, `(3)`, ... if that file exists.
#[must_use]
pub fn unique_destination(folder: &Path, name: &str) -> PathBuf {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) => (stem, Some(extension)),
        None => (name, None),
    };
    let build = |suffix: Option<u32>| {
        let file_name = match suffix {
            None => name.to_owned(),
            Some(number) => match extension {
                Some(extension) => format!("{stem} ({number}).{extension}"),
                None => format!("{stem} ({number})"),
            },
        };
        folder.join(file_name)
    };
    let mut path = build(None);
    let mut suffix = 2;
    while path.exists() {
        path = build(Some(suffix));
        suffix += 1;
    }
    path
}

/// A save folder only counts while it is an existing directory, so a
/// removed or unmounted disk falls back to Videos instead of failing the
/// recording.
fn filter_existing(folder: Option<&Path>) -> Option<PathBuf> {
    folder
        .filter(|folder| folder.is_absolute() && folder.is_dir())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::{FrameRate, QualityProfile as Profile, Resolution};

    #[test]
    fn settings_round_trip_through_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = Settings::path_in(dir.path());
        let folder = tempfile::tempdir_in(dir.path()).unwrap();
        let settings = Settings {
            mode: Mode::Region,
            audio: vec!["alsa_input.mic".to_owned(), "speakers.monitor".to_owned()],
            folder: Some(folder.path().to_owned()),
            quality: Quality {
                profile: Profile::Maximum,
                frame_rate: FrameRate::Fps60,
                resolution: Resolution::Cap1080p,
            },
            countdown: false,
        };
        settings.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path).unwrap(), settings);
        // A microphone, a region and the quality all survive a restart.
        let loaded = load_at(Some(&path));
        assert_eq!(loaded.mode, Mode::Region);
        assert_eq!(loaded.quality.frame_rate, FrameRate::Fps60);
        // Only the config is left beside the folder: no temp files.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"clippy-cord".to_owned()), "{names:?}");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn the_countdown_is_on_by_default_for_screens_and_off_for_windows() {
        assert!(
            Settings::default().countdown,
            "old configs gain the countdown"
        );
        assert!(countdown_applies(true, Mode::Screen));
        assert!(countdown_applies(true, Mode::Region));
        assert!(
            !countdown_applies(true, Mode::Window),
            "windows start at once"
        );
        for mode in [Mode::Screen, Mode::Window, Mode::Region] {
            assert!(!countdown_applies(false, mode), "{mode:?}");
        }
        let saved = Settings::parse(r#"{"countdown":false}"#).unwrap();
        assert!(!saved.countdown);
        assert!(Settings::default().sanitized().countdown);
    }

    #[test]
    fn old_configs_gain_new_fields_and_unknown_fields_are_ignored() {
        let oldest = Settings::parse("{}").unwrap();
        assert_eq!(oldest, Settings::default());
        let older = Settings::parse(r#"{"mode":"Window","audio":["mic"]}"#).unwrap();
        assert_eq!(older.mode, Mode::Window);
        assert_eq!(older.audio, ["mic"]);
        assert_eq!(older.quality, Quality::default());
        assert_eq!(older.folder, None);
        // A field added by a newer version is dropped rather than fatal.
        let newer = Settings::parse(r#"{"mode":"Screen","something_new":42}"#).unwrap();
        assert_eq!(newer, Settings::default());
        // A value a version does not know falls back to the default field.
        let future = Settings::parse(r#"{"mode":"Hologram"}"#);
        assert!(
            future.is_err(),
            "an unknown variant is reported, not guessed"
        );
    }

    #[test]
    fn a_broken_config_is_an_error_and_a_missing_one_is_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = Settings::path_in(dir.path());
        assert_eq!(Settings::load_from(&path).unwrap(), Settings::default());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(Settings::load_from(&path).is_err());
        // The caller carries on with the defaults instead of failing.
        assert_eq!(load_at(Some(&path)), Settings::default());
        // A struct would otherwise deserialize field by field from an array.
        for foreign in ["[]", "[\"Screen\"]", "\"Screen\"", "42", "null"] {
            assert!(
                Settings::parse(foreign).is_err(),
                "{foreign} loaded as settings"
            );
        }
    }

    #[test]
    fn unusable_values_are_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("removed-disk");
        let settings = Settings::parse(&format!(
            r#"{{"audio":["mic","mic","  ",""],"folder":"{}","mode":"Screen"}}"#,
            gone.display()
        ))
        .unwrap();
        assert_eq!(settings.audio, ["mic"], "duplicates and blanks are dropped");
        assert_eq!(settings.folder, None, "a folder that is gone is ignored");
        let settings = Settings::parse(r#"{"folder":"relative/path"}"#).unwrap();
        assert_eq!(settings.folder, None, "a relative folder cannot be trusted");
        let ok = Settings::parse(&format!(r#"{{"folder":"{}"}}"#, dir.path().display())).unwrap();
        assert_eq!(ok.folder.as_deref(), Some(dir.path()));
        assert_eq!(Settings::default().sanitized(), Settings::default());
        // ...and it survives a save and a load.
        let dir = tempfile::tempdir().unwrap();
        let path = Settings::path_in(dir.path());
        let off = Settings {
            countdown: false,
            ..Settings::default()
        };
        off.save_to(&path).unwrap();
        assert!(!Settings::load_from(&path).unwrap().countdown);
    }

    #[test]
    fn saving_creates_the_config_folder_and_replaces_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep").join("clippy-cord").join(FILE_NAME);
        Settings::default().save_to(&path).unwrap();
        let first = Settings {
            mode: Mode::Window,
            ..Settings::default()
        };
        first.save_to(&path).unwrap();
        assert_eq!(Settings::load_from(&path).unwrap(), first);
        // The document stays small and readable.
        let json = std::fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"mode\": \"Window\""), "{json}");
        assert!(json.len() < 400, "{json}");
    }

    #[test]
    fn disconnected_devices_are_pruned_and_present_ones_kept() {
        let devices = |names: &[&str]| {
            names
                .iter()
                .map(|name| Source {
                    name: (*name).to_owned(),
                    label: String::new(),
                    output: true,
                    rate: None,
                    default: false,
                })
                .collect::<Vec<_>>()
        };
        let mut selected: HashSet<String> = ["mic", "gone", "speakers.monitor"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            prune_missing(
                &mut selected,
                &devices(&["mic", "speakers.monitor", "other"])
            ),
            1
        );
        let mut kept: Vec<String> = selected.into_iter().collect();
        kept.sort();
        assert_eq!(kept, ["mic", "speakers.monitor"]);
        // Nothing to prune when the list changed in other ways.
        let mut selected: HashSet<String> = ["mic"].into_iter().map(String::from).collect();
        assert_eq!(prune_missing(&mut selected, &devices(&["mic", "new"])), 0);
        assert_eq!(selected.len(), 1);
        // An empty device list keeps nothing, so a recording cannot start on
        // a device nobody has seen.
        let mut selected: HashSet<String> = ["mic"].into_iter().map(String::from).collect();
        assert_eq!(prune_missing(&mut selected, &[]), 1);
        assert!(selected.is_empty());
    }

    #[test]
    fn the_default_folder_is_the_chosen_one_while_it_exists_then_videos() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            default_folder(Some(dir.path())),
            dir.path().to_owned(),
            "a chosen folder is used as long as it exists"
        );
        let gone = dir.path().join("unmounted");
        let fallback = default_folder(Some(&gone));
        assert!(fallback.is_absolute(), "{}", fallback.display());
        assert!(
            fallback != gone,
            "a missing folder is not handed to the recorder"
        );
        assert_eq!(fallback, default_folder(None));
    }

    #[test]
    fn automatic_names_never_overwrite_an_existing_recording() {
        let dir = tempfile::tempdir().unwrap();
        let first = unique_destination(dir.path(), "Clippy Cord 2026-11-25 10-00-00.mp4");
        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some("Clippy Cord 2026-11-25 10-00-00.mp4")
        );
        std::fs::write(&first, "earlier recording").unwrap();
        let second = unique_destination(dir.path(), "Clippy Cord 2026-11-25 10-00-00.mp4");
        assert_eq!(
            second.file_name().and_then(|name| name.to_str()),
            Some("Clippy Cord 2026-11-25 10-00-00 (2).mp4"),
            "the extension stays the extension"
        );
        std::fs::write(&second, "").unwrap();
        let third = unique_destination(dir.path(), "Clippy Cord 2026-11-25 10-00-00.mp4");
        assert!(third.to_string_lossy().ends_with("(3).mp4"));
        // Other names are not in the way.
        assert_eq!(
            unique_destination(dir.path(), "notes.mkv"),
            dir.path().join("notes.mkv")
        );
        let folder = tempfile::tempdir_in(dir.path()).unwrap();
        let automatic = automatic_destination(Some(folder.path()));
        assert_eq!(automatic.parent(), Some(folder.path()));
        assert!(automatic.to_string_lossy().ends_with(".mp4"));
        assert!(!automatic.exists());
    }

    #[test]
    fn the_config_lives_in_the_standard_place() {
        assert_eq!(
            Settings::path_in(Path::new("/home/me/.config")),
            PathBuf::from("/home/me/.config/clippy-cord/config.json")
        );
    }
}
