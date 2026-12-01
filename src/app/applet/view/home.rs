use cosmic::Element;
use cosmic::iced::core::text::LineHeight;
use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, container, text};
use std::borrow::Cow;

use super::super::{Applet, Message, Phase};
use super::error_notice;
use crate::app::style as controls;
use crate::portal::Mode;
use crate::quality::Quality;
use crate::settings;

pub(super) fn page(app: &Applet) -> Element<'_, Message> {
    let mut content = widget::Column::new().spacing(16).width(Length::Fill);
    if app.phase == Phase::Idle {
        content = content
            .push(text::heading(app.phase.label()))
            .push(text::caption(capture_hint(app.mode)))
            .push(summary(app));
        if let Some(error) = &app.audio_error {
            content = content.push(text::caption(error));
        }
        if let Some(error) = &app.error {
            content = content.push(error_notice(error));
        }
        if let Some(path) = &app.saved {
            content = content.push(text::body(format!("Recording saved\n{}", path.display())));
        }
        content = content.push(text::caption(encoder_line(app)));
    } else if app.phase == Phase::Starting {
        content = content
            .push(text::heading(app.phase.label()))
            .push(text::body("Starting the encoder..."));
    } else if app.phase == Phase::Countdown {
        let seconds = app
            .countdown_ends
            .map(|end| countdown_remaining(end, std::time::Instant::now()))
            .unwrap_or_default();
        content = content
            .push(text::heading("Get ready"))
            .push(
                container(display(
                    if seconds == 0 {
                        "".to_owned()
                    } else {
                        seconds.to_string()
                    },
                    COUNTDOWN_DIGIT_SIZE,
                ))
                .width(Length::Fill)
                .align_x(Alignment::Center)
                .padding(8)
                .class(cosmic::theme::Container::Card),
            )
            .push(text::caption(
                "Recording starts when the countdown ends. Esc cancels.",
            ));
    } else {
        content = content.push(timer(app));
        if let Some(path) = &app.destination {
            content = content.push(text::caption(format!("Saving to {}", path.display())));
        }
        content = content.push(text::caption(format!(
            "{} - {}",
            app.mode.label(),
            listed_audio(app)
        )));
    }
    content.into()
}

pub(super) fn actions(app: &Applet) -> Element<'_, Message> {
    match app.phase {
        Phase::Idle => controls::suggested(start_label(app))
            .on_press_maybe(app.can_begin().then_some(Message::Start))
            .width(Length::Fill)
            .into(),
        Phase::Recording | Phase::Paused => widget::Row::new()
            .spacing(8)
            .push(
                controls::standard(if app.phase == Phase::Paused {
                    "Resume"
                } else {
                    "Pause"
                })
                .on_press(if app.phase == Phase::Paused {
                    Message::Resume
                } else {
                    Message::Pause
                })
                .width(Length::Fill),
            )
            // A phone call, someone at the door: the microphone goes off
            // while the screen keeps recording.
            .push_maybe(app.has_microphone().then(|| {
                controls::standard(mic_button_label(app.mic_muted))
                    .on_press_maybe((app.phase == Phase::Recording).then_some(Message::ToggleMic))
                    .width(Length::Fill)
            }))
            .push(
                controls::destructive("Stop & save")
                    .on_press(Message::Stop)
                    .width(Length::Fill),
            )
            .into(),
        Phase::Countdown => controls::standard("Cancel")
            .on_press(Message::CancelCountdown)
            .width(Length::Fill)
            .into(),
        _ => controls::standard(app.phase.label())
            .width(Length::Fill)
            .into(),
    }
}

fn summary(app: &Applet) -> Element<'_, Message> {
    widget::settings::section()
        .title("This recording")
        .add(link_row(
            "Capture",
            app.mode.label().to_string(),
            Message::ShowCapture,
        ))
        .add(link_row("Audio", listed_audio(app), Message::ShowAudio))
        .add(link_row(
            "Countdown",
            countdown_label(settings::countdown_applies(app.countdown, app.mode)).to_owned(),
            Message::ShowSettings,
        ))
        .add(link_row(
            "Quality",
            app.quality.summary(),
            Message::ShowSettings,
        ))
        .add(
            widget::settings::item::builder("Save to")
                .description(destination_label(app))
                .control(
                    controls::standard("Change")
                        .on_press_maybe(app.editable().then_some(Message::ChooseFile)),
                ),
        )
        .into()
}

fn link_row(
    title: &'static str,
    value: String,
    message: Message,
) -> widget::list::ListButton<'static, Message> {
    widget::list::button(widget::settings::item(
        title,
        widget::Row::new()
            .spacing(8)
            .align_y(Alignment::Center)
            .push(text::body(value))
            .push(widget::icon::from_name("go-next-symbolic").icon().size(16)),
    ))
    .on_press(message)
}

