use cosmic::Element;
use cosmic::iced::Length;
use cosmic::widget::{self, text};

use super::super::Message;

pub(super) fn page() -> Element<'static, Message> {
    widget::Column::new()
        .spacing(12)
        .width(Length::Fill)
        .push(text::title4("Settings"))
        .into()
}
