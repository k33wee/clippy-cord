//! Recording quality: how much encoder effort, how many frames per second,
//! and how large a frame is encoded.
//!
//! The settings are independent of the display. Each one is turned into
//! concrete numbers when a recording starts, from the size of the captured
//! frame: a bigger frame is given proportionally more bits instead of the
//! same flat rate.

use serde::{Deserialize, Serialize};

use crate::encoder::{Encoder, Profile, Tuning};

pub use crate::encoder::Profile as QualityProfile;

/// Frames per second kept from the capture stream. The capture itself runs
/// at the display rate; the rest is dropped before encoding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameRate {
    #[default]
    Fps30,
    Fps60,
}

impl FrameRate {
    pub const ALL: [FrameRate; 2] = [FrameRate::Fps30, FrameRate::Fps60];

    #[must_use]
    pub fn fps(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
        }
    }

    #[must_use]
    pub fn label(self) -> String {
        format!("{} fps", self.fps())
    }
}

/// The largest frame that is encoded. Frames are only ever scaled down, and
/// their aspect ratio is kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    /// The frame's own size.
    #[default]
    Native,
    /// 1920 x 1080 at most.
    Cap1080p,
    /// 1280 x 720 at most.
    Cap720p,
}

impl Resolution {
    pub const ALL: [Resolution; 3] = [
        Resolution::Native,
        Resolution::Cap1080p,
        Resolution::Cap720p,
    ];

