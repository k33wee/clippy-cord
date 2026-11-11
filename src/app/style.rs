//! Keep native COSMIC colors and focus states without pill-shaped controls.
use std::borrow::Cow;

use cosmic::{
    iced::Length,
    theme::Button,
    widget::{
        self,
        button::{Catalog, Style},
    },
};

#[derive(Clone, Copy)]
enum Kind {
    Standard,
    Suggested,
    Destructive,
    Text,
}

impl Kind {
    fn class(self) -> Button {
        match self {
            Self::Standard => Button::Standard,
            Self::Suggested => Button::Suggested,
            Self::Destructive => Button::Destructive,
            Self::Text => Button::Text,
        }
    }
}

fn square(mut style: Style) -> Style {
    style.border_radius = 4.0.into();
    style
}

fn control<'a, Message: Clone + 'static>(
    label: impl Into<Cow<'a, str>>,
    kind: Kind,
) -> widget::button::Button<'a, Message> {
    let label = label.into();
    widget::button::custom(widget::text::body(label.clone()))
        .name(label)
        .padding([6, 12])
        .height(Length::Fixed(36.0))
        .class(Button::Custom {
            active: Box::new(move |focused, theme| {
                square(theme.active(focused, false, &kind.class()))
            }),
            hovered: Box::new(move |focused, theme| {
                square(theme.hovered(focused, false, &kind.class()))
            }),
            pressed: Box::new(move |focused, theme| {
                square(theme.pressed(focused, false, &kind.class()))
            }),
            disabled: Box::new(move |theme| square(theme.disabled(&kind.class()))),
        })
}

pub fn standard<'a, Message: Clone + 'static>(
    label: impl Into<Cow<'a, str>>,
) -> widget::button::Button<'a, Message> {
    control(label, Kind::Standard)
}
pub fn suggested<'a, Message: Clone + 'static>(
    label: impl Into<Cow<'a, str>>,
) -> widget::button::Button<'a, Message> {
    control(label, Kind::Suggested)
}
pub fn destructive<'a, Message: Clone + 'static>(
    label: impl Into<Cow<'a, str>>,
) -> widget::button::Button<'a, Message> {
    control(label, Kind::Destructive)
}
pub fn text<'a, Message: Clone + 'static>(
    label: impl Into<Cow<'a, str>>,
) -> widget::button::Button<'a, Message> {
    control(label, Kind::Text)
}
