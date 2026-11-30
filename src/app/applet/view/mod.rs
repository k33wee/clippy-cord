mod about;
mod audio;
mod border;

pub(super) use border::FrameSize;
mod capture;
mod home;
mod picker;
mod settings;

use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, container, text};
use cosmic::{Element, theme};

use super::{Applet, Message, Page};
use crate::app::style as controls;

pub(super) const SHORTCUT_WIDTH: f32 = 440.0;
pub(super) const SHORTCUT_HEIGHT: f32 = 620.0;

pub(super) fn shortcut(app: &Applet) -> Element<'_, Message> {
    container(
        container(popup(app))
            .width(SHORTCUT_WIDTH)
            .height(SHORTCUT_HEIGHT)
            // The applet theme is transparent. Paint the real window color so
            // the card stays readable without blurring the desktop.
            .class(theme::Container::custom(|theme| {
                // Opaque fill. The flag asks the theme for a transparent background.
                theme::Container::background(theme.cosmic(), false)
            })),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .align_x(Alignment::Center)
    .align_y(Alignment::Center)
    .class(theme::Container::Transparent)
    .into()
}

#[must_use]
pub(super) fn shortcut_input_zone(surface: cosmic::iced::Size) -> cosmic::iced::Rectangle {
    let width = SHORTCUT_WIDTH.min(surface.width);
    let height = SHORTCUT_HEIGHT.min(surface.height);
    cosmic::iced::Rectangle::new(
        cosmic::iced::Point::new(
            ((surface.width - width) * 0.5).max(0.0),
            ((surface.height - height) * 0.5).max(0.0),
        ),
        cosmic::iced::Size::new(width, height),
    )
}

pub(super) fn popup(app: &Applet) -> Element<'_, Message> {
    let mut content = widget::Column::new()
        .spacing(12)
        .width(Length::Fill)
        .height(Length::Fill);
    if app.page == Page::Home {
        content = content.push(header());
    } else if app.phase != super::Phase::Idle {
        // Recording controls stay in the footer, so Back has to live up here.
        content = content.push(back_button());
    }
    let body = match app.page {
        Page::Home => home::page(app),
        Page::Capture => capture::page(app),
        Page::Audio => audio::page(app),
        Page::Settings => settings::page(app),
        Page::About => about::page(),
    };
    content = content
        .push(
            widget::scrollable(body)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .push(widget::divider::horizontal::light())
        .push(footer(app));
    container(content)
        .padding(16)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

pub(super) fn border(app: &Applet) -> Element<'_, Message> {
    border::view(app.border_frame, app.border_surface)
}

pub(super) fn picker(app: &Applet) -> Element<'_, Message> {
    picker::view(app)
}

fn header() -> Element<'static, Message> {
    widget::Row::new()
        .height(32)
        .width(Length::Fill)
        .align_y(Alignment::Center)
        .push(widget::tooltip(
            icon_button("help-about-symbolic", Message::ShowAbout),
            text::body("About"),
            widget::tooltip::Position::Bottom,
        ))
        .push(widget::Space::new().width(Length::Fill))
        .push(widget::tooltip(
            icon_button("preferences-system-symbolic", Message::ShowSettings),
            text::body("Settings"),
            widget::tooltip::Position::Bottom,
        ))
        .into()
}

fn icon_button(
    name: &'static str,
    message: Message,
) -> widget::button::IconButton<'static, Message> {
    widget::button::icon(widget::icon::from_name(name).handle())
        .width(32)
        .height(32)
        .padding(6)
        .on_press(message)
}

fn footer(app: &Applet) -> Element<'_, Message> {
    if app.page != Page::Home && app.phase == super::Phase::Idle {
        return back_button();
    }
    home::actions(app)
}

fn back_button() -> Element<'static, Message> {
    widget::button::text("Back")
        .leading_icon(widget::icon::from_name("go-previous-symbolic").handle())
        .on_press(Message::ShowHome)
        .into()
}

pub(super) fn error_notice(error: &str) -> Element<'_, Message> {
    container(
        widget::Column::new()
            .spacing(8)
            .push(text::body(error))
            .push(controls::text("Dismiss").on_press(Message::DismissError)),
    )
    .padding(12)
    .width(Length::Fill)
    .class(theme::Container::Card)
    .into()
}

#[cfg(test)]
mod tests {
    use super::{SHORTCUT_HEIGHT, SHORTCUT_WIDTH, shortcut_input_zone};
    use cosmic::iced::Size;

    #[test]
    fn shortcut_card_is_centered_and_clamped_to_a_small_output() {
        let zone = shortcut_input_zone(Size::new(1920.0, 1080.0));
        assert_eq!(zone.width, SHORTCUT_WIDTH);
        assert_eq!(zone.height, SHORTCUT_HEIGHT);
        assert_eq!(zone.x, (1920.0 - SHORTCUT_WIDTH) / 2.0);
        assert_eq!(zone.y, (1080.0 - SHORTCUT_HEIGHT) / 2.0);

        let small = shortcut_input_zone(Size::new(320.0, 400.0));
        assert_eq!(small.x, 0.0);
        assert_eq!(small.y, 0.0);
        assert_eq!(small.width, 320.0);
        assert_eq!(small.height, 400.0);
    }
}