    /// The largest `(width, height)` a frame may have.
    #[must_use]
    pub fn limit(self) -> Option<(u32, u32)> {
        match self {
            Self::Native => None,
            Self::Cap1080p => Some((1920, 1080)),
            Self::Cap720p => Some((1280, 720)),
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Cap1080p => "Up to 1080p",
            Self::Cap720p => "Up to 720p",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quality {
    pub profile: Profile,
    pub frame_rate: FrameRate,
    pub resolution: Resolution,
}

/// Software encoders never see more than this: a CPU encoding a 1440p or 4K
/// frame could not keep pace with the recording.
pub const SOFTWARE_LIMIT: (u32, u32) = (1280, 720);

/// The smallest and largest video bitrate, in kbit/s, by profile. A floor
/// keeps a small region crisp; a ceiling keeps the hardware encoders and the
/// muxer within their usual limits.
fn bitrate_range(profile: Profile) -> (u32, u32) {
    match profile {
        Profile::Balanced => (2_500, 40_000),
        Profile::High => (2_500, 60_000),
        Profile::Maximum => (2_500, 90_000),
    }
}

/// Bits spent per pixel per frame. Screen content is mostly flat color and
/// sharp text, which needs far fewer bits per pixel than film.
fn bits_per_pixel(profile: Profile) -> f64 {
    match profile {
        Profile::Balanced => 0.10,
        Profile::High => 0.14,
        Profile::Maximum => 0.20,
    }
}

impl Quality {
    /// The video bitrate for a frame of `width` x `height` pixels, in
    /// kbit/s: pixels per second times the profile's bits per pixel, rounded
    /// to 100 kbit/s and clamped to the profile's range.
    #[must_use]
    pub fn bitrate_kbps(self, width: u32, height: u32) -> u32 {
        let pixels_per_second =
            f64::from(width) * f64::from(height) * f64::from(self.frame_rate.fps());
        let (low, high) = bitrate_range(self.profile);
        let raw = pixels_per_second * bits_per_pixel(self.profile) / 1000.0;
        let rounded = (raw / 100.0).round() as u32 * 100;
        rounded.clamp(low, high.max(low))
    }

    /// The frame size to encode, or `None` to keep `width` x `height`.
    ///
    /// The result keeps the aspect ratio, never exceeds the chosen limit
    /// (or the software ceiling for a software encoder), never upscales, and
    /// is always even, which 4:2:0 encoders need.
    #[must_use]
    pub fn frame_size(self, width: u32, height: u32, encoder: Encoder) -> Option<(u32, u32)> {
        let mut limit = self.resolution.limit();
        if !encoder.hardware {
            limit = Some(match limit {
                None => SOFTWARE_LIMIT,
                Some((w, h)) => (w.min(SOFTWARE_LIMIT.0), h.min(SOFTWARE_LIMIT.1)),
            });
        }
        let even = |value: u32| (value & !1).max(2);
        let (even_width, even_height) = (even(width), even(height));
        let Some((max_width, max_height)) = limit else {
            // Nothing to scale, but an odd frame still has to become even.
            return (even_width != width || even_height != height)
                .then_some((even_width, even_height));
        };
        let fits = width <= max_width && height <= max_height;
        if fits && even_width == width && even_height == height {
            return None;
        }
        if fits {
            return Some((even_width, even_height));
        }
        let factor = f64::from(max_width) / f64::from(width).max(1.0);
        let factor = factor.min(f64::from(max_height) / f64::from(height).max(1.0));
        Some((
            even((f64::from(width) * factor).round() as u32),
            even((f64::from(height) * factor).round() as u32),
        ))
    }

    /// What the encoder is asked for, for a captured frame of `width` x
    /// `height`. The bitrate follows the frame the encoder is actually fed,
    /// so a capped recording is not given the display's worth of bits.
    #[must_use]
    pub fn tuning(self, width: u32, height: u32, encoder: Encoder) -> Tuning {
        let output = self.frame_size(width, height, encoder);
        let (encoded_width, encoded_height) = output.unwrap_or((width, height));
        Tuning {
            bitrate_kbps: self.bitrate_kbps(encoded_width, encoded_height),
            fps: self.frame_rate.fps(),
            profile: self.profile,
            output,
        }
    }

    /// One line for the recording summary, e.g. `High - 60 fps - up to 1080p`.
    #[must_use]
    pub fn summary(self) -> String {
        format!(
            "{} - {} - {}",
            self.profile.label(),
            self.frame_rate.label(),
            self.resolution.label()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::X264;

    const HD: (u32, u32) = (1920, 1080);
    const QHD: (u32, u32) = (2560, 1440);
    const UHD: (u32, u32) = (3840, 2160);
    const NVENC: Encoder = crate::encoder::CANDIDATES[0];

    #[test]
    fn bitrate_scales_with_pixels_frame_rate_and_profile() {
        let of = |profile, frame_rate, (w, h)| {
            Quality {
                profile,
                frame_rate,
                resolution: Resolution::Native,
            }
            .bitrate_kbps(w, h)
        };
        // 1080p30 Balanced: 62M pixels/s at 0.10 bits = 6.2 Mbit/s.
        assert_eq!(of(Profile::Balanced, FrameRate::Fps30, HD), 6_200);
        assert_eq!(of(Profile::High, FrameRate::Fps30, HD), 8_700);
        assert_eq!(of(Profile::Maximum, FrameRate::Fps30, HD), 12_400);
        // More pixels or more frames means proportionally more bits, so a
        // 1440p or 60 fps recording is not starved by a flat rate.
        assert_eq!(of(Profile::High, FrameRate::Fps60, HD), 17_400);
        // 1440p has 1.78 times the pixels of 1080p, and gets 1.78 times the bits.
        let hd_high = of(Profile::High, FrameRate::Fps30, HD);
        let qhd_high = of(Profile::High, FrameRate::Fps30, QHD);
        assert!((1.7 * hd_high as f64..1.9 * hd_high as f64).contains(&qhd_high.into()));
        for frame_rate in FrameRate::ALL {
            assert_eq!(
                of(Profile::Balanced, frame_rate, UHD),
                of(Profile::Balanced, frame_rate, (2160, 3840)),
                "orientation does not matter"
            );
        }
        // Every result is a whole number of 100 kbit/s.
        for profile in Profile::ALL {
            for (w, h) in [(641, 479), (1366, 768), QHD, (5120, 2880)] {
                let kbps = of(profile, FrameRate::Fps60, (w, h));
                assert_eq!(kbps % 100, 0);
            }
        }
    }

    #[test]
    fn bitrate_stays_inside_the_profile_range() {
        let of = |profile, (w, h)| {
            Quality {
                profile,
                frame_rate: FrameRate::Fps30,
                resolution: Resolution::Native,
            }
            .bitrate_kbps(w, h)
        };
        // A tiny region still gets enough for sharp text.
        for profile in Profile::ALL {
            assert_eq!(of(profile, (400, 200)), 2_500, "{profile:?}");
        }
        // An 8K60 frame would ask for far more than an encoder should be given.
        assert_eq!(of(Profile::Balanced, (7680, 4320)), 40_000);
        assert_eq!(of(Profile::High, (7680, 4320)), 60_000);
        assert_eq!(of(Profile::Maximum, (7680, 4320)), 90_000);
    }

    #[test]
    fn native_keeps_the_frame_and_a_cap_only_ever_shrinks_it() {
        let native = Quality::default();
        assert_eq!(native.frame_size(3440, 1440, NVENC), None);
        assert_eq!(native.frame_size(1920, 1080, NVENC), None);
        let hd = Quality {
            resolution: Resolution::Cap1080p,
            ..Quality::default()
        };
        // A frame that fits is left alone.
        assert_eq!(hd.frame_size(HD.0, HD.1, NVENC), None);
        assert_eq!(hd.frame_size(1280, 720, NVENC), None);
        // A 4K frame becomes exactly 1080p, a 1440p frame 2560 -> 1920.
        assert_eq!(hd.frame_size(UHD.0, UHD.1, NVENC), Some(HD));
        assert_eq!(hd.frame_size(QHD.0, QHD.1, NVENC), Some((1920, 1080)));
        // A frame that fits by height but not width, like 3440x1440, scales
        // by its wider side and keeps the aspect ratio.
        let (w, h) = hd.frame_size(3440, 1440, NVENC).unwrap();
        assert_eq!((w, h), (1920, 804));
        assert!(w <= 1920 && h <= 1080);
        // A portrait frame is limited by height, not width.
        assert_eq!(hd.frame_size(1440, 3440, NVENC), Some((452, 1080)));
        let small = Quality {
            resolution: Resolution::Cap720p,
            ..Quality::default()
        };
        assert_eq!(small.frame_size(UHD.0, UHD.1, NVENC), Some((1280, 720)));
    }

    #[test]
    fn scaled_frames_are_even_and_keep_their_aspect_ratio() {
        for resolution in Resolution::ALL {
            for encoder in [NVENC, X264] {
                for (w, h) in [
                    (1366, 768),
                    (1360, 1024),
                    (3440, 1440),
                    (1920, 1200),
                    (2560, 1080),
                    (1001, 501),
                    (3840, 2160),
                    (3839, 2159),
                ] {
                    let quality = Quality {
                        resolution,
                        ..Quality::default()
                    };
                    if let Some((out_w, out_h)) = quality.frame_size(w, h, encoder) {
                        assert_eq!((out_w, out_h), (out_w & !1, out_h & !1), "{w}x{h} is odd");
                        assert!(out_w >= 2 && out_h >= 2, "{w}x{h} -> {out_w}x{out_h}");
                        let (limit_w, limit_h) = match quality.resolution.limit() {
                            None => (u32::MAX, u32::MAX),
                            Some((lw, lh)) if encoder.hardware => (lw, lh),
                            Some((lw, lh)) => (lw.min(SOFTWARE_LIMIT.0), lh.min(SOFTWARE_LIMIT.1)),
                        };
                        assert!(
                            out_w <= limit_w && out_h <= limit_h,
                            "{w}x{h} -> {out_w}x{out_h}"
                        );
                        let before = f64::from(w) / f64::from(h);
                        let after = f64::from(out_w) / f64::from(out_h);
                        assert!(
                            (before - after).abs() < 0.02 * before,
                            "{w}x{h} -> {out_w}x{out_h} distorts the picture"
                        );
                    }
                }
            }
        }
        // An odd frame is evened out even at Native, which 4:2:0 needs.
        assert_eq!(
            Quality::default().frame_size(1001, 501, NVENC),
            Some((1000, 500))
        );
    }

    #[test]
    fn software_encoders_never_see_more_than_720p() {
        for resolution in Resolution::ALL {
            let quality = Quality {
                resolution,
                ..Quality::default()
            };
            assert_eq!(
                quality.frame_size(QHD.0, QHD.1, X264),
                Some((1280, 720)),
                "{resolution:?}"
            );
            assert_eq!(quality.frame_size(1280, 720, X264), None);
            assert_eq!(quality.frame_size(640, 480, X264), None);
        }
    }

    #[test]
    fn tuning_carries_the_frame_rate_profile_and_size() {
        let quality = Quality {
            profile: Profile::High,
            frame_rate: FrameRate::Fps60,
            resolution: Resolution::Cap1080p,
        };
        let tuning = quality.tuning(UHD.0, UHD.1, NVENC);
        assert_eq!(tuning.fps, 60);
        assert_eq!(tuning.profile, Profile::High);
        assert_eq!(tuning.output, Some(HD));
        // Bits follow the frame the encoder is actually fed: the scaled
        // size, not the display's.
        assert_eq!(tuning.bitrate_kbps, quality.bitrate_kbps(HD.0, HD.1));
        assert_eq!(tuning.bitrate_kbps, 17_400);
        // A software encoder gets its own ceiling and the bits for that.
        let software = quality.tuning(UHD.0, UHD.1, X264);
        assert_eq!(software.output, Some((1280, 720)));
        assert_eq!(software.bitrate_kbps, 7_700);
    }

    #[test]
    fn summary_and_labels_read_well() {
        assert_eq!(Quality::default().summary(), "Balanced - 30 fps - Native");
        assert_eq!(FrameRate::Fps60.fps(), 60);
        assert_eq!(Resolution::Cap1080p.label(), "Up to 1080p");
        assert_eq!(Resolution::Native.limit(), None);
        assert_eq!(Resolution::Cap720p.limit(), Some((1280, 720)));
    }
}