fn timer(app: &Applet) -> Element<'_, Message> {
    let elapsed = app.elapsed
        + app
            .resumed
            .map(|instant| instant.elapsed())
            .unwrap_or_default();
    let bytes: &'static [u8] = if matches!(app.phase, Phase::Paused | Phase::Pausing) {
        include_bytes!("../../../../resources/paused.svg")
    } else {
        include_bytes!("../../../../resources/recording.svg")
    };
    container(
        widget::Column::new()
            .spacing(8)
            .push(
                widget::Row::new()
                    .spacing(10)
                    .align_y(Alignment::Center)
                    .push(widget::icon::from_svg_bytes(bytes).icon().size(24))
                    .push(text::heading(app.phase.label())),
            )
            .push(display(format_elapsed(elapsed.as_secs()), TIMER_SIZE))
            .push(text::caption(
                app.encoder
                    .map(|encoder| encoder.label)
                    .unwrap_or("Preparing capture and encoder..."),
            ))
            .push_maybe(app.mic_muted.then(|| text::caption("Microphone muted"))),
    )
    .padding(16)
    .width(Length::Fill)
    .class(cosmic::theme::Container::Card)
    .into()
}

/// Font size of the countdown digit, in logical pixels.
pub(crate) const COUNTDOWN_DIGIT_SIZE: f32 = 72.0;
/// Font size of the elapsed time while recording.
pub(crate) const TIMER_SIZE: f32 = 40.0;
/// Line height of display-size text, as a multiple of its font size: the
/// ratio of libcosmic's own typography (a 14 px body on 21 px lines).
const DISPLAY_LINE_HEIGHT: f32 = 1.5;

/// The line height for text of `size`. `text::body` pins its line to 21 px
/// whatever the font size, so a 40 or 72 px digit set with `.size()` alone is
/// laid out in a 21 px box and its glyphs run over the rows above and below.
#[must_use]
pub(crate) fn display_line_height(size: f32) -> LineHeight {
    LineHeight::Absolute((size * DISPLAY_LINE_HEIGHT).into())
}

/// Body text at display size, on a line that fits it.
fn display<'a>(
    content: impl Into<Cow<'a, str>> + 'a,
    size: f32,
) -> cosmic::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    text::body(content)
        .size(size)
        .line_height(display_line_height(size))
}

fn start_label(app: &Applet) -> &'static str {
    if app.choosing {
        "Waiting for your choice..."
    } else if app.encoders.is_empty() && app.error.is_none() {
        "Checking encoders..."
    } else {
        "Start recording"
    }
}

fn encoder_line(app: &Applet) -> String {
    if let Some(encoder) = app.encoders.first() {
        encoder_summary(app.quality, encoder.hardware, encoder.label)
    } else {
        "Hardware encoding is used whenever available.".into()
    }
}

/// The encoder line on the home page: which encoder, and its frame rate.
#[must_use]
fn encoder_summary(quality: Quality, hardware: bool, label: &str) -> String {
    let fps = quality.frame_rate.fps();
    if hardware {
        format!("{label} - up to {fps} fps")
    } else {
        // Software encoders are capped at 720p (see quality::SOFTWARE_LIMIT).
        format!(
            "Fast CPU encoding at up to 720p - up to {fps} fps. No usable hardware encoder was found."
        )
    }
}

/// Where this recording goes: the file chosen for it, else the folder
/// automatic names are given in.
#[must_use]
pub(crate) fn destination_description(
    destination: Option<&std::path::Path>,
    folder: Option<&std::path::Path>,
) -> String {
    if let Some(path) = destination {
        return path.display().to_string();
    }
    match folder {
        Some(folder) => format!("{}, named automatically", folder.display()),
        None => "Videos folder, named automatically".into(),
    }
}

fn destination_label(app: &Applet) -> String {
    destination_description(app.destination.as_deref(), app.folder.as_deref())
}

/// The summary row's value for the countdown.
#[must_use]
pub(crate) fn countdown_label(applies: bool) -> &'static str {
    if applies { "3 seconds" } else { "Off" }
}

/// The whole seconds left in a countdown, never less than one until it is
/// over: "1" is shown for the whole last second.
#[must_use]
pub(crate) fn countdown_remaining(ends: std::time::Instant, now: std::time::Instant) -> u64 {
    let left = ends.saturating_duration_since(now);
    match left.as_millis() {
        0 => 0,
        millis => u64::try_from(millis.div_ceil(1000)).unwrap_or(u64::MAX),
    }
}

/// The footer's microphone button names what pressing it will do.
#[must_use]
pub(crate) fn mic_button_label(muted: bool) -> &'static str {
    if muted { "Unmute mic" } else { "Mute mic" }
}

#[must_use]
pub(crate) fn capture_hint(mode: Mode) -> &'static str {
    match mode {
        Mode::Screen => "Start asks for a display, then records it.",
        Mode::Window => "Start asks for a window, then records it.",
        Mode::Region => "Start asks for a display, then you draw the area to record.",
    }
}

/// Whether the audio device list has arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioDevices {
    Loading,
    Ready,
}

