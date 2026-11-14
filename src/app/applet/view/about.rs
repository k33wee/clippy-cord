use cosmic::Element;
use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, text};

use super::super::Message;

pub(super) fn page() -> Element<'static, Message> {
    let identity = widget::Column::new()
        .spacing(8)
        .align_x(Alignment::Center)
        .width(Length::Fill)
        .push(
            widget::icon::from_svg_bytes(include_bytes!("../../../../resources/icon.svg"))
                .symbolic(true)
                .icon()
                .size(48),
        )
        .push(text::title3("Clippy Cord"))
        .push(text::caption(format!(
            "Version {}",
            env!("CARGO_PKG_VERSION")
        )))
        .push(text::body("Just your screen. Just what you need.").align_x(Alignment::Center));

    widget::Column::new()
        .spacing(12)
        .width(Length::Fill)
        .push(text::title4("About"))
        .push(
            widget::container(identity)
                .width(Length::Fill)
                .align_x(Alignment::Center),
        )
        .push(widget::divider::horizontal::light())
        .push(
            widget::button::link("Source code")
                .on_press(Message::OpenLink("https://github.com/k33wee/clippy-cord")),
        )
        .push(
            widget::button::link("Report an issue").on_press(Message::OpenLink(
                "https://github.com/k33wee/clippy-cord/issues",
            )),
        )
        .push(
            widget::button::link("GPL-3.0-or-later").on_press(Message::OpenLink(
                "https://www.gnu.org/licenses/gpl-3.0.html",
            )),
        )
        .into()
}
