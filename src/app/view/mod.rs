mod about;
mod audio;
mod capture;
mod home;
mod picker;
mod settings;

use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, container, text};
use cosmic::{Element, theme};

use super::{Applet, Message, Page};
use crate::app::style as controls;

pub(super) const SHORTCUT_WIDTH: u32 = 440;
pub(super) const SHORTCUT_HEIGHT: u32 = 620;

pub(super) fn shortcut(app: &Applet) -> Element<'_, Message> {
    container(popup(app))
        .width(Length::Fill)
        .height(Length::Fill)
        // The applet theme is transparent. Paint the real window color so
        // the card stays readable without blurring the desktop.
        .class(theme::Container::custom(|theme| {
            theme::Container::background(theme.cosmic(), false)
        }))
        .into()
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
        Page::Settings => settings::page(),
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
