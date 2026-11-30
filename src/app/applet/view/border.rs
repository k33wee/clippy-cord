//! The click-through border drawn around a recorded region.
//!
//! The surface is a top layer with an empty input region, so the mouse
//! reaches the desktop as if it were not there, and the bars sit just
//! outside the recorded rectangle, so they are never in the video.

use cosmic::Element;
use cosmic::iced::Length;
use cosmic::iced::mouse;
use cosmic::iced::widget::canvas::{self, Action, Frame, Geometry};
use cosmic::widget;

use super::super::Message;
use crate::geometry::{self, Bar, Crop};

/// Draws the bars and reacts to nothing.
struct Border {
    bars: [Option<Bar>; 4],
}

impl canvas::Program<Message, cosmic::Theme, cosmic::Renderer> for Border {
    type State = ();

    fn update(
        &self,
        _state: &mut (),
        _event: &canvas::Event,
        _bounds: cosmic::iced::Rectangle,
        _cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        None
    }

    fn draw(
        &self,
        _state: &(),
        renderer: &cosmic::Renderer,
        theme: &cosmic::Theme,
        bounds: cosmic::iced::Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry<cosmic::Renderer>> {
        let mut frame = Frame::new(renderer, bounds.size());
        let accent: cosmic::iced::Color = theme.cosmic().accent_color().into();
        for bar in self.bars.iter().flatten() {
            frame.fill_rectangle(
                cosmic::iced::Point::new(bar.x, bar.y),
                cosmic::iced::Size::new(bar.width, bar.height),
                accent,
            );
        }
        // Nothing else is painted, so the rest of the surface is transparent
        // and the desktop shows through.
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &(),
        _bounds: cosmic::iced::Rectangle,
        _cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        mouse::Interaction::default()
    }
}

/// The recorded region in stream pixels, and the stream's size.
pub type FrameSize = ((u32, u32), Crop);

/// The bars to draw: nothing until the region and the output's size are
/// both known, since the one is mapped onto the other.
#[must_use]
pub(super) fn bars(
    frame: Option<FrameSize>,
    surface: Option<cosmic::iced::Size>,
) -> [Option<Bar>; 4] {
    let (Some((stream, crop)), Some(surface)) = (frame, surface) else {
        return [None; 4];
    };
    geometry::border_bars(crop, stream, (surface.width, surface.height))
}

pub(in super::super) fn view(
    frame: Option<FrameSize>,
    surface: Option<cosmic::iced::Size>,
) -> Element<'static, Message> {
    match (frame, surface) {
        (Some(frame), Some(surface)) => widget::canvas(Border {
            bars: bars(Some(frame), Some(surface)),
        })
        .width(Length::Fill)
        .height(Length::Fill)
        .into(),
        // An empty, fully transparent surface until the compositor has
        // configured it.
        _ => widget::Space::new()
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::Size;

    fn frame() -> FrameSize {
        (
            (1920, 1080),
            Crop {
                left: 400,
                top: 300,
                width: 800,
                height: 600,
            },
        )
    }

    #[test]
    fn nothing_is_drawn_until_the_region_and_the_output_size_are_known() {
        assert_eq!(bars(None, None), [None; 4]);
        assert_eq!(bars(Some(frame()), None), [None; 4]);
        assert_eq!(bars(None, Some(Size::new(1920.0, 1080.0))), [None; 4]);
        let drawn = bars(Some(frame()), Some(Size::new(1920.0, 1080.0)));
        assert!(drawn.iter().all(Option::is_some), "{drawn:?}");
    }

    #[test]
    fn the_overlay_builds_with_and_without_a_region() {
        // Building the widget tree must work in every state: the surface is
        // created before the compositor has given it a size.
        let _ = view(None, None);
        let _ = view(Some(frame()), None);
        let _ = view(Some(frame()), Some(Size::new(960.0, 540.0)));
    }
}
