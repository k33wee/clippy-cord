use cosmic::Element;
use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, container, text};

use super::super::{Applet, Message, Phase};
use super::error_notice;
use crate::app::style as controls;
use crate::portal::Mode;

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
            .push(
                controls::destructive("Stop & save")
                    .on_press(Message::Stop)
                    .width(Length::Fill),
            )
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
            .push(text::body(format_elapsed(elapsed.as_secs())).size(40))
            .push(text::caption(
                app.encoder
                    .map(|encoder| encoder.label)
                    .unwrap_or("Preparing capture and encoder..."),
            )),
    )
    .padding(16)
    .width(Length::Fill)
    .class(cosmic::theme::Container::Card)
    .into()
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
        if encoder.hardware {
            format!("{} - up to 30 fps", encoder.label)
        } else {
            "Fast CPU encoding - up to 30 fps. No usable hardware encoder was found.".into()
        }
    } else {
        "Hardware encoding is used whenever available.".into()
    }
}

fn destination_label(app: &Applet) -> String {
    app.destination
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "Videos folder, named automatically".into())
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
    use super::{AudioDevices, audio_summary, capture_hint, format_elapsed};
    use crate::portal::Mode;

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