fn listed_audio(app: &Applet) -> String {
    let devices = if app.audio_loading {
        AudioDevices::Loading
    } else {
        AudioDevices::Ready
    };
    audio_summary(devices, app.selected_audio.len())
}

#[must_use]
pub(crate) fn audio_summary(devices: AudioDevices, selected: usize) -> String {
    match devices {
        AudioDevices::Loading => "Checking audio devices...".into(),
        AudioDevices::Ready if selected == 0 => "Silent".into(),
        AudioDevices::Ready if selected == 1 => "1 audio source".into(),
        AudioDevices::Ready => format!("{selected} audio sources"),
    }
}

fn format_elapsed(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AudioDevices, COUNTDOWN_DIGIT_SIZE, TIMER_SIZE, audio_summary, capture_hint,
        countdown_label, countdown_remaining, destination_description, display_line_height,
        encoder_summary, format_elapsed, mic_button_label,
    };
    use crate::portal::Mode;
    use crate::quality::{FrameRate, Quality};
    use crate::settings::countdown_applies;
    use std::time::{Duration, Instant};

    #[test]
    fn the_countdown_row_says_whether_one_will_run() {
        assert_eq!(
            countdown_label(countdown_applies(true, Mode::Screen)),
            "3 seconds"
        );
        assert_eq!(
            countdown_label(countdown_applies(true, Mode::Region)),
            "3 seconds"
        );
        assert_eq!(
            countdown_label(countdown_applies(true, Mode::Window)),
            "Off"
        );
        assert_eq!(
            countdown_label(countdown_applies(false, Mode::Screen)),
            "Off"
        );
    }

    #[test]
    fn the_countdown_shows_three_whole_seconds_then_nothing() {
        let now = Instant::now();
        assert_eq!(countdown_remaining(now + Duration::from_secs(3), now), 3);
        assert_eq!(
            countdown_remaining(now + Duration::from_millis(2400), now),
            3,
            "2.4 s left is still \"3\""
        );
        assert_eq!(countdown_remaining(now + Duration::from_secs(2), now), 2);
        assert_eq!(
            countdown_remaining(now + Duration::from_millis(1001), now),
            2
        );
        assert_eq!(countdown_remaining(now + Duration::from_millis(1), now), 1);
        assert_eq!(countdown_remaining(now, now), 0, "the countdown is over");
        assert_eq!(countdown_remaining(now - Duration::from_secs(1), now), 0);
    }

    #[test]
    fn display_sized_digits_get_a_line_box_that_fits_them() {
        // A 72 px digit in body text's fixed 21 px line spilled over the
        // heading above and the caption below; the timer did the same.
        for size in [COUNTDOWN_DIGIT_SIZE, TIMER_SIZE] {
            let line = display_line_height(size).to_absolute(size.into()).0;
            assert!(line >= size, "{size} px text on a {line} px line");
            assert_ne!(line, 21.0, "body text's line height must not leak in");
        }
    }

    #[test]
    fn the_mic_button_offers_the_opposite_of_the_current_state() {
        assert_eq!(mic_button_label(false), "Mute mic");
        assert_eq!(mic_button_label(true), "Unmute mic");
    }

    #[test]
    fn the_save_to_row_names_the_file_then_the_folder_then_videos() {
        let folder = std::path::Path::new("/home/me/Videos");
        assert_eq!(
            destination_description(None, None),
            "Videos folder, named automatically"
        );
        assert_eq!(
            destination_description(None, Some(folder)),
            "/home/me/Videos, named automatically"
        );
        // A file chosen for this one recording wins over the default folder.
        assert_eq!(
            destination_description(Some(std::path::Path::new("/tmp/take.mp4")), Some(folder)),
            "/tmp/take.mp4"
        );
    }

    #[test]
    fn encoder_line_names_the_frame_rate_and_the_software_ceiling() {
        let mut quality = Quality::default();
        assert_eq!(
            encoder_summary(quality, true, "NVIDIA NVENC"),
            "NVIDIA NVENC - up to 30 fps"
        );
        quality.frame_rate = FrameRate::Fps60;
        assert_eq!(
            encoder_summary(quality, true, "VA-API"),
            "VA-API - up to 60 fps"
        );
        let software = encoder_summary(quality, false, "CPU - x264");
        assert!(
            software.contains("720p") && software.contains("60 fps"),
            "{software}"
        );
    }

    #[test]
    fn summaries_stay_short_and_the_clock_grows_an_hour_field() {
        assert_eq!(
            audio_summary(AudioDevices::Loading, 4),
            "Checking audio devices..."
        );
        assert_eq!(audio_summary(AudioDevices::Ready, 0), "Silent");
        assert_eq!(audio_summary(AudioDevices::Ready, 1), "1 audio source");
        assert_eq!(audio_summary(AudioDevices::Ready, 2), "2 audio sources");
        assert!(capture_hint(Mode::Region).contains("draw"));
        assert_eq!(format_elapsed(65), "01:05");
        assert_eq!(format_elapsed(3661), "01:01:01");
    }
}
