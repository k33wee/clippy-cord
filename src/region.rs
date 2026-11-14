use cosmic::iced::mouse;
use cosmic::iced::{Color, Point, Rectangle, Size};
use cosmic::widget::canvas::{self, Action, Frame, Geometry, Stroke};

use crate::app::Message;
use crate::geometry::Selection;

pub struct Picker {
    pub width: u32,
    pub height: u32,
    pub selection: Option<Selection>,
}

#[derive(Default)]
pub struct Drag {
    start: Option<(f32, f32)>,
    end: Option<(f32, f32)>,
}

fn image_bounds(bounds: Rectangle, width: u32, height: u32) -> Rectangle {
    let scale = (bounds.width / width as f32).min(bounds.height / height as f32);
    let size = Size::new(width as f32 * scale, height as f32 * scale);
    Rectangle::new(
        Point::new(
            (bounds.width - size.width) / 2.0,
            (bounds.height - size.height) / 2.0,
        ),
        size,
    )
}

impl canvas::Program<Message, cosmic::Theme, cosmic::Renderer> for Picker {
    type State = Drag;

    fn update(
        &self,
        state: &mut Drag,
        event: &canvas::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        let image = image_bounds(bounds, self.width, self.height);
        let position = cursor.position().map(|position| {
            (
                ((position.x - bounds.x - image.x) / image.width).clamp(0.0, 1.0),
                ((position.y - bounds.y - image.y) / image.height).clamp(0.0, 1.0),
            )
        });
        match event {
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let local = cursor.position_in(bounds)?;
                if !image.contains(local) {
                    return None;
                }
                state.start = position;
                state.end = position;
                Some(Action::request_redraw().and_capture())
            }
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) if state.start.is_some() => {
                state.end = position;
                Some(Action::request_redraw().and_capture())
            }
            canvas::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if state.start.is_some() =>
            {
                let start = state.start.take()?;
                let end = position.or(state.end.take()).unwrap_or(start);
                state.end = None;
                Some(
                    Action::publish(Message::RegionSelected(Selection::between(start, end)))
                        .and_capture(),
                )
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Drag,
        renderer: &cosmic::Renderer,
        _theme: &cosmic::Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry<cosmic::Renderer>> {
        let mut frame = Frame::new(renderer, bounds.size());
        let image = image_bounds(bounds, self.width, self.height);
        let selection = state
            .start
            .zip(state.end)
            .map(|(start, end)| Selection::between(start, end))
            .or(self.selection);
        if let Some(selection) = selection {
            let selected = Rectangle {
                x: image.x + selection.x * image.width,
                y: image.y + selection.y * image.height,
                width: selection.width * image.width,
                height: selection.height * image.height,
            };
            let shade = Color::from_rgba(0.0, 0.0, 0.0, 0.72);
            for rect in [
                Rectangle {
                    height: selected.y - image.y,
                    ..image
                },
                Rectangle {
                    y: selected.y + selected.height,
                    height: image.y + image.height - selected.y - selected.height,
                    ..image
                },
                Rectangle {
                    x: image.x,
                    y: selected.y,
                    width: selected.x - image.x,
                    height: selected.height,
                },
                Rectangle {
                    x: selected.x + selected.width,
                    y: selected.y,
                    width: image.x + image.width - selected.x - selected.width,
                    height: selected.height,
                },
            ] {
                frame.fill_rectangle(rect.position(), rect.size(), shade);
            }
            frame.stroke_rectangle(
                selected.position(),
                selected.size(),
                Stroke::default()
                    .with_color(Color::from_rgb(0.4, 0.8, 1.0))
                    .with_width(2.0),
            );
        }
        vec![frame.into_geometry()]
    }

    fn mouse_interaction(
        &self,
        _state: &Drag,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if cursor.is_over(bounds) {
            mouse::Interaction::Crosshair
        } else {
            mouse::Interaction::default()
        }
    }
}
