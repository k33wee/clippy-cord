use crate::app::style as controls;
use cosmic::Element;
use cosmic::iced::Alignment;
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
    if app.remembered_target {
        content = content.push(
            widget::Row::new()
                .spacing(12)
                .align_y(Alignment::Center)
                .push(text::caption(remembered_note(app.mode)).width(Length::Fill))
                .push(
                    controls::standard("Ask me again")
                        .on_press_maybe(app.editable().then_some(Message::ForgetTarget)),
                ),
        );
    }
    if !app.editable() {
        content = content.push(text::caption(
            "This choice unlocks again before the next recording.",
        ));
    }
    content.into()
}

/// What the Capture page says while a screen or window choice is remembered.
#[must_use]
pub(crate) fn remembered_note(mode: Mode) -> String {
    match mode {
        Mode::Window => "Start reuses the window you chose last time, without asking.".into(),
        _ => "Start reuses the display you chose last time, without asking.".into(),
    }
}

fn mode_hint(mode: Mode) -> &'static str {
    match mode {
        Mode::Screen => "The display you pick",
        Mode::Window => "One window",
        Mode::Region => "A rectangle on the display you pick",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_names_what_will_be_reused() {
        assert!(remembered_note(Mode::Screen).contains("display"));
        assert!(remembered_note(Mode::Region).contains("display"));
        assert!(remembered_note(Mode::Window).contains("window"));
    }
}
