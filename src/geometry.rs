//! Selection coordinates are normalized against the actual captured frame, not
//! portal logical coordinates (which differ on HiDPI displays).

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Selection {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

impl Selection {
    #[must_use]
    pub fn between(start: (f32, f32), end: (f32, f32)) -> Self {
        let (x1, y1) = (start.0.clamp(0.0, 1.0), start.1.clamp(0.0, 1.0));
        let (x2, y2) = (end.0.clamp(0.0, 1.0), end.1.clamp(0.0, 1.0));
        Self {
            x: x1.min(x2),
            y: y1.min(y2),
            width: (x2 - x1).abs(),
            height: (y2 - y1).abs(),
        }
    }

    pub fn pixels(self, width: u32, height: u32) -> Option<Crop> {
        if width < 2
            || height < 2
            || ![self.x, self.y, self.width, self.height]
                .iter()
                .all(|v| v.is_finite())
        {
            return None;
        }
        let left = ((self.x.clamp(0.0, 1.0) * width as f32) as u32) & !1;
        let top = ((self.y.clamp(0.0, 1.0) * height as f32) as u32) & !1;
        let w = ((self.width.clamp(0.0, 1.0) * width as f32) as u32)
            .min(width.saturating_sub(left))
            & !1;
        let h = ((self.height.clamp(0.0, 1.0) * height as f32) as u32)
            .min(height.saturating_sub(top))
            & !1;
        (w >= 2 && h >= 2).then_some(Crop {
            left,
            top,
            width: w,
            height: h,
        })
    }
}

/// A rectangle on the overlay surface, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bar {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Bar {
    /// Whether the bar is clear of the rectangle `(x, y, width, height)`:
    /// true when they share no point, edges included.
    #[must_use]
    pub fn misses(self, x: f32, y: f32, width: f32, height: f32) -> bool {
        let (right, bottom) = (x + width, y + height);
        self.x + self.width <= x || self.y + self.height <= y || self.x >= right || self.y >= bottom
    }
}

/// How the border around a recorded region is drawn, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorderStyle {
    /// Space between the recorded rectangle and the border, so the border is
    /// never in the video.
    pub gap: f32,
    pub width: f32,
}

pub const BORDER: BorderStyle = BorderStyle {
    gap: 4.0,
    width: 3.0,
};

