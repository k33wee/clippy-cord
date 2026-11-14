use cosmic::Element;
use cosmic::iced::Length;
use cosmic::widget::{self, text};

use super::super::{Applet, Message};
use crate::portal::Mode;

pub(super) fn page(app: &Applet) -> Element<'_, Message> {
    let mut capture = widget::settings::section().title("Capture");
    for mode in [Mode::Screen, Mode::Window, Mode::Region] {
        capture = capture.add(
            widget::settings::item::builder(mode.label())
                .description(mode_hint(mode))
                .radio(mode, Some(app.mode), Message::Mode),
        );
    }
    let mut content = widget::Column::new()
        .spacing(16)
        .width(Length::Fill)
        .push(capture);
    if !app.editable() {
        content = content.push(text::caption(
            "This choice unlocks again before the next recording.",
        ));
    }
    content.into()
}

fn mode_hint(mode: Mode) -> &'static str {
    match mode {
        Mode::Screen => "The display you pick",
        Mode::Window => "One window",
        Mode::Region => "A rectangle on the display you pick",
    }
}
