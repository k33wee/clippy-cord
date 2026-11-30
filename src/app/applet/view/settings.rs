use cosmic::Element;
use cosmic::iced::Length;
use cosmic::widget::{self, text};

use super::super::{Applet, Message};
use crate::app::style as controls;
use crate::quality::QualityProfile as Profile;
use crate::quality::{FrameRate, Resolution};

pub(super) fn page(app: &Applet) -> Element<'_, Message> {
    let mut content = widget::Column::new().spacing(16).width(Length::Fill);
    let mut quality = widget::settings::section().title("Recording quality");
    for profile in Profile::ALL {
        quality = quality.add(
            widget::settings::item::builder(profile.label())
                .description(profile_hint(profile))
                .radio(profile, Some(app.quality.profile), Message::QualityProfile),
        );
    }
    quality = quality.add(widget::divider::horizontal::light());
    for frame_rate in FrameRate::ALL {
        quality = quality.add(
            widget::settings::item::builder(frame_rate.label())
                .description(frame_rate_hint(frame_rate))
                .radio(
                    frame_rate,
                    Some(app.quality.frame_rate),
                    Message::QualityFrameRate,
                ),
        );
    }
    quality = quality.add(widget::divider::horizontal::light());
    for resolution in Resolution::ALL {
        quality = quality.add(
            widget::settings::item::builder(resolution.label())
                .description(resolution_hint(resolution))
                .radio(
                    resolution,
                    Some(app.quality.resolution),
                    Message::QualityResolution,
                ),
        );
    }
    content = content.push(quality);
    content = content.push(save_folder(app));
    content = content.push(
        widget::settings::section().title("Start").add(
            widget::settings::item::builder("Countdown before recording")
                .description(
                    "Three seconds to get ready, so the first moment is not cut off. \
                         Window recordings start at once.",
                )
                .control(widget::toggler(app.countdown).on_toggle(Message::ToggleCountdown)),
        ),
    );
    if !app.editable() {
        content = content.push(text::caption(
            "These choices unlock again before the next recording.",
        ));
    }
    content.into()
}

/// Where recordings with an automatic name are saved. A file chosen for one
/// recording with "Save to" overrides this for that recording only.
fn save_folder(app: &Applet) -> Element<'_, Message> {
    let custom = app.folder.is_some();
    let editable = app.editable();
    widget::settings::section()
        .title("Save recordings in")
        .add(
            widget::settings::item::builder(if custom {
                "Chosen folder"
            } else {
                "Videos folder"
            })
            .description(super::home::destination_description(
                None,
                app.folder.as_deref(),
            ))
            .control(
                widget::Row::new()
                    .spacing(8)
                    .push(
                        controls::standard("Change")
                            .on_press_maybe(editable.then_some(Message::ChooseFolder)),
                    )
                    .push_maybe(custom.then(|| {
                        controls::text::<Message>("Use Videos")
                            .on_press_maybe(editable.then_some(Message::ResetFolder))
                    })),
            ),
        )
        .into()
}

fn profile_hint(profile: Profile) -> &'static str {
    match profile {
        // The numbers are the 1080p30 bitrate each profile asks for.
        Profile::Balanced => "Small files. 6 Mbit/s at 1080p",
        Profile::High => "Sharp text. 9 Mbit/s at 1080p",
        Profile::Maximum => "Best quality. 12 Mbit/s at 1080p",
    }
}

fn frame_rate_hint(frame_rate: FrameRate) -> &'static str {
    match frame_rate {
        FrameRate::Fps30 => "30 fps is enough for most screens",
        FrameRate::Fps60 => "60 fps: smoother motion, larger files",
    }
}

fn resolution_hint(resolution: Resolution) -> &'static str {
    match resolution {
        Resolution::Native => "Record at the captured size",
        Resolution::Cap1080p => "Scale down larger screens",
        Resolution::Cap720p => "The smallest files",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_choice_has_a_hint_that_says_what_it_costs() {
        for profile in Profile::ALL {
            assert!(profile_hint(profile).contains("Mbit/s"), "{profile:?}");
        }
        assert!(frame_rate_hint(FrameRate::Fps30).contains("30"));
        assert!(frame_rate_hint(FrameRate::Fps60).contains("60"));
        for resolution in Resolution::ALL {
            assert!(!resolution_hint(resolution).is_empty());
        }
    }
}