/// The bars drawn around a recorded region: top, right, bottom, left.
///
/// `crop` is in stream pixels of the captured output; `surface` is the
/// output's size in logical pixels, which is what the overlay draws in. A
/// bar is `None` when it would not fit on screen, as for a region that
/// touches an edge.
#[must_use]
pub fn border_bars(crop: Crop, stream: (u32, u32), surface: (f32, f32)) -> [Option<Bar>; 4] {
    let (stream_width, stream_height) = ((stream.0 as f32).max(1.0), (stream.1 as f32).max(1.0));
    if !(surface.0.is_finite() && surface.1.is_finite()) || surface.0 <= 0.0 || surface.1 <= 0.0 {
        return [None; 4];
    }
    // The output is shown whole, so one scale factor maps stream pixels onto
    // the surface, whichever axis is the tighter fit.
    let scale = (surface.0 / stream_width).min(surface.1 / stream_height);
    let (x, y) = (crop.left as f32 * scale, crop.top as f32 * scale);
    let (width, height) = (crop.width as f32 * scale, crop.height as f32 * scale);
    let (gap, thick) = (BORDER.gap, BORDER.width);
    let fits = |start: f32, length: f32, limit: f32| start >= 0.0 && start + length <= limit;
    [
        fits(y - gap - thick, thick, surface.1).then_some(Bar {
            x,
            y: y - gap - thick,
            width,
            height: thick,
        }),
        fits(x + width + gap, thick, surface.0).then_some(Bar {
            x: x + width + gap,
            y,
            width: thick,
            height,
        }),
        fits(y + height + gap, thick, surface.1).then_some(Bar {
            x,
            y: y + height + gap,
            width,
            height: thick,
        }),
        fits(x - gap - thick, thick, surface.0).then_some(Bar {
            x: x - gap - thick,
            y,
            width: thick,
            height,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A crop as `Selection::pixels` would make it.
    fn crop(left: u32, top: u32, width: u32, height: u32) -> Crop {
        Crop {
            left,
            top,
            width,
            height,
        }
    }

    #[test]
    fn the_border_sits_just_outside_the_recorded_region() {
        let crop = crop(400, 300, 800, 600);
        let [top, right, bottom, left] = border_bars(crop, (1920, 1080), (1920.0, 1080.0));
        let top = top.unwrap();
        assert_eq!((top.x, top.width), (400.0, 800.0));
        assert_eq!(top.y + top.height, 300.0 - BORDER.gap);
        let right = right.unwrap();
        assert_eq!(right.x, 1200.0 + BORDER.gap);
        assert_eq!((right.y, right.height), (300.0, 600.0));
        assert_eq!(bottom.unwrap().y, 900.0 + BORDER.gap);
        assert_eq!(left.unwrap().x + BORDER.width, 400.0 - BORDER.gap);
    }

    #[test]
    fn no_bar_is_ever_inside_the_recorded_region() {
        for stream in [(1920, 1080), (2560, 1440), (3840, 2160), (1366, 768)] {
            for surface in [
                (stream.0 as f32, stream.1 as f32),
                (stream.0 as f32 / 2.0, stream.1 as f32 / 2.0),
            ] {
                for (left, top, width, height) in [
                    (0, 0, stream.0, stream.1),
                    (0, 0, 800, 600),
                    (stream.0 - 800, stream.1 - 600, 800, 600),
                    (400, 300, 800, 600),
                    (stream.0 - 400, 100, 400, 200),
                    (2, 2, 64, 64),
                ] {
                    // As Selection::pixels would clamp it to the frame.
                    let crop = Crop {
                        left,
                        top,
                        width: width.min(stream.0 - left),
                        height: height.min(stream.1 - top),
                    };
                    let scale = (surface.0 / stream.0 as f32).min(surface.1 / stream.1 as f32);
                    let (x, y) = (left as f32 * scale, top as f32 * scale);
                    let (w, h) = (width as f32 * scale, height as f32 * scale);
                    let bars = border_bars(crop, stream, surface);
                    assert_eq!(bars.len(), 4);
                    for bar in bars.into_iter().flatten() {
                        assert!(
                            bar.misses(x, y, w, h),
                            "{bar:?} overlaps the region {crop:?} on {stream:?}/{surface:?}"
                        );
                        assert!(
                            bar.x >= 0.0
                                && bar.y >= 0.0
                                && bar.x + bar.width <= surface.0
                                && bar.y + bar.height <= surface.1,
                            "{bar:?} runs off the surface {surface:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn bars_that_would_run_off_screen_are_skipped() {
        // A region in the top-left corner has no room above or left of it.
        let [top, right, bottom, left] =
            border_bars(crop(0, 0, 800, 600), (1920, 1080), (1920.0, 1080.0));
        assert!(top.is_none() && left.is_none());
        assert!(right.is_some() && bottom.is_some());
        // Exactly enough room is enough room.
        let [top, _, _, left] = border_bars(crop(10, 10, 800, 600), (1920, 1080), (1920.0, 1080.0));
        assert!(top.is_some() && left.is_some(), "{BORDER:?} needs 7px");
        let [top, _, _, left] = border_bars(crop(6, 6, 800, 600), (1920, 1080), (1920.0, 1080.0));
        assert!(top.is_none() && left.is_none());
        // The whole screen has no border at all.
        assert_eq!(
            border_bars(crop(0, 0, 1920, 1080), (1920, 1080), (1920.0, 1080.0)),
            [None, None, None, None]
        );
    }

    #[test]
    fn the_border_maps_hidpi_stream_pixels_onto_logical_pixels() {
        // A 4K stream shown on a 1920x1080 logical output: everything halves.
        let [top, right, bottom, left] =
            border_bars(crop(960, 540, 1920, 1080), (3840, 2160), (1920.0, 1080.0));
        assert_eq!(top.unwrap().x, 480.0);
        assert_eq!(right.unwrap().x, 1440.0 + BORDER.gap);
        assert_eq!(bottom.unwrap().y, 810.0 + BORDER.gap);
        assert_eq!(left.unwrap().x + BORDER.width, 480.0 - BORDER.gap);
    }

    #[test]
    fn an_unsized_surface_draws_nothing() {
        assert_eq!(
            border_bars(crop(10, 10, 800, 600), (1920, 1080), (0.0, 0.0)),
            [None; 4]
        );
        assert_eq!(
            border_bars(crop(10, 10, 800, 600), (1920, 1080), (f32::NAN, 1080.0)),
            [None; 4]
        );
    }

    #[test]
    fn dragging_in_either_direction_is_identical() {
        assert_eq!(
            Selection::between((0.2, 0.3), (0.8, 0.9)),
            Selection::between((0.8, 0.9), (0.2, 0.3))
        );
    }

    #[test]
    fn uses_actual_hidpi_frame_and_even_encoder_dimensions() {
        let crop = Selection::between((0.25, 0.25), (0.75, 0.75))
            .pixels(5504, 2304)
            .unwrap();
        assert_eq!(
            crop,
            Crop {
                left: 1376,
                top: 576,
                width: 2752,
                height: 1152
            }
        );
    }

    #[test]
    fn clamps_and_rejects_empty_or_invalid_selections() {
        assert_eq!(
            Selection::between((-1.0, -1.0), (2.0, 2.0)).pixels(1919, 1079),
            Some(Crop {
                left: 0,
                top: 0,
                width: 1918,
                height: 1078
            })
        );
        assert!(
            Selection::between((0.5, 0.5), (0.5, 0.5))
                .pixels(1920, 1080)
                .is_none()
        );
        assert!(
            Selection::between((0.0, 0.0), (1.0, 1.0))
                .pixels(1, 1)
                .is_none()
        );
        assert!(
            Selection {
                x: f32::NAN,
                y: 0.0,
                width: 1.0,
                height: 1.0
            }
            .pixels(1920, 1080)
            .is_none()
        );
    }

    #[test]
    fn all_crops_stay_inside_source() {
        for width in [2, 3, 1919, 5504] {
            for height in [2, 3, 1079, 2304] {
                for x in 0..=10 {
                    let selection = Selection::between((x as f32 / 10.0, 0.15), (1.0, 1.0));
                    if let Some(crop) = selection.pixels(width, height) {
                        assert!(crop.left + crop.width <= width);
                        assert!(crop.top + crop.height <= height);
                        assert_eq!((crop.left | crop.top | crop.width | crop.height) & 1, 0);
                    }
                }
            }
        }
    }
}
