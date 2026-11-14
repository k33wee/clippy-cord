use cosmic::Element;
use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, container, text};

use super::super::{Applet, Message};
use crate::app::style as controls;
use crate::region;

pub(super) fn view(app: &Applet) -> Element<'_, Message> {
    let Some(snapshot) = &app.snapshot else {
        return text::body("No screen selected").into();
    };
    let Some(image) = &app.image else {
        return text::body("No preview available").into();
    };
    let overlay = widget::canvas(region::Picker {
        width: snapshot.width,
        height: snapshot.height,
        selection: app.selection,
    })
    .width(Length::Fill)
    .height(Length::Fill);
    let picker = cosmic::iced::widget::Stack::new()
        .push(
            widget::image(image.clone())
                .width(Length::Fill)
                .height(Length::Fill)
                .content_fit(cosmic::iced::ContentFit::Contain),
        )
        .push(overlay);
    let dimensions = app
        .selected_crop()
        .map(|crop| format!("{} x {} pixels", crop.width, crop.height))
        .unwrap_or_else(|| "Drag a rectangle over the part you want to record".into());
    container(
        widget::Column::new()
            .spacing(12)
            .push(
                widget::header_bar()
                    .title("Choose a screen portion")
                    .on_close(Message::CancelRegion),
            )
            .push(text::caption(
                "This is a still preview. Nothing is being recorded yet.",
            ))
            .push(picker)
            .push(
                widget::Row::new()
                    .spacing(12)
                    .align_y(Alignment::Center)
                    .push(text::body(dimensions))
                    .push(widget::Space::new().width(Length::Fill))
                    .push(controls::standard("Cancel").on_press(Message::CancelRegion))
                    .push(
                        controls::suggested("Start recording")
                            .on_press_maybe(app.selected_crop().map(|_| Message::ConfirmRegion)),
                    ),
            ),
    )
    .padding(16)
    .width(Length::Fill)
    .height(Length::Fill)
    // The applet theme is translucent and WindowBackground rounds the bottom
    // corners, so those wedges showed the desktop. Fill them solid.
    .class(cosmic::theme::Container::custom(|theme| {
        let mut style = cosmic::theme::Container::background(theme.cosmic(), false);
        style.border.radius = 0.0.into();
        style
    }))
    .into()
}
