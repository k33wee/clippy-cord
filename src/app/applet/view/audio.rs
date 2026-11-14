use cosmic::Element;
use cosmic::iced::Length;
use cosmic::widget::{self, text};

use super::super::{Applet, Message};
use crate::app::style as controls;

pub(super) fn page(app: &Applet) -> Element<'_, Message> {
    let editable = app.editable();
    let mut audio = widget::settings::section().title("Audio").add(
        widget::settings::item::builder("Sources")
            .description(
                "Any mix of speakers and microphones. Leave them off for a silent recording.",
            )
            .control(
                controls::text(if app.audio_loading {
                    "Loading..."
                } else {
                    "Refresh"
                })
                .on_press_maybe((editable && !app.audio_loading).then_some(Message::RefreshAudio)),
            ),
    );
    for source in &app.sources {
        let selected = app.selected_audio.contains(&source.name);
        let toggle = if editable {
            let name = source.name.clone();
            Some(move |value| Message::AudioToggled {
                name: name.clone(),
                enabled: value,
            })
        } else {
            None
        };
        audio = audio.add(
            widget::settings::item::builder(source.label.clone()).checkbox_maybe(selected, toggle),
        );
    }
    if app.sources.is_empty() && !app.audio_loading {
        audio = audio.add(text::caption(
            "No audio devices found. Silent recording is still available.",
        ));
    }
    let mut content = widget::Column::new()
        .spacing(16)
        .width(Length::Fill)
        .push(audio);
    if !editable {
        content = content.push(text::caption(
            "These choices unlock again before the next recording.",
        ));
    }
    if let Some(error) = &app.audio_error {
        content = content.push(text::caption(error));
    }
    content.into()
}
