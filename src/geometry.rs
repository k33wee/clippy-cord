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

#[cfg(test)]
mod tests {
    use super::*;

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
